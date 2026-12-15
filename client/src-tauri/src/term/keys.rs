//! Keys pressed in the terminal, as the messages the host takes from the
//! viewer page: `kd`/`ku` with a key's code (as a browser names it), or `tx`
//! with typed text.
//!
//! A terminal reports keys, not key presses and releases (most can't say when
//! a key goes up), so every key is a tap: down, then straight away up. Plain
//! typing goes as text, which gets the right characters whatever either
//! side's keyboard layout. Anything with Ctrl or Alt held, and keys that
//! aren't characters, go as key codes with the modifiers around them.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use serde_json::{Value, json};

/// The browser code for a character's key on a US keyboard.
fn char_code(c: char) -> Option<String> {
    let lower = c.to_ascii_lowercase();
    Some(match lower {
        'a'..='z' => format!("Key{}", lower.to_ascii_uppercase()),
        '0'..='9' => format!("Digit{lower}"),
        ' ' => "Space".into(),
        '-' | '_' => "Minus".into(),
        '=' | '+' => "Equal".into(),
        '[' | '{' => "BracketLeft".into(),
        ']' | '}' => "BracketRight".into(),
        '\\' | '|' => "Backslash".into(),
        ';' | ':' => "Semicolon".into(),
        '\'' | '"' => "Quote".into(),
        ',' | '<' => "Comma".into(),
        '.' | '>' => "Period".into(),
        '/' | '?' => "Slash".into(),
        '`' | '~' => "Backquote".into(),
        _ => return None,
    })
}

fn key_code(code: KeyCode) -> Option<String> {
    Some(match code {
        KeyCode::Enter => "Enter".into(),
        KeyCode::Backspace => "Backspace".into(),
        KeyCode::Tab | KeyCode::BackTab => "Tab".into(),
        KeyCode::Esc => "Escape".into(),
        KeyCode::Left => "ArrowLeft".into(),
        KeyCode::Right => "ArrowRight".into(),
        KeyCode::Up => "ArrowUp".into(),
        KeyCode::Down => "ArrowDown".into(),
        KeyCode::Home => "Home".into(),
        KeyCode::End => "End".into(),
        KeyCode::PageUp => "PageUp".into(),
        KeyCode::PageDown => "PageDown".into(),
        KeyCode::Insert => "Insert".into(),
        KeyCode::Delete => "Delete".into(),
        KeyCode::F(n) if (1..=12).contains(&n) => format!("F{n}"),
        KeyCode::Char(c) => return char_code(c),
        _ => return None,
    })
}

/// The messages for one key from the terminal (empty if it means nothing to
/// the host, or is a release).
pub fn messages(key: KeyEvent) -> Vec<Value> {
    if key.kind == KeyEventKind::Release {
        return Vec::new();
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT) || key.code == KeyCode::BackTab;
    // Typing: the character itself, whatever the keyboard layouts.
    if let KeyCode::Char(c) = key.code
        && !ctrl
        && !alt
    {
        return vec![json!({ "t": "tx", "s": c.to_string() })];
    }
    let Some(code) = key_code(key.code) else { return Vec::new() };
    let mut mods = Vec::new();
    if ctrl {
        mods.push("ControlLeft");
    }
    if alt {
        mods.push("AltLeft");
    }
    // Shift matters for keys that aren't characters (Shift+Tab, Shift+arrows)
    // and with Ctrl (Ctrl+Shift+Esc); a shifted character already says it.
    let shifted_char = matches!(key.code, KeyCode::Char(c) if c.is_ascii_uppercase() || !c.is_ascii_alphanumeric());
    if shift && !(shifted_char && !ctrl) {
        mods.push("ShiftLeft");
    }
    let mut out: Vec<Value> = mods.iter().map(|m| json!({ "t": "kd", "code": m })).collect();
    out.push(json!({ "t": "kd", "code": code }));
    out.push(json!({ "t": "ku", "code": code }));
    out.extend(mods.iter().rev().map(|m| json!({ "t": "ku", "code": m })));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn codes(messages: &[Value]) -> Vec<String> {
        messages.iter().map(|m| format!("{}:{}", m["t"].as_str().unwrap(), m["code"].as_str().or(m["s"].as_str()).unwrap())).collect()
    }

    #[test]
    fn typing_goes_as_text() {
        assert_eq!(codes(&messages(key(KeyCode::Char('é'), KeyModifiers::NONE))), ["tx:é"]);
        assert_eq!(codes(&messages(key(KeyCode::Char('A'), KeyModifiers::SHIFT))), ["tx:A"]);
    }

    #[test]
    fn ctrl_c_is_a_key_combination() {
        assert_eq!(
            codes(&messages(key(KeyCode::Char('c'), KeyModifiers::CONTROL))),
            ["kd:ControlLeft", "kd:KeyC", "ku:KeyC", "ku:ControlLeft"]
        );
    }

    #[test]
    fn shift_counts_for_keys_that_are_not_characters() {
        assert_eq!(codes(&messages(key(KeyCode::BackTab, KeyModifiers::SHIFT))), ["kd:ShiftLeft", "kd:Tab", "ku:Tab", "ku:ShiftLeft"]);
        assert_eq!(codes(&messages(key(KeyCode::Enter, KeyModifiers::NONE))), ["kd:Enter", "ku:Enter"]);
        assert_eq!(codes(&messages(key(KeyCode::F(5), KeyModifiers::NONE))), ["kd:F5", "ku:F5"]);
    }

    #[test]
    fn releases_and_unknown_keys_send_nothing() {
        let mut up = key(KeyCode::Enter, KeyModifiers::NONE);
        up.kind = KeyEventKind::Release;
        assert!(messages(up).is_empty());
        assert!(messages(key(KeyCode::CapsLock, KeyModifiers::NONE)).is_empty());
    }
}
