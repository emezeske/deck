//! Translating a client's key presses for each kind of surface: the bytes a
//! terminal program expects, and Neovim's key notation.

use deck_protocol::Key;

/// The bytes a key sends to a terminal program, or `None` for a key that
/// sends nothing (a bare modifier, an unknown name).
///
/// `application_cursor` is the terminal's DECCKM mode, in which unmodified
/// arrows and Home/End send `ESC O` instead of `ESC [`.
pub(crate) fn terminal_bytes(key: &Key, application_cursor: bool) -> Option<Vec<u8>> {
    // xterm's modifier parameter: 1 plus a bit for each modifier.
    let modifier = 1 + u8::from(key.shift) + 2 * u8::from(key.alt) + 4 * u8::from(key.control);
    let cursor_key = |letter: char| {
        if modifier > 1 {
            format!("\x1b[1;{modifier}{letter}").into_bytes()
        } else if application_cursor {
            format!("\x1bO{letter}").into_bytes()
        } else {
            format!("\x1b[{letter}").into_bytes()
        }
    };
    let tilde_key = |number: u8| {
        if modifier > 1 {
            format!("\x1b[{number};{modifier}~").into_bytes()
        } else {
            format!("\x1b[{number}~").into_bytes()
        }
    };
    let bytes = match key.name.as_str() {
        "enter" => with_alt(key, b"\r"),
        "tab" if key.shift => b"\x1b[Z".to_vec(),
        "tab" => with_alt(key, b"\t"),
        "escape" => b"\x1b".to_vec(),
        "backspace" if key.control => with_alt(key, b"\x08"),
        "backspace" => with_alt(key, b"\x7f"),
        "space" if key.control => with_alt(key, b"\0"),
        "up" => cursor_key('A'),
        "down" => cursor_key('B'),
        "right" => cursor_key('C'),
        "left" => cursor_key('D'),
        "home" => cursor_key('H'),
        "end" => cursor_key('F'),
        "insert" => tilde_key(2),
        "delete" => tilde_key(3),
        "pageup" => tilde_key(5),
        "pagedown" => tilde_key(6),
        "f1" => function_key(modifier, 'P'),
        "f2" => function_key(modifier, 'Q'),
        "f3" => function_key(modifier, 'R'),
        "f4" => function_key(modifier, 'S'),
        "f5" => tilde_key(15),
        "f6" => tilde_key(17),
        "f7" => tilde_key(18),
        "f8" => tilde_key(19),
        "f9" => tilde_key(20),
        "f10" => tilde_key(21),
        "f11" => tilde_key(23),
        "f12" => tilde_key(24),
        _ => return character_bytes(key),
    };
    Some(bytes)
}

fn function_key(modifier: u8, letter: char) -> Vec<u8> {
    if modifier > 1 {
        format!("\x1b[1;{modifier}{letter}").into_bytes()
    } else {
        format!("\x1bO{letter}").into_bytes()
    }
}

/// Alt sends ESC before the key's own bytes.
fn with_alt(key: &Key, bytes: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(bytes.len() + 1);
    if key.alt {
        output.push(0x1b);
    }
    output.extend_from_slice(bytes);
    output
}

fn character_bytes(key: &Key) -> Option<Vec<u8>> {
    if key.control {
        let mut characters = key.name.chars();
        let (Some(character), None) = (characters.next(), characters.next()) else {
            return None;
        };
        let control = match character.to_ascii_lowercase() {
            letter @ 'a'..='z' => letter as u8 - b'a' + 1,
            '@' | '2' => 0,
            '[' | '3' => 0x1b,
            '\\' | '4' => 0x1c,
            ']' | '5' => 0x1d,
            '^' | '6' => 0x1e,
            '_' | '-' | '7' => 0x1f,
            _ => return None,
        };
        return Some(with_alt(key, &[control]));
    }
    let text = key.text.as_deref().filter(|text| !text.is_empty())?;
    Some(with_alt(key, text.as_bytes()))
}

