//! The Chrome peer is served on loopback. Only the active WebSocket can signal
//! an offer, and dropping that connection cancels any pending HTTP request.
use std::{
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{
        Query, Request, State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket},
    },
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{Mutex as AsyncMutex, mpsc},
    time::{interval, sleep, timeout},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    backend::{Backend, Capture},
    brand,
    ink::Tone,
    options::{Mode, Options, chrome},
    process::{command, isolate_process_group, terminate_gracefully},
    protocol::{self, Screen, Trace},
    renderer::Renderer,
    session::{self, Packet},
};

fn page(opts: &Options, screen: Screen) -> String {
    let connect = !opts.ui || opts.auto_connect;
    let mut target = match opts.mode {
        Mode::Sandbox => "Sandbox",
        Mode::Linux => "Linux desktop",
        Mode::Windows => "Windows desktop",
        Mode::Android => "Android",
    }
    .to_owned();
    if opts.mode != Mode::Sandbox && screen.ink && opts.has_local_actions() {
        target.push_str(" · @ff actions");
    }
    include_str!("ui.html")
        .replace("@WIDTH@", &screen.width.to_string())
        .replace("@HEIGHT@", &screen.height.to_string())
        .replace("@TARGET@", &target)
        .replace("@MIC@", &opts.ui.to_string())
        .replace("@AUTO@", &connect.to_string())
        .replace("@INK@", if screen.ink { "" } else { "disabled" })
        .replace(
            "@PREVIEW@",
            if opts.mode.is_desktop() { "hidden" } else { "" },
        )
        .replace("@ICON@", &BASE64_STANDARD.encode(brand::ICON))
        .replace("@WORDMARK@", &BASE64_STANDARD.encode(brand::WORDMARK_DARK))
}

struct OfferSlot {
    id: Uuid,
    cancel: CancellationToken,
    used: bool,
}

struct App {
    opts: Options,
    trace: Trace,
    screen: Screen,
    renderer: Option<Renderer>,
    capture: Capture,
    backend: Arc<AsyncMutex<Backend>>,
    active: Mutex<Option<OfferSlot>>,
    stop: CancellationToken,
    finished: mpsc::Sender<Result<()>>,
    port: u16,
}

type Shared = Arc<App>;

struct Lease(Shared, Uuid);
impl Drop for Lease {
    fn drop(&mut self) {
        let mut active = self.0.active.lock().unwrap();
        if let Some(slot) = active.take_if(|slot| slot.id == self.1) {
            slot.cancel.cancel();
        }
    }
}

fn allowed_request(request: &Request, port: u16) -> bool {
    let header = |name| {
        request
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
    };
    let host = header("host");
    (host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}"))
        && header("sec-fetch-site") != "cross-site"
        && (request.uri().path() == "/" || header("origin") == format!("http://{host}"))
}

