//! Opus transport. Silence is the default. Capture, playback and recording are opt-in.
#[path = "../../audio_recovery.rs"]
mod recovery;

use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
#[cfg(not(windows))]
use std::process::Stdio;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
};
use std::time::Duration;
#[cfg(not(windows))]
use std::time::Instant;

#[cfg(not(windows))]
use anyhow::bail;
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use hound::{SampleFormat, WavReader, WavSpec, WavWriter};
use opus::{Application, Channels, Decoder, Encoder};
use recovery::BackoffPolicy;
#[cfg(not(windows))]
use recovery::{RetryDecision, RetryState};
use serde::Deserialize;
use serde_json::{Value, json};
#[cfg(not(windows))]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(not(windows))]
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tokio::time::{self, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use webrtc::data_channel::{RTCDataChannel, data_channel_state::RTCDataChannelState};
use webrtc::media::Sample;
use webrtc::peer_connection::RTCPeerConnection;
#[cfg(any(target_os = "linux", test))]
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp_transceiver::rtp_codec::{RTCRtpCodecCapability, RTPCodecType};
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

use crate::{add_track, log, send};

const SPEC: WavSpec = WavSpec {
    channels: 1,
    sample_rate: 48_000,
    bits_per_sample: 16,
    sample_format: SampleFormat::Int,
};
const PERIOD: Duration = Duration::from_millis(20);
const FRAME: usize = 960;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Options {
    pub mic: bool,
    pub system_audio: bool,
    pub play: bool,
    pub input: Option<PathBuf>,
    pub output: Option<PathBuf>,
}

#[derive(Default)]
pub struct Stats {
    sent: AtomicU64,
    received: AtomicU64,
    outgoing_peak: AtomicU64,
    incoming_peak: AtomicU64,
    rx_samples: AtomicU64,
}

impl Stats {
    pub fn snapshot(&self, done: bool) -> Value {
        json!({"kind":"stats","final":done,"audio_tx":self.sent.load(Relaxed),
            "audio_rx":self.received.load(Relaxed),"tx_peak":self.outgoing_peak.load(Relaxed),
            "rx_peak":self.incoming_peak.load(Relaxed),"rx_samples":self.rx_samples.load(Relaxed)})
    }
}

fn peak(pcm: &[i16]) -> u64 {
    pcm.iter()
        .map(|v| u64::from(v.unsigned_abs()))
        .max()
        .unwrap_or_default()
}

#[cfg(not(windows))]
#[derive(Clone, Copy, Debug)]
enum PulseStream {
    Microphone,
    #[cfg(target_os = "linux")]
    Monitor,
    Playback,
}

#[cfg(not(windows))]
fn pulse(stream: PulseStream) -> Result<Child> {
    let mut command = Command::new("pacat");
    command
        .args([
            "--raw",
            "--format=s16le",
            "--rate=48000",
            "--channels=1",
            "--latency-msec=60",
            "--client-name=freefall",
        ])
        .kill_on_drop(true);
    #[cfg(target_os = "linux")]
    if matches!(stream, PulseStream::Monitor) {
        command.arg("--device=@DEFAULT_MONITOR@");
    }
    if !matches!(stream, PulseStream::Playback) {
        command
            .arg("--record")
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
    } else {
        command
            .arg("--playback")
            .stdin(Stdio::piped())
            .stdout(Stdio::null());
    }
    command.spawn().context("starting pacat")
}

#[cfg(not(windows))]
fn is_permanent_spawn_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::NotFound)
    })
}

