//! Windows desktop input backend using `enigo` (`SendInput`).
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use enigo::{Axis, Coordinate, Direction, Enigo, Key as EnigoKey, Keyboard, Mouse, Settings};
use serde_json::Value;
use tokio::time::{sleep, timeout};

use super::{capture::Monitor, keys};
use crate::cursor::Cursor;

pub struct Windows {
    monitor: Monitor,
    cursor: Cursor,
    enigo: Option<Arc<Mutex<Enigo>>>,
    buttons: BTreeSet<String>,
    pub modifiers: Vec<String>,
    pending_keys: Vec<EnigoKey>,
}

impl Windows {
    pub fn new(monitor: Monitor) -> Self {
        Self {
            cursor: Cursor::center(monitor.screen),
            monitor,
            enigo: None,
            buttons: BTreeSet::new(),
            modifiers: vec![],
            pending_keys: vec![],
        }
    }

    async fn with_enigo<F>(&mut self, op: F) -> Result<()>
    where
        F: FnOnce(&mut Enigo) -> Result<()> + Send + 'static,
    {
        let enigo = if let Some(existing) = &self.enigo {
            existing.clone()
        } else {
            let created = timeout(
                Duration::from_secs(3),
                tokio::task::spawn_blocking(|| {
                    Enigo::new(&Settings::default())
                        .map_err(|e| anyhow!("Failed to initialize Windows input via enigo: {e}"))
                }),
            )
            .await
            .context("Initializing Windows input timed out")??;
            let shared = Arc::new(Mutex::new(created?));
            self.enigo = Some(shared.clone());
            shared
        };
        timeout(
            Duration::from_secs(3),
            tokio::task::spawn_blocking(move || {
                let mut guard = enigo
                    .lock()
                    .map_err(|_| anyhow!("Windows input lock poisoned"))?;
                op(&mut guard)
            }),
        )
        .await
        .context("Windows input timed out")??
    }

    async fn move_to(&mut self, cursor: Cursor) -> Result<()> {
        let (sx, sy) = self.monitor.position(cursor);
        self.with_enigo(move |enigo| {
            enigo
                .move_mouse(sx, sy, Coordinate::Abs)
                .map_err(|e| anyhow!("Windows pointer move failed: {e}"))
        })
        .await?;
        self.cursor = cursor;
        Ok(())
    }

    async fn button(&mut self, button: &str, down: bool) -> Result<()> {
        let enigo_button = keys::enigo_button(button)?;
        if down {
            self.buttons.insert(button.to_owned());
        }
        let dir = if down {
            Direction::Press
        } else {
            Direction::Release
        };
        self.with_enigo(move |enigo| {
            enigo
                .button(enigo_button, dir)
                .map_err(|e| anyhow!("Windows mouse button failed: {e}"))
        })
        .await?;
        if !down {
            self.buttons.remove(button);
        }
        Ok(())
    }

    async fn release_pending_keys(&mut self) -> Result<()> {
        if !self.pending_keys.is_empty() {
            let keys: Vec<EnigoKey> = self.pending_keys.drain(..).rev().collect();
            if self.enigo.is_some() {
                self.with_enigo(move |enigo| {
                    for key in keys {
                        enigo
                            .key(key, Direction::Release)
                            .map_err(|e| anyhow!("Windows key release failed: {e}"))?;
                    }
                    Ok(())
                })
                .await?;
            }
        }
        Ok(())
    }

    async fn start_pointer_modifiers(&mut self) -> Result<()> {
        if self.modifiers.is_empty() {
            return Ok(());
        }
        let mods: Vec<EnigoKey> = self
            .modifiers
            .iter()
            .map(|m| keys::enigo_modifier(m))
            .collect::<Result<_>>()?;
        self.pending_keys = mods.clone();
        self.with_enigo(move |enigo| {
            for key in mods {
                enigo
                    .key(key, Direction::Press)
                    .map_err(|e| anyhow!("Windows modifier press failed: {e}"))?;
            }
            Ok(())
        })
        .await
    }

    async fn press(&mut self, key: &str, mods: &[String]) -> Result<()> {
        let mut enigo_mods: Vec<EnigoKey> = mods
            .iter()
            .map(|m| keys::enigo_modifier(m))
            .collect::<Result<_>>()?;
        if enigo_mods.is_empty() && key.chars().count() == 1 && !key.contains(['\n', '\r', '\t']) {
            return self.type_part(key).await;
        }
        let target =
            if !enigo_mods.is_empty() && key.len() == 1 && key.as_bytes()[0].is_ascii_uppercase() {
                if !enigo_mods.contains(&EnigoKey::Shift) && !enigo_mods.contains(&EnigoKey::RShift)
                {
                    enigo_mods.push(EnigoKey::Shift);
                }
                EnigoKey::Unicode(key.as_bytes()[0].to_ascii_lowercase() as char)
            } else {
                keys::enigo_key(key)?
            };
        self.pending_keys = enigo_mods.clone();
        self.with_enigo(move |enigo| {
            for &m in &enigo_mods {
                enigo
                    .key(m, Direction::Press)
                    .map_err(|e| anyhow!("Windows modifier press failed: {e}"))?;
            }
            let click_result = enigo
                .key(target, Direction::Click)
                .map_err(|e| anyhow!("Windows key press failed: {e}"));
            let mut release_err = None;
            for &m in enigo_mods.iter().rev() {
                if let Err(e) = enigo.key(m, Direction::Release)
                    && release_err.is_none()
                {
                    release_err = Some(anyhow!("Windows modifier release failed: {e}"));
                }
            }
            click_result?;
            if let Some(err) = release_err {
                return Err(err);
            }
            Ok(())
        })
        .await?;
        self.pending_keys.clear();
        Ok(())
    }