/// A key in Neovim's notation, for `nvim_input`, or `None` for a key Neovim
/// has no name for.
pub(crate) fn neovim_input(key: &Key) -> Option<String> {
    let special = match key.name.as_str() {
        "enter" => Some("CR"),
        "escape" => Some("Esc"),
        "backspace" => Some("BS"),
        "tab" => Some("Tab"),
        "space" => Some("Space"),
        "delete" => Some("Del"),
        "insert" => Some("Insert"),
        "up" => Some("Up"),
        "down" => Some("Down"),
        "left" => Some("Left"),
        "right" => Some("Right"),
        "home" => Some("Home"),
        "end" => Some("End"),
        "pageup" => Some("PageUp"),
        "pagedown" => Some("PageDown"),
        _ => None,
    };
    let mut prefix = String::new();
    if key.control {
        prefix.push_str("C-");
    }
    if key.alt {
        prefix.push_str("M-");
    }
    if key.platform {
        prefix.push_str("D-");
    }
    if let Some(special) = special {
        if key.shift {
            prefix.push_str("S-");
        }
        return Some(format!("<{prefix}{special}>"));
    }
    if is_function_key(&key.name) {
        if key.shift {
            prefix.push_str("S-");
        }
        return Some(format!("<{prefix}{}>", key.name.to_uppercase()));
    }
    if prefix.is_empty() {
        let text = key.text.as_deref().filter(|text| !text.is_empty())?;
        // "<" starts a key name in the notation, so a typed one is escaped.
        return Some(text.replace('<', "<lt>"));
    }
    // With a modifier, the key's own name, which is what Neovim maps on
    // (Ctrl+Shift+A is <C-S-a>, never the typed text).
    let mut characters = key.name.chars();
    let (Some(character), None) = (characters.next(), characters.next()) else {
        return None;
    };
    if key.shift {
        prefix.push_str("S-");
    }
    let name = if character == '<' {
        "lt".to_owned()
    } else {
        character.to_string()
    };
    Some(format!("<{prefix}{name}>"))
}

fn is_function_key(name: &str) -> bool {
    name.strip_prefix('f')
        .and_then(|number| number.parse::<u8>().ok())
        .is_some_and(|number| (1..=35).contains(&number))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str, text: Option<&str>) -> Key {
        Key {
            name: name.to_owned(),
            text: text.map(str::to_owned),
            control: false,
            alt: false,
            shift: false,
            platform: false,
        }
    }

    #[test]
    fn terminal_bytes_for_common_keys() {
        assert_eq!(
            terminal_bytes(&key("a", Some("a")), false),
            Some(b"a".to_vec())
        );
        assert_eq!(
            terminal_bytes(&key("enter", None), false),
            Some(b"\r".to_vec())
        );
        assert_eq!(
            terminal_bytes(&key("up", None), false),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            terminal_bytes(&key("up", None), true),
            Some(b"\x1bOA".to_vec())
        );
        let control_c = Key {
            control: true,
            ..key("c", None)
        };
        assert_eq!(terminal_bytes(&control_c, false), Some(vec![3]));
        let control_left = Key {
            control: true,
            ..key("left", None)
        };
        assert_eq!(
            terminal_bytes(&control_left, true),
            Some(b"\x1b[1;5D".to_vec())
        );
        let shift_tab = Key {
            shift: true,
            ..key("tab", None)
        };
        assert_eq!(terminal_bytes(&shift_tab, false), Some(b"\x1b[Z".to_vec()));
        assert_eq!(terminal_bytes(&key("shift", None), false), None);
    }

    #[test]
    fn neovim_input_for_common_keys() {
        assert_eq!(neovim_input(&key("a", Some("a"))), Some("a".to_owned()));
        assert_eq!(neovim_input(&key(",", Some("<"))), Some("<lt>".to_owned()));
        assert_eq!(neovim_input(&key("escape", None)), Some("<Esc>".to_owned()));
        let control_w = Key {
            control: true,
            ..key("w", None)
        };
        assert_eq!(neovim_input(&control_w), Some("<C-w>".to_owned()));
        let shift_f5 = Key {
            shift: true,
            ..key("f5", None)
        };
        assert_eq!(neovim_input(&shift_f5), Some("<S-F5>".to_owned()));
        assert_eq!(neovim_input(&key("shift", None)), None);
    }
}
