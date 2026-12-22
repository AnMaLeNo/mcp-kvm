//! From text and key names to key positions.
use std::fmt;

use clap::ValueEnum;
use kvm_protocol::command::Stroke;
use kvm_protocol::hid::{KeyboardReport, mods};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::layouts::{self, Flavour, Keys};
use crate::{Error, Result};

/// A keyboard layout, as chosen on the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
pub enum LayoutName {
    /// QWERTY
    Us,
    /// AZERTY
    Fr,
}

/// What the target runs, as far as typing goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
pub enum TargetOs {
    Windows,
    Linux,
    Macos,
    /// Firmware setup, boot loader, installer, any other system
    Other,
}

impl fmt::Display for LayoutName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Us => "us",
            Self::Fr => "fr",
        })
    }
}

impl fmt::Display for TargetOs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Windows => "windows",
            Self::Linux => "linux",
            Self::Macos => "macos",
            Self::Other => "other",
        })
    }
}

/// How to type a stretch of text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Typing {
    Strokes(Vec<Stroke>),
    /// A character missing from the layout, which Windows takes as its number
    /// typed on the keypad with Alt held.
    AltCode(u8),
}

pub struct Keyboard {
    pub layout: LayoutName,
    pub target_os: TargetOs,
    keys: Keys,
}

/// With one of these held, a key stands for itself: Ctrl+C is Ctrl and the key
/// of C, not Ctrl+Shift+C, and Ctrl+1 is the key of 1 even where 1 needs Shift.
const SHORTCUT: u8 = mods::CTRL | mods::RIGHT_CTRL | mods::ALT | mods::GUI | mods::RIGHT_GUI;

impl Keyboard {
    pub fn new(layout: LayoutName, target_os: TargetOs) -> Self {
        let flavour = match target_os {
            TargetOs::Windows => Flavour::Windows,
            TargetOs::Linux => Flavour::Linux,
            TargetOs::Macos => Flavour::Mac,
            TargetOs::Other => Flavour::Other,
        };
        let keys = match layout {
            LayoutName::Us => layouts::us(flavour),
            LayoutName::Fr => layouts::fr(flavour),
        };
        Self { layout, target_os, keys }
    }

    /// How to type a text, or which of its characters this keyboard does not have.
    pub fn typing(&self, text: &str) -> Result<Vec<Typing>> {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let mut plan: Vec<Typing> = Vec::new();
        let mut missing: Vec<char> = Vec::new();
        for c in compose(&text) {
            match self.keys.get(&c) {
                Some(strokes) => match plan.last_mut() {
                    Some(Typing::Strokes(run)) => run.extend(strokes),
                    _ => plan.push(Typing::Strokes(strokes.clone())),
                },
                None => match windows_1252(c).filter(|_| self.target_os == TargetOs::Windows) {
                    Some(code) => plan.push(Typing::AltCode(code)),
                    None if missing.contains(&c) => {}
                    None => missing.push(c),
                },
            }
        }
        if missing.is_empty() {
            return Ok(plan);
        }
        let list: Vec<String> = missing.iter().map(|c| format!("{c:?}")).collect();
        Err(Error::Invalid(format!(
            "nothing was typed: the {} layout on {} has no key for {}",
            self.layout,
            self.target_os,
            list.join(" ")
        )))
    }

    /// Reads "ctrl+shift+esc", "é" or "f5" as the keys to hold together.
    pub fn combination(&self, text: &str) -> Result<KeyboardReport> {
        let mut parts: Vec<&str> = match text.trim() {
            "" if text.contains(' ') => vec!["space"],
            trimmed => trimmed.split('+').map(str::trim).collect(),
        };
        // "ctrl++" is Ctrl and the plus key: it splits into "ctrl", "", "".
        if parts.contains(&"") {
            parts.retain(|part| !part.is_empty());
            parts.push("+");
        }
        let mut report = KeyboardReport::default();
        let mut keys = Vec::new();
        let mut characters = Vec::new();
        for part in parts {
            let name = part.to_lowercase();
            let mut chars = part.chars();
            if let Some(bits) = modifier(&name) {
                report.mods |= bits;
            } else if let Some(key) = named_key(&name) {
                keys.push(key);
            } else if let (Some(c), None) = (chars.next(), chars.next()) {
                characters.push(c);
            } else {
                return Err(Error::Invalid(format!(
                    "unknown key {part:?} in {text:?}: a key is a character or one of {KEY_NAMES}"
                )));
            }
        }
        let shortcut = report.mods & SHORTCUT != 0;
        for c in characters {
            let c = if shortcut { c.to_lowercase().next().unwrap_or(c) } else { c };
            let strokes = self.keys.get(&c).ok_or_else(|| {
                Error::Invalid(format!("the {} layout on {} has no key for {c:?}", self.layout, self.target_os))
            })?;
            let [stroke] = strokes[..] else {
                return Err(Error::Invalid(format!(
                    "{c:?} takes two keys one after the other on the {} layout: use `type_text`",
                    self.layout
                )));
            };
            if !(shortcut && c.is_ascii_digit()) {
                report.mods |= stroke.mods;
            }
            keys.push(stroke.key);
        }
        if keys.len() > report.keys.len() {
            return Err(Error::Invalid(format!("more than 6 keys held at once in {text:?}")));
        }
        report.keys[..keys.len()].copy_from_slice(&keys);
        Ok(report)
    }
}

