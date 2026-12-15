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
    sync::{mpsc, watch},
    time::{sleep, timeout},
};

use crate::{
    backend::{Backend, Capture},
    ink::Tone,
    options::{Options, Transport},
    protocol::{self, Trace},
    readback::Readback,
    renderer::Renderer,
};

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
                "log" => log(self.trace, packet["message"].as_str().unwrap_or_default()),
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
                        }
                        "session.closed" => {
                            let reason = event["reason"].as_str().unwrap_or_default();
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
                }
                "computer.safety.started" => backend.status("Safety check…", Tone::Warning).await,
                "computer.safety.finished" if event["outcome"] == "blocked" => {
                    let why = event["explanation"].as_str().unwrap_or("Action blocked");
                    backend
                        .status(&format!("Blocked: {why}"), Tone::Error)
                        .await;
                }
                "computer.safety.finished" => backend.status("", Tone::Info).await,
                "annotations.clear" if backend.screen.ink => backend.execute(&event).await?,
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
                            if self.opts.transport() == Transport::Chrome {
                                self.send(json!({"kind":"failed","message":message}))
                                    .await?;
                            }
                        } else if kind == "computer.ink" && cmd["tool"] == "text1" {
                            let text = cmd["text"].as_str().unwrap_or_default();
                            if self.opts.transport() == Transport::Rust {
                                println!("[SKYDIVE TEXT] {text}");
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

    async fn startup(&self) -> Result<()> {
        let mut ready = self.ready.subscribe();
        timeout(Duration::from_secs(8), ready.wait_for(|r| *r))
            .await
            .context("No session.created message within 8 seconds")??;
        std::future::pending().await
    }

    pub async fn run(self, backend: &mut Backend, input: mpsc::Receiver<Value>) -> Result<()> {
        let (send, commands) = mpsc::channel(256);
        let capture = backend.capture.clone();
        let renderer = backend.renderer.clone();
        tokio::select! {
            result = self.receive(input,send) => result,
            result = self.commands(backend,commands) => result,
            result = self.frames(capture) => result,
            result = self.startup(), if self.opts.transport()==Transport::Rust => result,
            result = self.terminal(renderer), if self.opts.interactive => result,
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
}
