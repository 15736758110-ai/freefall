//! Key names in computer commands refer to the advertised US keyboard.
use anyhow::{Result, bail};

pub fn button(name: &str) -> Result<u32> {
    match name {
        "left" => Ok(272),
        "right" => Ok(273),
        "middle" => Ok(274),
        _ => bail!("Unknown pointer button: {name}"),
    }
}

pub fn modifier(name: &str) -> Result<(&'static str, u32, u32)> {
    Ok(match name {
        "shift" => ("shift", 42, 1),
        "right_shift" => ("shift", 54, 1),
        "ctrl" | "control" | "cmd" | "command" => ("ctrl", 29, 4),
        "right_ctrl" | "right_control" => ("ctrl", 97, 4),
        "alt" | "option" => ("alt", 56, 8),
        "right_alt" | "right_option" => ("alt", 100, 8),
        "super" | "meta" | "logo" => ("logo", 125, 64),
        _ => bail!("Unknown modifier: {name}"),
    })
}

pub fn mask(mods: &[String]) -> Result<u32> {
    mods.iter()
        .try_fold(0, |mask, name| Ok(mask | modifier(name)?.2))
}

pub fn codes(mods: &[String]) -> Result<Vec<u32>> {
    mods.iter().map(|m| Ok(modifier(m)?.1)).collect()
}

pub fn key(name: &str) -> Option<(u32, bool)> {
    if name.len() == 1 {
        let ch = name.as_bytes()[0];
        for (first, base, shift) in [
            (2, "1234567890-=", "!@#$%^&*()_+"),
            (16, "qwertyuiop[]", "QWERTYUIOP{}"),
            (30, "asdfghjkl;'", "ASDFGHJKL:\""),
            (41, "\x60", "~"),
            (43, "\\zxcvbnm,./", "|ZXCVBNM<>?"),
        ] {
            for (shifted, keys) in [(false, base), (true, shift)] {
                if let Some(index) = keys.as_bytes().iter().position(|&c| c == ch) {
                    return Some((first + index as u32, shifted));
                }
            }
        }
    }
    let lower = name.to_ascii_lowercase();
    let code = match lower.as_str() {
        "escape" | "esc" => 1,
        "minus" => 12,
        "equal" => 13,
        "backspace" => 14,
        "tab" | "\t" => 15,
        "left_bracket" => 26,
        "right_bracket" => 27,
        "enter" | "return" | "\r" | "\n" => 28,
        "semicolon" => 39,
        "apostrophe" => 40,
        "grave" => 41,
        "backslash" => 43,
        "comma" => 51,
        "period" => 52,
        "slash" => 53,
        "space" | " " => 57,
        "f11" => 87,
        "f12" => 88,
        "home" => 102,
        "up" => 103,
        "pageup" | "page_up" => 104,
        "left" => 105,
        "right" => 106,
        "end" => 107,
        "down" => 108,
        "pagedown" | "page_down" => 109,
        "delete" => 111,
        name if name.starts_with('f') => {
            let n = name[1..].parse::<u32>().ok()?;
            if !(1..=10).contains(&n) {
                return None;
            }
            58 + n
        }
        _ => modifier(&lower).ok()?.1,
    };
    Some((code, false))
}

pub fn wtype_key(key: &str) -> String {
    let lower = key.to_ascii_lowercase();
    match lower.as_str() {
        "enter" | "return" | "\n" | "\r" => "Return".into(),
        "esc" => "Escape".into(),
        "backspace" => "BackSpace".into(),
        "pageup" | "page_up" => "Page_Up".into(),
        "pagedown" | "page_down" => "Page_Down".into(),
        "space" | " " => "space".into(),
        "\t" => "Tab".into(),
        _ if lower.len() > 1 && lower.is_ascii() => lower[..1].to_ascii_uppercase() + &lower[1..],
        _ => lower,
    }
}

pub fn scroll(cmd: &serde_json::Value) -> (i32, i32) {
    let axis = |fields: &[&str]| ticks(fields.iter().find_map(|k| cmd[*k].as_f64()).unwrap_or(0.0));
    (axis(&["dx", "delta_x"]), axis(&["dy", "delta_y", "y"]))
}

fn ticks(distance: f64) -> i32 {
    if distance == 0.0 {
        return 0;
    }
    distance.signum() as i32 * (distance.abs() / 40.0).round_ties_even().clamp(1.0, 10.0) as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn us_shifted_characters_and_mac_shortcuts() -> Result<()> {
        assert_eq!(key("*"), Some((9, true)));
        assert_eq!(key("L"), Some((38, true)));
        assert_eq!(key("l"), Some((38, false)));
        assert_eq!(key("/"), Some((53, false)));
        assert_eq!(key(":"), Some((39, true)));
        assert_eq!(key("F10"), Some((68, false)));
        assert_eq!(key("é"), None);
        assert_eq!(mask(&["shift".into(), "cmd".into()])?, 5);
        assert_eq!(codes(&["command".into(), "option".into()])?, [29, 56]);
        assert!(mask(&["delete".into()]).is_err());
        assert_eq!((ticks(-240.0), ticks(0.0), ticks(480.0)), (-6, 0, 10));
        Ok(())
    }
}
