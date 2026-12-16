//! Cross-platform 16 kHz mono microphone stream and local earcon chimes for wake-word mode.
use std::f32::consts::PI;

use anyhow::{Context, Result};
use tokio::sync::mpsc;

use super::fbank::SAMPLE_RATE;

/// 1600 samples = 100 ms of 16 kHz mono audio.
pub const MIC_CHUNK_SAMPLES: usize = 1_600;

/// Speech-level meter for 10 Hz (`MIC_CHUNK_SAMPLES` = 100 ms) wake-word standby audio,
/// suppressing silence, inactive phases, and negligible changes.
#[derive(Default)]
pub(crate) struct WakeLevelMeter {
    last_emitted: f32,
}

impl WakeLevelMeter {
    const MIN_DB: f32 = -50.0;
    const MAX_DB: f32 = -6.0;
    const MIN_DELTA: f32 = 0.03;

    pub(crate) fn normalized_rms(samples: &[f32]) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum_sq: f64 = samples
            .iter()
            .map(|&s| {
                let v = f64::from(s);
                v * v
            })
            .sum();
        let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
        if !rms.is_finite() || rms <= 0.0 {
            return 0.0;
        }
        let db = 20.0 * rms.log10();
        if db <= Self::MIN_DB {
            return 0.0;
        }
        let raw = ((db - Self::MIN_DB) / (Self::MAX_DB - Self::MIN_DB)).clamp(0.0, 1.0);
        (raw * 100.0).round() / 100.0
    }

    pub(crate) fn push(&mut self, samples: &[f32], suppressed: bool) -> Option<f32> {
        if suppressed {
            if self.last_emitted > 0.0 {
                self.last_emitted = 0.0;
                return Some(0.0);
            }
            return None;
        }
        let level = Self::normalized_rms(samples);
        if level == 0.0 {
            if self.last_emitted > 0.0 {
                self.last_emitted = 0.0;
                return Some(0.0);
            }
            return None;
        }
        if self.last_emitted == 0.0 || (level - self.last_emitted).abs() >= Self::MIN_DELTA {
            self.last_emitted = level;
            return Some(level);
        }
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chime {
    /// Short rising two-tone cue when the wake word triggers.
    Wake,
    /// Brief high confirmation ping when Skydive connects (`session.created`).
    Ready,
    /// Short falling two-tone cue when the stop phrase ends the session.
    Stop,
}

fn synthesize_chime(chime: Chime, rate: u32) -> Vec<i16> {
    let notes: &[(f32, u32)] = match chime {
        Chime::Wake => &[(587.33, 85), (880.0, 115)], // D5 -> A5
        Chime::Ready => &[(1046.5, 90)],              // C6
        Chime::Stop => &[(659.25, 85), (440.0, 130)], // E5 -> A4
    };
    let mut out = Vec::new();
    let amplitude = 0.16f32;
    for &(freq, ms) in notes {
        let len = (rate as usize * ms as usize) / 1000;
        let fade = (len / 5).max(1);
        for i in 0..len {
            let env = if i < fade {
                i as f32 / fade as f32
            } else if i + fade >= len {
                (len - 1 - i) as f32 / fade as f32
            } else {
                1.0
            };
            let phase = 2.0 * PI * freq * i as f32 / rate as f32;
            let sample = (phase.sin() * amplitude * env * f32::from(i16::MAX))
                .round()
                .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
            out.push(sample);
        }
    }
    out
}

/// Play a brief non-blocking local chime. Errors are logged and ignored so
/// audio output issues never disrupt wake-word detection or session control.
pub fn play_chime(chime: Chime, speaker_device: Option<String>) {
    tokio::spawn(async move {
        if let Err(e) = play_chime_inner(chime, speaker_device).await {
            eprintln!("[WAKE] Chime playback skipped: {e:#}");
        }
    });
}

#[cfg(not(windows))]
async fn play_chime_inner(chime: Chime, speaker_device: Option<String>) -> Result<()> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    let rate = 24_000u32;
    let samples = synthesize_chime(chime, rate);
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for s in samples {
        bytes.extend_from_slice(&s.to_le_bytes());
    }

    let resolved = crate::audio_devices::resolve_linux_output_device(speaker_device.as_deref());
    if let crate::audio_devices::ResolvedDevice::FallbackToDefault { requested } = &resolved {
        eprintln!(
            "[WAKE] Saved speaker \"{requested}\" unavailable for chime; falling back to system default"
        );
    }

    let mut command = crate::process::command("pacat");
    command.args([
        "--playback",
        "--raw",
        "--format=s16le",
        "--channels=1",
        &format!("--rate={rate}"),
        "--latency-msec=60",
        "--client-name=freefall-wake-chime",
    ]);
    if let Some(dev) = resolved.device_arg() {
        command.arg(format!("--device={dev}"));
    }
    let mut proc = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("starting pacat for wake chime")?;

    if let Some(mut stdin) = proc.stdin.take() {
        let _ = stdin.write_all(&bytes).await;
        let _ = stdin.shutdown().await;
    }
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), proc.wait()).await;
    Ok(())
}

