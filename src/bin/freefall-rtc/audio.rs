//! Opus transport. Silence is the default. Capture, playback and recording are opt-in.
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
use anyhow::bail;
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use hound::{SampleFormat, WavReader, WavSpec, WavWriter};
use opus::{Application, Channels, Decoder, Encoder};
use serde::Deserialize;
use serde_json::{Value, json};
#[cfg(not(windows))]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(not(windows))]
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tokio::time::{self, MissedTickBehavior};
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
    pub mic_device: Option<String>,
    pub speaker_device: Option<String>,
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
fn resolve_pulse_device(stream: PulseStream, requested: Option<&str>) -> Option<String> {
    use freefall::audio_devices::{
        ResolvedDevice, resolve_linux_input_device, resolve_linux_output_device,
    };

    let resolved = match stream {
        PulseStream::Microphone => resolve_linux_input_device(requested),
        PulseStream::Playback => resolve_linux_output_device(requested),
        #[cfg(target_os = "linux")]
        PulseStream::Monitor => return None,
    };
    match resolved {
        ResolvedDevice::SystemDefault => None,
        ResolvedDevice::Selected(id) => Some(id),
        ResolvedDevice::FallbackToDefault { requested } => {
            let role = match stream {
                PulseStream::Microphone => "microphone",
                PulseStream::Playback => "speaker",
                #[cfg(target_os = "linux")]
                PulseStream::Monitor => "monitor",
            };
            log(format!(
                "[AUDIO] Saved {role} \"{requested}\" unavailable; falling back to system default"
            ));
            None
        }
    }
}

