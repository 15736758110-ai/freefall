//! Feed test commands into the production backend on a private Sway display.
use std::{env, process::Command};

use anyhow::{Result, ensure};
use clap::Parser;
use freefall::{backend::Backend, options::Options};
use serde_json::{Value, json};
use tokio::io::{self, AsyncBufReadExt, BufReader};

#[derive(Parser)]
struct Replay {
    #[arg(long)]
    live_input: bool,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    ensure!(
        env::var("WLR_BACKENDS").as_deref() == Ok("headless")
            && env::var_os("SWAYSOCK").is_some()
            && env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_none()
            && env::var_os("WAYLAND_SOCKET").is_none()
            && env::var("HOME")? == env::var("XDG_RUNTIME_DIR")?
            && env::var("YDOTOOL_SOCKET")? == format!("{}/blocked", env::var("HOME")?),
        "Private Sway required"
    );
    let outputs: Vec<Value> = serde_json::from_slice(
        &Command::new("swaymsg")
            .args(["-r", "-t", "get_outputs"])
            .output()?
            .stdout,
    )?;
    ensure!(
        outputs.len() == 1 && outputs[0]["name"] == "HEADLESS-1",
        "Unexpected display"
    );
    let mut opts = Options::parse_from(["freefall", "--mode", "linux"]);
    opts.live_input = Replay::parse().live_input;
    let mut backend = Backend::open(&opts).await?;
    ensure!(backend.screen.ink, "Layer shell required");
    let mut lines = BufReader::new(io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        let cmd = serde_json::from_str(&line)?;
        let result = match backend.execute(&cmd).await {
            Ok(()) => json!({"ok":true}),
            Err(e) => json!({"ok":false,"error":format!("{e:#}")}),
        };
        println!("{result}");
    }
    backend.reset().await;
    Ok(())
}
