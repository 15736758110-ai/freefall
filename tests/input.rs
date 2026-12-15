//! Exercise real subprocess dispatch without changing the test runner's environment.
use std::{env, fs, os::unix::fs::PermissionsExt, process::Command, time::Duration};

use anyhow::{Context, Result};
use clap::Parser;
use freefall::{
    backend::Backend,
    options::{Options, executable},
};
use serde_json::json;
use tokio::time::timeout;

#[test]
fn missing_display_fails_before_auth_or_signaling() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let trace = dir.path().join("trace.jsonl");
    let output = Command::new(env!("CARGO_BIN_EXE_freefall"))
        .args(["--mode", "linux", "--no-overlay", "--trace"])
        .arg(&trace)
        .env_clear()
        .env("HOME", dir.path())
        .output()?;
    assert!(!output.status.success());
    let message = String::from_utf8(output.stderr)?;
    assert!(message.contains("Wayland display required"), "{message}");
    assert!(fs::read_to_string(trace)?.is_empty());
    Ok(())
}

#[test]
fn hyprland_input_and_cancellation() -> Result<()> {
    if env::var_os("FREEFALL_INPUT_FIXTURE").is_some() {
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(fixture());
    }
    let dir = tempfile::tempdir()?;
    for name in ["hyprctl", "dms", "wtype", "ydotool"] {
        let exe = dir.path().join(name);
        fs::write(
            &exe,
            r#"#!/bin/sh
echo "${0##*/} $*" >> calls
case "$*" in
    'monitors -j') echo '[{"focused":true,"name":"DP-1","width":3440,"height":1440}]' ;;
    'dispatch hl.dsp.cursor.move({x=50,y=80})') exit 1 ;;
    'ipc call island status')
        if test -e empty; then echo '{"launcherInputFocused":true,"launcherResultCount":0}'
        else echo '{"launcherInputFocused":true,"launcherResultCount":1}'; fi ;;
    '-s 45 -- first') exec "$SLEEP" 5 ;;
esac
"#,
        )?;
        fs::set_permissions(exe, fs::Permissions::from_mode(0o700))?;
    }
    let child = Command::new(env::current_exe()?)
        .args(["--exact", "hyprland_input_and_cancellation", "--nocapture"])
        .current_dir(dir.path())
        .env_clear()
        .env("FREEFALL_INPUT_FIXTURE", dir.path())
        .env("PATH", dir.path())
        .env("SLEEP", executable("sleep").context("missing sleep")?)
        .env("HYPRLAND_INSTANCE_SIGNATURE", "test")
        .env("YDOTOOL_SOCKET", dir.path().join("blocked"))
        .status()?;
    assert!(child.success());
    Ok(())
}

async fn fixture() -> Result<()> {
    assert_eq!(env::var("FREEFALL_INPUT_FIXTURE")?, env::var("PATH")?);
    let opts = Options::parse_from([
        "freefall",
        "--mode",
        "linux",
        "--no-overlay",
        "--live-input",
    ]);
    let mut desktop = Backend::open(&opts).await?;
    for (x, y) in [(550, 330), (25, 40), (50, 90)] {
        desktop
            .execute(&json!({"type":"computer.move","x":{"absolute":x},"y":{"absolute":y}}))
            .await?;
    }
    let calls = fs::read_to_string("calls")?;
    assert!(calls.contains("dispatch hl.dsp.cursor.move({x=1100,y=660})"));
    assert!(
        calls.ends_with("hyprctl dispatch movecursor 50 80\nhyprctl dispatch movecursor 100 180\n")
    );

    desktop
        .execute(&json!({"type":"computer.hotkey","name":"spotlight"}))
        .await?;
    desktop
        .execute(&json!({"type":"computer.text","text":"Mousepad"}))
        .await?;
    fs::write("empty", "")?;
    let enter = json!({"type":"computer.press","key":"enter"});
    assert!(desktop.execute(&enter).await.is_err());
    assert!(!fs::read_to_string("calls")?.contains("ydotool"));
    fs::remove_file("empty")?;
    desktop.execute(&enter).await?;
    desktop
        .execute(&json!({"type":"computer.hold","key":"ctrl"}))
        .await?;
    assert_eq!(desktop.modifiers(), ["ctrl"]);
    desktop
        .execute(&json!({"type":"computer.press","character":"l"}))
        .await?;
    desktop.execute(&json!({"type":"computer.release"})).await?;
    assert!(desktop.modifiers().is_empty());

    desktop
        .execute(&json!({"type":"computer.text","text":"echo hi\r\n\t"}))
        .await?;
    desktop
        .execute(&json!({"type":"computer.drag","button":"left"}))
        .await?;
    let paste = json!({"type":"computer.text","text":"first\nsecond"});
    assert!(
        timeout(Duration::from_millis(250), desktop.execute(&paste))
            .await
            .is_err()
    );
    desktop.reset().await;
    let calls = fs::read_to_string("calls")?;
    assert!(calls.contains("dms ipc call launcher open\ndms ipc call island status"));
    assert!(calls.contains("ydotool key 29:1 38:1 38:0 29:0"));
    assert!(calls.contains("wtype -s 45 -- echo hi\nydotool key 28:1 28:0\nydotool key 15:1 15:0"));
    assert!(calls.ends_with("ydotool click 0x40\nwtype -s 45 -- first\nydotool click 0x80\n"));
    Ok(())
}