#[cfg(windows)]
async fn play_chime_inner(chime: Chime, speaker_device: Option<String>) -> Result<()> {
    tokio::task::spawn_blocking(move || windows_audio::play_chime_blocking(chime, speaker_device))
        .await
        .context("Windows wake chime thread panicked")?
}

/// 16 kHz mono microphone capture stream yielding `Vec<f32>` chunks in `[-1.0, 1.0]`.
pub struct MicStream {
    rx: mpsc::Receiver<Vec<f32>>,
    #[cfg(not(windows))]
    _task: tokio::task::JoinHandle<()>,
    #[cfg(windows)]
    _stop: std::sync::mpsc::Sender<()>,
}

impl MicStream {
    #[cfg(not(windows))]
    pub fn open(mic_device: Option<&str>) -> Result<Self> {
        use std::process::Stdio;
        use tokio::io::AsyncReadExt;

        let resolved = crate::audio_devices::resolve_linux_input_device(mic_device);
        if let crate::audio_devices::ResolvedDevice::FallbackToDefault { requested } = &resolved {
            eprintln!(
                "[WAKE] Saved microphone \"{requested}\" unavailable; falling back to system default"
            );
        }

        let mut command = crate::process::command("pacat");
        command.args([
            "--record",
            "--raw",
            "--format=s16le",
            &format!("--rate={SAMPLE_RATE}"),
            "--channels=1",
            "--latency-msec=80",
            "--client-name=freefall-wake",
        ]);
        if let Some(dev) = resolved.device_arg() {
            command.arg(format!("--device={dev}"));
        }
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("starting pacat for wake-word microphone")?;
        let mut stdout = child
            .stdout
            .take()
            .context("Missing pacat stdout for wake-word microphone")?;

        let (tx, rx) = mpsc::channel::<Vec<f32>>(16);
        let task = tokio::spawn(async move {
            let _child = child; // kill_on_drop cleans up pacat when dropped
            let mut raw = vec![0u8; MIC_CHUNK_SAMPLES * 2];
            loop {
                if stdout.read_exact(&mut raw).await.is_err() {
                    break;
                }
                let samples: Vec<f32> = raw
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| f32::from(i16::from_le_bytes(*pair)) / 32768.0)
                    .collect();
                if tx.send(samples).await.is_err() {
                    break;
                }
            }
        });
        Ok(Self { rx, _task: task })
    }

    #[cfg(windows)]
    pub fn open(mic_device: Option<&str>) -> Result<Self> {
        windows_audio::open_mic(mic_device.map(str::to_owned))
    }

    pub async fn next_chunk(&mut self) -> Option<Vec<f32>> {
        self.rx.recv().await
    }
}

#[cfg(not(windows))]
impl Drop for MicStream {
    fn drop(&mut self) {
        self._task.abort();
    }
}