#[cfg(windows)]
mod wasapi {
    use std::collections::VecDeque;
    use std::sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    };
    use std::thread::{self, JoinHandle};
    use std::time::Instant;

    use anyhow::{Context, Result, anyhow, bail};
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{FromSample, Sample, SampleFormat, StreamConfig};
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;

    use super::recovery::{
        ActiveStream, ActivityHeartbeat, ActivityWatchdog, BackoffPolicy, OpenFailure,
        RecoveryAction, SupervisorEvent, SupervisorNotice, classify_cpal_error,
        run_blocking_supervisor,
    };
    use super::{FRAME, SPEC};

    struct LinearResampler {
        step: f64,
        pos: f64,
        prev: f32,
        initialized: bool,
    }

    impl LinearResampler {
        fn new(in_rate: u32, out_rate: u32) -> Self {
            Self {
                step: f64::from(in_rate) / f64::from(out_rate),
                pos: 0.0,
                prev: 0.0,
                initialized: false,
            }
        }

        fn push(&mut self, input: &[i16], out: &mut Vec<i16>) {
            if input.is_empty() {
                return;
            }
            if (self.step - 1.0).abs() < 1e-6 {
                out.extend_from_slice(input);
                return;
            }
            let first = f32::from(input[0]);
            if !self.initialized {
                self.prev = first;
                self.initialized = true;
            }
            let n = input.len() as f64;
            while self.pos < n {
                let idx = self.pos.floor() as isize;
                let frac = (self.pos - idx as f64) as f32;
                let s0 = if idx <= 0 {
                    self.prev
                } else {
                    f32::from(input[(idx - 1) as usize])
                };
                let s1 = f32::from(input[idx.clamp(0, input.len() as isize - 1) as usize]);
                let sample = (s0 + (s1 - s0) * frac).round().clamp(-32768.0, 32767.0) as i16;
                out.push(sample);
                self.pos += self.step;
            }
            self.pos -= n;
            self.prev = f32::from(*input.last().unwrap());
        }
    }

    fn mix_to_mono_i16<T>(data: &[T], channels: usize, out: &mut Vec<i16>)
    where
        T: Sample,
        i16: FromSample<T>,
    {
        out.clear();
        let ch = channels.max(1);
        for frame in data.chunks(ch) {
            let sum: i32 = frame.iter().map(|&s| i32::from(i16::from_sample(s))).sum();
            out.push((sum / frame.len() as i32).clamp(-32768, 32767) as i16);
        }
    }

    fn device_label(device: &cpal::Device) -> String {
        device
            .description()
            .map(|d| d.name().to_owned())
            .unwrap_or_else(|_| "default".into())
    }

    fn open_cpal_failure(context: &str, err: cpal::Error) -> OpenFailure {
        OpenFailure {
            action: classify_cpal_error(&err),
            detail: format!("{context}: {err}"),
        }
    }

    pub struct Mic {
        rx: broadcast::Receiver<[i16; FRAME]>,
        fatal: Arc<StdMutex<Option<String>>>,
        stop: std_mpsc::Sender<SupervisorEvent>,
        cancel_watch: tokio::task::JoinHandle<()>,
        thread: Option<JoinHandle<()>>,
    }

    impl Mic {
        pub fn open(policy: BackoffPolicy, cancel: CancellationToken) -> Result<Self> {
            let (frame_tx, frame_rx) = broadcast::channel::<[i16; FRAME]>(8);
            let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<()>>(1);
            let (ctrl_tx, ctrl_rx) = std_mpsc::channel::<SupervisorEvent>();
            let fatal = Arc::new(StdMutex::new(None::<String>));

            let stop_tx = ctrl_tx.clone();
            let cancel_tx = ctrl_tx.clone();
            let cancel_watch = tokio::spawn(async move {
                cancel.cancelled().await;
                let _ = cancel_tx.send(SupervisorEvent::Stop);
            });

            let fatal_bg = fatal.clone();
            let thread = thread::Builder::new()
                .name("wasapi-mic".into())
                .spawn(move || {
                    let epoch = Instant::now();
                    let mut ready_tx = Some(ready_tx);

                    let open_stream = |generation: u64| -> Result<ActiveStream<cpal::Stream>, OpenFailure> {
                        let host = cpal::default_host();
                        let device = host.default_input_device().ok_or_else(|| OpenFailure {
                            action: RecoveryAction::Reconnect,
                            detail: "No default Windows microphone found".into(),
                        })?;
                        let label = device_label(&device);
                        let supported = device
                            .default_input_config()
                            .map_err(|e| open_cpal_failure("Reading default Windows microphone config", e))?;
                        let channels = usize::from(supported.channels());
                        let in_rate = supported.sample_rate();
                        let sample_format = supported.sample_format();
                        let config: StreamConfig = supported.into();

                        struct MicState {
                            resampler: LinearResampler,
                            resampled: Vec<i16>,
                            pending: Vec<i16>,
                        }
                        let state = Arc::new(StdMutex::new(MicState {
                            resampler: LinearResampler::new(in_rate, SPEC.sample_rate),
                            resampled: Vec::new(),
                            pending: Vec::new(),
                        }));
                        let tx = frame_tx.clone();
                        let heartbeat = ActivityHeartbeat::new(epoch);
                        let hb_cb = heartbeat.clone();
                        let active_sent = Arc::new(AtomicBool::new(false));
                        let ctrl_active = ctrl_tx.clone();
                        let ctrl_err = ctrl_tx.clone();

                        let err_fn = move |err: cpal::Error| {
                            let action = classify_cpal_error(&err);
                            if action == RecoveryAction::Ignore {
                                crate::log(format!(
                                    "[AUDIO] WASAPI mic notice ({:?}): {err}",
                                    err.kind()
                                ));
                                return;
                            }
                            let _ = ctrl_err.send(SupervisorEvent::StreamError {
                                generation,
                                action,
                                detail: format!("{:?}: {err}", err.kind()),
                            });
                        };

                        let push_mono = move |mono: &[i16], state: &StdMutex<MicState>| {
                            hb_cb.mark();
                            if !active_sent.load(Ordering::Relaxed)
                                && !active_sent.swap(true, Ordering::AcqRel)
                            {
                                let _ = ctrl_active.send(SupervisorEvent::Active { generation });
                            }
                            let Ok(mut guard) = state.lock() else {
                                return;
                            };
                            let MicState {
                                resampler,
                                resampled,
                                pending,
                            } = &mut *guard;
                            resampled.clear();
                            resampler.push(mono, resampled);
                            pending.extend_from_slice(resampled);
                            while pending.len() >= FRAME {
                                let mut frame = [0i16; FRAME];
                                for (dst, src) in frame.iter_mut().zip(pending.drain(..FRAME)) {
                                    *dst = src;
                                }
                                let _ = tx.send(frame);
                            }
                        };

                        let stream = match sample_format {
                            SampleFormat::F32 => {
                                let state = state.clone();
                                device.build_input_stream(
                                    config,
                                    move |data: &[f32], _| {
                                        let mut mono =
                                            Vec::with_capacity(data.len() / channels.max(1));
                                        mix_to_mono_i16(data, channels, &mut mono);
                                        push_mono(&mono, &state);
                                    },
                                    err_fn,
                                    None,
                                )
                            }
                            SampleFormat::I16 => {
                                let state = state.clone();
                                device.build_input_stream(
                                    config,
                                    move |data: &[i16], _| {
                                        let mut mono =
                                            Vec::with_capacity(data.len() / channels.max(1));
                                        mix_to_mono_i16(data, channels, &mut mono);
                                        push_mono(&mono, &state);
                                    },
                                    err_fn,
                                    None,
                                )
                            }
                            SampleFormat::U16 => {
                                let state = state.clone();
                                device.build_input_stream(
                                    config,
                                    move |data: &[u16], _| {
                                        let mut mono =
                                            Vec::with_capacity(data.len() / channels.max(1));
                                        mix_to_mono_i16(data, channels, &mut mono);
                                        push_mono(&mono, &state);
                                    },
                                    err_fn,
                                    None,
                                )
                            }
                            other => {
                                return Err(OpenFailure {
                                    action: RecoveryAction::Reconnect,
                                    detail: format!(
                                        "Unsupported WASAPI input sample format: {other:?}"
                                    ),
                                });
                            }
                        }
                        .map_err(|e| open_cpal_failure("Opening Windows microphone stream", e))?;

                        stream
                            .play()
                            .map_err(|e| open_cpal_failure("Starting Windows microphone stream", e))?;

                        Ok(ActiveStream {
                            stream,
                            label: format!("{label} ({in_rate} Hz, {channels} ch)"),
                            heartbeat,
                        })
                    };

                    let failed = run_blocking_supervisor(
                        policy,
                        ActivityWatchdog::DEFAULT_STALL_TIMEOUT,
                        &ctrl_rx,
                        open_stream,
                        |notice| match notice {
                            SupervisorNotice::Opened { label, recovered } => {
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Ok(()));
                                }
                                if !recovered {
                                    crate::log(format!("[AUDIO] WASAPI mic opened on {label}"));
                                }
                            }
                            SupervisorNotice::Active { label, recovered } => {
                                if recovered {
                                    crate::log(format!("[AUDIO] WASAPI mic recovered on {label}"));
                                }
                            }
                            SupervisorNotice::Reconnecting {
                                reason,
                                attempt,
                                max_retries,
                                delay,
                            } => {
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Ok(()));
                                }
                                crate::log(format!(
                                    "[AUDIO] WASAPI mic disconnected ({reason}); reconnecting in {} ms (attempt {attempt}/{max_retries})",
                                    delay.as_millis()
                                ));
                            }
                            SupervisorNotice::Failed(msg) => {
                                crate::log(format!("[AUDIO] WASAPI mic failed: {msg}"));
                                let full = format!("WASAPI microphone failed: {msg}");
                                if let Ok(mut guard) = fatal_bg.lock() {
                                    *guard = Some(full.clone());
                                }
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Err(anyhow!(full)));
                                }
                            }
                        },
                    );

                    let _ = failed;
                    // Ensure ready_rx never hangs if stopped before opening.
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(Ok(()));
                    }
                })
                .context("Spawning WASAPI microphone thread")?;

            if let Err(err) = ready_rx
                .recv()
                .context("WASAPI microphone thread exited unexpectedly")?
            {
                cancel_watch.abort();
                let _ = stop_tx.send(SupervisorEvent::Stop);
                let _ = thread.join();
                return Err(err);
            }

            Ok(Self {
                rx: frame_rx,
                fatal,
                stop: stop_tx,
                cancel_watch,
                thread: Some(thread),
            })
        }

        pub fn next_frame(&mut self, pcm: &mut [i16; FRAME]) -> Result<()> {
            use broadcast::error::TryRecvError;
            loop {
                match self.rx.try_recv() {
                    Ok(frame) => {
                        *pcm = frame;
                        return Ok(());
                    }
                    Err(TryRecvError::Lagged(_)) => continue,
                    // Emit silence while reconnecting or waiting for the next WASAPI buffer.
                    Err(TryRecvError::Empty) => {
                        pcm.fill(0);
                        return Ok(());
                    }
                    Err(TryRecvError::Closed) => {
                        let msg = self
                            .fatal
                            .lock()
                            .ok()
                            .and_then(|g| g.clone())
                            .unwrap_or_else(|| "WASAPI microphone stream closed".into());
                        bail!("{msg}");
                    }
                }
            }
        }
    }

    impl Drop for Mic {
        fn drop(&mut self) {
            self.cancel_watch.abort();
            let _ = self.stop.send(SupervisorEvent::Stop);
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    struct PlaybackBuffer {
        queue: VecDeque<i16>,
        resampler: LinearResampler,
        channels: usize,
        max_samples: usize,
    }

    impl PlaybackBuffer {
        fn new(out_rate: u32, channels: usize) -> Self {
            let channels = channels.max(1);
            Self {
                queue: VecDeque::new(),
                resampler: LinearResampler::new(SPEC.sample_rate, out_rate),
                channels,
                max_samples: (out_rate as usize * channels / 2).max(FRAME * channels),
            }
        }

        fn reconfigure(&mut self, out_rate: u32, channels: usize) {
            let channels = channels.max(1);
            self.queue.clear();
            self.resampler = LinearResampler::new(SPEC.sample_rate, out_rate);
            self.channels = channels;
            self.max_samples = (out_rate as usize * channels / 2).max(FRAME * channels);
        }

        fn push_mono(&mut self, pcm: &[i16]) {
            let mut resampled = Vec::with_capacity(pcm.len() + 16);
            self.resampler.push(pcm, &mut resampled);
            for sample in resampled {
                for _ in 0..self.channels {
                    if self.queue.len() >= self.max_samples {
                        self.queue.pop_front();
                    }
                    self.queue.push_back(sample);
                }
            }
        }
    }

    pub struct Speaker {
        buffer: Arc<StdMutex<PlaybackBuffer>>,
        fatal: Arc<StdMutex<Option<String>>>,
        stop: std_mpsc::Sender<SupervisorEvent>,
        cancel_watch: tokio::task::JoinHandle<()>,
        thread: Option<JoinHandle<()>>,
    }

    impl Speaker {
        pub fn open(policy: BackoffPolicy, cancel: CancellationToken) -> Result<Self> {
            let buffer = Arc::new(StdMutex::new(PlaybackBuffer::new(SPEC.sample_rate, 1)));
            let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<()>>(1);
            let (ctrl_tx, ctrl_rx) = std_mpsc::channel::<SupervisorEvent>();
            let fatal = Arc::new(StdMutex::new(None::<String>));

            let stop_tx = ctrl_tx.clone();
            let cancel_tx = ctrl_tx.clone();
            let cancel_watch = tokio::spawn(async move {
                cancel.cancelled().await;
                let _ = cancel_tx.send(SupervisorEvent::Stop);
            });

            let buffer_bg = buffer.clone();
            let fatal_bg = fatal.clone();
            let thread = thread::Builder::new()
                .name("wasapi-speaker".into())
                .spawn(move || {
                    let epoch = Instant::now();
                    let mut ready_tx = Some(ready_tx);

                    let open_stream = |generation: u64| -> Result<ActiveStream<cpal::Stream>, OpenFailure> {
                        let host = cpal::default_host();
                        let device = host.default_output_device().ok_or_else(|| OpenFailure {
                            action: RecoveryAction::Reconnect,
                            detail: "No default Windows audio output device found".into(),
                        })?;
                        let label = device_label(&device);
                        let supported = device
                            .default_output_config()
                            .map_err(|e| open_cpal_failure("Reading default Windows speaker config", e))?;
                        let channels = usize::from(supported.channels());
                        let out_rate = supported.sample_rate();
                        let sample_format = supported.sample_format();
                        let config: StreamConfig = supported.into();

                        if let Ok(mut guard) = buffer_bg.lock() {
                            guard.reconfigure(out_rate, channels);
                        }

                        let heartbeat = ActivityHeartbeat::new(epoch);
                        let hb_cb = heartbeat.clone();
                        let active_sent = Arc::new(AtomicBool::new(false));
                        let ctrl_active = ctrl_tx.clone();
                        let ctrl_err = ctrl_tx.clone();

                        let err_fn = move |err: cpal::Error| {
                            let action = classify_cpal_error(&err);
                            if action == RecoveryAction::Ignore {
                                crate::log(format!(
                                    "[AUDIO] WASAPI speaker notice ({:?}): {err}",
                                    err.kind()
                                ));
                                return;
                            }
                            let _ = ctrl_err.send(SupervisorEvent::StreamError {
                                generation,
                                action,
                                detail: format!("{:?}: {err}", err.kind()),
                            });
                        };

                        fn fill_output<T>(
                            out: &mut [T],
                            buffer: &StdMutex<PlaybackBuffer>,
                            heartbeat: &ActivityHeartbeat,
                            active_sent: &AtomicBool,
                            ctrl_active: &std_mpsc::Sender<SupervisorEvent>,
                            generation: u64,
                        ) where
                            T: Sample + FromSample<i16>,
                        {
                            heartbeat.mark();
                            if !active_sent.load(Ordering::Relaxed)
                                && !active_sent.swap(true, Ordering::AcqRel)
                            {
                                let _ = ctrl_active.send(SupervisorEvent::Active { generation });
                            }
                            let mut guard = buffer.lock().ok();
                            for slot in out.iter_mut() {
                                let sample = guard
                                    .as_mut()
                                    .and_then(|b| b.queue.pop_front())
                                    .unwrap_or(0);
                                *slot = T::from_sample(sample);
                            }
                        }

                        let stream = match sample_format {
                            SampleFormat::F32 => {
                                let b = buffer_bg.clone();
                                device.build_output_stream(
                                    config,
                                    move |data: &mut [f32], _| {
                                        fill_output(
                                            data,
                                            &b,
                                            &hb_cb,
                                            &active_sent,
                                            &ctrl_active,
                                            generation,
                                        );
                                    },
                                    err_fn,
                                    None,
                                )
                            }
                            SampleFormat::I16 => {
                                let b = buffer_bg.clone();
                                device.build_output_stream(
                                    config,
                                    move |data: &mut [i16], _| {
                                        fill_output(
                                            data,
                                            &b,
                                            &hb_cb,
                                            &active_sent,
                                            &ctrl_active,
                                            generation,
                                        );
                                    },
                                    err_fn,
                                    None,
                                )
                            }
                            SampleFormat::U16 => {
                                let b = buffer_bg.clone();
                                device.build_output_stream(
                                    config,
                                    move |data: &mut [u16], _| {
                                        fill_output(
                                            data,
                                            &b,
                                            &hb_cb,
                                            &active_sent,
                                            &ctrl_active,
                                            generation,
                                        );
                                    },
                                    err_fn,
                                    None,
                                )
                            }
                            other => {
                                return Err(OpenFailure {
                                    action: RecoveryAction::Reconnect,
                                    detail: format!(
                                        "Unsupported WASAPI output sample format: {other:?}"
                                    ),
                                });
                            }
                        }
                        .map_err(|e| open_cpal_failure("Opening Windows speaker stream", e))?;

                        stream
                            .play()
                            .map_err(|e| open_cpal_failure("Starting Windows speaker stream", e))?;

                        Ok(ActiveStream {
                            stream,
                            label: format!("{label} ({out_rate} Hz, {channels} ch)"),
                            heartbeat,
                        })
                    };

                    let failed = run_blocking_supervisor(
                        policy,
                        ActivityWatchdog::DEFAULT_STALL_TIMEOUT,
                        &ctrl_rx,
                        open_stream,
                        |notice| match notice {
                            SupervisorNotice::Opened { label, recovered } => {
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Ok(()));
                                }
                                if !recovered {
                                    crate::log(format!(
                                        "[AUDIO] WASAPI speaker opened on {label}"
                                    ));
                                }
                            }
                            SupervisorNotice::Active { label, recovered } => {
                                if recovered {
                                    crate::log(format!(
                                        "[AUDIO] WASAPI speaker recovered on {label}"
                                    ));
                                }
                            }
                            SupervisorNotice::Reconnecting {
                                reason,
                                attempt,
                                max_retries,
                                delay,
                            } => {
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Ok(()));
                                }
                                crate::log(format!(
                                    "[AUDIO] WASAPI speaker disconnected ({reason}); reconnecting in {} ms (attempt {attempt}/{max_retries})",
                                    delay.as_millis()
                                ));
                            }
                            SupervisorNotice::Failed(msg) => {
                                crate::log(format!("[AUDIO] WASAPI speaker failed: {msg}"));
                                let full = format!("WASAPI speaker failed: {msg}");
                                if let Ok(mut guard) = fatal_bg.lock() {
                                    *guard = Some(full.clone());
                                }
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Err(anyhow!(full)));
                                }
                            }
                        },
                    );

                    let _ = failed;
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(Ok(()));
                    }
                })
                .context("Spawning WASAPI speaker thread")?;

            if let Err(err) = ready_rx
                .recv()
                .context("WASAPI speaker thread exited unexpectedly")?
            {
                cancel_watch.abort();
                let _ = stop_tx.send(SupervisorEvent::Stop);
                let _ = thread.join();
                return Err(err);
            }

            Ok(Self {
                buffer,
                fatal,
                stop: stop_tx,
                cancel_watch,
                thread: Some(thread),
            })
        }

        pub fn write(&mut self, pcm: &[i16]) -> Result<()> {
            if let Some(msg) = self.fatal.lock().ok().and_then(|g| g.clone()) {
                bail!("{msg}");
            }
            if let Ok(mut buffer) = self.buffer.lock() {
                buffer.push_mono(pcm);
            }
            Ok(())
        }
    }

    impl Drop for Speaker {
        fn drop(&mut self) {
            self.cancel_watch.abort();
            let _ = self.stop.send(SupervisorEvent::Stop);
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(not(windows))]
struct PulseCapture(tokio::sync::broadcast::Receiver<Result<[i16; FRAME], String>>);

#[cfg(not(windows))]
impl PulseCapture {
    fn start(
        stream: PulseStream,
        policy: BackoffPolicy,
        cancel: CancellationToken,
        readers: &mut JoinSet<()>,
    ) -> Result<Self> {
        let (initial_child, initial_err) = match pulse(stream) {
            Ok(child) => (Some(child), None),
            Err(err) if is_permanent_spawn_error(&err) => {
                return Err(err).with_context(|| format!("Opening {stream:?}"));
            }
            Err(err) => (None, Some(err)),
        };

        // Pulse sources have independent clocks. Keep up to 160 ms per source
        // and drop the oldest frames when capture runs ahead of the Opus clock.
        let (tx, rx) = tokio::sync::broadcast::channel(8);
        readers.spawn(async move {
            #[cfg(target_os = "linux")]
            let allow_idle_stability = matches!(stream, PulseStream::Monitor);
            #[cfg(not(target_os = "linux"))]
            let allow_idle_stability = false;

            let mut retry = RetryState::new(policy).with_idle_stability(allow_idle_stability);
            let mut recovering = false;
            let mut pending_child = initial_child;
            let mut pending_err = initial_err;
            let mut raw = [0; FRAME * 2];

            loop {
                if cancel.is_cancelled() || tx.receiver_count() == 0 {
                    break;
                }

                let child = if let Some(err) = pending_err.take() {
                    Err(err)
                } else if let Some(child) = pending_child.take() {
                    Ok(child)
                } else {
                    pulse(stream)
                };

                let mut child = match child {
                    Ok(child) => child,
                    Err(err) => {
                        if is_permanent_spawn_error(&err) {
                            let _ = tx.send(Err(format!(
                                "pacat {stream:?} capture unavailable: {err:#}"
                            )));
                            break;
                        }
                        match retry.on_failure(Instant::now()) {
                            RetryDecision::Retry {
                                attempt,
                                max_retries,
                                delay,
                            } => {
                                recovering = true;
                                log(format!(
                                    "[AUDIO] pacat {stream:?} open failed ({err:#}); reconnecting in {} ms (attempt {attempt}/{max_retries})",
                                    delay.as_millis()
                                ));
                                tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => break,
                                    _ = time::sleep(delay) => {}
                                }
                                continue;
                            }
                            RetryDecision::Exhausted { attempts } => {
                                log(format!(
                                    "[AUDIO] pacat {stream:?} capture recovery exhausted after {attempts} attempts: {err:#}"
                                ));
                                let _ = tx.send(Err(format!(
                                    "pacat {stream:?} capture stopped after {attempts} reconnect attempts: {err:#}"
                                )));
                                break;
                            }
                        }
                    }
                };

                let Some(mut stdout) = child.stdout.take() else {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    let _ = tx.send(Err(format!(
                        "pacat {stream:?} capture stopped: missing stdout pipe"
                    )));
                    break;
                };

                retry.mark_connected(Instant::now());

                let read_err = loop {
                    let read_res = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            drop(stdout);
                            let _ = child.kill().await;
                            let _ = child.wait().await;
                            return;
                        }
                        res = stdout.read_exact(&mut raw) => res,
                    };
                    match read_res {
                        Ok(_) => {
                            retry.mark_activity(Instant::now());
                            if recovering {
                                recovering = false;
                                log(format!("[AUDIO] pacat {stream:?} capture recovered"));
                            }
                            let mut pcm = [0; FRAME];
                            for (sample, pair) in pcm.iter_mut().zip(raw.as_chunks::<2>().0) {
                                *sample = i16::from_le_bytes(*pair);
                            }
                            if tx.send(Ok(pcm)).is_err() {
                                drop(stdout);
                                let _ = child.kill().await;
                                let _ = child.wait().await;
                                return;
                            }
                        }
                        Err(e) => break e,
                    }
                };

                drop(stdout);
                let _ = child.kill().await;
                let _ = child.wait().await;

                if cancel.is_cancelled() || tx.receiver_count() == 0 {
                    break;
                }

                match retry.on_failure(Instant::now()) {
                    RetryDecision::Retry {
                        attempt,
                        max_retries,
                        delay,
                    } => {
                        recovering = true;
                        log(format!(
                            "[AUDIO] pacat {stream:?} capture stopped ({read_err}); reconnecting in {} ms (attempt {attempt}/{max_retries})",
                            delay.as_millis()
                        ));
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break,
                            _ = time::sleep(delay) => {}
                        }
                    }
                    RetryDecision::Exhausted { attempts } => {
                        log(format!(
                            "[AUDIO] pacat {stream:?} capture recovery exhausted after {attempts} attempts: {read_err}"
                        ));
                        let _ = tx.send(Err(format!(
                            "pacat {stream:?} capture stopped after {attempts} reconnect attempts: {read_err}"
                        )));
                        break;
                    }
                }
            }
        });
        Ok(Self(rx))
    }

    fn frame(&mut self) -> Result<[i16; FRAME]> {
        use tokio::sync::broadcast::error::TryRecvError;
        loop {
            match self.0.try_recv() {
                Ok(frame) => return frame.map_err(anyhow::Error::msg),
                Err(TryRecvError::Lagged(_)) => continue,
                // A suspended output monitor or a stream in reconnect backoff emits silence.
                Err(TryRecvError::Empty) => return Ok([0; FRAME]),
                Err(TryRecvError::Closed) => bail!("Audio capture reader stopped"),
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct MicPriority {
    detector: earshot::Detector,
    samples: Vec<i16>,
    preroll: std::collections::VecDeque<[i16; FRAME]>,
    hold: usize,
}

#[cfg(target_os = "linux")]
impl MicPriority {
    // Each outgoing packet spans 20 ms. Delay only the microphone to preserve
    // the first syllable and hold it through brief pauses between words.
    const PREROLL_FRAMES: usize = 5;
    const HOLD_FRAMES: usize = 20;

    fn select(&mut self, mic: [i16; FRAME], desktop: [i16; FRAME]) -> [i16; FRAME] {
        // The detector takes 16 ms at 16 kHz. Keep the remainder between 20 ms Opus frames.
        self.samples.extend(
            mic.as_chunks::<3>()
                .0
                .iter()
                .map(|&[a, b, c]| ((i32::from(a) + i32::from(b) + i32::from(c)) / 3) as i16),
        );
        let mut speech = false;
        while self.samples.len() >= earshot::FRAME_SIZE {
            speech |= self
                .detector
                .predict(&self.samples[..earshot::FRAME_SIZE])
                .is_voice();
            self.samples.drain(..earshot::FRAME_SIZE);
        }
        self.route(speech, mic, desktop)
    }

    fn route(&mut self, speech: bool, mic: [i16; FRAME], desktop: [i16; FRAME]) -> [i16; FRAME] {
        self.preroll.push_back(mic);
        let delayed = if self.preroll.len() > Self::PREROLL_FRAMES {
            self.preroll.pop_front().unwrap()
        } else {
            [0; FRAME]
        };
        if speech {
            self.hold = Self::HOLD_FRAMES;
            delayed
        } else if self.hold > 0 {
            self.hold -= 1;
            delayed
        } else {
            desktop
        }
    }
}

enum Source {
    Silent,
    Wav(WavReader<BufReader<File>>),
    Mic,
    #[cfg(target_os = "linux")]
    Monitor,
    #[cfg(target_os = "linux")]
    MicPriority,
}

impl Source {
    fn open(options: &Options) -> Result<Vec<Self>> {
        if let Some(path) = &options.input {
            ensure!(
                !options.mic && !options.system_audio,
                "WAV input cannot be mixed with live audio"
            );
            let reader = WavReader::open(path)?;
            ensure!(
                reader.spec() == SPEC && reader.len() > 0,
                "expected nonempty 48 kHz mono 16-bit PCM WAV"
            );
            return Ok(vec![Self::Wav(reader)]);
        }
        ensure!(
            !options.system_audio || cfg!(target_os = "linux"),
            "System audio requires Linux"
        );
        let mut sources = Vec::new();
        if options.mic {
            sources.push(Self::Mic);
        }
        #[cfg(target_os = "linux")]
        if options.system_audio {
            sources.push(Self::Monitor);
        }
        if sources.is_empty() {
            sources.push(Self::Silent);
        }
        Ok(sources)
    }

    async fn transmit(
        self,
        track: Arc<TrackLocalStaticSample>,
        stats: Arc<Stats>,
        mic_muted: Arc<AtomicBool>,
        cancel: CancellationToken,
    ) -> Result<()> {
        self.transmit_with_policy(track, stats, mic_muted, cancel, BackoffPolicy::RTC)
            .await
    }

    async fn transmit_with_policy(
        mut self,
        track: Arc<TrackLocalStaticSample>,
        stats: Arc<Stats>,
        mic_muted: Arc<AtomicBool>,
        cancel: CancellationToken,
        policy: BackoffPolicy,
    ) -> Result<()> {
        #[cfg(not(windows))]
        let mut readers = JoinSet::new();
        #[cfg(not(windows))]
        let mut input = match self {
            Self::Mic => Some(PulseCapture::start(
                PulseStream::Microphone,
                policy,
                cancel.clone(),
                &mut readers,
            )?),
            #[cfg(target_os = "linux")]
            Self::Monitor => Some(PulseCapture::start(
                PulseStream::Monitor,
                policy,
                cancel.clone(),
                &mut readers,
            )?),
            #[cfg(target_os = "linux")]
            Self::MicPriority => Some(PulseCapture::start(
                PulseStream::Microphone,
                policy,
                cancel.clone(),
                &mut readers,
            )?),
            _ => None,
        };
        #[cfg(target_os = "linux")]
        let mut priority = if matches!(self, Self::MicPriority) {
            Some((
                PulseCapture::start(PulseStream::Monitor, policy, cancel.clone(), &mut readers)?,
                MicPriority::default(),
            ))
        } else {
            None
        };
        #[cfg(windows)]
        let mut mic = if matches!(self, Self::Mic) {
            Some(wasapi::Mic::open(policy, cancel.clone())?)
        } else {
            None
        };
        let mut codec = Encoder::new(48_000, Channels::Mono, Application::Voip)?;
        let mut clock = time::interval(PERIOD);
        clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut pcm = [0i16; FRAME];
        #[cfg(target_os = "linux")]
        let mic_source = matches!(self, Self::Mic | Self::MicPriority);
        #[cfg(all(not(target_os = "linux"), not(windows)))]
        let mic_source = matches!(self, Self::Mic);
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = clock.tick() => {}
            }
            match &mut self {
                #[cfg(windows)]
                Self::Mic => {
                    mic.as_mut()
                        .context("WASAPI mic unavailable")?
                        .next_frame(&mut pcm)?;
                    if mic_muted.load(Relaxed) {
                        pcm.fill(0);
                    }
                }
                Self::Wav(file) => {
                    pcm.fill(0);
                    let mut samples = file.samples::<i16>();
                    for sample in &mut pcm {
                        let Some(value) = samples.next() else { break };
                        *sample = value?;
                    }
                    if samples.len() == 0 {
                        self = Self::Silent;
                        log("[AUDIO] Input WAV complete");
                    }
                }
                Self::Silent => pcm.fill(0),
                #[cfg(not(windows))]
                _ => {
                    let capture = input.as_mut().context("Missing audio capture process")?;
                    pcm = capture.frame()?;
                    if mic_source && mic_muted.load(Relaxed) {
                        pcm.fill(0);
                    }
                    #[cfg(target_os = "linux")]
                    if let Some((monitor, selector)) = &mut priority {
                        pcm = selector.select(pcm, monitor.frame()?);
                    }
                }
            }
            let data = Bytes::from(codec.encode_vec(&pcm, 4000)?);
            let sample = Sample {
                data,
                duration: PERIOD,
                ..Default::default()
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                res = track.write_sample(&sample) => res?,
            }
            stats.outgoing_peak.fetch_max(peak(&pcm), Relaxed);
            let count = stats.sent.fetch_add(1, Relaxed) + 1;
            if count == 50 || count.is_multiple_of(250) {
                send(stats.snapshot(false));
            }
        }
        #[cfg(not(windows))]
        readers.shutdown().await;
        Ok(())
    }
}

#[cfg(not(windows))]
struct PulseSpeaker {
    child: Option<Child>,
    retry: RetryState,
    next_retry_at: Option<Instant>,
    recovering: bool,
    writes_since_open: usize,
    cancel: CancellationToken,
}

#[cfg(not(windows))]
impl PulseSpeaker {
    fn new(policy: BackoffPolicy, cancel: CancellationToken) -> Self {
        Self {
            child: None,
            retry: RetryState::new(policy),
            next_retry_at: None,
            recovering: false,
            writes_since_open: 0,
            cancel,
        }
    }

    async fn write(&mut self, pcm: &[i16]) -> Result<()> {
        if self.cancel.is_cancelled() {
            return Ok(());
        }
        let now = Instant::now();
        if self.next_retry_at.is_some_and(|at| now < at) {
            return Ok(());
        }

        if self.child.is_none() {
            match pulse(PulseStream::Playback) {
                Ok(child) => {
                    self.child = Some(child);
                    self.next_retry_at = None;
                    self.writes_since_open = 0;
                    self.retry.mark_connected(now);
                }
                Err(err) if is_permanent_spawn_error(&err) => return Err(err),
                Err(err) => return self.handle_failure(now, format!("{err:#}")),
            }
        }

        if let Some(child) = self.child.as_mut()
            && let Ok(Some(status)) = child.try_wait()
        {
            self.drop_child().await;
            return self.handle_failure(
                Instant::now(),
                format!("pacat playback exited with {status}"),
            );
        }

        let Some(output) = self.child.as_mut().and_then(|c| c.stdin.as_mut()) else {
            self.drop_child().await;
            return self.handle_failure(Instant::now(), "speaker pipe closed".into());
        };
        let bytes: Vec<_> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        let write_res = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Ok(()),
            res = time::timeout(Duration::from_secs(1), output.write_all(&bytes)) => res,
        };
        match write_res {
            Ok(Ok(())) => {
                self.writes_since_open = self.writes_since_open.saturating_add(1);
                if self.writes_since_open >= 3 {
                    self.retry.mark_activity(Instant::now());
                    if self.recovering {
                        self.recovering = false;
                        log("[AUDIO] pacat Playback recovered");
                    }
                }
                Ok(())
            }
            Ok(Err(e)) => {
                self.drop_child().await;
                if self.cancel.is_cancelled() {
                    return Ok(());
                }
                self.handle_failure(Instant::now(), e.to_string())
            }
            Err(_) => {
                self.drop_child().await;
                if self.cancel.is_cancelled() {
                    return Ok(());
                }
                self.handle_failure(Instant::now(), "playback write timed out".into())
            }
        }
    }

    async fn drop_child(&mut self) {
        if let Some(mut child) = self.child.take() {
            drop(child.stdin.take());
            let _ = child.start_kill();
            let _ = time::timeout(Duration::from_millis(100), child.wait()).await;
        }
    }

    fn handle_failure(&mut self, now: Instant, reason: String) -> Result<()> {
        match self.retry.on_failure(now) {
            RetryDecision::Retry {
                attempt,
                max_retries,
                delay,
            } => {
                self.recovering = true;
                self.next_retry_at = Some(now + delay);
                log(format!(
                    "[AUDIO] pacat Playback failed ({reason}); reconnecting in {} ms (attempt {attempt}/{max_retries})",
                    delay.as_millis()
                ));
                Ok(())
            }
            RetryDecision::Exhausted { attempts } => {
                log(format!(
                    "[AUDIO] pacat Playback recovery exhausted after {attempts} attempts: {reason}"
                ));
                bail!("Audio playback failed after {attempts} reconnect attempts: {reason}")
            }
        }
    }

    async fn finish(&mut self) -> Result<()> {
        if let Some(mut speaker) = self.child.take() {
            drop(speaker.stdin.take());
            if let Ok(result) = time::timeout(Duration::from_millis(750), speaker.wait()).await
                && !result?.success()
                && !self.recovering
            {
                bail!("audio playback failed");
            }
        }
        Ok(())
    }
}