#[cfg(not(windows))]
fn pulse(stream: PulseStream, device: Option<&str>) -> Result<Child> {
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
    let is_monitor = matches!(stream, PulseStream::Monitor);
    #[cfg(not(target_os = "linux"))]
    let is_monitor = false;

    if is_monitor {
        command.arg("--device=@DEFAULT_MONITOR@");
    } else if let Some(dev) = resolve_pulse_device(stream, device) {
        command.arg(format!("--device={dev}"));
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

#[cfg(windows)]
mod wasapi {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex as StdMutex, mpsc as std_mpsc};
    use std::thread;

    use anyhow::{Context, Result, anyhow};
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{FromSample, Sample, SampleFormat, StreamConfig};
    use tokio::sync::mpsc;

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

    pub struct Mic {
        rx: mpsc::Receiver<Vec<i16>>,
        _stop: std_mpsc::Sender<()>,
    }

    impl Mic {
        pub fn open(device_name: Option<String>) -> Result<Self> {
            let (frame_tx, frame_rx) = mpsc::channel::<Vec<i16>>(16);
            let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<()>>(1);
            let (stop_tx, stop_rx) = std_mpsc::channel::<()>();

            thread::Builder::new()
                .name("wasapi-mic".into())
                .spawn(move || {
                    let open_device = |device: &cpal::Device| -> Result<cpal::Stream> {
                        let supported = device
                            .default_input_config()
                            .context("Reading Windows microphone config")?;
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
                        let err_fn = |err| {
                            crate::log(format!("[AUDIO] WASAPI mic error: {err}"));
                        };

                        let push_mono = move |mono: &[i16], state: &StdMutex<MicState>| {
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
                                let frame: Vec<i16> = pending.drain(..FRAME).collect();
                                let _ = tx.try_send(frame);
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
                                return Err(anyhow!(
                                    "Unsupported WASAPI input sample format: {other:?}"
                                ));
                            }
                        }
                        .context("Opening Windows microphone stream")?;
                        stream
                            .play()
                            .context("Starting Windows microphone stream")?;
                        Ok(stream)
                    };

                    let init = || -> Result<cpal::Stream> {
                        let host = cpal::default_host();
                        let (device, resolved) = freefall::audio_devices::pick_cpal_input_device(
                            &host,
                            device_name.as_deref(),
                        );
                        if let freefall::audio_devices::ResolvedDevice::FallbackToDefault {
                            requested,
                        } = &resolved
                        {
                            crate::log(format!(
                                "[AUDIO] Saved microphone \"{requested}\" unavailable; falling back to system default"
                            ));
                        }
                        let device = device.context("No Windows microphone found")?;
                        match open_device(&device) {
                            Ok(stream) => Ok(stream),
                            Err(err)
                                if matches!(
                                    resolved,
                                    freefall::audio_devices::ResolvedDevice::Selected(_)
                                ) =>
                            {
                                crate::log(format!(
                                    "[AUDIO] Failed to open saved microphone ({err:#}); falling back to system default"
                                ));
                                let fallback = host
                                    .default_input_device()
                                    .context("No default Windows microphone found")?;
                                open_device(&fallback)
                            }
                            Err(err) => Err(err),
                        }
                    };

                    match init() {
                        Ok(_stream) => {
                            let _ = ready_tx.send(Ok(()));
                            let _ = stop_rx.recv();
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                        }
                    }
                })
                .context("Spawning WASAPI microphone thread")?;

            ready_rx
                .recv()
                .context("WASAPI microphone thread exited unexpectedly")??;
            Ok(Self {
                rx: frame_rx,
                _stop: stop_tx,
            })
        }

        pub async fn read_frame(&mut self, pcm: &mut [i16; FRAME]) -> Result<()> {
            let frame = tokio::time::timeout(std::time::Duration::from_secs(4), self.rx.recv())
                .await
                .context("WASAPI microphone timed out")?
                .context("WASAPI microphone stream closed")?;
            pcm.copy_from_slice(&frame[..FRAME]);
            Ok(())
        }
    }

    pub struct Speaker {
        queue: Arc<StdMutex<VecDeque<i16>>>,
        resampler: LinearResampler,
        channels: usize,
        _stop: std_mpsc::Sender<()>,
    }

    impl Speaker {
        pub fn open(device_name: Option<String>) -> Result<Self> {
            let queue = Arc::new(StdMutex::new(VecDeque::<i16>::new()));
            let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<(u32, usize)>>(1);
            let (stop_tx, stop_rx) = std_mpsc::channel::<()>();
            let queue_cb = queue.clone();

            thread::Builder::new()
                .name("wasapi-speaker".into())
                .spawn(move || {
                    let open_device =
                        |device: &cpal::Device| -> Result<(cpal::Stream, u32, usize)> {
                            let supported = device
                                .default_output_config()
                                .context("Reading Windows speaker config")?;
                            let channels = usize::from(supported.channels());
                            let out_rate = supported.sample_rate();
                            let sample_format = supported.sample_format();
                            let config: StreamConfig = supported.into();
                            let err_fn = |err| {
                                crate::log(format!("[AUDIO] WASAPI speaker error: {err}"));
                            };

                            fn fill_output<T>(out: &mut [T], queue: &StdMutex<VecDeque<i16>>)
                            where
                                T: Sample + FromSample<i16>,
                            {
                                let mut guard = queue.lock().ok();
                                for slot in out.iter_mut() {
                                    let sample =
                                        guard.as_mut().and_then(|q| q.pop_front()).unwrap_or(0);
                                    *slot = T::from_sample(sample);
                                }
                            }

                            let stream = match sample_format {
                                SampleFormat::F32 => {
                                    let q = queue_cb.clone();
                                    device.build_output_stream(
                                        config,
                                        move |data: &mut [f32], _| fill_output(data, &q),
                                        err_fn,
                                        None,
                                    )
                                }
                                SampleFormat::I16 => {
                                    let q = queue_cb.clone();
                                    device.build_output_stream(
                                        config,
                                        move |data: &mut [i16], _| fill_output(data, &q),
                                        err_fn,
                                        None,
                                    )
                                }
                                SampleFormat::U16 => {
                                    let q = queue_cb.clone();
                                    device.build_output_stream(
                                        config,
                                        move |data: &mut [u16], _| fill_output(data, &q),
                                        err_fn,
                                        None,
                                    )
                                }
                                other => {
                                    return Err(anyhow!(
                                        "Unsupported WASAPI output sample format: {other:?}"
                                    ));
                                }
                            }
                            .context("Opening Windows speaker stream")?;
                            stream.play().context("Starting Windows speaker stream")?;
                            Ok((stream, out_rate, channels))
                        };

                    let init = || -> Result<(cpal::Stream, u32, usize)> {
                        let host = cpal::default_host();
                        let (device, resolved) = freefall::audio_devices::pick_cpal_output_device(
                            &host,
                            device_name.as_deref(),
                        );
                        if let freefall::audio_devices::ResolvedDevice::FallbackToDefault {
                            requested,
                        } = &resolved
                        {
                            crate::log(format!(
                                "[AUDIO] Saved speaker \"{requested}\" unavailable; falling back to system default"
                            ));
                        }
                        let device = device.context("No Windows audio output device found")?;
                        match open_device(&device) {
                            Ok(opened) => Ok(opened),
                            Err(err)
                                if matches!(
                                    resolved,
                                    freefall::audio_devices::ResolvedDevice::Selected(_)
                                ) =>
                            {
                                crate::log(format!(
                                    "[AUDIO] Failed to open saved speaker ({err:#}); falling back to system default"
                                ));
                                let fallback = host
                                    .default_output_device()
                                    .context("No default Windows audio output device found")?;
                                open_device(&fallback)
                            }
                            Err(err) => Err(err),
                        }
                    };

                    match init() {
                        Ok((_stream, out_rate, channels)) => {
                            let _ = ready_tx.send(Ok((out_rate, channels)));
                            let _ = stop_rx.recv();
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                        }
                    }
                })
                .context("Spawning WASAPI speaker thread")?;

            let (out_rate, channels) = ready_rx
                .recv()
                .context("WASAPI speaker thread exited unexpectedly")??;
            Ok(Self {
                queue,
                resampler: LinearResampler::new(SPEC.sample_rate, out_rate),
                channels: channels.max(1),
                _stop: stop_tx,
            })
        }

        pub fn write(&mut self, pcm: &[i16]) {
            let mut resampled = Vec::with_capacity(pcm.len() + 16);
            self.resampler.push(pcm, &mut resampled);
            if let Ok(mut queue) = self.queue.lock() {
                let max_samples = 48_000 * self.channels / 2;
                for sample in resampled {
                    for _ in 0..self.channels {
                        if queue.len() >= max_samples {
                            queue.pop_front();
                        }
                        queue.push_back(sample);
                    }
                }
            }
        }
    }
}

