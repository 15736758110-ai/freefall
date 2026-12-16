//! One exchange for both peers. Receiving and frame delivery keep running while
//! a command is executing. Closing the peer drops the command future immediately.
use std::{
    collections::HashSet,
    io::{self, BufRead},
    sync::{Arc, Mutex},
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

struct Freshness {
    capture: Capture,
    delivered: Mutex<Option<(u64, Instant)>>,
    max_age: Duration,
}

impl Freshness {
    fn is_current(&self, epoch: u64) -> bool {
        self.capture.current_epoch() == Some(epoch)
    }

    fn record_delivery(&self, epoch: u64) {
        let mut delivered = self.delivered.lock().unwrap();
        if self.is_current(epoch) {
            *delivered = Some((epoch, Instant::now()));
        }
    }

    fn fresh_epoch(&self) -> Option<u64> {
        let (epoch, at) = (*self.delivered.lock().unwrap())?;
        (self.is_current(epoch) && at.elapsed() <= self.max_age).then_some(epoch)
    }

    fn authorize(&self, ingress: Option<u64>) -> Result<()> {
        let epoch = ingress.context("Waiting for a fresh screen capture")?;
        ensure!(
            self.is_current(epoch),
            "Display changed after command was received"
        );
        ensure!(
            self.fresh_epoch() == ingress,
            "Waiting for a fresh screen capture"
        );
        Ok(())
    }
}

pub struct Delivery {
    revision: u64,
    epoch: u64,
    freshness: Arc<Freshness>,
    completed: oneshot::Sender<()>,
}

impl Delivery {
    pub async fn transmit<E>(self, send: impl Future<Output = Result<(), E>>) -> Result<(), E> {
        let current = || {
            self.freshness.capture.banner_revision() == self.revision
                && self.freshness.is_current(self.epoch)
        };
        if current() {
            send.await?;
            if current() {
                self.freshness.record_delivery(self.epoch);
            }
        }
        let _ = self.completed.send(());
        Ok(())
    }
}

pub struct StampedPacket {
    packet: Value,
    ingress: Option<u64>,
}

pub struct Incoming {
    send: mpsc::Sender<StampedPacket>,
    freshness: Arc<Freshness>,
}

impl Incoming {
    pub async fn send(&self, packet: Value) -> Result<()> {
        let ingress = self.freshness.fresh_epoch();
        self.send
            .send(StampedPacket { packet, ingress })
            .await
            .context("Session closed")
    }
}

enum Command {
    LocalClearOverlay,
    AudioClear,
    Status { text: String, tone: Tone },
    RemoteClear { ingress: Option<u64> },
    RemoteBatch { event: Value, ingress: Option<u64> },
}

pub enum Packet {
    Frame(Vec<u8>, Delivery),
    Json(Value),
}

pub struct Peer {
    pub incoming: Incoming,
    pub outgoing: mpsc::Receiver<Packet>,
    pub ready: watch::Receiver<bool>,
}

pub struct Session<'a> {
    opts: &'a Options,
    trace: &'a Trace,
    start: Instant,
    outgoing: mpsc::Sender<Packet>,
    ready: watch::Sender<bool>,
    freshness: Arc<Freshness>,
    observer: Option<mpsc::UnboundedSender<SessionEvent>>,
}

