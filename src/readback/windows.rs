//! Local SAPI speech. Keep the COM apartment and its interfaces on one thread.
use anyhow::{Context, Result};
use tokio_util::sync::CancellationToken;
use windows::{
    Win32::{
        Foundation::RPC_E_CHANGED_MODE,
        Media::Speech::{
            ISpeechVoice, SVSFIsNotXML, SVSFPurgeBeforeSpeak, SVSFlagsAsync, SpVoice,
            SpeechVoiceSpeakFlags,
        },
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
    },
    core::BSTR,
};

pub(super) async fn speak(text: &str, speaker_device: Option<&str>) -> Result<()> {
    let text = text.to_owned();
    let device = crate::audio_devices::normalize_device_name(speaker_device);
    // Dropping a spawn_blocking handle doesn't stop an utterance on timeout or
    // session shutdown. Signal the thread so it can purge the speech queue.
    let cancel = CancellationToken::new();
    let _stop = cancel.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        with_voice(|voice| {
            if let Some(name) = device
                && !select_output(voice, &name)?
            {
                eprintln!(
                    "[LOCAL SPEECH] Saved speaker \"{name}\" unavailable, using the default output"
                );
            }
            speak_label(voice, &text, &cancel)
        })
    })
    .await?
}

fn with_voice(job: impl FnOnce(&ISpeechVoice) -> Result<()>) -> Result<()> {
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    // A reused worker can already have an STA (e.g. after audio enumeration).
    // SAPI works in either apartment. Balance only our successful calls.
    let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let _apartment = if initialized == RPC_E_CHANGED_MODE {
        None
    } else {
        initialized
            .ok()
            .context("Initializing COM for Windows speech")?;
        Some(Apartment)
    };
    let voice = unsafe { CoCreateInstance(&SpVoice, None, CLSCTX_INPROC_SERVER) }
        .context("Creating Windows speech voice")?;
    job(&voice)
}

fn select_output(voice: &ISpeechVoice, requested: &str) -> Result<bool> {
    let empty = BSTR::new();
    let outputs = unsafe { voice.GetAudioOutputs(&empty, &empty) }?;
    for index in 0..unsafe { outputs.Count() }? {
        let output = unsafe { outputs.Item(index) }?;
        if unsafe { output.GetDescription(0) }?.to_string().trim() == requested {
            unsafe { voice.putref_AudioOutput(&output) }?;
            return Ok(true);
        }
    }
    Ok(false)
}

fn speak_label(voice: &ISpeechVoice, text: &str, cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Ok(());
    }
    // A label starting with '<' is still plain text, never SAPI markup.
    let flags = SpeechVoiceSpeakFlags(SVSFlagsAsync.0 | SVSFIsNotXML.0);
    unsafe { voice.Speak(&BSTR::from(text), flags) }?;
    while unsafe { voice.WaitUntilDone(40) }?.0 == 0 {
        if cancel.is_cancelled() {
            unsafe { voice.Speak(&BSTR::new(), SVSFPurgeBeforeSpeak) }?;
            break;
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires a Windows voice and speaker, synthesizes to a temporary WAV only"]
fn windows_speech_smoke() -> Result<()> {
    use windows::Win32::{
        Foundation::VARIANT_FALSE,
        Media::Speech::{ISpeechFileStream, SSFMCreateForWrite, SpFileStream},
    };

    let devices = crate::audio_devices::enumerate_devices();
    let requested = &devices
        .outputs
        .iter()
        .min_by_key(|d| d.is_default)
        .context("No Windows speakers")?
        .id;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("label.wav");
    with_voice(|voice| {
        assert!(!select_output(voice, "freefall-missing-speaker")?);
        assert!(select_output(voice, requested)?);
        let actual = unsafe { voice.AudioOutput()?.GetDescription(0) }?;
        assert_eq!(actual.to_string().trim(), requested);
        let file: ISpeechFileStream =
            unsafe { CoCreateInstance(&SpFileStream, None, CLSCTX_INPROC_SERVER) }?;
        unsafe {
            file.Open(
                &BSTR::from(path.to_string_lossy().as_ref()),
                SSFMCreateForWrite,
                VARIANT_FALSE,
            )?;
            voice.putref_AudioOutputStream(&file)?;
        }
        speak_label(voice, "<label> café — “hello”", &CancellationToken::new())?;
        unsafe { file.Close() }?;
        Ok(())
    })?;
    assert!(hound::WavReader::open(path)?.duration() > 0);
    Ok(())
}
