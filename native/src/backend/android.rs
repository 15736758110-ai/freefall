use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

use super::capture::Dimensions;
use crate::{cursor::Cursor, process::run, protocol::Screen};

pub const SCREEN: Screen = Screen {
    width: 540,
    height: 1200,
    ink: false,
};

pub struct Android {
    pub cursor: Cursor,
    pub dimensions: Dimensions,
}

fn text_argument(text: &str) -> Result<String> {
    // adb shell joins arguments into a command on the device.
    ensure!(
        !text.is_empty()
            && text.chars().all(|c| c.is_ascii() && !c.is_control())
            && !text.contains("%s"),
        "ADB input text requires printable ASCII without %s"
    );
    Ok(format!(
        "'{}'",
        text.replace('\'', "'\\''").replace(' ', "%s")
    ))
}

impl Android {
    pub async fn execute(&mut self, kind: &str, cmd: &Value) -> Result<()> {
        match kind {
            "computer.move" | "computer.click" => {
                self.cursor = self.cursor.target(cmd, SCREEN)?;
                if kind == "computer.click" {
                    let dims = *self.dimensions.read().unwrap();
                    ensure!(dims.0 > 0 && dims.1 > 0, "No device capture yet");
                    let (x, y) = self.cursor.scale(SCREEN, dims);
                    run(
                        "adb",
                        &["shell", "input", "tap", &x.to_string(), &y.to_string()],
                    )
                    .await?;
                }
            }
            "computer.press" if cmd["key"].is_string() && cmd["character"].is_null() => {
                let code = match cmd["key"].as_str().unwrap_or_default() {
                    "enter" | "return" => "66",
                    "backspace" => "67",
                    "escape" => "4",
                    "space" => "62",
                    "tab" => "61",
                    "up" => "19",
                    "down" => "20",
                    "left" => "21",
                    "right" => "22",
                    _ => bail!("Unsupported Android key"),
                };
                run("adb", &["shell", "input", "keyevent", code]).await?;
            }
            "computer.text" | "computer.press" => {
                let text = cmd["text"]
                    .as_str()
                    .or_else(|| cmd["character"].as_str())
                    .context("Missing Android text")?;
                run("adb", &["shell", "input", "text", &text_argument(text)?]).await?;
            }
            "computer.release" => {}
            _ => bail!("Unsupported Android command: {kind}"),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn adb_input_is_one_literal_shell_argument() -> Result<()> {
        assert_eq!(text_argument("isn't $5")?, "'isn'\\''t%s$5'");
        assert!(text_argument("line\nbreak").is_err());
        assert!(text_argument("é").is_err());
        Ok(())
    }
}