struct Sink {
    play: bool,
    cancel: CancellationToken,
    policy: BackoffPolicy,
    #[cfg(not(windows))]
    speaker: Option<PulseSpeaker>,
    #[cfg(windows)]
    speaker: Option<wasapi::Speaker>,
    file: Option<WavWriter<BufWriter<File>>>,
}

impl Sink {
    fn open(options: &Options, cancel: CancellationToken) -> Result<Self> {
        Self::open_with_policy(options, cancel, BackoffPolicy::RTC)
    }

    fn open_with_policy(
        options: &Options,
        cancel: CancellationToken,
        policy: BackoffPolicy,
    ) -> Result<Self> {
        let file = if let Some(path) = &options.output {
            let mut open = OpenOptions::new();
            open.write(true).create_new(true);
            #[cfg(unix)]
            open.mode(0o600);
            let output = open.open(path).context("create a new audio output file")?;
            Some(WavWriter::new(BufWriter::new(output), SPEC)?)
        } else {
            None
        };
        Ok(Self {
            play: options.play,
            cancel,
            policy,
            speaker: None,
            file,
        })
    }

    async fn write(&mut self, pcm: &[i16]) -> Result<()> {
        if let Some(file) = &mut self.file {
            for sample in pcm {
                file.write_sample(*sample)?;
            }
        }
        if self.play && !self.cancel.is_cancelled() {
            #[cfg(not(windows))]
            {
                let speaker = self
                    .speaker
                    .get_or_insert_with(|| PulseSpeaker::new(self.policy, self.cancel.clone()));
                speaker.write(pcm).await?;
            }
            #[cfg(windows)]
            {
                if self.speaker.is_none() {
                    self.speaker = Some(wasapi::Speaker::open(self.policy, self.cancel.clone())?);
                }
                if let Some(speaker) = &mut self.speaker {
                    speaker.write(pcm)?;
                }
            }
        }
        Ok(())
    }

