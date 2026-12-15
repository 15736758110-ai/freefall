//! The WebRTC child sees audio settings, SDP, frames and events only.
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::{io::AsyncWriteExt, process::ChildStdin, sync::mpsc, time::timeout};

use crate::{
    backend::Backend,
    options::{Mode, Options},
    process::Worker,
    protocol::{self, Trace},
    session::{self, Packet},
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
                send(&mut writer, &jpeg).await?;
                delivered.send_replace(Some(std::time::Instant::now()));
            }
        }
    }
    Ok(())
}

async fn read(worker: &mut Worker, incoming: mpsc::Sender<Value>) -> Result<()> {
    while let Some(line) = worker.reader.next_line().await? {
        incoming
            .send(serde_json::from_str(&line)?)
            .await
            .context("Session closed")?;
    }
    bail!("Media worker closed unexpectedly")
}

async fn handshake(
    opts: &Options,
    backend: &Backend,
    worker: &mut Worker,
    trace: &Trace,
) -> Result<()> {
    let config = json!({"mic":opts.mic,"play":opts.play_audio,"input":opts.audio_input,"output":opts.audio_output});
    send(worker.stdin()?, &serde_json::to_vec(&config)?).await?;
    let line = worker
        .reader
        .next_line()
        .await?
        .context("freefall-rtc exited before signaling")?;
    let offer: Value = serde_json::from_str(&line)?;
    ensure!(offer["kind"] == "offer", "Expected a WebRTC offer");
    let sdp = offer["sdp"].as_str().context("Missing offer SDP")?;
    let (status, answer) = protocol::signal(opts, backend.screen, trace, sdp).await?;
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
    let mut worker = Worker::start("freefall-rtc")?;
    let (session, events, peer) = session::pair(opts, &trace);
    let ready = peer.ready;
    let mut writer = None;
    let mut interrupted = false;
    let result = {
        let exchange = async {
            handshake(opts, &backend, &mut worker, &trace).await?;
            let stdin = worker.writer.take().context("Media input closed")?;
            // Finish writing any in-flight packet before closing the pipe.
            writer = Some(tokio::spawn(write(stdin, peer.outgoing)));
            tokio::select! {
                result = session.run(&mut backend,events) => result?,
                result = read(&mut worker,peer.incoming) => result?,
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
    let (closed, ()) = tokio::join!(close, backend.reset());
    result?;
    if !interrupted {
        closed?;
    }
    Ok(())
}