pub fn modifier(name: &str) -> Option<u8> {
    Some(match name {
        "ctrl" | "control" | "lctrl" => mods::CTRL,
        "shift" | "lshift" => mods::SHIFT,
        "alt" | "lalt" | "option" | "opt" => mods::ALT,
        "win" | "windows" | "super" | "meta" | "gui" | "cmd" | "command" => mods::GUI,
        "rctrl" => mods::RIGHT_CTRL,
        "rshift" => mods::RIGHT_SHIFT,
        "altgr" | "ralt" => mods::RIGHT_ALT,
        "rwin" | "rcmd" => mods::RIGHT_GUI,
        _ => return None,
    })
}

const KEY_NAMES: &str = "enter, esc, tab, space, backspace, delete, insert, home, end, pageup, pagedown, up, down, \
                         left, right, f1 to f24, capslock, numlock, scrolllock, printscreen, pause, menu, ctrl, \
                         shift, alt, altgr, win";

/// Keys that are where they are whatever the layout.
fn named_key(name: &str) -> Option<u8> {
    if let Some(n) = name.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()) {
        return match n {
            1..=12 => Some(0x39 + n),
            13..=24 => Some(0x5b + n),
            _ => None,
        };
    }
    Some(match name {
        "enter" | "return" => 0x28,
        "esc" | "escape" => 0x29,
        "backspace" => 0x2a,
        "tab" => 0x2b,
        "space" => 0x2c,
        "capslock" => CAPS_LOCK,
        "printscreen" | "prtsc" => 0x46,
        "scrolllock" => 0x47,
        "pause" => 0x48,
        "insert" | "ins" => 0x49,
        "home" => 0x4a,
        "pageup" | "pgup" => 0x4b,
        "delete" | "del" => 0x4c,
        "end" => 0x4d,
        "pagedown" | "pgdn" => 0x4e,
        "right" => 0x4f,
        "left" => 0x50,
        "down" => 0x51,
        "up" => 0x52,
        "numlock" => NUM_LOCK,
        "menu" | "apps" => 0x65,
        _ => return None,
    })
}

pub const CAPS_LOCK: u8 = 0x39;
pub const NUM_LOCK: u8 = 0x53;

/// The key of a digit on the keypad.
pub fn keypad(digit: u8) -> u8 {
    if digit == 0 { 0x62 } else { 0x58 + digit }
}

/// Characters in one piece: "e" followed by a separate accent, as some programs
/// write it, is the same letter as "é".
fn compose(text: &str) -> impl Iterator<Item = char> {
    use unicode_normalization::UnicodeNormalization;
    text.nfc()
}