    async fn finish(&mut self) -> Result<()> {
        if let Some(file) = self.file.take() {
            file.finalize()?;
        }
        #[cfg(not(windows))]
        if let Some(mut speaker) = self.speaker.take() {
            speaker.finish().await?;
        }
        #[cfg(windows)]
        {
            self.speaker.take();
        }
        Ok(())
    }
}

pub struct Audio {
    sources: Vec<Source>,
    sink: Arc<Mutex<Sink>>,
    stats: Arc<Stats>,
    mic_muted: Arc<AtomicBool>,
    cancel: CancellationToken,
    tx: JoinSet<()>,
}

impl Audio {
    pub fn open(options: &Options) -> Result<Self> {
        let cancel = CancellationToken::new();
        Ok(Self {
            sources: Source::open(options)?,
            sink: Arc::new(Mutex::new(Sink::open(options, cancel.clone())?)),
            stats: Arc::default(),
            mic_muted: Arc::default(),
            cancel,
            tx: JoinSet::new(),
        })
    }

    pub fn set_mic(&self, enabled: bool) {
        if self.mic_muted.swap(!enabled, Relaxed) == enabled {
            log(if enabled {
                "[AUDIO] Microphone unmuted"
            } else {
                "[AUDIO] Microphone muted"
            });
        }
    }

