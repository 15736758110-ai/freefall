//! One exchange for both peers. Receiving and frame delivery keep running while
//! a command is executing. Closing the peer drops the command future immediately.
use std::{
    collections::HashSet,
    io::{self, BufRead},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, watch},
    time::{sleep, timeout},
};

use crate::{
    backend::{Backend, Capture},
    demo,
    ink::{self, Tone},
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

pub enum Packet {
    Frame(Vec<u8>, watch::Sender<Option<Instant>>),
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
    // FIFO renderer replies can wake the command and local clear futures in either order.
    speech: tokio::sync::Mutex<()>,
    disconnected: AtomicBool,
    observer: Option<mpsc::UnboundedSender<SessionEvent>>,
}

pub fn pair<'a>(opts: &'a Options, trace: &'a Trace) -> (Session<'a>, mpsc::Receiver<Value>, Peer) {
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
        speech: tokio::sync::Mutex::new(()),
        disconnected: AtomicBool::new(false),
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

pub(crate) fn clear_speech(transport: Transport) {
    if transport == Transport::Rust {
        println!("[SKYDIVE CLEAR]");
    }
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

    fn disconnected(&self, reason: impl std::fmt::Display) {
        if self.opts.transport() == Transport::Rust
            && !self.disconnected.swap(true, Ordering::AcqRel)
        {
            println!("[DISCONNECTED] {reason}");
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

    async fn frames(&self, capture: Capture) -> Result<()> {
        let period = Duration::from_secs_f64(1.0 / self.opts.fps);
        let mut failures = 0;
        loop {
            let start = Instant::now();
            let frame = match capture.jpeg().await {
                Ok(bytes) => bytes,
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
            let mut delivered = self.last_frame.subscribe();
            self.outgoing
                .send(Packet::Frame(frame, self.last_frame.clone()))
                .await
                .context("Peer closed")?;
            timeout(Duration::from_secs(4), delivered.changed())
                .await
                .context("Frame delivery stalled")??;
            sleep(period.saturating_sub(start.elapsed())).await;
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
                    self.disconnected("Data channel closed");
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
                "clear_overlay" => commands
                    .try_send(json!({"type":"annotations.clear"}))
                    .context("Input queue full")?,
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
                            if reason.is_empty() {
                                self.disconnected("Session closed");
                            } else {
                                self.disconnected(format_args!("Session closed ({reason})"));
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
                    let _speech =
                        (self.opts.transport() == Transport::Rust).then(|| self.speech.lock());
                    let _speech = match _speech {
                        Some(fut) => Some(fut.await),
                        None => None,
                    };
                    let cleared = backend.execute_command(&event).await?;
                    if cleared {
                        clear_speech(self.opts.transport());
                        if readback.is_some() {
                            readback = Some(Readback::start());
                        }
                    }
                    self.notify(SessionEvent::Cleared);
                }
                "audio_clear" => {
                    let _speech = if self.opts.transport() == Transport::Rust {
                        Some(self.speech.lock().await)
                    } else {
                        None
                    };
                    clear_speech(self.opts.transport());
                    if readback.is_some() {
                        readback = Some(Readback::start());
                    }
                }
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
                        let reply = ink::is_reply(cmd);
                        let _speech = if (reply || ink::is_drawing(kind))
                            && self.opts.transport() == Transport::Rust
                        {
                            Some(self.speech.lock().await)
                        } else {
                            None
                        };
                        let fresh = self.fresh();
                        if !fresh {
                            backend.discard_pending_gesture();
                        }
                        let result = if fresh
                            || matches!(
                                kind,
                                "computer.release" | "computer.hangup" | "computer.stop"
                            ) {
                            backend.execute_command(cmd).await
                        } else {
                            Err(anyhow::anyhow!("Waiting for a fresh screen capture"))
                        };
                        results.push(protocol::result(id, self.start, result.is_ok()));
                        match result {
                            Err(e) => {
                                let message = format!("{kind}: {e:#}");
                                eprintln!("[COMMAND FAILED] {message}");
                                self.trace
                                    .record("failure", &json!({"command_id":id,"message":message}));
                                self.notify(SessionEvent::Log(format!(
                                    "Command failed: {message}"
                                )));
                                if self.opts.transport() == Transport::Chrome {
                                    self.send(json!({"kind":"failed","message":message}))
                                        .await?;
                                }
                            }
                            Ok(true) => {
                                clear_speech(self.opts.transport());
                                if readback.is_some() {
                                    readback = Some(Readback::start());
                                }
                            }
                            Ok(false) if reply => {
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
                            Ok(false) => {}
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
                        if stop {
                            self.disconnected("Remote hangup");
                            println!("[DONE] Session ended by model");
                        } else {
                            println!("[DONE] Both targets clicked");
                        }
                        sleep(Duration::from_millis(250)).await;
                        break;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn clear_overlay(&self, renderer: Option<&Renderer>) -> Result<()> {
        let _speech = self.speech.lock().await;
        let result = match renderer {
            Some(renderer) => renderer
                .apply(&json!({"type":"annotations.clear"}))
                .await
                .map(|_| ()),
            None => Ok(()),
        };
        clear_speech(self.opts.transport());
        result
    }

    async fn set_overlay_visible(&self, renderer: Option<&Renderer>, visible: bool) {
        match renderer {
            Some(renderer) => {
                if let Err(error) = renderer.set_visible(visible).await {
                    eprintln!("[OVERLAY] Visibility change failed: {error:#}");
                }
            }
            None => eprintln!("[OVERLAY] No desktop overlay available"),
        }
    }

    async fn terminal(&self, renderer: Option<Renderer>) -> Result<()> {
        self.ready.subscribe().wait_for(|ready| *ready).await?;
        println!(
            "[READY] Enter an instruction, /overlay off or /overlay on to hide or show overlay ink, /clear to erase drawings, or /quit to disconnect."
        );
        // A blocking Tokio stdin read would hold runtime shutdown open on SIGINT.
        let (tx, lines) = mpsc::channel(16);
        std::thread::Builder::new()
            .name("terminal".into())
            .spawn(move || {
                for line in io::stdin().lock().lines() {
                    if tx.blocking_send(line).is_err() {
                        break;
                    }
                }
            })?;
        self.terminal_lines(renderer, lines).await
    }

    async fn terminal_lines(
        &self,
        renderer: Option<Renderer>,
        mut lines: mpsc::Receiver<io::Result<String>>,
    ) -> Result<()> {
        while let Some(line) = lines.recv().await {
            match line?.trim() {
                "/quit" => break,
                "/clear" => self.clear_overlay(renderer.as_ref()).await?,
                "" => {}
                text => {
                    let mut parts = text.split_whitespace();
                    if parts.next() == Some("/overlay") {
                        match (parts.next(), parts.next()) {
                            (Some("on"), None) => {
                                self.set_overlay_visible(renderer.as_ref(), true).await;
                            }
                            (Some("off"), None) => {
                                self.set_overlay_visible(renderer.as_ref(), false).await;
                            }
                            _ => eprintln!("[OVERLAY] Usage: /overlay on | /overlay off"),
                        }
                    } else {
                        self.event(protocol::text_event(text)).await?;
                    }
                }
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
                    if let Err(e) = self.clear_overlay(renderer.as_ref()).await {
                        self.notify(SessionEvent::Log(format!("Clear overlay failed: {e:#}")));
                    } else if let Some(renderer) = &renderer {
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
        let capture = backend.capture.clone();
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
            result = self.frames(capture) => result,
            result = self.startup(), if self.opts.transport()==Transport::Rust => result,
            result = self.terminal(renderer), if self.opts.interactive => result,
            result = control_fut, if has_control => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
    async fn terminal_toggles_overlay_locally_with_or_without_a_renderer() -> Result<()> {
        use crate::renderer::Request;
        let opts = Options::parse_from(["freefall", "--interactive"]);
        let trace = Trace::default();
        let (session, _, mut peer) = pair(&opts, &trace);
        for enabled in [true, false] {
            let (renderer, mut requests) = Renderer::channel();
            let (tx, lines) = mpsc::channel(6);
            for line in [
                " /overlay   off ",
                "/overlay bogus",
                "/overlay",
                "/overlay on",
                "/quit",
            ] {
                tx.send(Ok(line.to_owned())).await?;
            }
            let terminal = session.terminal_lines(enabled.then_some(renderer), lines);
            let replies = async {
                let mut changes = Vec::new();
                while let Some(request) = requests.recv().await {
                    let Request::Visible(visible, reply) = request else {
                        panic!("Unexpected renderer request")
                    };
                    changes.push(visible);
                    reply.send(Ok(())).unwrap();
                }
                changes
            };
            let (result, changes) = tokio::join!(terminal, replies);
            result?;
            if enabled {
                assert_eq!(changes, [false, true]);
            } else {
                assert!(changes.is_empty());
            }
            assert!(peer.outgoing.try_recv().is_err());
        }
        // Unsupported sandbox visibility errors are reported locally without disconnecting.
        let sandbox = Renderer::sandbox(false)?;
        assert!(sandbox.set_visible(false).await.is_err());
        let (tx, lines) = mpsc::channel(2);
        tx.send(Ok("/overlay off".to_owned())).await?;
        tx.send(Ok("/quit".to_owned())).await?;
        session.terminal_lines(Some(sandbox), lines).await?;
        assert!(peer.outgoing.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn native_stdout_marks_speech_clears_and_disconnects() -> Result<()> {
        const CHILD: &str = "FREEFALL_STDOUT_TEST";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "session::tests::native_stdout_marks_speech_clears_and_disconnects",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()?;
            assert!(output.status.success(), "{output:?}");
            let stdout = String::from_utf8(output.stdout)?;
            let (native, chrome) = stdout
                .split_once("testing --ui")
                .context("Chrome session missing")?;
            let (native, queued) = native.split_once("testing queued clear").unwrap();
            assert_eq!(
                queued
                    .lines()
                    .filter(|s| s.starts_with("[SKYDIVE ") || *s == "acknowledging clear")
                    .collect::<Vec<_>>(),
                [
                    "[SKYDIVE TEXT] queued",
                    "acknowledging clear",
                    "[SKYDIVE CLEAR]",
                    "[SKYDIVE CLEAR]",
                    "[SKYDIVE TEXT] after clear",
                ],
                "{stdout}"
            );
            assert_eq!(
                native
                    .lines()
                    .filter(|s| s.starts_with("[SKYDIVE "))
                    .collect::<Vec<_>>(),
                [
                    "[SKYDIVE CLEAR]",
                    "[SKYDIVE CLEAR]",
                    "[SKYDIVE TEXT] first",
                    "[SKYDIVE CLEAR]",
                    "[SKYDIVE TEXT] second",
                    "[SKYDIVE CLEAR]",
                    "[SKYDIVE CLEAR]",
                    "[SKYDIVE CLEAR]",
                    "[SKYDIVE CLEAR]",
                ],
                "{stdout}"
            );
            assert!(!chrome.contains("[SKYDIVE TEXT]"), "{stdout}");
            assert!(!chrome.contains("[SKYDIVE CLEAR]"), "{stdout}");
            assert_eq!(
                native
                    .lines()
                    .filter(|s| s.starts_with("[DISCONNECTED]"))
                    .collect::<Vec<_>>(),
                [
                    "[DISCONNECTED] Data channel closed",
                    "[DISCONNECTED] Session closed",
                    "[DISCONNECTED] Session closed (idle_timeout)",
                    "[DISCONNECTED] Session closed",
                    "[DISCONNECTED] Session closed (server_error)",
                    "[DISCONNECTED] Remote hangup",
                    "[DISCONNECTED] Remote hangup",
                    "[DISCONNECTED] Remote hangup",
                ],
                "{stdout}"
            );
            assert!(!chrome.contains("[DISCONNECTED]"), "{stdout}");
            return Ok(());
        }
        for mode in ["--interactive", "--ui"] {
            println!("testing {mode}");
            let opts = Options::parse_from(["freefall", mode]);
            let trace = Trace::default();
            let mut backend = Backend::open(&opts).await?;
            {
                let (session, events, peer) = pair(&opts, &trace);
                peer.incoming.send(json!({"kind":"dc_closed"})).await?;
                drop(peer);
                session.receive(events, mpsc::channel(1).0).await?;
            }
            for event in [
                json!({"type":"session.closed"}),
                json!({"type":"session.closed","reason":"idle_timeout"}),
                json!({"type":"session.closed","reason":""}),
                json!({"type":"session.closed","reason":"server_error"}),
            ] {
                let (session, events, peer) = pair(&opts, &trace);
                let is_error = event["reason"] == "server_error";
                receive(&peer, event).await?;
                drop(peer);
                let result = session.receive(events, mpsc::channel(1).0).await;
                if is_error {
                    assert_eq!(
                        result.unwrap_err().to_string(),
                        "Skydive closed the session (server_error)"
                    );
                } else {
                    result?;
                }
            }
            // Hangup followed immediately by session.closed and dc_closed must emit [DISCONNECTED] once.
            {
                let hangup_opts = if opts.transport() == Transport::Rust {
                    Options::parse_from(["freefall"])
                } else {
                    opts.clone()
                };
                let (session, events, mut peer) = pair(&hangup_opts, &trace);
                session.last_frame.send_replace(Some(Instant::now()));
                let driver = async {
                    receive(&peer, json!({"type":"session.created"})).await?;
                    let Packet::Frame(_, sent) = peer.outgoing.recv().await.unwrap() else {
                        panic!("expected initial frame")
                    };
                    sent.send_replace(Some(Instant::now()));
                    receive(
                        &peer,
                        json!({"type":"computer.commands","updates":[
                            {"op":"ready","command_id":"hangup-once","command":{"type":"computer.hangup"}}
                        ]}),
                    )
                    .await?;
                    loop {
                        match peer.outgoing.recv().await.context("No hangup ack")? {
                            Packet::Frame(_, sent) => {
                                sent.send_replace(Some(Instant::now()));
                            }
                            Packet::Json(msg)
                                if msg["event"]["type"] == "computer.command.results" =>
                            {
                                break;
                            }
                            Packet::Json(_) => {}
                        }
                    }
                    // Deliver remote close while commands() is in its 250ms post-hangup grace window.
                    receive(&peer, json!({"type":"session.closed","reason":"hangup"})).await?;
                    let _ = peer.incoming.send(json!({"kind":"dc_closed"})).await;
                    Ok::<(), anyhow::Error>(())
                };
                timeout(Duration::from_secs(5), async {
                    tokio::try_join!(session.run(&mut backend, events), driver)
                })
                .await??;
                backend.reset().await;
            }
            let (session, _, _peer) = pair(&opts, &trace);
            session.last_frame.send_replace(Some(Instant::now()));
            let (tx, rx) = mpsc::channel(3);
            tx.send(json!({"type":"annotations.clear"})).await?;
            tx.send(json!({"type":"audio_clear"})).await?;
            tx.send(json!({"type":"computer.commands","updates":[
                {"op":"ready","command_id":"invalid","command":{"type":"computer.ink","tool":"eraser","points":[]}},
                {"op":"ready","command_id":"pen","command":{"type":"computer.ink","tool":"pen","points":[[300,300],[360,300]]}},
                {"op":"ready","command_id":"erase-pen","command":{"type":"computer.ink","tool":"eraser","size":20,"points":[[300,300],[360,300]]}},
                {"op":"ready","command_id":"first","command":{"type":"computer.ink","tool":"text1","points":[[64,32]],"text":"first"}},
                {"op":"ready","command_id":"miss","command":{"type":"computer.ink","tool":"eraser","points":[[900,600]]}},
                {"op":"ready","command_id":"erase","command":{"type":"computer.ink","tool":"eraser","points":[[80,60]]}},
                {"op":"ready","command_id":"second","command":{"type":"text1","points":[[64,160]],"text":"second"}},
                {"op":"ready","command_id":"erase-short","command":{"type":"drawing.eraser","points":[[80,190]]}},
                {"op":"ready","command_id":"clear","command":{"type":"annotations.clear"}},
                {"op":"ready","command_id":"clear-short","command":{"type":"drawing.clear"}},
                {"op":"ready","command_id":"hangup","command":{"type":"computer.hangup"}}
            ]})).await?;
            drop(tx);
            session.commands(&mut backend, rx).await?;
            backend.reset().await;
            let (stop_session, _, _stop_peer) = pair(&opts, &trace);
            let (tx, rx) = mpsc::channel(1);
            tx.send(json!({"type":"computer.commands","updates":[
                {"op":"ready","command_id":"stop","command":{"type":"computer.stop"}}
            ]}))
            .await?;
            drop(tx);
            stop_session.commands(&mut backend, rx).await?;
            let (closed, requests) = Renderer::channel();
            drop(requests);
            let (tx, rx) = mpsc::channel(2);
            tx.send(ControlCommand::ClearOverlay).await?;
            tx.send(ControlCommand::Disconnect).await?;
            let (observer, mut events) = mpsc::unbounded_channel();
            session
                .with_observer(observer)
                .control(rx, Some(closed), backend.screen)
                .await?;
            assert!(
                matches!(events.try_recv()?, SessionEvent::Log(message) if message.contains("Renderer unavailable"))
            );
            assert!(matches!(events.try_recv()?, SessionEvent::Cleared));
            if opts.transport() == Transport::Rust {
                println!("testing queued clear");
                queued_clear(&opts, &trace, &mut backend).await?;
            }
        }
        Ok(())
    }

    async fn queued_clear(opts: &Options, trace: &Trace, backend: &mut Backend) -> Result<()> {
        use crate::renderer::{Applied, Request};
        let (renderer, mut requests) = Renderer::channel();
        backend.renderer = Some(renderer.clone());
        let (session, _, _peer) = pair(opts, trace);
        session.last_frame.send_replace(Some(Instant::now()));
        {
            let (tx, rx) = mpsc::channel(1);
            tx.send(json!({"type":"computer.commands","updates":[
                {"op":"ready","command_id":"queued","command":{"type":"computer.ink","tool":"text1","points":[[64,32]],"text":"queued"}}
            ]})).await?;
            drop(tx);
            let mut commands = std::pin::pin!(session.commands(backend, rx));
            assert!(futures_util::poll!(&mut commands).is_pending());
            let Request::Apply(text, applied) = requests.try_recv()? else {
                panic!()
            };
            assert_eq!(text["tool"], "text1");
            let mut clear = std::pin::pin!(session.clear_overlay(Some(&renderer)));
            assert!(futures_util::poll!(&mut clear).is_pending());
            assert!(requests.try_recv().is_err());
            applied.send(Ok(Applied::default())).unwrap();
            commands.await?;
            assert!(futures_util::poll!(&mut clear).is_pending());
            let Request::Apply(cmd, applied) = requests.try_recv()? else {
                panic!()
            };
            assert_eq!(cmd["type"], "annotations.clear");
            println!("acknowledging clear");
            applied
                .send(Ok(Applied {
                    cleared: true,
                    step: 0,
                }))
                .unwrap();
            clear.await?;
        }

        // Reverse order: an in-flight local clear must finish before a new text1 prints.
        let mut clear = std::pin::pin!(session.clear_overlay(Some(&renderer)));
        assert!(futures_util::poll!(&mut clear).is_pending());
        let Request::Apply(cmd, clear_applied) = requests.try_recv()? else {
            panic!()
        };
        assert_eq!(cmd["type"], "annotations.clear");
        let (tx, rx) = mpsc::channel(1);
        tx.send(json!({"type":"computer.commands","updates":[
            {"op":"ready","command_id":"after","command":{"type":"computer.ink","tool":"text1","points":[[64,32]],"text":"after clear"}}
        ]})).await?;
        drop(tx);
        let mut commands = std::pin::pin!(session.commands(backend, rx));
        assert!(futures_util::poll!(&mut commands).is_pending());
        assert!(requests.try_recv().is_err());
        clear_applied
            .send(Ok(Applied {
                cleared: true,
                step: 0,
            }))
            .unwrap();
        clear.await?;
        assert!(futures_util::poll!(&mut commands).is_pending());
        let Request::Apply(text, text_applied) = requests.try_recv()? else {
            panic!()
        };
        assert_eq!(text["text"], "after clear");
        text_applied.send(Ok(Applied::default())).unwrap();
        commands.await
    }

    #[tokio::test]
    async fn only_unique_ready_commands_receive_ordered_results() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (session, events, mut peer) = pair(&opts, &trace);
        let driver = async {
            receive(&peer, json!({"type":"session.created"})).await?;
            let Packet::Frame(jpeg, sent) = peer.outgoing.recv().await.unwrap() else {
                panic!()
            };
            assert!(jpeg.starts_with(&[0xff, 0xd8]));
            sent.send_replace(Some(Instant::now()));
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
                        sent.send_replace(Some(Instant::now()));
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
    async fn three_failed_captures_end_the_session_without_a_placeholder() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let attempts = Arc::new(AtomicUsize::new(0));
        backend.capture = Capture::Unavailable(attempts.clone());
        let (session, events, mut peer) = pair(&opts, &trace);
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
        let (session, events, peer) = pair(&opts, &trace);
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
        let (session, _events, _peer) = pair(&opts, &trace);
        let (tx, mut events) = mpsc::unbounded_channel();
        let session = session.with_observer(tx);
        for (renderer, expected) in [
            (
                Some(Renderer::sandbox(false)?),
                "Drew test overlay on active session",
            ),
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
        let (session, events, mut peer) = pair(&opts, &trace);
        let session = session.with_observer(obs_tx);

        let driver = async {
            receive(&peer, json!({"type":"session.created"})).await?;
            let Packet::Frame(_, sent) = peer.outgoing.recv().await.unwrap() else {
                panic!("expected initial frame")
            };
            sent.send_replace(Some(Instant::now()));

            ctrl_tx
                .send(ControlCommand::SubmitText("Highlight the sidebar".into()))
                .await?;
            let sent_text = loop {
                match peer.outgoing.recv().await.context("No text event")? {
                    Packet::Frame(_, sent) => {
                        sent.send_replace(Some(Instant::now()));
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
                        sent.send_replace(Some(Instant::now()));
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
}