pub fn pair<'a>(
    opts: &'a Options,
    trace: &'a Trace,
    capture: &Capture,
) -> (Session<'a>, mpsc::Receiver<StampedPacket>, Peer) {
    let (send, events) = mpsc::channel(128);
    let (outgoing, receive) = mpsc::channel(8);
    let (ready, connected) = watch::channel(false);
    let freshness = Arc::new(Freshness {
        capture: capture.clone(),
        delivered: Mutex::new(None),
        max_age: Duration::from_secs_f64(1.0 / opts.fps)
            .saturating_mul(2)
            .max(Duration::from_secs(2)),
    });
    let session = Session {
        opts,
        trace,
        start: Instant::now(),
        outgoing,
        ready,
        freshness: freshness.clone(),
        observer: None,
    };
    (
        session,
        events,
        Peer {
            incoming: Incoming { send, freshness },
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
        let mut capture = self.freshness.capture.clone();
        let mut banner = capture.watch_banner();
        let period = Duration::from_secs_f64(1.0 / self.opts.fps);
        let mut failures = 0;
        loop {
            let start = Instant::now();
            let target = capture.wait_target().await?;
            let epoch = target.epoch();
            let revision = banner.revision();
            let frame = capture.jpeg_target(&target, revision).await;
            if !self.freshness.is_current(epoch) {
                continue;
            }
            let frame = match frame {
                Ok(Some(bytes)) => bytes,
                Ok(None) => {
                    failures = 0;
                    continue;
                }
                Err(e) => {
                    *self.freshness.delivered.lock().unwrap() = None;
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
            if !self.freshness.is_current(epoch) || capture.banner_revision() != revision {
                continue;
            }
            let (completed, delivered) = oneshot::channel();
            permit.send(Packet::Frame(
                frame,
                Delivery {
                    epoch,
                    revision,
                    freshness: self.freshness.clone(),
                    completed,
                },
            ));
            // Dropping an obsolete or failed packet also frees the producer.
            let _ = timeout(Duration::from_secs(4), delivered)
                .await
                .context("Frame delivery stalled")?;
            tokio::select! {
                changed = capture.display_changed() => changed?,
                changed = banner.changed() => changed?,
                _ = sleep(period.saturating_sub(start.elapsed())) => {}
            }
        }
    }

    async fn receive(
        &self,
        mut input: mpsc::Receiver<StampedPacket>,
        commands: mpsc::Sender<Command>,
    ) -> Result<()> {
        while let Some(StampedPacket { packet, ingress }) = input.recv().await {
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
                            .try_send(Command::AudioClear)
                            .context("Input queue full")?;
                    }
                }
                "clear_overlay" => {
                    self.freshness.capture.clear_banner();
                    commands
                        .try_send(Command::LocalClearOverlay)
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
                    let command = match kind {
                        "session.created" => {
                            self.ready.send_replace(true);
                            self.notify(SessionEvent::State(ConnectionState::Connected));
                            self.notify(SessionEvent::Log("Connected to Skydive".into()));
                            continue;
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
                        "computer.commands" => Command::RemoteBatch { event, ingress },
                        "annotations.clear" => Command::RemoteClear { ingress },
                        "computer.label.updated" => Command::Status {
                            text: ["title", "text", "label"]
                                .iter()
                                .find_map(|k| event[*k].as_str())
                                .unwrap_or_default()
                                .to_owned(),
                            tone: Tone::Info,
                        },
                        "computer.safety.started" => Command::Status {
                            text: "Safety check…".into(),
                            tone: Tone::Warning,
                        },
                        "computer.safety.finished" if event["outcome"] == "blocked" => {
                            let why = event["explanation"].as_str().unwrap_or("Action blocked");
                            Command::Status {
                                text: format!("Blocked: {why}"),
                                tone: Tone::Error,
                            }
                        }
                        "computer.safety.finished" => Command::Status {
                            text: String::new(),
                            tone: Tone::Info,
                        },
                        _ => continue,
                    };
                    ensure!(
                        *self.ready.borrow(),
                        "Received a command before session.created"
                    );
                    commands
                        .try_send(command)
                        .context("Command backlog exceeded")?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn commands(
        &self,
        backend: &mut Backend,
        mut queue: mpsc::Receiver<Command>,
    ) -> Result<()> {
        let mut readback = self.opts.speak_labels.then(Readback::start);
        let mut executed = HashSet::new();
        let mut steered = false;
        while let Some(command) = queue.recv().await {
            match command {
                Command::Status { text, tone } => {
                    backend.status(&text, tone).await;
                    self.notify(SessionEvent::Status { text, tone });
                }
                Command::RemoteClear { .. } | Command::LocalClearOverlay => {
                    if let Command::RemoteClear { ingress } = command
                        && !self.freshness.is_current(0)
                        && let Err(error) = self.freshness.authorize(ingress)
                    {
                        let message = format!("Ignored annotations.clear: {error}");
                        log(self.trace, &message);
                        self.notify(SessionEvent::Log(message));
                        continue;
                    }
                    if backend.screen.ink {
                        backend
                            .execute(&json!({"type":"annotations.clear"}))
                            .await?;
                        self.notify(SessionEvent::Cleared);
                    }
                }
                Command::AudioClear => {
                    if readback.is_some() {
                        readback = Some(Readback::start());
                    }
                }
                Command::RemoteBatch { event, ingress } => {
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
                        let authorized = self.freshness.authorize(ingress);
                        if authorized.is_err() {
                            backend.discard_pending_gesture();
                        }
                        let result = if authorized.is_ok()
                            || matches!(
                                kind,
                                "computer.release" | "computer.hangup" | "computer.stop"
                            ) {
                            backend.execute(cmd).await
                        } else {
                            authorized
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
                            let has_output = backend.capture.has_banner();
                            self.trace
                                .record("action", &json!({"name":action,"has_output":has_output}));
                            let summary = if has_output {
                                format!("Ran @ff {action} (output in video)")
                            } else {
                                format!("Ran @ff {action}")
                            };
                            self.notify(SessionEvent::Log(summary.clone()));
                            if self.opts.transport() == Transport::Chrome {
                                self.send(
                                    json!({"kind":"log","message":format!("[ACTION] {summary}")}),
                                )
                                .await?;
                            } else {
                                println!("[ACTION] {summary}");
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
                    backend.check_input()?;
                    ensure!(
                        backend.capture.current_epoch().is_some(),
                        "Display unavailable"
                    );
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
                    self.freshness.capture.clear_banner();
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
                    self.freshness.capture.clear_banner();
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

    pub async fn run(
        self,
        backend: &mut Backend,
        input: mpsc::Receiver<StampedPacket>,
    ) -> Result<()> {
        self.run_with_control(backend, input, None).await
    }

    pub async fn run_with_control(
        self,
        backend: &mut Backend,
        input: mpsc::Receiver<StampedPacket>,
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
            result = self.receive(input, send) => result,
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

    use crate::backend::capture::{Compositor, DisplayTarget, Monitor};

    fn display(epoch: u64, name: &str) -> DisplayTarget {
        let mut monitor = Monitor::default_for(Compositor::Niri);
        monitor.output = Some(name.into());
        DisplayTarget {
            epoch,
            monitor: Arc::new(monitor),
        }
    }

    #[tokio::test]
    async fn queued_and_in_flight_frames_cannot_authorize_a_new_target() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let (switch, target) = watch::channel(Some(display(1, "A")));
        let mut capture = Capture::new(Source::Linux(target));
        let (session, _, _) = pair(&opts, &trace, &capture);
        let frame = |epoch| {
            let (completed, wait) = oneshot::channel();
            (
                Delivery {
                    epoch,
                    revision: session.freshness.capture.banner_revision(),
                    completed,
                    freshness: session.freshness.clone(),
                },
                wait,
            )
        };
        let snapshot = capture.wait_target().await?;
        let (queued, completed) = frame(snapshot.epoch());
        frame(1)
            .0
            .transmit(async {
                switch.send_replace(Some(display(2, "B")));
                Ok::<_, anyhow::Error>(())
            })
            .await?;
        assert_eq!(session.freshness.fresh_epoch(), None);
        frame(2)
            .0
            .transmit(async { Ok::<_, anyhow::Error>(()) })
            .await?;
        queued
            .transmit(async { anyhow::bail!("obsolete JPEG was sent") })
            .await?;
        completed.await?;
        assert_eq!(session.freshness.fresh_epoch(), Some(2));
        let (dropped, wait) = frame(2);
        drop(dropped);
        assert!(wait.await.is_err());
        drop(switch);
        assert_eq!(session.freshness.fresh_epoch(), None);
        assert!(capture.wait_target().await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn ingress_precedes_channel_capacity_and_requires_unexpired_delivery() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let (switch, target) = watch::channel(Some(display(1, "A")));
        let (session, mut events, peer) = pair(&opts, &trace, &Capture::new(Source::Linux(target)));
        session.freshness.record_delivery(1);
        while peer.incoming.send.capacity() > 0 {
            peer.incoming.send(Value::Null).await?;
        }
        let pending = peer.incoming.send(json!("blocked"));
        tokio::pin!(pending);
        assert!(futures_util::poll!(&mut pending).is_pending());
        switch.send_replace(Some(display(2, "B")));
        session.freshness.record_delivery(2);
        events.recv().await.unwrap();
        pending.await?;
        while let Ok(stamped) = events.try_recv() {
            assert_eq!(stamped.ingress, Some(1));
        }
        *session.freshness.delivered.lock().unwrap() = Some((
            2,
            Instant::now() - session.freshness.max_age - Duration::from_millis(1),
        ));
        assert!(session.freshness.authorize(Some(2)).is_err());
        peer.incoming.send(Value::Null).await?;
        assert_eq!(events.recv().await.unwrap().ingress, None);
        Ok(())
    }

    #[tokio::test]
    async fn switch_invalidates_same_batch_and_queued_clicks_even_after_delivery() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--interactive"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let first = display(1, "A");
        let (switch, target) = watch::channel(Some(first.clone()));
        backend.capture = Capture::new(Source::Linux(target));
        let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
        let (observer, mut observed) = mpsc::unbounded_channel();
        let session = session.with_observer(observer);
        let (tx, rx) = mpsc::channel(16);
        let click = |id, x| json!({"op":"ready","command_id":id,"command":{"type":"computer.click","x":x,"y":360}});
        session.freshness.record_delivery(1);
        receive(&peer, json!({"type":"session.created"})).await?;
        receive(
            &peer,
            json!({"type":"computer.commands","updates":[
                {"op":"ready","command_id":"switch","command":{"type":"computer.wait","ms":50}},
                click("same",310)
            ]}),
        )
        .await?;
        // Keep packets in the transport queue until after A is published again.
        let drive = async {
            receive(
                &peer,
                json!({"type":"computer.commands","updates":[
                    click("queued",310),
                    {"op":"ready","command_id":"release","command":{"type":"computer.release"}}
                ]}),
            )
            .await?;
            receive(&peer, json!({"type":"annotations.clear"})).await?;
            switch.send_replace(Some(display(2, "B")));
            session.freshness.record_delivery(2);
            switch.send_replace(Some(DisplayTarget { epoch: 3, ..first }));
            receive(
                &peer,
                json!({"type":"computer.commands","updates":[click("early",310)]}),
            )
            .await?;
            receive(&peer, json!({"type":"annotations.clear"})).await?;
            peer.incoming.send(json!({"kind":"clear_overlay"})).await?;
            session.freshness.record_delivery(3);
            receive(
                &peer,
                json!({"type":"computer.commands","updates":[click("new",10)]}),
            )
            .await?;
            peer.incoming.send(json!({"kind":"dc_closed"})).await?;
            Ok::<_, anyhow::Error>(())
        };
        tokio::try_join!(biased; session.receive(events, tx), session.commands(&mut backend,rx), drive)?;
        let mut clears = 0;
        let mut ignored = 0;
        while let Ok(event) = observed.try_recv() {
            match event {
                SessionEvent::Cleared => clears += 1,
                SessionEvent::Log(message) if message.contains("Ignored annotations.clear") => {
                    ignored += 1
                }
                _ => {}
            }
        }
        assert_eq!((clears, ignored), (1, 2));
        for expected in [
            vec![("switch", "succeeded"), ("same", "failed")],
            vec![("queued", "failed"), ("release", "succeeded")],
            vec![("early", "failed")],
            vec![("new", "succeeded")],
        ] {
            let Packet::Json(packet) = peer.outgoing.try_recv()? else {
                panic!()
            };
            let results = packet["event"]["results"].as_array().unwrap();
            assert_eq!(
                results
                    .iter()
                    .map(|r| (
                        r["command_id"].as_str().unwrap(),
                        r["status"].as_str().unwrap()
                    ))
                    .collect::<Vec<_>>(),
                expected
            );
        }
        assert_eq!(backend.step, 1, "an old click hit the first target");
        Ok(())
    }

    async fn seed_ink(backend: &mut Backend) -> Result<(Vec<u8>, Vec<u8>)> {
        let blank = backend.capture.jpeg().await?;
        backend
            .execute(&json!({
                "type":"computer.ink","tool":"pen","color":"cyan","size":12,
                "points":[[100,100],[300,100]]
            }))
            .await?;
        let ink = backend.capture.jpeg().await?;
        assert!(ink != blank, "stroke must be visible before clear");
        Ok((blank, ink))
    }

    #[tokio::test]
    async fn standalone_clear_requires_a_current_niri_frame() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--interactive"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (blank, ink) = seed_ink(&mut backend).await?;
        let sandbox = backend.capture.clone();
        let (switch, target) = watch::channel(Some(display(1, "A")));
        backend.capture = Capture::new(Source::Linux(target));
        for (epoch, expected) in [(1, ink), (2, blank)] {
            let (session, events, peer) = pair(&opts, &trace, &backend.capture);
            session.freshness.record_delivery(epoch);
            receive(&peer, json!({"type":"session.created"})).await?;
            receive(&peer, json!({"type":"annotations.clear"})).await?;
            peer.incoming.send(json!({"kind":"dc_closed"})).await?;
            if epoch == 1 {
                switch.send_replace(Some(display(2, "B")));
                session.freshness.record_delivery(2);
            }
            let (tx, rx) = mpsc::channel(1);
            session.receive(events, tx).await?;
            session.commands(&mut backend, rx).await?;
            assert!(
                sandbox.jpeg().await? == expected,
                "clear from epoch {epoch}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn standalone_clear_survives_a_failed_fixed_display_capture() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--interactive"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (blank, _) = seed_ink(&mut backend).await?;
        let sandbox = backend.capture.clone();
        let attempts = Arc::new(AtomicUsize::new(0));
        backend.capture = Capture::new(Source::Unavailable(attempts.clone()));
        let (session, events, peer) = pair(&opts, &trace, &backend.capture);
        let (observer, mut observed) = mpsc::unbounded_channel();
        let session = session.with_observer(observer);
        session.freshness.record_delivery(0);
        assert!(futures_util::poll!(Box::pin(session.frames())).is_pending());
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
        assert_eq!(session.freshness.fresh_epoch(), None);

        receive(&peer, json!({"type":"session.created"})).await?;
        receive(&peer, json!({"type":"annotations.clear"})).await?;
        peer.incoming.send(json!({"kind":"dc_closed"})).await?;
        let (tx, rx) = mpsc::channel(1);
        session.receive(events, tx).await?;
        session.commands(&mut backend, rx).await?;
        assert!(
            sandbox.jpeg().await? == blank,
            "clear left ink on the display"
        );
        assert!(
            std::iter::from_fn(|| observed.try_recv().ok())
                .any(|event| matches!(event, SessionEvent::Cleared))
        );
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
        session.freshness.record_delivery(0);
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
                assert!(session.freshness.fresh_epoch().is_none());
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
                assert!(session.freshness.fresh_epoch().is_none());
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
            assert!(session.freshness.fresh_epoch().is_some());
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
        session.freshness.record_delivery(0);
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
                    SessionEvent::Log(msg) if msg == "Ran @ff echo (output in video)" => {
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
                                Some("[ACTION] Ran @ff echo (output in video)")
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