    pub fn receive(&self, pc: &RTCPeerConnection) {
        let sink = self.sink.clone();
        let stats = self.stats.clone();
        let cancel = self.cancel.clone();
        pc.on_track(Box::new(move |track, _, _| {
            let sink = sink.clone();
            let stats = stats.clone();
            let cancel = cancel.clone();
            Box::pin(async move {
                if track.kind() != RTPCodecType::Audio {
                    return;
                }
                let result: Result<()> = async {
                    let mut decoder = Decoder::new(48000, Channels::Mono)?;
                    let mut pcm = [0i16; 5760];
                    loop {
                        let packet = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break,
                            res = track.read_rtp() => match res {
                                Ok((packet, _)) => packet,
                                Err(_) => break,
                            },
                        };
                        stats.received.fetch_add(1, Relaxed);
                        let samples = decoder.decode(&packet.payload, &mut pcm, false)?;
                        stats
                            .incoming_peak
                            .fetch_max(peak(&pcm[..samples]), Relaxed);
                        stats.rx_samples.fetch_add(samples as u64, Relaxed);
                        sink.lock().await.write(&pcm[..samples]).await?;
                    }
                    Ok(())
                }
                .await;
                if let Err(e) = result
                    && !cancel.is_cancelled()
                {
                    send(json!({"kind":"fatal","message":format!("Audio receive failed: {e:#}")}));
                }
            })
        }));
    }

    pub async fn add_tracks(
        &self,
        pc: &RTCPeerConnection,
        opus: RTCRtpCodecCapability,
    ) -> Result<Vec<Arc<TrackLocalStaticSample>>> {
        let mut tracks = vec![
            add_track(
                pc,
                opus.clone(),
                "audio",
                RTCRtpTransceiverDirection::Sendrecv,
            )
            .await?,
        ];
        if self.sources.len() == 2 {
            tracks.push(
                add_track(
                    pc,
                    opus,
                    "system-audio",
                    RTCRtpTransceiverDirection::Sendonly,
                )
                .await?,
            );
        }
        Ok(tracks)
    }

    #[cfg(target_os = "linux")]
    pub fn negotiate(
        &mut self,
        mut tracks: Vec<Arc<TrackLocalStaticSample>>,
        answer: &RTCSessionDescription,
    ) -> Result<Vec<Arc<TrackLocalStaticSample>>> {
        if tracks.len() == 2 || matches!(self.sources.as_slice(), [Source::Monitor]) {
            let sdp = answer.unmarshal()?;
            let directions = ["sendrecv", "recvonly", "sendonly", "inactive"];
            let session_direction = directions.iter().find(|d| sdp.has_attribute(d));
            let accepted: Vec<_> = sdp
                .media_descriptions
                .iter()
                .filter(|m| m.media_name.media == "audio")
                .take(tracks.len())
                .enumerate()
                .filter(|(_, m)| {
                    let direction = directions
                        .iter()
                        .find(|d| m.has_attribute(d))
                        .or(session_direction)
                        .copied()
                        .unwrap_or("sendrecv");
                    m.media_name.port.value != 0 && matches!(direction, "sendrecv" | "recvonly")
                })
                .map(|(index, _)| index)
                .collect();
            match accepted.as_slice() {
                [] => bail!("Server declined all offered audio inputs"),
                [_] if tracks.len() == 1 => return Ok(tracks),
                [index] => {
                    log("[AUDIO] One track accepted. Speech takes priority over system audio.");
                    self.sources = vec![Source::MicPriority];
                    return Ok(vec![tracks.remove(*index)]);
                }
                _ => log("[AUDIO] Sending microphone and system audio on separate tracks."),
            }
        }
        Ok(tracks)
    }

    pub fn start(&mut self, tracks: Vec<Arc<TrackLocalStaticSample>>, dc: Arc<RTCDataChannel>) {
        assert_eq!(tracks.len(), self.sources.len());
        for (source, track) in self.sources.drain(..).zip(tracks) {
            let stats = self.stats.clone();
            let mic_muted = self.mic_muted.clone();
            let cancel = self.cancel.clone();
            let dc = dc.clone();
            self.tx.spawn(async move {
                while dc.ready_state() != RTCDataChannelState::Open {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return,
                        _ = time::sleep(PERIOD) => {}
                    }
                }
                if let Err(e) = source
                    .transmit(track, stats, mic_muted, cancel.clone())
                    .await
                    && !cancel.is_cancelled()
                {
                    send(json!({"kind":"fatal","message":format!("Audio input failed: {e:#}")}));
                }
            });
        }
    }

    pub async fn finish(&mut self) -> Result<()> {
        self.cancel.cancel();
        self.tx.shutdown().await;
        self.sink.lock().await.finish().await?;
        send(self.stats.snapshot(true));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc_api;
    use webrtc::api::setting_engine::SettingEngine;

    async fn gather(
        pc: &RTCPeerConnection,
        sdp: RTCSessionDescription,
    ) -> Result<RTCSessionDescription> {
        let mut done = pc.gathering_complete_promise().await;
        pc.set_local_description(sdp).await?;
        done.recv().await;
        pc.local_description().await.context("missing loopback SDP")
    }

    #[tokio::test]
    async fn opus_over_local_webrtc_reaches_the_wav_sink() -> Result<()> {
        time::timeout(Duration::from_secs(8), loopback()).await?
    }

    async fn loopback() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("tone.wav");
        let output = dir.path().join("result.wav");
        let mut writer = WavWriter::create(&input, SPEC)?;
        for i in 0..24_000 {
            let phase = std::f64::consts::TAU * 440.0 * f64::from(i) / 48_000.0;
            writer.write_sample((phase.sin() * 12000.0) as i16)?;
        }
        writer.finalize()?;
        let source = Source::open(&Options {
            input: Some(input),
            ..Default::default()
        })?;
        let pcm = round_trip(source.into_iter().next().unwrap(), output).await?;
        assert!(peak(&pcm) > 5000);
        let crossings = pcm.windows(2).filter(|s| s[0] < 0 && s[1] >= 0).count();
        let hz = crossings * 48000 / pcm.len();
        assert!((410..=470).contains(&hz), "decoded frequency was {hz} Hz");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn isolates_microphone_and_output_monitor_over_webrtc() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        // Run with a private PATH so the test can never open the host microphone.
        if std::env::var_os("FREEFALL_FAKE_PACAT").is_none() {
            let dir = tempfile::tempdir()?;
            let pacat = dir.path().join("pacat");
            std::fs::write(
                &pacat,
                r#"#!/bin/sh
case "$*" in
    *--playback*)
        if test -e "stop-playback"; then exit 1; fi
        if test -e "fail-once-playback"; then
            "$RM" -f "fail-once-playback"
            exit 1
        fi
        exec "$CAT" > playback.raw
        ;;
    *--device=@DEFAULT_MONITOR@*) source=speaker ;;
    *--record*) source=mic ;;
    *) exit 1 ;;