    async fn type_part(&mut self, text: &str) -> Result<()> {
        let owned = text.to_owned();
        self.with_enigo(move |enigo| {
            enigo
                .text(&owned)
                .map_err(|e| anyhow!("Windows text input failed: {e}"))
        })
        .await
    }

    async fn type_text(&mut self, text: &str) -> Result<()> {
        ensure!(!text.contains('\0'), "Invalid text");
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

    async fn hotkey(&mut self, cmd: &Value) -> Result<()> {
        if let Some(name) = cmd["name"].as_str() {
            return match name.to_ascii_lowercase().as_str() {
                "spotlight" | "spotlight_window" => self.press("win", &[]).await,
                "show_desktop" => self.press("d", &["win".into()]).await,
                "space_left" => self.press("left", &["ctrl".into(), "win".into()]).await,
                "space_right" => self.press("right", &["ctrl".into(), "win".into()]).await,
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
        if keys::enigo_button(key).is_ok() {
            return self.button(key, down).await;
        }
        if !down && key.is_empty() {
            self.release_buttons().await;
            self.modifiers.clear();
        } else {
            let target = keys::enigo_modifier(key)?;
            self.modifiers
                .retain(|m| !keys::enigo_modifier(m).is_ok_and(|held| held == target));
            if down {
                self.modifiers.push(key.to_owned());
            }
        }
        Ok(())
    }

    fn inspect(&self) -> String {
        let (w, h) = *self.monitor.dimensions.read().unwrap();
        let screen = self.monitor.screen;
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut description = format!("display={w}x{h}; stream={}x{}", screen.width, screen.height);
        #[cfg(windows)]
        if let Some(title) = foreground_window_title() {
            description.push_str(&format!("; active_title={title}"));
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
                keys::enigo_button(button)?;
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
                let (dx, dy) = keys::scroll(cmd);
                self.start_pointer_modifiers().await?;
                let scroll_result = self
                    .with_enigo(move |enigo| {
                        if dy != 0 {
                            enigo
                                .scroll(-dy, Axis::Vertical)
                                .map_err(|e| anyhow!("Windows vertical scroll failed: {e}"))?;
                        }
                        if dx != 0 {
                            enigo
                                .scroll(-dx, Axis::Horizontal)
                                .map_err(|e| anyhow!("Windows horizontal scroll failed: {e}"))?;
                        }
                        Ok(())
                    })
                    .await;
                let release_result = self.release_pending_keys().await;
                scroll_result?;
                release_result?;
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
            "computer.inspect" => println!("[COMMAND OUTPUT] {}", self.inspect()),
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
        if let Some(enigo) = self.enigo.take() {
            let _ = tokio::task::spawn_blocking(move || drop(enigo)).await;
        }
    }
}

#[cfg(windows)]
fn foreground_window_title() -> Option<String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW};
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        let mut buf = [0u16; 256];
        let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if len <= 0 {
            return None;
        }
        let title = String::from_utf16_lossy(&buf[..len as usize]);
        let trimmed = title.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::capture::Compositor;
    use serde_json::json;

    #[tokio::test]
    async fn windows_input_tracks_modifiers_and_initializes_enigo_lazily() -> Result<()> {
        let mut win = Windows::new(Monitor::default_for(Compositor::Windows));
        assert!(win.enigo.is_none());
        win.execute("computer.hold", &json!({"key": "ctrl"}))
            .await?;
        win.execute("computer.hold", &json!({"key": "shift"}))
            .await?;
        assert_eq!(win.modifiers, ["ctrl", "shift"]);
        assert!(win.enigo.is_none());

        win.execute("computer.release", &json!({"key": "ctrl"}))
            .await?;
        assert_eq!(win.modifiers, ["shift"]);

        win.execute("computer.release", &json!({})).await?;
        assert!(win.modifiers.is_empty());

        let err = win
            .execute("computer.hotkey", &json!({"name": "nonexistent"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Unsupported hotkey"));
        assert!(win.enigo.is_none());

        win.reset().await;
        Ok(())
    }
}