#[cfg(windows)]
mod windows_audio {
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex as StdMutex, mpsc as std_mpsc},
        thread,
        time::Duration,
    };

    use anyhow::{Context, Result, anyhow};
    use cpal::{
        FromSample, Sample, SampleFormat, StreamConfig,
        traits::{DeviceTrait, HostTrait, StreamTrait},
    };
    use tokio::sync::mpsc;

    use super::{Chime, MIC_CHUNK_SAMPLES, MicStream, SAMPLE_RATE, synthesize_chime};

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

        fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
            if input.is_empty() {
                return;
            }
            if (self.step - 1.0).abs() < 1e-6 {
                out.extend_from_slice(input);
                return;
            }
            if !self.initialized {
                self.prev = input[0];
                self.initialized = true;
            }
            let n = input.len() as f64;
            while self.pos < n {
                let idx = self.pos.floor() as isize;
                let frac = (self.pos - idx as f64) as f32;
                let s0 = if idx <= 0 {
                    self.prev
                } else {
                    input[(idx - 1) as usize]
                };
                let s1 = input[idx.clamp(0, input.len() as isize - 1) as usize];
                out.push(s0 + (s1 - s0) * frac);
                self.pos += self.step;
            }
            self.pos -= n;
            self.prev = *input.last().unwrap();
        }
    }

    fn mix_to_mono_f32<T>(data: &[T], channels: usize, out: &mut Vec<f32>)
    where
        T: Sample,
        f32: FromSample<T>,
    {
        out.clear();
        let ch = channels.max(1);
        for frame in data.chunks(ch) {
            let sum: f32 = frame.iter().map(|&s| f32::from_sample(s)).sum();
            out.push((sum / frame.len() as f32).clamp(-1.0, 1.0));
        }
    }

    pub fn open_mic(mic_device: Option<String>) -> Result<MicStream> {
        let (tx, rx) = mpsc::channel::<Vec<f32>>(16);
        let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<()>>(1);
        let (stop_tx, stop_rx) = std_mpsc::channel::<()>();

        thread::Builder::new()
            .name("wake-wasapi-mic".into())
            .spawn(move || {
                let open_device = |device: &cpal::Device| -> Result<cpal::Stream> {
                    let supported = device
                        .default_input_config()
                        .context("Reading Windows microphone config")?;
                    let channels = usize::from(supported.channels());
                    let in_rate = supported.sample_rate();
                    let sample_format = supported.sample_format();
                    let config: StreamConfig = supported.into();

                    struct State {
                        resampler: LinearResampler,
                        resampled: Vec<f32>,
                        pending: Vec<f32>,
                    }
                    let state = Arc::new(StdMutex::new(State {
                        resampler: LinearResampler::new(in_rate, SAMPLE_RATE),
                        resampled: Vec::new(),
                        pending: Vec::new(),
                    }));
                    let tx_cb = tx.clone();
                    let err_fn = |err| {
                        eprintln!("[WAKE] WASAPI mic error: {err}");
                    };

                    let push_mono = move |mono: &[f32], state: &StdMutex<State>| {
                        let Ok(mut guard) = state.lock() else {
                            return;
                        };
                        let State {
                            resampler,
                            resampled,
                            pending,
                        } = &mut *guard;
                        resampled.clear();
                        resampler.push(mono, resampled);
                        pending.extend_from_slice(resampled);
                        while pending.len() >= MIC_CHUNK_SAMPLES {
                            let chunk: Vec<f32> = pending.drain(..MIC_CHUNK_SAMPLES).collect();
                            let _ = tx_cb.try_send(chunk);
                        }
                    };

                    let stream = match sample_format {
                        SampleFormat::F32 => {
                            let state = state.clone();
                            device.build_input_stream(
                                config,
                                move |data: &[f32], _| {
                                    let mut mono = Vec::with_capacity(data.len() / channels.max(1));
                                    mix_to_mono_f32(data, channels, &mut mono);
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
                                    let mut mono = Vec::with_capacity(data.len() / channels.max(1));
                                    mix_to_mono_f32(data, channels, &mut mono);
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
                                    let mut mono = Vec::with_capacity(data.len() / channels.max(1));
                                    mix_to_mono_f32(data, channels, &mut mono);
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
                    .context("Opening Windows microphone for wake-word")?;
                    stream
                        .play()
                        .context("Starting Windows wake-word microphone")?;
                    Ok(stream)
                };

                let init = || -> Result<cpal::Stream> {
                    let host = cpal::default_host();
                    let (device, resolved) = crate::audio_devices::pick_cpal_input_device(
                        &host,
                        mic_device.as_deref(),
                    );
                    if let crate::audio_devices::ResolvedDevice::FallbackToDefault { requested } =
                        &resolved
                    {
                        eprintln!(
                            "[WAKE] Saved microphone \"{requested}\" unavailable; falling back to system default"
                        );
                    }
                    let device = device.context("No Windows microphone found")?;
                    match open_device(&device) {
                        Ok(stream) => Ok(stream),
                        Err(err)
                            if matches!(
                                resolved,
                                crate::audio_devices::ResolvedDevice::Selected(_)
                            ) =>
                        {
                            eprintln!(
                                "[WAKE] Failed to open saved microphone ({err:#}); falling back to system default"
                            );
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
            .context("Spawning Windows wake-word microphone thread")?;

        ready_rx
            .recv()
            .context("Windows wake-word microphone thread exited unexpectedly")??;
        Ok(MicStream { rx, _stop: stop_tx })
    }

    pub fn play_chime_blocking(chime: Chime, speaker_device: Option<String>) -> Result<()> {
        let host = cpal::default_host();
        let (device, resolved) =
            crate::audio_devices::pick_cpal_output_device(&host, speaker_device.as_deref());
        if let crate::audio_devices::ResolvedDevice::FallbackToDefault { requested } = &resolved {
            eprintln!(
                "[WAKE] Saved speaker \"{requested}\" unavailable for chime; falling back to system default"
            );
        }
        let device = device.context("No Windows audio output device")?;
        let play_on = |dev: &cpal::Device| -> Result<()> {
            let supported = dev
                .default_output_config()
                .context("Reading Windows speaker config")?;
            let channels = usize::from(supported.channels()).max(1);
            let out_rate = supported.sample_rate();
            let sample_format = supported.sample_format();
            let config: StreamConfig = supported.into();

            let mono = synthesize_chime(chime, out_rate);
            let duration_ms = ((mono.len() as u64 * 1000) / u64::from(out_rate)).max(50);
            let mut expanded = VecDeque::with_capacity(mono.len() * channels);
            for s in mono {
                for _ in 0..channels {
                    expanded.push_back(s);
                }
            }
            let queue = Arc::new(StdMutex::new(expanded));
            let err_fn = |_| {};

            fn fill<T: Sample + FromSample<i16>>(out: &mut [T], q: &StdMutex<VecDeque<i16>>) {
                let mut guard = q.lock().ok();
                for slot in out.iter_mut() {
                    let sample = guard.as_mut().and_then(|d| d.pop_front()).unwrap_or(0);
                    *slot = T::from_sample(sample);
                }
            }

            let stream = match sample_format {
                SampleFormat::F32 => {
                    let q = queue.clone();
                    dev.build_output_stream(
                        config,
                        move |data: &mut [f32], _| fill(data, &q),
                        err_fn,
                        None,
                    )
                }
                SampleFormat::I16 => {
                    let q = queue.clone();
                    dev.build_output_stream(
                        config,
                        move |data: &mut [i16], _| fill(data, &q),
                        err_fn,
                        None,
                    )
                }
                SampleFormat::U16 => {
                    let q = queue.clone();
                    dev.build_output_stream(
                        config,
                        move |data: &mut [u16], _| fill(data, &q),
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
            .context("Opening Windows chime speaker stream")?;
            stream.play().context("Playing Windows wake chime")?;
            thread::sleep(Duration::from_millis(duration_ms + 80));
            Ok(())
        };

        match play_on(&device) {
            Ok(()) => Ok(()),
            Err(err) if matches!(resolved, crate::audio_devices::ResolvedDevice::Selected(_)) => {
                let fallback = host
                    .default_output_device()
                    .context("No default Windows audio output device")?;
                play_on(&fallback).map_err(|_| err)
            }
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chimes_synthesize_nonempty_bounded_pcm() {
        for chime in [Chime::Wake, Chime::Ready, Chime::Stop] {
            let samples = synthesize_chime(chime, 24_000);
            assert!(samples.len() > 1500);
            assert!(samples.iter().any(|&s| s.abs() > 1000));
            assert!(samples.iter().all(|&s| s.abs() <= 10_000));
        }
    }
    #[test]
    fn wake_level_meter_suppresses_silence_and_active_phase() {
        let mut meter = WakeLevelMeter::default();
        let silent = vec![0.0f32; MIC_CHUNK_SAMPLES];
        let noise = vec![0.0015f32; MIC_CHUNK_SAMPLES]; // ~-56 dBFS
        let soft = vec![0.03f32; MIC_CHUNK_SAMPLES]; // ~-30 dBFS
        let loud = vec![0.30f32; MIC_CHUNK_SAMPLES]; // ~-10 dBFS

        assert_eq!(meter.push(&silent, false), None);
        assert_eq!(meter.push(&noise, false), None);

        let soft_level = meter.push(&soft, false).expect("soft speech emits");
        assert!(soft_level > 0.3 && soft_level < 0.7, "soft={soft_level}");
        assert_eq!(meter.push(&soft, false), None);

        let loud_level = meter.push(&loud, false).expect("loud speech emits");
        assert!(loud_level > soft_level && loud_level <= 1.0);

        // Entering Active phase suppresses standby metering and emits 0.0 once.
        assert_eq!(meter.push(&loud, true), Some(0.0));
        assert_eq!(meter.push(&loud, true), None);

        // Returning to standby with silence emits nothing.
        assert_eq!(meter.push(&silent, false), None);

        // Speech followed by silence emits 0.0 once, then suppresses.
        assert!(meter.push(&soft, false).is_some());
        assert_eq!(meter.push(&silent, false), Some(0.0));
        assert_eq!(meter.push(&silent, false), None);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn wake_mic_passes_selected_device_and_falls_back_when_unplugged() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        if std::env::var_os("FREEFALL_FAKE_WAKE_AUDIO").is_none() {
            let dir = tempfile::tempdir()?;
            let pactl = dir.path().join("pactl");
            std::fs::write(
                &pactl,
                r#"#!/bin/sh
case "$*" in
    "list short sources")
        printf '1\talsa_input.usb-Mic\tPipeWire\ts16le 1ch 16000Hz\tRUNNING\n'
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
printf '%s\n' "$*" >> wake-pacat.args
"$CAT" chunk.pcm
"#,
            )?;
            std::fs::set_permissions(&pacat, std::fs::Permissions::from_mode(0o700))?;
            std::fs::write(
                dir.path().join("chunk.pcm"),
                vec![0u8; MIC_CHUNK_SAMPLES * 2],
            )?;

            let status = tokio::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "wake::audio::tests::wake_mic_passes_selected_device_and_falls_back_when_unplugged",
                ])
                .env_clear()
                .env("FREEFALL_FAKE_WAKE_AUDIO", dir.path())
                .env("PATH", dir.path())
                .env(
                    "CAT",
                    crate::options::executable("cat").context("missing cat")?,
                )
                .current_dir(dir.path())
                .status()
                .await?;
            anyhow::ensure!(status.success(), "isolated wake audio test failed");
            return Ok(());
        }

        let mut selected = MicStream::open(Some("alsa_input.usb-Mic"))?;
        assert_eq!(
            selected.next_chunk().await.map(|c| c.len()),
            Some(MIC_CHUNK_SAMPLES)
        );
        drop(selected);

        let mut fallback = MicStream::open(Some("alsa_input.unplugged"))?;
        assert_eq!(
            fallback.next_chunk().await.map(|c| c.len()),
            Some(MIC_CHUNK_SAMPLES)
        );
        drop(fallback);

        let logged = std::fs::read_to_string("wake-pacat.args")?;
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("--device=alsa_input.usb-Mic"));
        assert!(!lines[1].contains("--device="));
        Ok(())
    }
}
