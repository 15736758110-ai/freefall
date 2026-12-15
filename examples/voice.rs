//! Decode real loopback Opus packets and measure the tone on a private virtual speaker.
#[path = "headless/voice.rs"]
mod voice;

fn main() -> anyhow::Result<()> {
    voice::test_speaker()
}
