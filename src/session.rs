//! One exchange for both peers. Receiving and frame delivery keep running while
//! a command is executing. Closing the peer drops the command future immediately.
use std::{
    collections::HashSet,
    io::{self, BufRead},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{sleep, timeout},
};

use crate::{
    backend::{Backend, Capture},
    demo,
    ink::Tone,
    options::{Options, Transport},
    protocol::{self, Screen, Trace},
    readback::Readback,
    renderer::Renderer,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Connected,
    Demo,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlCommand {
    SubmitText(String),
    TestOverlay,
    ClearOverlay,
    Disconnect,
}

#[derive(Clone, Debug)]
pub enum SessionEvent {
    State(ConnectionState),
    Status { text: String, tone: Tone },
    Reply(String),
    Log(String),
    Cleared,
}

pub struct Delivery {
    capture: Capture,
    banner_rev: u64,
    last_frame: watch::Sender<Option<Instant>>,
    completed: oneshot::Sender<()>,
}

impl Delivery {
    pub async fn transmit<E>(self, send: impl Future<Output = Result<(), E>>) -> Result<(), E> {
        if self.capture.banner_revision() == self.banner_rev {
            send.await?;
            if self.capture.banner_revision() == self.banner_rev {
                self.last_frame.send_replace(Some(Instant::now()));
            }
        }
        let _ = self.completed.send(());
        Ok(())
    }
}

pub enum Packet {
    Frame(Vec<u8>, Delivery),
    Json(Value),
}

pub struct Peer {
    pub incoming: mpsc::Sender<Value>,
    pub outgoing: mpsc::Receiver<Packet>,
    pub ready: watch::Receiver<bool>,
}

pub struct Session<'a> {
    opts: &'a Options,
    trace: &'a Trace,
    start: Instant,
    outgoing: mpsc::Sender<Packet>,
    ready: watch::Sender<bool>,
    last_frame: watch::Sender<Option<Instant>>,
    capture: Capture,
    observer: Option<mpsc::UnboundedSender<SessionEvent>>,
}

pub fn pair<'a>(
    opts: &'a Options,
    trace: &'a Trace,
    capture: &Capture,
) -> (Session<'a>, mpsc::Receiver<Value>, Peer) {
    let (send, events) = mpsc::channel(128);
    let (outgoing, receive) = mpsc::channel(8);
    let (ready, connected) = watch::channel(false);
    let session = Session {
        opts,
        trace,
        start: Instant::now(),
        outgoing,
        ready,
        last_frame: watch::channel(None).0,
        capture: capture.clone(),
        observer: None,
    };
    (
        session,
        events,
        Peer {
            incoming: send,
            outgoing: receive,
            ready: connected,
        },
    )
}

pub fn stats(trace: &Trace, event: &Value) {
    trace.record("stats", event);
    println!(
        "[AUDIO] tx={} peak={} rx={} peak={} samples={}",
        event["audio_tx"],
        event["tx_peak"],
        event["audio_rx"],
        event["rx_peak"],
        event["rx_samples"]
    );
}

pub fn log(trace: &Trace, message: &str) {
    println!("{message}");
    trace.record("ui", &json!({"message":message}));
}