async fn local_only(State(app): State<Shared>, request: Request, next: Next) -> Response {
    if !allowed_request(&request, app.port) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn index(State(app): State<Shared>) -> Html<String> {
    Html(page(&app.opts, app.screen))
}

#[derive(Deserialize)]
struct Offer {
    id: String,
    sdp: String,
}

async fn offer(State(app): State<Shared>, Json(body): Json<Offer>) -> Result<Response, StatusCode> {
    let id = Uuid::parse_str(&body.id).map_err(|_| StatusCode::BAD_REQUEST)?;
    let cancel = {
        let mut active = app.active.lock().unwrap();
        let slot = active
            .as_mut()
            .filter(|s| s.id == id && !s.used)
            .ok_or(StatusCode::CONFLICT)?;
        slot.used = true;
        slot.cancel.clone()
    };
    let reply = tokio::select! {
        biased;
        _ = cancel.cancelled()=>return Err(StatusCode::GONE),
        result = protocol::signal(&app.opts,app.screen,&app.trace,&body.sdp)=>result,
    };
    match reply {
        Ok((status, sdp)) if status.is_success() => {
            Ok((status, Json(json!({"transport":{"sdp":sdp}}))).into_response())
        }
        Ok((status, _)) => Err(status),
        Err(e) => {
            eprintln!("[OFFER] {e:#}");
            Err(StatusCode::BAD_GATEWAY)
        }
    }
}

async fn browser_log(State(app): State<Shared>, Json(message): Json<Value>) -> Json<Value> {
    if let Some(line) = message["message"].as_str() {
        session::log(&app.trace, line);
    }
    Json(json!({"ok":true}))
}

async fn overlay(app: Shared, test: bool) -> Response {
    match update_overlay(&app, test).await {
        Ok(Some(jpeg)) => ([(header::CONTENT_TYPE, "image/jpeg")], jpeg).into_response(),
        Ok(None) => Json(json!({"ok":true})).into_response(),
        Err(e) => Json(json!({"ok":false, "reason":e.to_string()})).into_response(),
    }
}

async fn update_overlay(app: &App, test: bool) -> Result<Option<Vec<u8>>> {
    if !test {
        app.capture.clear_banner();
    }
    let renderer = app.renderer.as_ref().context("Overlay unavailable")?;
    if test {
        let (x, y) = (app.screen.width as i32 / 2, app.screen.height as i32 / 2);
        let points = [
            [x - 180, y - 70],
            [x + 180, y - 70],
            [x + 180, y + 70],
            [x - 180, y + 70],
            [x - 180, y - 70],
        ];
        renderer
            .apply(&json!({
                "type":"computer.ink", "tool":"pen", "color":"cyan", "points":points, "size":4
            }))
            .await?;
        renderer
            .apply(&json!({
                "type":"computer.ink", "tool":"text1", "color":"cyan", "points":[[x-140,y-18]],
                "size":26, "text":"freefall Overlay OK"
            }))
            .await?;
    } else {
        renderer.apply(&json!({"type":"annotations.clear"})).await?;
        renderer.status("", Tone::Info).await?;
    }
    if app.opts.mode == Mode::Sandbox && app.active.lock().unwrap().is_none() {
        return Ok(Some(renderer.frame().await?));
    }
    Ok(None)
}

async fn read(mut stream: SplitStream<WebSocket>, incoming: mpsc::Sender<Value>) -> Result<()> {
    while let Some(frame) = timeout(Duration::from_secs(25), stream.next())
        .await
        .context("Browser heartbeat expired")?
    {
        match frame? {
            Message::Text(data) => incoming.send(serde_json::from_str(&data)?).await?,
            Message::Close(_) => break,
            _ => {}
        }
    }
    Ok(())
}

async fn write(
    sink: &mut SplitSink<WebSocket, Message>,
    mut outgoing: mpsc::Receiver<Packet>,
) -> Result<()> {
    let mut heartbeat = interval(Duration::from_secs(10));
    loop {
        tokio::select! {
            _ = heartbeat.tick()=>sink.send(Message::Ping(Default::default())).await?,
            packet = outgoing.recv()=> match packet {
                Some(Packet::Frame(frame,delivered))=>{
                    delivered.transmit(sink.send(Message::Binary(frame.into()))).await?;
                }
                Some(Packet::Json(value))=>sink.send(Message::Text(value.to_string().into())).await?,
                None=>break,
            }
        }
    }
    Ok(())
}

async fn connection(
    app: Shared,
    lease: Lease,
    socket: WebSocket,
    mut backend: tokio::sync::OwnedMutexGuard<Backend>,
) {
    let (mut sink, stream) = socket.split();
    let (session, events, peer) = session::pair(&app.opts, &app.trace, &backend.capture);
    let mut reason = "Disconnected";
    let mut code = 1000;
    let limit = async {
        if let Some(limit) = app.opts.limit() {
            sleep(limit).await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    let result = tokio::select! {
        _ = app.stop.cancelled()=>Ok(()),
        _ = limit=>{
            reason = "Session time limit reached";
            println!("[TIMEOUT] {reason}");
            Ok(())
        }
        result = session.run(&mut backend,events)=>result,
        result = read(stream,peer.incoming)=>result,
        result = write(&mut sink,peer.outgoing)=>result,
    };
    drop(lease);
    if let Err(e) = &result {
        eprintln!("[SESSION] {e:#}");
        reason = "Session failed. Check freefall logs.";
        code = 1011;
    }
    app.trace.record("end", &json!({"transport":"chrome"}));
    let close = sink.send(Message::Close(Some(CloseFrame {
        code,
        reason: reason.into(),
    })));
    let _ = tokio::join!(timeout(Duration::from_millis(500), close), backend.reset());
    drop(backend);
    if !app.opts.ui {
        let outcome = result.and_then(|_| {
            ensure!(
                *peer.ready.borrow(),
                "Connection closed before the session started"
            );
            Ok(())
        });
        let _ = app.finished.send(outcome).await;
    }
}

#[derive(Deserialize)]
struct ConnectionId {
    id: String,
}

async fn upgrade(
    State(app): State<Shared>,
    Query(query): Query<ConnectionId>,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    let id = Uuid::parse_str(&query.id).map_err(|_| StatusCode::BAD_REQUEST)?;
    // The next upgrade can arrive before the previous socket's close frame.
    let backend = tokio::select! {
        biased;
        _ = app.stop.cancelled() => return Err(StatusCode::GONE),
        result = timeout(Duration::from_secs(1), app.backend.clone().lock_owned()) => {
            result.map_err(|_| StatusCode::CONFLICT)?
        }
    };
    *app.active.lock().unwrap() = Some(OfferSlot {
        id,
        cancel: app.stop.child_token(),
        used: false,
    });
    let lease = Lease(app.clone(), id);
    Ok(ws
        .max_message_size(1024 * 1024)
        .on_upgrade(move |socket| connection(app, lease, socket, backend)))
}

fn routes(app: Shared) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/offer", post(offer))
        .route("/log", post(browser_log))
        .route(
            "/overlay/test",
            post(|State(app): State<Shared>| overlay(app, true)),
        )
        .route(
            "/overlay/clear",
            post(|State(app): State<Shared>| overlay(app, false)),
        )
        .route("/ws", get(upgrade))
        .layer(middleware::from_fn_with_state(app.clone(), local_only))
        .with_state(app)
}

async fn headless(app: &App, url: &str, mut finished: mpsc::Receiver<Result<()>>) -> Result<()> {
    let chrome = chrome().context("Chrome or Chromium required for --transport chrome")?;
    let profile = tempfile::Builder::new()
        .prefix("freefall-chrome-")
        .tempdir()?;
    let mut cmd = command(chrome);
    cmd.arg("--headless=new")
        .arg(format!("--user-data-dir={}", profile.path().display()))
        .args([
            "--no-first-run",
            "--password-store=basic",
            "--mute-audio",
            "--disable-background-networking",
            "--autoplay-policy=no-user-gesture-required",
        ])
        .arg(url)
        .env_remove("CODEX_HOME");
    isolate_process_group(&mut cmd);
    let mut child = cmd.spawn()?;
    let result = tokio::select! {
        outcome = finished.recv()=>outcome.context("Browser stopped")?,
        status = child.wait()=>Err(anyhow::anyhow!("Chrome exited with {}",status?)),
        signal = crate::interrupt()=>signal,
        _ = sleep(app.opts.limit().unwrap()+Duration::from_secs(3))=>Err(anyhow::anyhow!("Browser session timed out")),
    };
    app.stop.cancel();
    terminate_gracefully(&mut child, Duration::from_secs(3)).await;
    result
}

pub async fn run(opts: Options, backend: Backend, trace: Trace) -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, opts.port)).await?;
    let port = listener.local_addr()?.port();
    let url = format!("http://127.0.0.1:{port}/");
    let (finished, outcome) = mpsc::channel(1);
    let app = Arc::new(App {
        opts,
        trace,
        port,
        finished,
        screen: backend.screen,
        renderer: backend.renderer.clone(),
        capture: backend.capture.clone(),
        backend: Arc::new(AsyncMutex::new(backend)),
        active: Mutex::new(None),
        stop: CancellationToken::new(),
    });
    let server = axum::serve(listener, routes(app.clone()))
        .with_graceful_shutdown(app.stop.clone().cancelled_owned());
    let mut server = tokio::spawn(async move { server.await });
    println!(
        "[SERVER] freefall listening on {url} (mode={:?})",
        app.opts.mode
    );
    let client = async {
        if app.opts.ui {
            println!("[UI] Open {url} in Chrome and click Connect to start a live session.");
            crate::interrupt().await
        } else {
            headless(&app, &url, outcome).await
        }
    };
    tokio::pin!(client);
    let result = tokio::select! {
        result = &mut client => result,
        ended = &mut server => {
            ended??;
            // Headless shutdown stops the server before it finishes reaping Chrome.
            ensure!(app.stop.is_cancelled(), "Control server stopped unexpectedly");
            client.await
        }
    };
    app.stop.cancel();
    if !server.is_finished() && timeout(Duration::from_secs(2), &mut server).await.is_err() {
        server.abort();
    }
    // Upgraded WebSockets outlive the HTTP server until their input has been released.
    let _guard = timeout(Duration::from_secs(6), app.backend.lock())
        .await
        .context("Timed out releasing browser input")?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn local_actions_are_visible_only_when_available() -> Result<()> {
        let mut opts = Options::parse_from([
            "freefall",
            "--ui",
            "--mode",
            "linux",
            "--session-config",
            "examples/hyprland.json",
        ]);
        opts.load_session_config()?;
        let mut screen = crate::sandbox::SCREEN;
        assert!(page(&opts, screen).contains("Linux desktop · @ff actions"));
        screen.ink = false;
        assert!(!page(&opts, screen).contains("@ff actions"));
        Ok(())
    }

    #[test]
    fn browser_defaults_and_preview_follow_the_target() {
        let opts = Options::parse_from(["freefall", "--ui", "--mode", "linux"]);
        let html = page(
            &opts,
            Screen {
                width: 1720,
                height: 720,
                ink: true,
            },
        );
        for token in [
            "AUTO_CONNECT = false",
            "USE_MIC = true",
            "Linux desktop",
            "width=\"1720\" height=\"720\" hidden",
            "negotiated: true, id: 0",
            "sessionBtn",
            "testOverlayBtn",
            "clearAudioBtn",
            "remoteAudio",
            "muteMicBtn",
        ] {
            assert!(html.contains(token), "{token}");
        }
        let opts = Options::parse_from(["freefall", "--transport", "chrome"]);
        let html = page(&opts, crate::sandbox::SCREEN);
        assert!(html.contains("AUTO_CONNECT = true") && html.contains("USE_MIC = false"));
    }

    #[tokio::test]
    async fn browser_clear_overlay_clears_capture_banner() -> Result<()> {
        use crate::backend::capture::ActionBanner;

        let opts = Options::parse_from(["freefall", "--ui"]);
        let backend = Backend::open(&opts).await?;
        let capture = backend.capture.clone();
        let plain = capture.jpeg().await?;
        let rev = capture.clear_banner();
        capture.set_banner_if_unchanged(
            rev,
            ActionBanner::new("@ff os • Linux", "cyan").context("banner")?,
        );
        assert!(capture.jpeg().await? != plain);

        let (finished, _rx) = mpsc::channel(1);
        let app = App {
            opts,
            trace: Trace::default(),
            port: 0,
            finished,
            screen: backend.screen,
            renderer: backend.renderer.clone(),
            capture: backend.capture.clone(),
            backend: Arc::new(AsyncMutex::new(backend)),
            active: Mutex::new(None),
            stop: CancellationToken::new(),
        };
        let frame = update_overlay(&app, false).await?;
        assert!(frame.is_some());
        assert!(capture.banner_text().is_none());
        assert!(capture.jpeg().await? == plain);
        Ok(())
    }
}
