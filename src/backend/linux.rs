use std::{collections::BTreeSet, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::{
    process::Child,
    time::{Instant, sleep, timeout},
};

use super::{
    capture::{Compositor, Monitor},
    keys,
};
use crate::{
    cursor::Cursor,
    options::{executable, ydotool_socket},
    process::{Worker, command, output, run},
};

pub struct Linux {
    monitor: Monitor,
    cursor: Cursor,
    devices: Option<Worker>,
    launcher: Option<Child>,
    dms: bool,
    legacy_dispatch: bool,
    buttons: BTreeSet<String>,
    pub modifiers: Vec<String>,
    pending_keys: Vec<u32>,
}

impl Linux {
    pub fn new(monitor: Monitor) -> Self {
        Self {
            cursor: Cursor::center(monitor.screen),
            monitor,
            devices: None,
            launcher: None,
            dms: false,
            legacy_dispatch: false,
            buttons: BTreeSet::new(),
            modifiers: vec![],
            pending_keys: vec![],
        }
    }

    fn sway(&self) -> bool {
        self.monitor.compositor == Compositor::Sway
    }
    fn hyprland(&self) -> bool {
        self.monitor.compositor == Compositor::Hyprland
    }

    async fn devices(&mut self) -> Result<&mut Worker> {
        if self.devices.is_none() {
            let mut worker = Worker::start("freefall-wayland")?;
            worker.expect("ready").await?;
            self.devices = Some(worker);
        }
        Ok(self.devices.as_mut().unwrap())
    }

    async fn dispatch(&mut self, expression: &str, legacy: &[&str]) -> Result<()> {
        if !self.legacy_dispatch && run("hyprctl", &["dispatch", expression]).await.is_ok() {
            return Ok(());
        }
        let mut args = vec!["dispatch"];
        args.extend_from_slice(legacy);
        run("hyprctl", &args).await?;
        self.legacy_dispatch = true;
        Ok(())
    }

    async fn ydotool(&self, args: &[&str]) -> Result<()> {
        ensure!(!self.sway(), "Global input is disabled for Sway");
        let mut cmd = command("ydotool");
        if let Some(socket) = ydotool_socket() {
            cmd.env("YDOTOOL_SOCKET", socket);
        }
        output(cmd.args(args), Duration::from_secs(3)).await?;
        Ok(())
    }

    async fn move_to(&mut self, cursor: Cursor) -> Result<()> {
        let Cursor { x, y } = cursor;
        let (sx, sy) = self.monitor.position(cursor);
        if self.sway() {
            let screen = self.monitor.screen;
            self.devices()
                .await?
                .input(json!({"op":"move","x":x,"y":y,"width":screen.width,"height":screen.height}))
                .await?;
        } else if self.hyprland() {
            self.dispatch(
                &format!("hl.dsp.cursor.move({{x={sx},y={sy}}})"),
                &["movecursor", &sx.to_string(), &sy.to_string()],
            )
            .await?;
        } else {
            self.ydotool(&[
                "mousemove",
                "--absolute",
                "-x",
                &sx.to_string(),
                "-y",
                &sy.to_string(),
            ])
            .await?;
        }
        self.cursor = cursor;
        Ok(())
    }

    async fn button(&mut self, button: &str, down: bool) -> Result<()> {
        let code = keys::button(button)?;
        // Register before awaiting the process. Disconnect can interrupt either edge.
        if down {
            self.buttons.insert(button.to_owned());
        }
        if self.sway() {
            self.devices()
                .await?
                .input(json!({"op":"button","code":code,"down":down}))
                .await?;
        } else {
            let action = if down { 0x40 } else { 0x80 };
            self.ydotool(&["click", &format!("{:#x}", action + code - 272)])
                .await?;
        }
        if !down {
            self.buttons.remove(button);
        }
        Ok(())
    }

    async fn send_keys(&self, sequence: impl IntoIterator<Item = (u32, bool)>) -> Result<()> {
        let seq: Vec<_> = sequence
            .into_iter()
            .map(|(k, down)| format!("{k}:{}", u8::from(down)))
            .collect();
        if seq.is_empty() {
            return Ok(());
        }
        let mut args = vec!["key"];
        args.extend(seq.iter().map(String::as_str));
        self.ydotool(&args).await
    }

    async fn release_pending_keys(&mut self) -> Result<()> {
        self.send_keys(self.pending_keys.iter().rev().map(|&k| (k, false)))
            .await?;
        self.pending_keys.clear();
        Ok(())
    }

    async fn start_pointer_modifiers(&mut self) -> Result<()> {
        if !self.sway() && !self.modifiers.is_empty() {
            self.pending_keys = keys::codes(&self.modifiers)?;
            self.send_keys(self.pending_keys.iter().map(|&k| (k, true)))
                .await?;
        }
        Ok(())
    }

    async fn press(&mut self, key: &str, mods: &[String]) -> Result<()> {
        let lower = key.to_ascii_lowercase();
        if self.dms && matches!(lower.as_str(), "enter" | "return" | "escape" | "esc") {
            if matches!(lower.as_str(), "enter" | "return") {
                self.wait_for_launcher(true).await?;
            }
            self.dms = false;
        }
        let mask = keys::mask(mods)?;
        if let Some((code, shifted)) = keys::key(key) {
            if self.sway() {
                return self
                    .devices()
                    .await?
                    .input(json!({"op":"press","code":code,"mods":mask|u32::from(shifted)}))
                    .await;
            }
            if (!mods.is_empty() || key.len() > 1 || key == " ") && executable("ydotool").is_some()
            {
                let mut codes = keys::codes(mods)?;
                if shifted && mask & 1 == 0 {
                    codes.push(42);
                }
                codes.push(code);
                self.pending_keys = codes;
                self.send_keys(
                    self.pending_keys
                        .iter()
                        .map(|&k| (k, true))
                        .chain(self.pending_keys.iter().rev().map(|&k| (k, false))),
                )
                .await?;
                self.pending_keys.clear();
                return Ok(());
            }
        }
        if mods.is_empty() && key.chars().count() == 1 && !key.contains(['\n', '\r', '\t']) {
            return self.type_part(key).await;
        }
        let name = keys::wtype_key(key);
        ensure!(!name.is_empty(), "Missing key name");
        let mut args = vec!["-s", "45"];
        for m in mods {
            args.extend(["-M", keys::modifier(m)?.0]);
        }
        args.extend(["-k", &name]);
        run("wtype", &args).await?;
        Ok(())
    }

    async fn type_part(&self, text: &str) -> Result<()> {
        if self.sway() || executable("wtype").is_some() {
            run("wtype", &["-s", "45", "--", text]).await?;
        } else {
            self.ydotool(&["type", "--key-delay", "1", "--", text])
                .await?;
        }
        Ok(())
    }

    async fn type_text(&mut self, text: &str) -> Result<()> {
        ensure!(!text.contains('\0'), "Invalid text");
        if self.dms {
            self.wait_for_launcher(false).await?;
        }
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        for chunk in text.split_inclusive(['\n', '\t']) {
            let part = chunk.trim_end_matches(['\n', '\t']);
            if !part.is_empty() {
                self.type_part(part).await?;
            }
            if chunk.ends_with('\n') {
                self.press("enter", &[]).await?;
            }
            if chunk.ends_with('\t') {
                self.press("tab", &[]).await?;
            }
        }
        Ok(())
    }

    async fn wait_for_launcher(&self, require_match: bool) -> Result<()> {
        let deadline = Instant::now() + Duration::from_millis(1500);
        loop {
            let data = run("dms", &["ipc", "call", "island", "status"]).await?;
            let status: Value = serde_json::from_str(&data)?;
            if status.get("launcherInputFocused").is_none() {
                // Older DMS versions don't report focus.
                sleep(Duration::from_millis(180)).await;
                return Ok(());
            }
            if status["launcherInputFocused"] == true
                && (!require_match || status["launcherResultCount"].as_u64().unwrap_or(0) > 0)
            {
                return Ok(());
            }
            ensure!(Instant::now() < deadline, "No focused launcher result");
            sleep(Duration::from_millis(50)).await;
        }
    }

    async fn open_launcher(&mut self) -> Result<()> {
        if let Some(launcher) = &mut self.launcher
            && launcher.try_wait()?.is_none()
        {
            return Ok(());
        }
        if self.hyprland()
            && executable("dms").is_some()
            && run("dms", &["ipc", "call", "launcher", "open"])
                .await
                .is_ok()
        {
            self.dms = true;
            return self.wait_for_launcher(false).await;
        }
        for (program, args) in [
            (
                "fuzzel",
                ["--prompt=Open app: ", "--no-exit-on-keyboard-focus-loss"],
            ),
            ("rofi", ["-show", "drun"]),
            ("wofi", ["--show", "drun"]),
        ] {
            if executable(program).is_none() {
                continue;
            }
            let mut launcher = command(program).args(args).stdout(Stdio::null()).spawn()?;
            if timeout(Duration::from_millis(200), launcher.wait())
                .await
                .is_err()
            {
                self.launcher = Some(launcher);
                return Ok(());
            }
        }
        bail!("No application launcher started")
    }

    async fn hotkey(&mut self, cmd: &Value) -> Result<()> {
        if let Some(name) = cmd["name"].as_str() {
            return match name.to_ascii_lowercase().as_str() {
                "spotlight" | "spotlight_window" => self.open_launcher().await,
                "show_desktop" if self.hyprland() => {
                    self.dispatch(
                        "hl.dsp.workspace.toggle_special()",
                        &["togglespecialworkspace"],
                    )
                    .await
                }
                key @ ("space_left" | "space_right") if self.hyprland() => {
                    let target = if key == "space_left" { "e-1" } else { "e+1" };
                    self.dispatch(
                        &format!("hl.dsp.focus({{workspace=\"{target}\"}})"),
                        &["workspace", target],
                    )
                    .await
                }
                _ => bail!("Unsupported hotkey: {name}"),
            };
        }
        let keys: Vec<String> = serde_json::from_value(cmd["keys"].clone())?;
        let (key, mods) = keys.split_last().context("Empty hotkey")?;
        self.press(key, mods).await
    }

    async fn drag(&mut self, cmd: &Value, button: &str) -> Result<()> {
        if let Some(start) = cmd.get("from") {
            self.move_to(self.cursor.target(start, self.monitor.screen)?)
                .await?;
        }
        let target = cmd.get("to").unwrap_or(cmd);
        if target.get("x").is_none() && target.get("y").is_none() {
            return self.button(button, true).await;
        }
        let start = self.cursor;
        let end = start.target(target, self.monitor.screen)?;
        self.button(button, true).await?;
        for i in 1..=8 {
            sleep(Duration::from_millis(15)).await;
            let interpolate = |x: u32, y: u32| (x * (8 - i) + y * i + 4) / 8;
            self.move_to(Cursor {
                x: interpolate(start.x, end.x),
                y: interpolate(start.y, end.y),
            })
            .await?;
        }
        self.button(button, false).await
    }

    async fn hold(&mut self, key: &str, down: bool) -> Result<()> {
        if keys::button(key).is_ok() {
            return self.button(key, down).await;
        }
        if !down && key.is_empty() {
            self.release_buttons().await;
            self.modifiers.clear();
        } else {
            keys::modifier(key)?;
            self.modifiers.retain(|m| m != key);
            if down {
                self.modifiers.push(key.to_owned());
            }
        }
        if self.sway() {
            let mods = keys::mask(&self.modifiers)?;
            self.devices()
                .await?
                .input(json!({"op":"modifiers","mods":mods}))
                .await?;
        }
        Ok(())
    }

    async fn inspect(&self) -> String {
        let (w, h) = *self.monitor.dimensions.read().unwrap();
        let screen = self.monitor.screen;
        let mut description = format!("display={w}x{h}; stream={}x{}", screen.width, screen.height);
        if self.hyprland()
            && let Ok(data) = run("hyprctl", &["activewindow", "-j"]).await
            && let Ok(win) = serde_json::from_str::<Value>(&data)
        {
            description.push_str(&format!(
                "; active_class={}; active_title={}",
                win["class"], win["title"]
            ));
        }
        description
    }

    async fn action(&mut self, kind: &str, cmd: &Value) -> Result<()> {
        let button = cmd["button"].as_str().unwrap_or("left");
        match kind {
            "computer.move" => {
                self.move_to(self.cursor.target(cmd, self.monitor.screen)?)
                    .await?
            }
            "computer.click" => {
                let count = cmd
                    .get("count")
                    .or_else(|| cmd.get("clicks"))
                    .map_or(Some(1), Value::as_u64)
                    .context("Invalid click count")?;
                ensure!((1..=3).contains(&count), "Invalid click count");
                keys::button(button)?;
                self.dms = false;
                if cmd.get("x").is_some() || cmd.get("y").is_some() {
                    self.move_to(self.cursor.target(cmd, self.monitor.screen)?)
                        .await?;
                }
                self.start_pointer_modifiers().await?;
                for _ in 0..count {
                    self.button(button, true).await?;
                    self.button(button, false).await?;
                }
                self.release_pending_keys().await?;
            }
            "computer.drag" => self.drag(cmd, button).await?,
            "computer.scroll" => {
                let axis = |fields: &[&str]| {
                    keys::ticks(fields.iter().find_map(|k| cmd[*k].as_f64()).unwrap_or(0.0))
                };
                let (dx, dy) = (axis(&["dx", "delta_x"]), axis(&["dy", "delta_y", "y"]));
                if self.sway() {
                    // A negative vertical service delta scrolls down, opposite to Wayland.
                    self.devices()
                        .await?
                        .input(json!({"op":"scroll","dx":-dx,"dy":-dy}))
                        .await?;
                } else {
                    self.start_pointer_modifiers().await?;
                    self.ydotool(&["mousemove", "-w", "--", &dx.to_string(), &dy.to_string()])
                        .await?;
                    self.release_pending_keys().await?;
                }
            }
            "computer.hold" | "computer.release" => {
                let key = cmd["key"]
                    .as_str()
                    .or_else(|| cmd["button"].as_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                self.hold(&key, kind == "computer.hold").await?;
            }
            "computer.press" => {
                let key = cmd["character"]
                    .as_str()
                    .or_else(|| cmd["key"].as_str())
                    .context("Missing key")?;
                self.press(key, &self.modifiers.clone()).await?;
            }
            "computer.hotkey" => self.hotkey(cmd).await?,
            "computer.text" => {
                self.type_text(cmd["text"].as_str().context("Missing text")?)
                    .await?
            }
            "computer.inspect" => println!("[COMMAND OUTPUT] {}", self.inspect().await),
            _ => bail!("Unsupported command: {kind}"),
        }
        Ok(())
    }

    pub async fn execute(&mut self, kind: &str, cmd: &Value) -> Result<()> {
        let result = self.action(kind, cmd).await;
        if result.is_err() {
            self.release_buttons().await;
            if let Err(e) = self.release_pending_keys().await {
                eprintln!("[INPUT] Releasing keys: {e:#}");
            }
        }
        result
    }

    async fn release_buttons(&mut self) {
        for button in self.buttons.clone() {
            if let Err(e) = self.button(&button, false).await {
                eprintln!("[INPUT] Releasing {button}: {e:#}");
            }
        }
    }

    pub async fn reset(&mut self) {
        self.release_buttons().await;
        if let Err(e) = self.release_pending_keys().await {
            eprintln!("[INPUT] Releasing keys: {e:#}");
        }
        self.modifiers.clear();
        self.dms = false;
        if let Some(mut worker) = self.devices.take() {
            drop(worker.writer.take());
            let _ = timeout(Duration::from_secs(1), worker.child.wait()).await;
        }
        if let Some(mut launcher) = self.launcher.take() {
            let _ = launcher.kill().await;
        }
    }
}