esac
if test -e "stop-$source"; then exit 1; fi
if test -e "fail-once-$source"; then
    "$RM" -f "fail-once-$source"
    exit 1
fi
if test -e "idle-$source"; then exec "$SLEEP" 10; fi
while "$CAT" "$source.pcm"; do "$SLEEP" 0.095; done
"#,
            )?;
            std::fs::set_permissions(pacat, std::fs::Permissions::from_mode(0o700))?;
            // Use whole cycles per Opus frame so scheduler jitter cannot shift phase.
            for (name, hz) in [("mic.pcm", 450.0), ("speaker.pcm", 1350.0)] {
                let samples: Vec<u8> = (0..4_800)
                    .flat_map(|i| {
                        let phase = std::f64::consts::TAU * hz * f64::from(i) / 48_000.0;
                        ((phase.sin() * 12_000.0) as i16).to_le_bytes()
                    })
                    .collect();
                std::fs::write(dir.path().join(name), samples)?;
            }
            let status = Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "audio::tests::isolates_microphone_and_output_monitor_over_webrtc",
                ])
                .env_clear()
                .env("FREEFALL_FAKE_PACAT", dir.path())
                .env("PATH", dir.path())
                .env(
                    "CAT",
                    freefall::options::executable("cat").context("missing cat")?,
                )
                .env(
                    "RM",
                    freefall::options::executable("rm").context("missing rm")?,
                )
                .env(
                    "SLEEP",
                    freefall::options::executable("sleep").context("missing sleep")?,
                )
                .current_dir(dir.path())
                .status()
                .await?;
            ensure!(status.success(), "isolated audio test failed");
            return Ok(());
        }
        assert_eq!(
            std::env::var("PATH")?,
            std::env::var("FREEFALL_FAKE_PACAT")?
        );
        for (mic, system) in [(false, false), (true, false), (false, true)] {
            let opts: Options = serde_json::from_value(json!({"mic":mic, "system_audio":system}))?;
            let mut sources = Source::open(&opts)?;
            assert_eq!(sources.len(), 1);
            let file = PathBuf::from(format!("received-{mic}-{system}.wav"));
            let pcm = time::timeout(Duration::from_secs(8), round_trip(sources.remove(0), file))
                .await??;
            check_tones(&pcm, mic, system);
        }
        time::timeout(Duration::from_secs(8), simultaneous_inputs()).await??;
        std::fs::write("idle-mic", "")?;
        let pcm = time::timeout(
            Duration::from_secs(3),
            round_trip(Source::MicPriority, "idle-mic.wav".into()),
        )
        .await??;
        assert!(peak(&pcm) > 5000, "idle microphone blocked playback");
        std::fs::write("idle-speaker", "")?;
        let pcm = time::timeout(
            Duration::from_secs(3),
            round_trip(Source::Monitor, "idle-monitor.wav".into()),
        )
        .await??;
        assert!(peak(&pcm) < 100, "idle monitor should send silence");
        let _ = std::fs::remove_file("idle-speaker");

        // Transient capture disconnect: emits silence while reconnecting, then recovers.
        let fast_policy = BackoffPolicy {
            initial_delay: Duration::from_millis(30),
            max_delay: Duration::from_millis(60),
            max_retries: 3,
            stable_reset: Duration::from_secs(5),
        };
        std::fs::write("fail-once-speaker", "")?;
        {
            let cancel = CancellationToken::new();
            let mut readers = JoinSet::new();
            let mut capture = PulseCapture::start(
                PulseStream::Monitor,
                fast_policy,
                cancel.clone(),
                &mut readers,
            )?;
            // During reconnect backoff, frame() returns silence instead of failing.
            let initial = capture.frame()?;
            assert_eq!(initial, [0; FRAME]);
            let mut recovered_peak = 0u64;
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                let pcm = capture.frame()?;
                recovered_peak = recovered_peak.max(peak(&pcm));
                if recovered_peak > 5000 {
                    break;
                }
                time::sleep(PERIOD).await;
            }
            assert!(
                recovered_peak > 5000,
                "expected monitor capture to recover after transient exit (peak={recovered_peak})"
            );
            cancel.cancel();
            readers.shutdown().await;
        }

        // Permanent capture failure: sends silence during retries, then exhausts with error.
        std::fs::write("stop-speaker", "")?;
        let (sender, receiver, opus) = loopback_peers().await?;
        let track = add_track(&sender, opus, "audio", RTCRtpTransceiverDirection::Sendrecv).await?;
        connect(&sender, &receiver).await?;
        let stats = Arc::new(Stats::default());
        let cancel = CancellationToken::new();
        let error = time::timeout(
            Duration::from_secs(3),
            Source::Monitor.transmit_with_policy(
                track,
                stats.clone(),
                Arc::default(),
                cancel,
                fast_policy,
            ),
        )
        .await?
        .unwrap_err();
        assert!(
            error.to_string().contains("Monitor capture stopped"),
            "{error}"
        );
        assert!(
            stats.sent.load(Relaxed) > 0,
            "expected silence frames to be sent while retrying before failing"
        );
        assert_eq!(
            stats.outgoing_peak.load(Relaxed),
            0,
            "expected only silence during reconnect backoff"
        );
        sender.close().await?;
        receiver.close().await?;

        // Immediate cancellation mid-backoff must not hang waiting for a long retry delay.
        {
            let slow_policy = BackoffPolicy {
                initial_delay: Duration::from_secs(30),
                max_delay: Duration::from_secs(60),
                max_retries: 4,
                stable_reset: Duration::from_secs(5),
            };
            let cancel = CancellationToken::new();
            let mut readers = JoinSet::new();
            let _capture = PulseCapture::start(
                PulseStream::Monitor,
                slow_policy,
                cancel.clone(),
                &mut readers,
            )?;
            time::sleep(Duration::from_millis(40)).await;
            let started = Instant::now();
            cancel.cancel();
            time::timeout(Duration::from_secs(1), readers.shutdown()).await?;
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "capture cancellation hung in backoff"
            );
        }

        // Playback recovery: survives transient broken pipe and resumes writing audio,
        // then fails cleanly once retries are permanently exhausted.
        {
            let cancel = CancellationToken::new();
            let mut speaker = PulseSpeaker::new(fast_policy, cancel.clone());
            let tone = [2_000i16; FRAME];
            std::fs::write("fail-once-playback", "")?;
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut recovered = false;
            while Instant::now() < deadline {
                speaker.write(&tone).await?;
                if std::fs::metadata("playback.raw").is_ok_and(|m| m.len() >= (FRAME * 2) as u64) {
                    recovered = true;
                    break;
                }
                time::sleep(Duration::from_millis(15)).await;
            }
            assert!(
                recovered,
                "expected playback to recover after transient exit"
            );
            speaker.finish().await?;

            // Permanent playback failure exhausts bounded retries.
            std::fs::write("stop-playback", "")?;
            let mut broken = PulseSpeaker::new(fast_policy, cancel);
            let mut playback_err = None;
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if let Err(err) = broken.write(&tone).await {
                    playback_err = Some(err);
                    break;
                }
                time::sleep(Duration::from_millis(15)).await;
            }
            let err =
                playback_err.context("expected permanent playback failure to exhaust retries")?;
            assert!(
                err.to_string()
                    .contains("Audio playback failed after 3 reconnect attempts"),
                "{err}"
            );
        }

        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn check_tones(pcm: &[i16], mic: bool, system: bool) {
        for (hz, present) in [(450.0, mic), (1350.0, system)] {
            let (mut x, mut y) = (0.0, 0.0);
            for (i, &v) in pcm.iter().enumerate() {
                let angle = std::f64::consts::TAU * hz * i as f64 / 48_000.0;
                x += f64::from(v) * angle.cos();
                y += f64::from(v) * angle.sin();
            }
            let amplitude = 2.0 * x.hypot(y) / pcm.len() as f64;
            let expected = if present { 8500.0..15000.0 } else { 0.0..500.0 };
            assert!(
                expected.contains(&amplitude),
                "{hz} Hz amplitude {amplitude}, mic={mic}, system={system}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    async fn simultaneous_inputs() -> Result<()> {
        let mut sound = Audio::open(&Options {
            mic: true,
            system_audio: true,
            ..Default::default()
        })?;
        let (sender, receiver, opus) = loopback_peers().await?;
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        receiver.on_track(Box::new(move |track, _, _| {
            let tx = tx.clone();
            Box::pin(async move {
                let _ = tx.send(track).await;
            })
        }));
        let tracks = sound.add_tracks(&sender, opus).await?;
        let answer = connect(&sender, &receiver).await?;
        let tracks = sound.negotiate(tracks, &answer)?;
        assert_eq!(tracks.len(), 2);
        let mut tasks = JoinSet::new();
        let cancel = CancellationToken::new();
        for (source, track) in sound.sources.drain(..).zip(tracks) {
            tasks.spawn(source.transmit(track, Arc::default(), Arc::default(), cancel.clone()));
        }
        let mut received = std::collections::HashSet::new();
        for _ in 0..2 {
            let track = rx.recv().await.context("Missing audio track")?;
            let id = track.id();
            assert!(received.insert(id.clone()));
            let mut decoder = Decoder::new(48_000, Channels::Mono)?;
            let mut pcm = Vec::new();
            while pcm.len() < 16_000 {
                let (packet, _) = track.read_rtp().await?;
                let mut frame = [0; FRAME];
                let len = decoder.decode(&packet.payload, &mut frame, false)?;
                pcm.extend_from_slice(&frame[..len]);
            }
            check_tones(&pcm, id == "audio", id == "system-audio");
        }
        tasks.shutdown().await;
        sender.close().await?;
        receiver.close().await?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn priority_preserves_onset_and_pauses_then_restores_playback() {
        let mut selector = MicPriority::default();
        let desktop = [1234; FRAME];
        for _ in 0..10 {
            assert_eq!(selector.select([0; FRAME], desktop), desktop);
        }
        let mic = [-456; FRAME];
        for _ in 0..MicPriority::PREROLL_FRAMES {
            assert_eq!(selector.route(false, mic, desktop), desktop);
        }
        assert_eq!(selector.route(true, mic, desktop), mic);
        for _ in 0..10 {
            assert_eq!(selector.route(false, mic, desktop), mic);
        }
        assert_eq!(selector.route(true, mic, desktop), mic);
        for _ in 0..MicPriority::HOLD_FRAMES {
            assert_eq!(selector.route(false, mic, desktop), mic);
        }
        assert_eq!(selector.route(false, mic, desktop), desktop);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn remote_audio_directions_choose_separate_tracks_or_mic_priority() -> Result<()> {
        use webrtc::track::track_local::TrackLocal;
        let (api, opus, _) = rtc_api(SettingEngine::default())?;
        let pc = api.new_peer_connection(Default::default()).await?;
        let mut audio = Audio::open(&Options {
            mic: true,
            system_audio: true,
            ..Default::default()
        })?;
        let tracks = audio.add_tracks(&pc, opus).await?;
        assert_eq!(tracks[0].id(), "audio");
        assert_eq!(tracks[1].id(), "system-audio");
        let answer = |session: &str, first: &str, second: &str| {
            RTCSessionDescription::answer(format!(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n{session}m=audio {first}\r\nm=audio {second}\r\n"
            ))
        };
        let default = "9 UDP/TLS/RTP/SAVPF 111";
        let receive = "9 UDP/TLS/RTP/SAVPF 111\r\na=recvonly";
        let disabled = "0 UDP/TLS/RTP/SAVPF 111\r\na=sendrecv";
        for both in [
            answer("", default, default)?,
            answer("a=recvonly\r\n", default, default)?,
            answer("a=inactive\r\n", receive, receive)?,
        ] {
            assert_eq!(audio.negotiate(tracks.clone(), &both)?.len(), 2);
        }
        assert!(matches!(
            audio.sources.as_slice(),
            [Source::Mic, Source::Monitor]
        ));
        let neither = answer("a=sendonly\r\n", default, disabled)?;
        assert!(audio.negotiate(tracks.clone(), &neither).is_err());
        let mut monitor = Audio::open(&Options {
            system_audio: true,
            ..Default::default()
        })?;
        assert!(
            monitor
                .negotiate(vec![tracks[0].clone()], &neither)
                .is_err()
        );
        assert!(matches!(monitor.sources.as_slice(), [Source::Monitor]));
        let second = answer("", disabled, receive)?;
        let selected = audio.negotiate(tracks.clone(), &second)?;
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id(), "system-audio");
        assert!(matches!(audio.sources.as_slice(), [Source::MicPriority]));
        let one = answer("", receive, "9 UDP/TLS/RTP/SAVPF 111\r\na=inactive")?;
        let selected = audio.negotiate(tracks, &one)?;
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id(), "audio");
        assert!(matches!(audio.sources.as_slice(), [Source::MicPriority]));
        pc.close().await?;
        Ok(())
    }

    async fn loopback_peers()
    -> Result<(RTCPeerConnection, RTCPeerConnection, RTCRtpCodecCapability)> {
        let mut settings = SettingEngine::default();
        settings.set_include_loopback_candidate(true);
        settings.set_ip_filter(Box::new(|ip| ip.is_loopback()));
        let (api, opus, _) = rtc_api(settings)?;
        let sender = api.new_peer_connection(Default::default()).await?;
        let receiver = api.new_peer_connection(Default::default()).await?;
        Ok((sender, receiver, opus))
    }

    async fn connect(
        sender: &RTCPeerConnection,
        receiver: &RTCPeerConnection,
    ) -> Result<RTCSessionDescription> {
        let offer = gather(sender, sender.create_offer(None).await?).await?;
        receiver.set_remote_description(offer).await?;
        let answer = gather(receiver, receiver.create_answer(None).await?).await?;
        sender.set_remote_description(answer.clone()).await?;
        while sender.connection_state()
            != webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState::Connected
        {
            time::sleep(PERIOD).await;
        }
        Ok(answer)
    }

    async fn round_trip(source: Source, output: PathBuf) -> Result<Vec<i16>> {
        let mut sound = Audio::open(&Options {
            output: Some(output.clone()),
            play: std::env::var("FREEFALL_TEST_SPEAKER").is_ok_and(|socket| {
                socket.starts_with("unix:")
                    && std::env::var("PULSE_SERVER").as_deref() == Ok(socket.as_str())
                    && std::env::var("PULSE_SINK").as_deref() == Ok("readback")
            }),
            ..Default::default()
        })?;
        let (sender, receiver, opus) = loopback_peers().await?;
        sound.receive(&receiver);
        let track = add_track(&sender, opus, "audio", RTCRtpTransceiverDirection::Sendrecv).await?;
        connect(&sender, &receiver).await?;
        let cancel = CancellationToken::new();
        let tx =
            tokio::spawn(source.transmit(track, Arc::default(), Arc::default(), cancel.clone()));
        while sound.stats.rx_samples.load(Relaxed) < 16_000 {
            if tx.is_finished() {
                tx.await??;
                anyhow::bail!("Audio sender ended before the test received enough packets");
            }
            time::sleep(PERIOD).await;
        }
        cancel.cancel();
        let _ = time::timeout(Duration::from_secs(1), tx).await;
        sender.close().await?;
        receiver.close().await?;
        sound.finish().await?;
        let mut recording = WavReader::open(output)?;
        assert_eq!(recording.spec(), SPEC);
        let pcm = recording
            .samples::<i16>()
            .collect::<hound::Result<Vec<_>>>()?;
        Ok(pcm)
    }
}
