//! Opus transport. Silence is the default. Capture, playback and recording are opt-in.
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering::Relaxed},
};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use hound::{SampleFormat, WavReader, WavSpec, WavWriter};
use opus::{Application, Channels, Decoder, Encoder};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio::time::{self, MissedTickBehavior};
use webrtc::data_channel::{RTCDataChannel, data_channel_state::RTCDataChannelState};
use webrtc::media::Sample;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtp_transceiver::rtp_codec::RTPCodecType;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

use crate::{log, send};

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

fn pulse(record: bool) -> Result<Child> {
    let mut command = Command::new("pacat");
    command
        .args([
            "--raw",
            "--format=s16le",
            "--rate=48000",
            "--channels=1",
            "--latency-msec=60",
            "--client-name=Freefall",
        ])
        .kill_on_drop(true);
    if record {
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

enum Source {
    Silent,
    Wav(WavReader<BufReader<File>>),
    Mic,
}

impl Source {
    fn open(options: &Options) -> Result<Self> {
        if let Some(path) = &options.input {
            ensure!(!options.mic, "select only one audio source");
            let reader = WavReader::open(path)?;
            ensure!(
                reader.spec() == SPEC && reader.len() > 0,
                "expected nonempty 48 kHz mono 16-bit PCM WAV"
            );
            return Ok(Self::Wav(reader));
        }
        if options.mic {
            Ok(Self::Mic)
        } else {
            Ok(Self::Silent)
        }
    }

    async fn transmit(
        mut self,
        track: Arc<TrackLocalStaticSample>,
        stats: Arc<Stats>,
    ) -> Result<()> {
        let mut mic = if matches!(self, Self::Mic) {
            Some(pulse(true)?)
        } else {
            None
        };
        let mut codec = Encoder::new(48_000, Channels::Mono, Application::Voip)?;
        let mut clock = time::interval(PERIOD);
        clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut pcm = [0i16; FRAME];
        loop {
            clock.tick().await;
            match &mut self {
                Self::Mic => {
                    let mut raw = [0u8; FRAME * 2];
                    let stdout = mic
                        .as_mut()
                        .and_then(|p| p.stdout.as_mut())
                        .context("mic pipe closed")?;
                    time::timeout(Duration::from_secs(4), stdout.read_exact(&mut raw)).await??;
                    for (sample, pair) in pcm.iter_mut().zip(raw.as_chunks::<2>().0) {
                        *sample = i16::from_le_bytes(*pair);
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
    speaker: Option<Child>,
    file: Option<WavWriter<BufWriter<File>>>,
}

impl Sink {
    fn open(options: &Options) -> Result<Self> {
        let file = if let Some(path) = &options.output {
            let output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .context("create a new audio output file")?;
            Some(WavWriter::new(BufWriter::new(output), SPEC)?)
        } else {
            None
        };
        Ok(Self {
            play: options.play,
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
            if self.speaker.is_none() {
                self.speaker = Some(pulse(false)?);
            }
            let output = self
                .speaker
                .as_mut()
                .and_then(|c| c.stdin.as_mut())
                .context("speaker pipe closed")?;
            let bytes: Vec<_> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
            time::timeout(Duration::from_secs(1), output.write_all(&bytes)).await??;
        }
        Ok(())
    }

    async fn finish(&mut self) -> Result<()> {
        if let Some(file) = self.file.take() {
            file.finalize()?;
        }
        if let Some(mut speaker) = self.speaker.take() {
            drop(speaker.stdin.take());
            if let Ok(result) = time::timeout(Duration::from_millis(750), speaker.wait()).await
                && !result?.success()
            {
                bail!("audio playback failed");
            }
        }
        Ok(())
    }
}

pub struct Audio {
    source: Option<Source>,
    sink: Arc<Mutex<Sink>>,
    stats: Arc<Stats>,
    tx: Option<JoinHandle<()>>,
}

impl Audio {
    pub fn open(options: &Options) -> Result<Self> {
        Ok(Self {
            source: Some(Source::open(options)?),
            sink: Arc::new(Mutex::new(Sink::open(options)?)),
            stats: Arc::default(),
            tx: None,
        })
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

    pub fn start(&mut self, track: Arc<TrackLocalStaticSample>, dc: Arc<RTCDataChannel>) {
        let stats = self.stats.clone();
        let source = self.source.take().expect("audio already started");
        self.tx = Some(tokio::spawn(async move {
            while dc.ready_state() != RTCDataChannelState::Open {
                time::sleep(PERIOD).await;
            }
            if let Err(e) = source.transmit(track, stats).await {
                send(json!({"kind":"fatal","message":format!("Audio input failed: {e:#}")}));
            }
        }));
    }

    pub async fn finish(&mut self) -> Result<()> {
        if let Some(tx) = self.tx.take() {
            tx.abort();
            let _ = tx.await;
        }
        self.sink.lock().await.finish().await?;
        send(self.stats.snapshot(true));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{add_track, rtc_api};
    use webrtc::api::setting_engine::SettingEngine;
    use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
    use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;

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
        let mut sound = Audio::open(&Options {
            output: Some(output.clone()),
            play: std::env::var("FREEFALL_TEST_SPEAKER").is_ok_and(|socket| {
                socket.starts_with("unix:")
                    && std::env::var("PULSE_SERVER").as_deref() == Ok(socket.as_str())
                    && std::env::var("PULSE_SINK").as_deref() == Ok("readback")
            }),
            ..Default::default()
        })?;
        let mut settings = SettingEngine::default();
        settings.set_include_loopback_candidate(true);
        settings.set_ip_filter(Box::new(|ip| ip.is_loopback()));
        let (api, opus, _) = rtc_api(settings)?;
        let sender = api.new_peer_connection(Default::default()).await?;
        let receiver = api.new_peer_connection(Default::default()).await?;
        sound.receive(&receiver);
        let track = add_track(&sender, opus, "audio", RTCRtpTransceiverDirection::Sendrecv).await?;
        let offer = gather(&sender, sender.create_offer(None).await?).await?;
        receiver.set_remote_description(offer).await?;
        let answer = gather(&receiver, receiver.create_answer(None).await?).await?;
        sender.set_remote_description(answer).await?;
        while sender.connection_state()
            != webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState::Connected
        {
            time::sleep(PERIOD).await;
        }
        let tx = tokio::spawn(source.transmit(track, Arc::default()));
        while sound.stats.rx_samples.load(Relaxed) < 16_000 {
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
        assert!(peak(&pcm) > 5000);
        let crossings = pcm.windows(2).filter(|s| s[0] < 0 && s[1] >= 0).count();
        let hz = crossings * 48000 / pcm.len();
        assert!((410..=470).contains(&hz), "decoded frequency was {hz} Hz");
        Ok(())
    }
}
