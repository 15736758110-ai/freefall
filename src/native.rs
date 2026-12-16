//! The WebRTC child sees audio settings, SDP, frames and events only.
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::{io::AsyncWriteExt, process::ChildStdin, sync::mpsc, time::timeout};
use tokio_util::sync::CancellationToken;

use crate::{
    backend::Backend,
    options::{Mode, Options},
    process::Worker,
    protocol::{self, Trace},
    session::{self, ConnectionState, ControlCommand, Packet, SessionEvent},
};

async fn send(writer: &mut ChildStdin, bytes: &[u8]) -> Result<()> {
    ensure!(
        (1..=16 * 1024 * 1024).contains(&bytes.len()),
        "Invalid media packet size"
    );
    writer.write_u32(bytes.len() as u32).await?;
    writer.write_all(bytes).await?;
    Ok(())
}

async fn write(mut writer: ChildStdin, mut packets: mpsc::Receiver<Packet>) -> Result<()> {
    while let Some(packet) = packets.recv().await {
        match packet {
            Packet::Json(event) => send(&mut writer, &serde_json::to_vec(&event)?).await?,
            Packet::Frame(jpeg, delivered) => {
                delivered.transmit(send(&mut writer, &jpeg)).await?;
            }
        }
    }
    Ok(())
}

async fn read(
    reader: &mut tokio::io::Lines<impl tokio::io::AsyncBufRead + Unpin>,
    incoming: session::Incoming,
) -> Result<()> {
    while let Some(line) = reader.next_line().await? {
        let event: Value = serde_json::from_str(&line)?;
        // EOF can win the session's select before a queued fatal event is read.
        if event["kind"] == "fatal" {
            bail!("{}", event["message"].as_str().unwrap_or("Media error"));
        }
        incoming.send(event).await?;
    }
    bail!("Media worker closed unexpectedly")
}

async fn handshake(
    opts: &Options,
    backend: &Backend,
    worker: &mut Worker,
    trace: &Trace,
    planner: Option<protocol::PlannerClient>,
) -> Result<()> {
    let mut config = json!({"mic":opts.mic(),"play":opts.play_audio(),"input":opts.audio_input,"output":opts.audio_output});
    if opts.system_audio() {
        config["system_audio"] = json!(true);
    }
    send(worker.stdin()?, &serde_json::to_vec(&config)?).await?;
    let line = worker
        .reader
        .next_line()
        .await?
        .context("freefall-rtc exited before signaling")?;
    let offer: Value = serde_json::from_str(&line)?;
    ensure!(offer["kind"] == "offer", "Expected a WebRTC offer");
    let sdp = offer["sdp"].as_str().context("Missing offer SDP")?;
    let (status, answer) =
        protocol::signal_with_planner(opts, backend.screen, &backend.capture, trace, sdp, planner)
            .await?;
    ensure!(status.is_success(), "Skydive offer failed (HTTP {status})");
    send(
        worker.stdin()?,
        &serde_json::to_vec(&json!({"kind":"answer","sdp":answer}))?,
    )
    .await
}

async fn drain(worker: &mut Worker, trace: &Trace) -> Result<()> {
    drop(worker.writer.take());
    while let Some(line) = worker.reader.next_line().await? {
        let event: Value = serde_json::from_str(&line)?;
        if event["kind"] == "stats" {
            session::stats(trace, &event);
        }
    }
    let status = worker.child.wait().await?;
    ensure!(status.success(), "freefall-rtc exited with {status}");
    Ok(())
}

pub async fn run(opts: &Options, mut backend: Backend, trace: Trace) -> Result<()> {
    let limit = opts.limit().context("Missing session timeout")?;
    let deadline = tokio::time::Instant::now() + limit;
    if opts.mode != Mode::Sandbox {
        tokio::select! {
            signal = crate::interrupt() => return signal,
            frame = tokio::time::timeout_at(deadline, backend.capture.jpeg()) => {
                frame.context("Timed out checking screen capture")?
                    .context("Cannot capture the screen before connecting")?;
            }
        }
    }
    let mut worker = Worker::start("freefall-rtc", [])?;
    let (session, events, peer) = session::pair(opts, &trace, &backend.capture);
    let ready = peer.ready;
    let mut writer = None;
    let mut interrupted = false;
    let result = {
        let exchange = async {
            handshake(
                opts,
                &backend,
                &mut worker,
                &trace,
                session.planner_client(),
            )
            .await?;
            let stdin = worker.writer.take().context("Media input closed")?;
            // Finish writing any in-flight packet before closing the pipe.
            writer = Some(tokio::spawn(write(stdin, peer.outgoing)));
            tokio::select! {
                result = session.run(&mut backend,events) => result?,
                result = read(&mut worker.reader,peer.incoming) => result?,
            }
            ensure!(
                *ready.borrow(),
                "Connection closed before the session started"
            );
            Ok(())
        };
        tokio::select! {
            result = exchange => result,
            signal = crate::interrupt() => {interrupted=true;signal}
            _ = tokio::time::sleep_until(deadline) => {
                if *ready.borrow() {
                    println!("[TIMEOUT] Reached {}s",limit.as_secs_f64());
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("Timed out before the session started"))
                }
            }
        }
    };
    trace.record("end", &json!({"transport":"rust"}));
    let close = async {
        let drained = timeout(Duration::from_secs(3), drain(&mut worker, &trace)).await;
        if drained.is_err() {
            let _ = worker.child.kill().await;
        }
        if let Some(writer) = writer {
            writer.await??;
        }
        drained.context("Timed out stopping freefall-rtc")?
    };
    let (closed, reset) = tokio::join!(close, backend.reset());
    if *ready.borrow() {
        session::clear_speech(opts.transport());
    }
    if let Err(e) = &result
        && reset.is_err()
    {
        eprintln!("[SESSION] {e:#}");
    }
    reset?;
    result?;
    if !interrupted {
        closed?;
    }
    Ok(())
}