/// The number of a character in the code page that Windows' Alt codes use.
fn windows_1252(c: char) -> Option<u8> {
    const HIGH: [char; 32] = [
        '€', '\0', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\0', 'Ž', '\0', //
        '\0', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\0', 'ž', 'Ÿ',
    ];
    match c {
        '\u{a0}'..='\u{ff}' => Some(c as u8),
        '\0' => None,
        _ => HIGH.iter().position(|h| *h == c).map(|i| 0x80 + i as u8),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_protocol::hid::mods::*;

    fn held(layout: LayoutName, os: TargetOs, keys: &str) -> (u8, Vec<u8>) {
        let report = Keyboard::new(layout, os).combination(keys).unwrap_or_else(|e| panic!("{keys}: {e}"));
        (report.mods, report.keys.into_iter().filter(|k| *k != 0).collect())
    }

    #[test]
    fn combinations_are_read_as_a_person_writes_them() {
        let us = |keys| held(LayoutName::Us, TargetOs::Windows, keys);
        assert_eq!(us("ctrl+c"), (CTRL, vec![0x06]));
        assert_eq!(us("Ctrl + C"), (CTRL, vec![0x06]), "a capital in a shortcut does not mean Shift");
        assert_eq!(us("ctrl+shift+c"), (CTRL | SHIFT, vec![0x06]));
        assert_eq!(us("C"), (SHIFT, vec![0x06]));
        assert_eq!(us("ctrl+shift+esc"), (CTRL | SHIFT, vec![0x29]));
        assert_eq!(us("win+r"), (GUI, vec![0x15]));
        assert_eq!(us("ctrl++"), (CTRL | SHIFT, vec![0x2e]));
        assert_eq!(us("+"), (SHIFT, vec![0x2e]));
        assert_eq!(us(" "), (0, vec![0x2c]), "a space is the space bar");
        assert_eq!(us("shift"), (SHIFT, vec![]));
        assert_eq!(us("f12"), (0, vec![0x45]));
        assert_eq!(us("F13"), (0, vec![0x68]));
        assert_eq!(us("alt+f4"), (ALT, vec![0x3d]));
    }

    #[test]
    fn combinations_follow_the_layout() {
        let fr = |keys| held(LayoutName::Fr, TargetOs::Windows, keys);
        assert_eq!(fr("ctrl+a"), (CTRL, vec![0x14]));
        assert_eq!(fr("ctrl+1"), (CTRL, vec![0x1e]), "the key of 1, without the Shift it takes to type a 1");
        assert_eq!(fr("1"), (SHIFT, vec![0x1e]));
        assert_eq!(fr("shift+1"), (SHIFT, vec![0x1e]));
        assert_eq!(fr("@"), (RIGHT_ALT, vec![0x27]));
        assert_eq!(fr("ctrl+/"), (CTRL | SHIFT, vec![0x37]));
        assert_eq!(held(LayoutName::Fr, TargetOs::Macos, "cmd+shift+4"), (GUI | SHIFT, vec![0x21]));
    }

    #[test]
    fn wrong_combinations_say_what_is_wrong() {
        let keyboard = Keyboard::new(LayoutName::Fr, TargetOs::Windows);
        for (keys, why) in [
            ("ctrl+foo", "unknown key \"foo\""),
            ("ê", "use `type_text`"),
            ("ctrl+字", "has no key for '字'"),
            ("a+b+c+d+e+f+g", "more than 6 keys"),
            ("f25", "unknown key \"f25\""),
        ] {
            let error = keyboard.combination(keys).unwrap_err().to_string();
            assert!(error.contains(why), "{keys}: {error}");
        }
    }

    #[test]
    fn text_is_cut_where_an_alt_code_is_needed() {
        let keyboard = Keyboard::new(LayoutName::Fr, TargetOs::Windows);
        let plan = keyboard.typing("aÉb\r\n").unwrap();
        let strokes = |s: &[(u8, u8)]| Typing::Strokes(s.iter().map(|&(m, k)| Stroke::new(m, k)).collect());
        assert_eq!(plan, [strokes(&[(0, 0x14)]), Typing::AltCode(0xc9), strokes(&[(0, 0x05), (0, 0x28)])]);
        assert_eq!(keyboard.typing("’").unwrap(), [Typing::AltCode(0x92)]);
        // An accent written apart from its letter.
        assert_eq!(keyboard.typing("e\u{301}").unwrap(), keyboard.typing("é").unwrap());
        assert_eq!(keyboard.typing("").unwrap(), []);
    }

    #[test]
    fn a_text_that_cannot_be_typed_is_refused_whole() {
        let error = Keyboard::new(LayoutName::Us, TargetOs::Linux).typing("a→é→").unwrap_err().to_string();
        assert_eq!(error, "nothing was typed: the us layout on linux has no key for '→' 'é'");
        assert!(Keyboard::new(LayoutName::Us, TargetOs::Windows).typing("é").is_ok());
    }

    #[test]
    fn keypad_digits() {
        assert_eq!([0, 1, 9].map(keypad), [0x62, 0x59, 0x61]);
    }
}