#[cfg(not(windows))]
struct PulseCapture(tokio::sync::broadcast::Receiver<Result<[i16; FRAME], String>>);

#[cfg(not(windows))]
impl PulseCapture {
    fn start(stream: PulseStream, device: Option<&str>, readers: &mut JoinSet<()>) -> Result<Self> {
        let mut child = pulse(stream, device).with_context(|| format!("Opening {stream:?}"))?;
        let mut stdout = child.stdout.take().context("Missing audio capture pipe")?;
        // Pulse sources have independent clocks. Keep up to 160 ms per source
        // and drop the oldest frames when capture runs ahead of the Opus clock.
        let (tx, rx) = tokio::sync::broadcast::channel(8);
        readers.spawn(async move {
            // Keep the kill-on-drop process alive for the lifetime of this reader.
            let _child = child;
            let mut raw = [0; FRAME * 2];
            loop {
                if let Err(e) = stdout.read_exact(&mut raw).await {
                    let _ = tx.send(Err(format!("pacat {stream:?} capture stopped: {e}")));
                    break;
                }
                let mut pcm = [0; FRAME];
                for (sample, pair) in pcm.iter_mut().zip(raw.as_chunks::<2>().0) {
                    *sample = i16::from_le_bytes(*pair);
                }
                if tx.send(Ok(pcm)).is_err() {
                    break;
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
                // A suspended output monitor can remain silent indefinitely.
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
        mut self,
        track: Arc<TrackLocalStaticSample>,
        stats: Arc<Stats>,
        mic_muted: Arc<AtomicBool>,
        mic_device: Option<String>,
    ) -> Result<()> {
        #[cfg(not(windows))]
        let mut readers = JoinSet::new();
        #[cfg(not(windows))]
        let mut input = match self {
            Self::Mic => Some(PulseCapture::start(
                PulseStream::Microphone,
                mic_device.as_deref(),
                &mut readers,
            )?),
            #[cfg(target_os = "linux")]
            Self::Monitor => Some(PulseCapture::start(
                PulseStream::Monitor,
                None,
                &mut readers,
            )?),
            #[cfg(target_os = "linux")]
            Self::MicPriority => Some(PulseCapture::start(
                PulseStream::Microphone,
                mic_device.as_deref(),
                &mut readers,
            )?),
            _ => None,
        };
        #[cfg(target_os = "linux")]
        let mut priority = if matches!(self, Self::MicPriority) {
            Some((
                PulseCapture::start(PulseStream::Monitor, None, &mut readers)?,
                MicPriority::default(),
            ))
        } else {
            None
        };
        #[cfg(windows)]
        let mut mic = if matches!(self, Self::Mic) {
            Some(wasapi::Mic::open(mic_device)?)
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
            clock.tick().await;
            match &mut self {
                #[cfg(windows)]
                Self::Mic => {
                    mic.as_mut()
                        .context("WASAPI mic unavailable")?
                        .read_frame(&mut pcm)
                        .await?;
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
            track
                .write_sample(&Sample {
                    data,
                    duration: PERIOD,
                    ..Default::default()
                })
                .await?;
            stats.outgoing_peak.fetch_max(peak(&pcm), Relaxed);
            let count = stats.sent.fetch_add(1, Relaxed) + 1;
            if count == 50 || count.is_multiple_of(250) {
                send(stats.snapshot(false));
            }
        }
    }
}

struct Sink {
    play: bool,
    speaker_device: Option<String>,
    #[cfg(not(windows))]
    speaker: Option<Child>,
    #[cfg(windows)]
    speaker: Option<wasapi::Speaker>,
    file: Option<WavWriter<BufWriter<File>>>,
}

impl Sink {
    fn open(options: &Options) -> Result<Self> {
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
            speaker_device: options.speaker_device.clone(),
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
        if self.play {
            #[cfg(not(windows))]
            {
                if self.speaker.is_none() {
                    self.speaker = Some(pulse(
                        PulseStream::Playback,
                        self.speaker_device.as_deref(),
                    )?);
                }
                let output = self
                    .speaker
                    .as_mut()
                    .and_then(|c| c.stdin.as_mut())
                    .context("speaker pipe closed")?;
                let bytes: Vec<_> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
                time::timeout(Duration::from_secs(1), output.write_all(&bytes)).await??;
            }
            #[cfg(windows)]
            {
                if self.speaker.is_none() {
                    self.speaker = Some(wasapi::Speaker::open(self.speaker_device.clone())?);
                }
                if let Some(speaker) = &mut self.speaker {
                    speaker.write(pcm);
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
            drop(speaker.stdin.take());
            if let Ok(result) = time::timeout(Duration::from_millis(750), speaker.wait()).await
                && !result?.success()
            {
                bail!("audio playback failed");
            }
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
    mic_device: Option<String>,
    sink: Arc<Mutex<Sink>>,
    stats: Arc<Stats>,
    mic_muted: Arc<AtomicBool>,
    tx: JoinSet<()>,
}

impl Audio {
    pub fn open(options: &Options) -> Result<Self> {
        Ok(Self {
            sources: Source::open(options)?,
            mic_device: options.mic_device.clone(),
            sink: Arc::new(Mutex::new(Sink::open(options)?)),
            stats: Arc::default(),
            mic_muted: Arc::default(),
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
        pc.on_track(Box::new(move |track, _, _| {
            let sink = sink.clone();
            let stats = stats.clone();
            Box::pin(async move {
                if track.kind() != RTPCodecType::Audio {
                    return;
                }
                let result: Result<()> = async {
                    let mut decoder = Decoder::new(48000, Channels::Mono)?;
                    let mut pcm = [0i16; 5760];
                    while let Ok((packet, _)) = track.read_rtp().await {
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
                if let Err(e) = result {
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
            let mic_device = self.mic_device.clone();
            let dc = dc.clone();
            self.tx.spawn(async move {
                while dc.ready_state() != RTCDataChannelState::Open {
                    time::sleep(PERIOD).await;
                }
                if let Err(e) = source.transmit(track, stats, mic_muted, mic_device).await {
                    send(json!({"kind":"fatal","message":format!("Audio input failed: {e:#}")}));
                }
            });
        }
    }

    pub async fn finish(&mut self) -> Result<()> {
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
    *--device=@DEFAULT_MONITOR@*) source=speaker ;;
    *--record*) source=mic ;;
    *) exit 1 ;;
esac
if test -e "stop-$source"; then exit 1; fi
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
        std::fs::write("stop-speaker", "")?;
        let error = time::timeout(
            Duration::from_secs(3),
            round_trip(Source::Monitor, "stopped-monitor.wav".into()),
        )
        .await?
        .unwrap_err();
        assert!(
            error.to_string().contains("Monitor capture stopped"),
            "{error}"
        );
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
        for (source, track) in sound.sources.drain(..).zip(tracks) {
            tasks.spawn(source.transmit(track, Arc::default(), Arc::default(), None));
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
        let tx = tokio::spawn(source.transmit(track, Arc::default(), Arc::default(), None));
        while sound.stats.rx_samples.load(Relaxed) < 16_000 {
            if tx.is_finished() {
                tx.await??;
                anyhow::bail!("Audio sender ended before the test received enough packets");
            }
            time::sleep(PERIOD).await;
        }
        tx.abort();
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

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_pacat_uses_selected_devices_and_falls_back_when_unplugged() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        if std::env::var_os("FREEFALL_FAKE_AUDIO_DEVICES").is_none() {
            let dir = tempfile::tempdir()?;
            let pactl = dir.path().join("pactl");
            std::fs::write(
                &pactl,
                r#"#!/bin/sh
case "$*" in
    "list short sources")
        printf '1\talsa_input.usb-Yeti\tPipeWire\ts16le 1ch 48000Hz\tRUNNING\n'
        printf '2\talsa_output.usb-DAC.monitor\tPipeWire\ts16le 2ch 48000Hz\tSUSPENDED\n'
        ;;
    "list short sinks")
        printf '10\talsa_output.usb-DAC\tPipeWire\ts16le 2ch 48000Hz\tRUNNING\n'
        ;;
    *) exit 1 ;;
esac
"#,
            )?;
            std::fs::set_permissions(&pactl, std::fs::Permissions::from_mode(0o700))?;

            let pacat = dir.path().join("pacat");
            std::fs::write(
                &pacat,
                r#"#!/bin/sh
printf '%s\n' "$*" >> pacat.args
case "$*" in
    *--playback*)
        "$CAT" > /dev/null
        exit 0
        ;;
    *--record*)
        "$CAT" silence.pcm
        exit 0
        ;;
    *) exit 1 ;;
esac
"#,
            )?;
            std::fs::set_permissions(&pacat, std::fs::Permissions::from_mode(0o700))?;
            std::fs::write(dir.path().join("silence.pcm"), vec![0u8; FRAME * 4])?;

            let status = Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "audio::tests::linux_pacat_uses_selected_devices_and_falls_back_when_unplugged",
                ])
                .env_clear()
                .env("FREEFALL_FAKE_AUDIO_DEVICES", dir.path())
                .env("PATH", dir.path())
                .env(
                    "CAT",
                    freefall::options::executable("cat").context("missing cat")?,
                )
                .current_dir(dir.path())
                .status()
                .await?;
            ensure!(status.success(), "isolated device selection test failed");
            return Ok(());
        }

        // Available saved mic & speaker pass `--device=<id>`.
        let mut mic_ok = pulse(PulseStream::Microphone, Some("alsa_input.usb-Yeti"))?;
        assert!(mic_ok.wait().await?.success());
        let mut spk_ok = pulse(PulseStream::Playback, Some("alsa_output.usb-DAC"))?;
        drop(spk_ok.stdin.take());
        assert!(spk_ok.wait().await?.success());

        // Unplugged saved mic & speaker omit `--device=...` and fall back to default.
        let mut mic_fallback = pulse(PulseStream::Microphone, Some("alsa_input.unplugged"))?;
        assert!(mic_fallback.wait().await?.success());
        let mut spk_fallback = pulse(PulseStream::Playback, Some("alsa_output.unplugged"))?;
        drop(spk_fallback.stdin.take());
        assert!(spk_fallback.wait().await?.success());

        let logged = std::fs::read_to_string("pacat.args")?;
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[0].contains("--device=alsa_input.usb-Yeti"));
        assert!(lines[1].contains("--device=alsa_output.usb-DAC"));
        assert!(!lines[2].contains("--device="));
        assert!(!lines[3].contains("--device="));
        Ok(())
    }
}