impl Session<'_> {
    pub fn with_observer(mut self, observer: mpsc::UnboundedSender<SessionEvent>) -> Self {
        self.observer = Some(observer);
        self
    }

    fn notify(&self, event: SessionEvent) {
        if let Some(observer) = &self.observer {
            let _ = observer.send(event);
        }
    }

    async fn send(&self, message: Value) -> Result<()> {
        self.outgoing
            .send(Packet::Json(message))
            .await
            .context("Peer closed")?;
        Ok(())
    }

    async fn event(&self, event: Value) -> Result<()> {
        self.trace.record("out", &event);
        self.send(json!({"kind":"dc_send","event":event})).await
    }

    async fn frames(&self) -> Result<()> {
        let capture = &self.capture;
        let mut banner = capture.watch_banner();
        let period = Duration::from_secs_f64(1.0 / self.opts.fps);
        let mut failures = 0;
        loop {
            let start = Instant::now();
            let revision = banner.revision();
            let frame = match capture.jpeg_for_revision(revision).await {
                Ok(Some(bytes)) => bytes,
                Ok(None) => {
                    failures = 0;
                    continue;
                }
                Err(e) => {
                    self.last_frame.send_replace(None);
                    failures += 1;
                    eprintln!("[CAPTURE] {e:#}");
                    if failures >= 3 {
                        return Err(e.context("Screen capture failed three times, disconnecting"));
                    }
                    sleep(Duration::from_millis(150)).await;
                    continue;
                }
            };
            failures = 0;
            if capture.banner_revision() != revision {
                continue;
            }
            let permit = self.outgoing.reserve().await.context("Peer closed")?;
            if capture.banner_revision() != revision {
                continue;
            }
            let (completed, delivered) = oneshot::channel();
            permit.send(Packet::Frame(
                frame,
                Delivery {
                    capture: capture.clone(),
                    banner_rev: revision,
                    last_frame: self.last_frame.clone(),
                    completed,
                },
            ));
            // Dropping an obsolete or failed packet also frees the producer.
            let _ = timeout(Duration::from_secs(4), delivered)
                .await
                .context("Frame delivery stalled")?;
            tokio::select! {
                changed = banner.changed() => changed?,
                _ = sleep(period.saturating_sub(start.elapsed())) => {}
            }
        }
    }

    fn fresh(&self) -> bool {
        let max_age = (2.0 / self.opts.fps).max(2.0);
        self.last_frame
            .borrow()
            .is_some_and(|last| last.elapsed().as_secs_f64() <= max_age)
    }

    async fn receive(
        &self,
        mut input: mpsc::Receiver<Value>,
        commands: mpsc::Sender<Value>,
    ) -> Result<()> {
        while let Some(packet) = input.recv().await {
            match packet["kind"].as_str().unwrap_or_default() {
                "stats" => stats(self.trace, &packet),
                "log" => {
                    let message = packet["message"].as_str().unwrap_or_default();
                    log(self.trace, message);
                    self.notify(SessionEvent::Log(message.to_owned()));
                }
                "fatal" => bail!("{}", packet["message"].as_str().unwrap_or("Media error")),
                "dc_open" => self.trace.record("channel", &json!({"state":"open"})),
                "dc_closed" => {
                    self.trace.record("channel", &json!({"state":"closed"}));
                    break;
                }
                "sent" => {
                    self.trace.record("out", &packet["event"]);
                    if packet["event"]["type"] == "audio_clear" {
                        commands
                            .try_send(json!({"type":"audio_clear"}))
                            .context("Input queue full")?;
                    }
                }
                "clear_overlay" => {
                    self.capture.clear_banner();
                    commands
                        .try_send(json!({"type":"annotations.clear"}))
                        .context("Input queue full")?;
                }
                "dc_recv" => {
                    let raw = packet["raw"].as_str().context("Missing channel payload")?;
                    let event: Value = serde_json::from_str(raw)?;
                    self.trace.record("in", &event);
                    let kind = event["type"].as_str().context("Missing event type")?;
                    if kind == "telemetry.frame" {
                        continue;
                    }
                    let elapsed = self.start.elapsed().as_secs_f64();
                    println!(
                        "[{elapsed:5.2}s] [SKYDIVE -> CLIENT] {kind}: {}",
                        raw.chars().take(500).collect::<String>()
                    );
                    match kind {
                        "session.created" => {
                            self.ready.send_replace(true);
                            self.notify(SessionEvent::State(ConnectionState::Connected));
                            self.notify(SessionEvent::Log("Connected to Skydive".into()));
                        }
                        "session.closed" => {
                            let reason = event["reason"].as_str().unwrap_or_default();
                            if !reason.is_empty() {
                                self.notify(SessionEvent::Log(format!("Session closed: {reason}")));
                            }
                            ensure!(
                                !reason.ends_with("_error"),
                                "Skydive closed the session ({reason})"
                            );
                            break;
                        }
                        "computer.commands"
                        | "annotations.clear"
                        | "computer.label.updated"
                        | "computer.safety.started"
                        | "computer.safety.finished" => {
                            ensure!(
                                *self.ready.borrow(),
                                "Received a command before session.created"
                            );
                            commands
                                .try_send(event)
                                .context("Command backlog exceeded")?;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn commands(
        &self,
        backend: &mut Backend,
        mut queue: mpsc::Receiver<Value>,
    ) -> Result<()> {
        let mut readback = self.opts.speak_labels.then(Readback::start);
        let mut executed = HashSet::new();
        let mut steered = false;
        while let Some(event) = queue.recv().await {
            match event["type"].as_str().unwrap_or_default() {
                "computer.label.updated" => {
                    let text = ["title", "text", "label"]
                        .iter()
                        .find_map(|k| event[*k].as_str())
                        .unwrap_or_default();
                    backend.status(text, Tone::Info).await;
                    self.notify(SessionEvent::Status {
                        text: text.to_owned(),
                        tone: Tone::Info,
                    });
                }
                "computer.safety.started" => {
                    backend.status("Safety check…", Tone::Warning).await;
                    self.notify(SessionEvent::Status {
                        text: "Safety check…".into(),
                        tone: Tone::Warning,
                    });
                }
                "computer.safety.finished" if event["outcome"] == "blocked" => {
                    let why = event["explanation"].as_str().unwrap_or("Action blocked");
                    let text = format!("Blocked: {why}");
                    backend.status(&text, Tone::Error).await;
                    self.notify(SessionEvent::Status {
                        text,
                        tone: Tone::Error,
                    });
                }
                "computer.safety.finished" => {
                    backend.status("", Tone::Info).await;
                    self.notify(SessionEvent::Status {
                        text: String::new(),
                        tone: Tone::Info,
                    });
                }
                "annotations.clear" if backend.screen.ink => {
                    backend.execute(&event).await?;
                    self.notify(SessionEvent::Cleared);
                }
                "audio_clear" if readback.is_some() => readback = Some(Readback::start()),
                "computer.commands" => {
                    let mut results = Vec::new();
                    let mut stop = false;
                    let updates = event["updates"]
                        .as_array()
                        .context("Missing command updates")?;
                    for update in updates.iter().filter(|u| u["op"] == "ready") {
                        let id = update["command_id"]
                            .as_str()
                            .context("Missing command id")?;
                        if !executed.insert(id.to_owned()) {
                            continue;
                        }
                        let cmd = &update["command"];
                        let kind = cmd["type"].as_str().unwrap_or_default();
                        stop |= matches!(kind, "computer.stop" | "computer.hangup");
                        let fresh = self.fresh();
                        if !fresh {
                            backend.discard_pending_gesture();
                        }
                        let result = if fresh
                            || matches!(
                                kind,
                                "computer.release" | "computer.hangup" | "computer.stop"
                            ) {
                            backend.execute(cmd).await
                        } else {
                            Err(anyhow::anyhow!("Waiting for a fresh screen capture"))
                        };
                        results.push(protocol::result(id, self.start, result.is_ok()));
                        if let Err(e) = result {
                            let message = format!("{kind}: {e:#}");
                            eprintln!("[COMMAND FAILED] {message}");
                            self.trace
                                .record("failure", &json!({"command_id":id,"message":message}));
                            self.notify(SessionEvent::Log(format!("Command failed: {message}")));
                            if self.opts.transport() == Transport::Chrome {
                                self.send(json!({"kind":"failed","message":message}))
                                    .await?;
                            }
                        } else if let Some(action) = backend.action_request(cmd) {
                            let banner = backend.capture.banner_text();
                            self.trace
                                .record("action", &json!({"name": action, "output": banner}));
                            let summary = match &banner {
                                Some(text) => format!("Sent to Skydive: {text}"),
                                None => format!("Ran @ff {action} (no output)"),
                            };
                            self.notify(SessionEvent::Log(summary.clone()));
                            if self.opts.transport() == Transport::Chrome {
                                self.send(
                                    json!({"kind":"log","message":format!("[ACTION] {summary}")}),
                                )
                                .await?;
                            }
                        } else if kind == "computer.ink" && cmd["tool"] == "text1" {
                            let text = cmd["text"].as_str().unwrap_or_default();
                            if self.opts.transport() == Transport::Rust {
                                println!("[SKYDIVE TEXT] {text}");
                            }
                            if !text.trim().is_empty() {
                                self.notify(SessionEvent::Reply(text.to_owned()));
                            }
                            if let Some(reader) = &mut readback {
                                reader.add(text);
                            }
                        }
                    }
                    if !results.is_empty() {
                        println!(
                            "[{:5.2}s] [CLIENT -> SKYDIVE] computer.command.results ({} cmds)",
                            self.start.elapsed().as_secs_f64(),
                            results.len()
                        );
                        self.event(protocol::acknowledgment(results, backend.modifiers()))
                            .await?;
                    }
                    if !steered && backend.step == 2 && !self.opts.steer_on_step2.is_empty() {
                        steered = true;
                        self.event(protocol::text_event(&self.opts.steer_on_step2))
                            .await?;
                    }
                    if stop || self.opts.sandbox_task() && backend.step == 3 {
                        println!(
                            "[DONE] {}",
                            if stop {
                                "Session ended by model"
                            } else {
                                "Both targets clicked"
                            }
                        );
                        sleep(Duration::from_millis(250)).await;
                        break;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn terminal(&self, renderer: Option<Renderer>) -> Result<()> {
        self.ready.subscribe().wait_for(|ready| *ready).await?;
        println!("[READY] Enter an instruction, /clear to erase drawings, or /quit to disconnect.");
        // A blocking Tokio stdin read would hold runtime shutdown open on SIGINT.
        let (tx, mut lines) = mpsc::channel(16);
        std::thread::Builder::new()
            .name("terminal".into())
            .spawn(move || {
                for line in io::stdin().lock().lines() {
                    if tx.blocking_send(line).is_err() {
                        break;
                    }
                }
            })?;
        while let Some(line) = lines.recv().await {
            match line?.trim() {
                "/quit" => break,
                "/clear" => {
                    self.capture.clear_banner();
                    if let Some(renderer) = &renderer {
                        renderer.apply(&json!({"type":"annotations.clear"})).await?;
                    }
                }
                "" => {}
                text => self.event(protocol::text_event(text)).await?,
            }
        }
        Ok(())
    }

    async fn control(
        &self,
        mut commands: mpsc::Receiver<ControlCommand>,
        renderer: Option<Renderer>,
        screen: Screen,
    ) -> Result<()> {
        let mut ready = self.ready.subscribe();
        while let Some(command) = commands.recv().await {
            match command {
                ControlCommand::Disconnect => break,
                ControlCommand::ClearOverlay => {
                    self.capture.clear_banner();
                    if let Some(renderer) = &renderer {
                        let _ = renderer.apply(&json!({"type":"annotations.clear"})).await;
                        let _ = renderer.status("", Tone::Info).await;
                    }
                    self.notify(SessionEvent::Cleared);
                }
                ControlCommand::TestOverlay => {
                    let result = match &renderer {
                        Some(renderer) => demo::draw_sample_overlay(renderer, screen).await,
                        None => Err(anyhow::anyhow!("no desktop overlay available")),
                    };
                    self.notify(SessionEvent::Log(match result {
                        Ok(()) => "Drew test overlay on active session".into(),
                        Err(e) => format!("Overlay test failed: {e:#}"),
                    }));
                }
                ControlCommand::SubmitText(text) => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if !*ready.borrow() && ready.wait_for(|r| *r).await.is_err() {
                        break;
                    }
                    self.event(protocol::text_event(trimmed)).await?;
                }
            }
        }
        Ok(())
    }

    async fn startup(&self) -> Result<()> {
        let mut ready = self.ready.subscribe();
        timeout(Duration::from_secs(8), ready.wait_for(|r| *r))
            .await
            .context("No session.created message within 8 seconds")??;
        std::future::pending().await
    }

    pub async fn run(self, backend: &mut Backend, input: mpsc::Receiver<Value>) -> Result<()> {
        self.run_with_control(backend, input, None).await
    }

    pub async fn run_with_control(
        self,
        backend: &mut Backend,
        input: mpsc::Receiver<Value>,
        control: Option<mpsc::Receiver<ControlCommand>>,
    ) -> Result<()> {
        let (send, commands) = mpsc::channel(256);
        let renderer = backend.renderer.clone();
        let control_renderer = renderer.clone();
        let screen = backend.screen;
        let has_control = control.is_some();
        let control_fut = async {
            match control {
                Some(rx) => self.control(rx, control_renderer, screen).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            result = self.receive(input,send) => result,
            result = self.commands(backend,commands) => result,
            result = self.frames() => result,
            result = self.startup(), if self.opts.transport()==Transport::Rust => result,
            result = self.terminal(renderer), if self.opts.interactive => result,
            result = control_fut, if has_control => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::capture::Source;
    use clap::Parser;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    async fn receive(peer: &Peer, event: Value) -> Result<()> {
        peer.incoming
            .send(json!({"kind":"dc_recv","raw":event.to_string()}))
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn only_unique_ready_commands_receive_ordered_results() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
        let driver = async {
            receive(&peer, json!({"type":"session.created"})).await?;
            let Packet::Frame(jpeg, sent) = peer.outgoing.recv().await.unwrap() else {
                panic!()
            };
            assert!(jpeg.starts_with(&[0xff, 0xd8]));
            sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
            let click = json!({"op":"ready","command_id":"b","command":{"type":"computer.click","x":310,"y":360}});
            receive(&peer,json!({"type":"computer.commands","updates":[
                {"op":"begin","command_id":"a","command":{"type":"computer.ink"}},
                {"op":"delta","command_id":"a"},
                {"op":"ready","command_id":"a","command":{"type":"computer.ink","tool":"text1","points":[]}},
                click,click
            ]})).await?;
            loop {
                match peer.outgoing.recv().await.context("No acknowledgment")? {
                    Packet::Frame(_, sent) => {
                        sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                    }
                    Packet::Json(reply) => {
                        assert_eq!(reply["kind"], "dc_send");
                        let ack = &reply["event"];
                        assert_eq!(ack["type"], "computer.command.results");
                        let results = ack["results"].as_array().unwrap();
                        assert_eq!(results.len(), 2);
                        assert_eq!(results[0]["command_id"], "a");
                        assert_eq!(results[0]["code"], "execution_failed");
                        assert!(results[0]["timestamp"].is_u64());
                        assert_eq!(results[1]["command_id"], "b");
                        assert_eq!(results[1]["status"], "succeeded");
                        break;
                    }
                }
            }
            peer.incoming.send(json!({"kind":"dc_closed"})).await?;
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(5), async {
            tokio::try_join!(session.run(&mut backend, events), driver)
        })
        .await??;
        assert_eq!(backend.step, 2);
        Ok(())
    }

    #[tokio::test]
    async fn banner_changes_count_only_consecutive_capture_failures() -> Result<()> {
        use crate::{actions::Actions, renderer::Request};
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let (renderer, mut requests) = Renderer::channel();
        let capture = Capture::new(Source::Sandbox(renderer));
        let (session, _, _peer) = pair(&opts, &trace, &capture);
        session.last_frame.send_replace(Some(Instant::now()));
        let mut frames = std::pin::pin!(session.frames());
        let plain = Renderer::sandbox(false)?.frame().await?;
        for attempt in 1..=5 {
            let Some(Request::Frame(reply)) = (tokio::select! {
                result = &mut frames => panic!("early exit: {result:?}"),
                request = requests.recv() => request,
            }) else {
                panic!()
            };
            if attempt == 2 {
                capture.clear_banner();
                reply.send(Ok(plain.clone())).unwrap();
                continue;
            }
            Actions::show_result(
                "list",
                Ok(attempt.to_string()),
                &capture,
                capture.banner_revision(),
            )?;
            reply
                .send(Err(anyhow::anyhow!("capture {attempt}")))
                .unwrap();
            if attempt < 5 {
                assert!(futures_util::poll!(&mut frames).is_pending());
                assert!(!session.fresh());
            }
        }
        let error = timeout(Duration::from_secs(1), frames).await?.unwrap_err();
        assert_eq!(
            error.to_string(),
            "Screen capture failed three times, disconnecting"
        );
        assert_eq!(error.root_cause().to_string(), "capture 5");
        Ok(())
    }

    #[tokio::test]
    async fn banner_changes_discard_capturing_and_queued_frames() -> Result<()> {
        use crate::{actions::Actions, renderer::Request};
        let opts = Options::parse_from(["freefall", "--fps", "0.01"]);
        let trace = Trace::default();
        let (renderer, mut requests) = Renderer::channel();
        let capture = Capture::new(Source::Sandbox(renderer));
        let (session, _, mut peer) = pair(&opts, &trace, &capture);
        let plain = Renderer::sandbox(false)?.frame().await?;
        let show = |text: &str| {
            Actions::show_result("list", Ok(text.into()), &capture, capture.banner_revision())
        };
        show("first")?;
        let driver = async {
            let Some(Request::Frame(reply)) = requests.recv().await else {
                panic!()
            };
            capture.clear_banner();
            reply.send(Ok(plain.clone())).unwrap();
            for next in [Some("second"), Some("third"), None] {
                let request = tokio::select! {
                    request = requests.recv() => request,
                    _ = peer.outgoing.recv() => bail!("obsolete capture queued"),
                };
                let Some(Request::Frame(reply)) = request else {
                    panic!()
                };
                reply.send(Ok(plain.clone())).unwrap();
                let Some(Packet::Frame(_, delivery)) = peer.outgoing.recv().await else {
                    panic!()
                };
                match next {
                    Some(text) => show(text)?,
                    None => {
                        capture.clear_banner();
                    }
                }
                delivery
                    .transmit(async { bail!("obsolete banner frame sent") })
                    .await?;
                assert!(!session.fresh());
            }
            let Some(Request::Frame(reply)) = requests.recv().await else {
                panic!()
            };
            reply.send(Ok(plain.clone())).unwrap();
            let Some(Packet::Frame(bytes, delivery)) = peer.outgoing.recv().await else {
                panic!()
            };
            assert!(bytes == plain);
            delivery
                .transmit(async { Ok::<_, anyhow::Error>(()) })
                .await?;
            assert!(session.fresh());
            Ok(())
        };
        tokio::select! {
            result = session.frames() => result,
            result = timeout(Duration::from_secs(5), driver) => result?,
        }
    }

    #[tokio::test]
    async fn three_failed_captures_end_the_session_without_a_placeholder() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let attempts = Arc::new(AtomicUsize::new(0));
        backend.capture = Capture::new(Source::Unavailable(attempts.clone()));
        let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
        let error = session.run(&mut backend, events).await.unwrap_err();
        assert!(error.to_string().contains("capture failed"));
        assert_eq!(attempts.load(Ordering::Relaxed), 3);
        assert!(peer.outgoing.recv().await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn disconnect_interrupts_an_in_flight_batch() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (session, events, peer) = pair(&opts, &trace, &backend.capture);
        session.last_frame.send_replace(Some(Instant::now()));
        receive(&peer, json!({"type":"session.created"})).await?;
        receive(&peer,json!({"type":"computer.commands","updates":[
            {"op":"ready","command_id":"wait","command":{"type":"computer.sleep","seconds":2}},
            {"op":"ready","command_id":"click","command":{"type":"computer.click","x":310,"y":360}}
        ]})).await?;
        let disconnect = async {
            sleep(Duration::from_millis(50)).await;
            peer.incoming.send(json!({"kind":"dc_closed"})).await?;
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(1), async {
            tokio::try_join!(session.run(&mut backend, events), disconnect)
        })
        .await??;
        assert_eq!(backend.step, 1);
        Ok(())
    }

    #[tokio::test]
    async fn overlay_test_reports_the_result_once() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--bar"]);
        let trace = Trace::default();
        let backend = Backend::open(&opts).await?;
        let (session, _events, _peer) = pair(&opts, &trace, &backend.capture);
        let (tx, mut events) = mpsc::unbounded_channel();
        let session = session.with_observer(tx);
        for (renderer, expected) in [
            (backend.renderer, "Drew test overlay on active session"),
            (None, "Overlay test failed: no desktop overlay available"),
        ] {
            let (tx, commands) = mpsc::channel(1);
            tx.send(ControlCommand::TestOverlay).await?;
            drop(tx);
            session
                .control(commands, renderer, crate::sandbox::SCREEN)
                .await?;
            assert!(matches!(events.try_recv()?, SessionEvent::Log(msg) if msg == expected));
            assert!(events.try_recv().is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn control_channel_dispatches_text_overlay_clear_and_disconnect() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--bar"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
        let (ctrl_tx, ctrl_rx) = mpsc::channel(8);
        let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
        let session = session.with_observer(obs_tx);

        let driver = async {
            receive(&peer, json!({"type":"session.created"})).await?;
            let Packet::Frame(_, sent) = peer.outgoing.recv().await.unwrap() else {
                panic!("expected initial frame")
            };
            sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;

            ctrl_tx
                .send(ControlCommand::SubmitText("Highlight the sidebar".into()))
                .await?;
            let sent_text = loop {
                match peer.outgoing.recv().await.context("No text event")? {
                    Packet::Frame(_, sent) => {
                        sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                    }
                    Packet::Json(msg) => break msg,
                }
            };
            assert_eq!(sent_text["kind"], "dc_send");
            assert_eq!(sent_text["event"]["type"], "input.text.append");
            assert_eq!(sent_text["event"]["text"], "Highlight the sidebar");

            receive(
                &peer,
                json!({"type":"computer.commands","updates":[
                    {"op":"ready","command_id":"r1","command":{
                        "type":"computer.ink","tool":"text1","color":"cyan",
                        "points":["100,100"],"text":"Look on the left"
                    }}
                ]}),
            )
            .await?;

            // Wait for command acknowledgment so we know the reply was processed.
            loop {
                match peer.outgoing.recv().await.context("No ack")? {
                    Packet::Frame(_, sent) => {
                        sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                    }
                    Packet::Json(msg) if msg["event"]["type"] == "computer.command.results" => {
                        break;
                    }
                    Packet::Json(_) => {}
                }
            }

            ctrl_tx.send(ControlCommand::ClearOverlay).await?;
            ctrl_tx.send(ControlCommand::Disconnect).await?;
            Ok::<(), anyhow::Error>(())
        };

        timeout(Duration::from_secs(5), async {
            tokio::try_join!(
                session.run_with_control(&mut backend, events, Some(ctrl_rx)),
                driver
            )
        })
        .await??;

        let mut saw_connected = false;
        let mut saw_reply = false;
        let mut saw_cleared = false;
        while let Ok(ev) = obs_rx.try_recv() {
            match ev {
                SessionEvent::State(ConnectionState::Connected) => saw_connected = true,
                SessionEvent::Reply(text) if text == "Look on the left" => saw_reply = true,
                SessionEvent::Cleared => saw_cleared = true,
                _ => {}
            }
        }
        assert!(saw_connected);
        assert!(saw_reply);
        assert!(saw_cleared);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn action_audit_logs_and_local_clears_work_on_native_and_chrome() -> Result<()> {
        let make_desktop = async |args: &[&str]| -> Result<(Options, Backend)> {
            let mut opts = Options::parse_from(args);
            opts.actions = serde_json::from_value(json!({
                "echo": {"description":"Echo", "argv":["sh","-c","echo hello"]}
            }))?;
            opts.actions.validate()?;
            let mut backend = Backend::open(&opts).await?;
            backend.use_desktop_input_for_tests();
            Ok((opts, backend))
        };

        // Native transport with observer (--bar) + ControlCommand::ClearOverlay.
        {
            let (opts, mut backend) = make_desktop(&["freefall", "--bar"]).await?;
            let trace = Trace::default();
            let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
            let (ctrl_tx, ctrl_rx) = mpsc::channel(8);
            let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
            let session = session.with_observer(obs_tx);
            let capture = backend.capture.clone();
            let plain = capture.jpeg().await?;
            let driver = async {
                receive(&peer, json!({"type":"session.created"})).await?;
                let Packet::Frame(_, sent) = peer.outgoing.recv().await.unwrap() else {
                    panic!()
                };
                sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                receive(
                    &peer,
                    json!({"type":"computer.commands","updates":[
                        {"op":"ready","command_id":"a1","command":{"type":"computer.text","text":"@ff echo"}}
                    ]}),
                )
                .await?;
                loop {
                    match peer.outgoing.recv().await.context("No ack")? {
                        Packet::Frame(_, sent) => {
                            sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                        }
                        Packet::Json(msg) if msg["event"]["type"] == "computer.command.results" => {
                            break;
                        }
                        Packet::Json(_) => {}
                    }
                }
                assert_eq!(capture.banner_text().as_deref(), Some("@ff echo • hello"));
                assert!(capture.jpeg().await? != plain);
                ctrl_tx.send(ControlCommand::ClearOverlay).await?;
                timeout(Duration::from_secs(1), async {
                    while capture.banner_text().is_some() {
                        sleep(Duration::from_millis(5)).await;
                    }
                })
                .await?;
                assert!(capture.jpeg().await? == plain);
                ctrl_tx.send(ControlCommand::Disconnect).await?;
                Ok::<(), anyhow::Error>(())
            };
            timeout(Duration::from_secs(5), async {
                tokio::try_join!(
                    session.run_with_control(&mut backend, events, Some(ctrl_rx)),
                    driver
                )
            })
            .await??;
            let mut saw_action_log = false;
            let mut saw_cleared = false;
            while let Ok(ev) = obs_rx.try_recv() {
                match ev {
                    SessionEvent::Log(msg) if msg == "Sent to Skydive: @ff echo • hello" => {
                        saw_action_log = true;
                    }
                    SessionEvent::Cleared => saw_cleared = true,
                    _ => {}
                }
            }
            assert!(saw_action_log);
            assert!(saw_cleared);
        }

        // Chrome transport emits local log packet and clears banner on clear_overlay.
        {
            let (opts, mut backend) =
                make_desktop(&["freefall", "--ui", "--transport", "chrome"]).await?;
            let trace = Trace::default();
            let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
            let capture = backend.capture.clone();
            let plain = capture.jpeg().await?;
            let driver = async {
                receive(&peer, json!({"type":"session.created"})).await?;
                let Packet::Frame(_, sent) = peer.outgoing.recv().await.unwrap() else {
                    panic!()
                };
                sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                receive(
                    &peer,
                    json!({"type":"computer.commands","updates":[
                        {"op":"ready","command_id":"a1","command":{"type":"computer.text","text":"@ff echo"}}
                    ]}),
                )
                .await?;
                let mut saw_log = false;
                loop {
                    match peer.outgoing.recv().await.context("No ack")? {
                        Packet::Frame(_, sent) => {
                            sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                        }
                        Packet::Json(msg) if msg["kind"] == "log" => {
                            assert_eq!(
                                msg["message"].as_str(),
                                Some("[ACTION] Sent to Skydive: @ff echo • hello")
                            );
                            saw_log = true;
                        }
                        Packet::Json(msg) if msg["event"]["type"] == "computer.command.results" => {
                            break;
                        }
                        Packet::Json(_) => {}
                    }
                }
                assert!(saw_log);
                assert!(capture.jpeg().await? != plain);
                peer.incoming.send(json!({"kind":"clear_overlay"})).await?;
                timeout(Duration::from_secs(1), async {
                    while capture.banner_text().is_some() {
                        sleep(Duration::from_millis(5)).await;
                    }
                })
                .await?;
                assert!(capture.jpeg().await? == plain);
                peer.incoming.send(json!({"kind":"dc_closed"})).await?;
                Ok::<(), anyhow::Error>(())
            };
            timeout(Duration::from_secs(5), async {
                tokio::try_join!(session.run(&mut backend, events), driver)
            })
            .await??;
        }
        Ok(())
    }
}