/// Run the native Rust WebRTC session under external UI control.
/// Cancellation immediately stops signaling or in-flight actions, terminates
/// `freefall-rtc`, releases any held input, and clears the overlay.
pub async fn run_controlled(
    opts: &Options,
    mut backend: Backend,
    trace: Trace,
    control: mpsc::Receiver<ControlCommand>,
    observer: mpsc::UnboundedSender<SessionEvent>,
    cancel: CancellationToken,
) -> Result<()> {
    let _ = observer.send(SessionEvent::State(ConnectionState::Connecting));
    let limit = opts.limit();
    let deadline = limit.map(|d| tokio::time::Instant::now() + d);

    if opts.mode != Mode::Sandbox {
        let capture_check = async {
            match deadline {
                Some(dl) => tokio::time::timeout_at(dl, backend.capture.jpeg())
                    .await
                    .context("Timed out checking screen capture")?
                    .context("Cannot capture the screen before connecting"),
                None => backend
                    .capture
                    .jpeg()
                    .await
                    .context("Cannot capture the screen before connecting"),
            }
        };
        let checked = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let reset = backend.reset().await;
                if let Err(e) = &reset {
                    let _ = observer.send(SessionEvent::Log(format!("Reset error: {e:#}")));
                }
                let _ = observer.send(SessionEvent::State(ConnectionState::Disconnected));
                return reset;
            }
            frame = capture_check => frame,
        };
        if let Err(e) = checked {
            let reset = backend.reset().await;
            let _ = observer.send(SessionEvent::Log(format!("Capture error: {e:#}")));
            if let Err(reset_err) = &reset {
                let _ = observer.send(SessionEvent::Log(format!("Reset error: {reset_err:#}")));
            }
            let _ = observer.send(SessionEvent::State(ConnectionState::Disconnected));
            reset?;
            return Err(e);
        }
    }

    let mut worker = match Worker::start("freefall-rtc", []) {
        Ok(worker) => worker,
        Err(e) => {
            let reset = backend.reset().await;
            let _ = observer.send(SessionEvent::Log(format!("Media worker error: {e:#}")));
            if let Err(reset_err) = &reset {
                let _ = observer.send(SessionEvent::Log(format!("Reset error: {reset_err:#}")));
            }
            let _ = observer.send(SessionEvent::State(ConnectionState::Disconnected));
            reset?;
            return Err(e);
        }
    };

    let (session, events, peer) = session::pair(opts, &trace, &backend.capture);
    let session = session.with_observer(observer.clone());
    let ready = peer.ready;
    let mut writer = None;
    let mut cancelled = false;

    let limit_wait = async {
        match deadline {
            Some(dl) => tokio::time::sleep_until(dl).await,
            None => std::future::pending().await,
        }
    };

    let result = {
        let exchange = async {
            handshake(
                opts,
                &backend,
                &mut worker,
                &trace,
                session.planner_client(),
            )
            .await?;
            let stdin = worker.writer.take().context("Media input closed")?;
            writer = Some(tokio::spawn(write(stdin, peer.outgoing)));
            tokio::select! {
                result = session.run_with_control(&mut backend, events, Some(control)) => result?,
                result = read(&mut worker.reader, peer.incoming) => result?,
            }
            Ok::<(), anyhow::Error>(())
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                cancelled = true;
                Ok(())
            }
            result = exchange => result,
            _ = limit_wait => {
                if *ready.borrow() {
                    if let Some(limit) = limit {
                        let msg = format!("Reached {}s session limit", limit.as_secs_f64());
                        println!("[TIMEOUT] {msg}");
                        let _ = observer.send(SessionEvent::Log(msg));
                    }
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("Timed out before the session started"))
                }
            }
        }
    };

    trace.record("end", &json!({"transport":"rust"}));
    let close = async {
        let drained = timeout(Duration::from_secs(3), drain(&mut worker, &trace)).await;
        if drained.is_err() {
            let _ = worker.child.kill().await;
        }
        if let Some(writer) = writer {
            let _ = writer.await;
        }
        drained.context("Timed out stopping freefall-rtc")?
    };
    let (closed, reset) = tokio::join!(close, backend.reset());
    if *ready.borrow() {
        session::clear_speech(opts.transport());
    }

    if let Err(e) = &result {
        let _ = observer.send(SessionEvent::Log(format!("Session error: {e:#}")));
    }
    if let Err(e) = &reset {
        let _ = observer.send(SessionEvent::Log(format!("Reset error: {e:#}")));
    }
    let _ = observer.send(SessionEvent::State(ConnectionState::Disconnected));

    reset?;
    result?;
    if !cancelled {
        closed?;
    }
    Ok(())
}

#[tokio::test]
async fn worker_exit_preserves_the_fatal_diagnostic() {
    use clap::Parser;
    use tokio::io::AsyncBufReadExt;
    let output = b"{\"kind\":\"fatal\",\"message\":\"Audio negotiation failed\"}\n";
    let opts = Options::parse_from(["freefall"]);
    let capture = crate::backend::Capture::new(crate::backend::capture::Source::Unavailable(
        Default::default(),
    ));
    let (_, _rx, peer) = session::pair(&opts, &Trace::default(), &capture);
    let error = read(&mut output.as_slice().lines(), peer.incoming)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Audio negotiation failed");
}
