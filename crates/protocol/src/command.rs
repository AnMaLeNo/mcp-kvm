//! The commands a board carries out, and its answers.
//!
//! A command is a line of text; its answer is one line: `ok`, `ok <data>` or
//! `err <reason>`. Both sides use these types, so what one writes the other reads.
use core::fmt::{self, Display};

use heapless::Vec;

use crate::hid::{KeyboardReport, POINTER_MAX};

/// Keystrokes in one `t` line.
pub const STROKES_MAX: usize = 128;
/// Bytes of a firmware image in one `fw data` line.
pub const CHUNK: usize = 256;
/// `err` reason when the target takes no input: nothing listens, or it is asleep.
pub const NOT_TAKEN: &str = "timeout";
/// Answer to a command sent again while it is still being carried out.
pub const WAIT: &str = "wait";

/// One key pressed and released, with the modifiers held meanwhile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Stroke {
    pub mods: u8,
    pub key: u8,
}

impl Stroke {
    pub const fn new(mods: u8, key: u8) -> Self {
        Self { mods, key }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command<'a> {
    Ping,
    Info,
    /// Sends the text back, to try the link.
    Echo(&'a str),
    /// Sets the whole state of the keyboard.
    Keys(KeyboardReport),
    /// Types keystrokes one after the other.
    Type(Vec<Stroke, STROKES_MAX>),
    /// Sets the absolute pointer: buttons and position.
    Pointer {
        buttons: u8,
        x: u16,
        y: u16,
    },
    /// Moves the relative mouse and sets its buttons.
    Mouse {
        buttons: u8,
        dx: i8,
        dy: i8,
    },
    /// Turns the wheels, where the pointer is.
    Wheel {
        dy: i8,
        dx: i8,
    },
    /// Lets go of every key and button held.
    Release,
    /// Answered once the target has taken everything sent before.
    Sync,
    /// Bridge board only: checks its own end of the wire.
    SelfTest,
    /// A new firmware is coming: its size and its CRC-32.
    UpdateBegin {
        size: u32,
        crc: u32,
    },
    UpdateData {
        offset: u32,
        data: Vec<u8, CHUNK>,
    },
    /// The image is complete: checks it, and restarts on it.
    UpdateEnd,
    /// The firmware on trial stays: said by the server once it has heard it answer.
    UpdateKeep,
    Reboot,
    /// Restarts in the chip's own USB loader (the RPI-RP2 drive).
    Bootsel,
}

impl<'a> Command<'a> {
    pub fn parse(line: &'a str) -> Result<Self, &'static str> {
        let (name, rest) = line.trim().split_once(' ').unwrap_or((line.trim(), ""));
        let mut words = rest.split_ascii_whitespace();
        let command = match name {
            "ping" => Self::Ping,
            "info" => Self::Info,
            "echo" => return Ok(Self::Echo(rest)),
            "k" => {
                let mut report = KeyboardReport::default();
                if let Some(mods) = words.next() {
                    report.mods = hex8(mods).ok_or("bad mods")?;
                }
                for (i, word) in words.by_ref().enumerate() {
                    *report.keys.get_mut(i).ok_or("too many keys")? = hex8(word).ok_or("bad key")?;
                }
                Self::Keys(report)
            }
            "t" => {
                let mut strokes = Vec::new();
                for word in words.by_ref() {
                    let stroke = hex(word).filter(|_| word.len() == 4).ok_or("bad stroke")?;
                    strokes.push(Stroke::new((stroke >> 8) as u8, stroke as u8)).map_err(|_| "too many strokes")?;
                }
                if strokes.is_empty() {
                    return Err("no strokes");
                }
                Self::Type(strokes)
            }
            "p" => {
                let mut next = || words.next();
                let buttons = next().and_then(hex8).filter(|b| *b <= 0x1f);
                let mut axis = || next().and_then(|w| w.parse().ok()).filter(|v| *v <= POINTER_MAX);
                let (Some(buttons), Some(x), Some(y)) = (buttons, axis(), axis()) else {
                    return Err("usage: p buttons x y");
                };
                Self::Pointer { buttons, x, y }
            }
            "m" => {
                let buttons = words.next().and_then(hex8).filter(|b| *b <= 0x07);
                let (Some(buttons), Some(dx), Some(dy)) = (buttons, step(words.next()), step(words.next())) else {
                    return Err("usage: m buttons dx dy");
                };
                Self::Mouse { buttons, dx, dy }
            }
            "w" => {
                let dy = step(words.next()).ok_or("usage: w dy [dx]")?;
                let dx = match words.next() {
                    Some(word) => step(Some(word)).ok_or("bad dx")?,
                    None => 0,
                };
                Self::Wheel { dy, dx }
            }
            "r" => Self::Release,
            "sync" => Self::Sync,
            "selftest" => Self::SelfTest,
            "fw" => match words.next() {
                Some("begin") => {
                    let size = words.next().and_then(|w| w.parse().ok());
                    let crc = words.next().and_then(hex);
                    let (Some(size), Some(crc)) = (size, crc) else {
                        return Err("usage: fw begin size crc");
                    };
                    Self::UpdateBegin { size, crc }
                }
                Some("data") => {
                    let offset = words.next().and_then(hex).ok_or("bad offset")?;
                    let digits = words.next().filter(|w| w.len() % 2 == 0).ok_or("bad data")?;
                    let mut data = Vec::new();
                    for pair in digits.as_bytes().chunks(2) {
                        let byte = core::str::from_utf8(pair).ok().and_then(hex8).ok_or("bad data")?;
                        data.push(byte).map_err(|_| "too much data")?;
                    }
                    Self::UpdateData { offset, data }
                }
                Some("end") => Self::UpdateEnd,
                Some("keep") => Self::UpdateKeep,
                _ => return Err("usage: fw begin|data|end|keep"),
            },
            "reboot" => Self::Reboot,
            "bootsel" => Self::Bootsel,
            _ => return Err("unknown command"),
        };
        if words.next().is_some() { Err("too many words") } else { Ok(command) }
    }

    /// The command itself, without what it carries: for messages.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Ping => "ping",
            Self::Info => "info",
            Self::Echo(_) => "echo",
            Self::Keys(_) => "k",
            Self::Type(_) => "t",
            Self::Pointer { .. } => "p",
            Self::Mouse { .. } => "m",
            Self::Wheel { .. } => "w",
            Self::Release => "r",
            Self::Sync => "sync",
            Self::SelfTest => "selftest",
            Self::UpdateBegin { .. } | Self::UpdateData { .. } | Self::UpdateEnd | Self::UpdateKeep => "fw",
            Self::Reboot => "reboot",
            Self::Bootsel => "bootsel",
        }
    }
}

/// Hexadecimal digits only: Rust would also accept a leading plus.
fn hex(word: &str) -> Option<u32> {
    word.bytes().all(|b| b.is_ascii_hexdigit()).then(|| u32::from_str_radix(word, 16).ok()).flatten()
}

fn hex8(word: &str) -> Option<u8> {
    hex(word).and_then(|v| v.try_into().ok())
}

fn step(word: Option<&str>) -> Option<i8> {
    word?.parse().ok().filter(|v| *v != i8::MIN)
}

impl Display for Command<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())?;
        match self {
            Self::Echo(text) => write!(f, " {text}"),
            Self::Keys(report) => {
                let held = report.keys.iter().rposition(|k| *k != 0).map_or(0, |last| last + 1);
                if report.mods != 0 || held != 0 {
                    write!(f, " {:02x}", report.mods)?;
                }
                report.keys[..held].iter().try_for_each(|key| write!(f, " {key:02x}"))
            }
            Self::Type(strokes) => strokes.iter().try_for_each(|s| write!(f, " {:02x}{:02x}", s.mods, s.key)),
            Self::Pointer { buttons, x, y } => write!(f, " {buttons:x} {x} {y}"),
            Self::Mouse { buttons, dx, dy } => write!(f, " {buttons:x} {dx} {dy}"),
            Self::Wheel { dy, dx } => write!(f, " {dy} {dx}"),
            Self::UpdateBegin { size, crc } => write!(f, " begin {size} {crc:08x}"),
            Self::UpdateData { offset, data } => {
                write!(f, " data {offset:x} ")?;
                data.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
            }
            Self::UpdateEnd => f.write_str(" end"),
            Self::UpdateKeep => f.write_str(" keep"),
            _ => Ok(()),
        }
    }
}

/// How far the firmware running now is trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Trust {
    /// The server has kept it, or it came with the board.
    #[default]
    Confirmed,
    /// Just installed: unless the server keeps it within a minute, the board goes back to the previous one.
    Trial,
    /// The previous firmware, back because the last one installed was not kept.
    Reverted,
}

/// What `info` answers: the state of the target board, or of the bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Info<'a> {
    pub version: &'a str,
    /// The target has set the board up as a USB device.
    pub mounted: bool,
    pub suspended: bool,
    /// How many times it did: changes when the target restarts, or when its
    /// firmware hands over to an operating system.
    pub configurations: u32,
    /// The target asked the keyboard, the mouse, for the boot protocol.
    pub boot: (bool, bool),
    /// Lights of the keyboard: [`crate::hid::leds`].
    pub leds: u8,
    /// Reports the target has not taken yet: keyboard, pointer, mouse.
    pub waiting: (u16, u16, u16),
    pub uptime_ms: u64,
    pub trust: Trust,
    /// Bridge only: level of the wire, high at rest.
    pub wire: Option<bool>,
}

impl<'a> Info<'a> {
    /// Reads `key=value` pairs. Boards of earlier versions give fewer of them, or others.
    pub fn parse(text: &'a str) -> Option<Self> {
        let mut info = Self { version: "", ..Self::default() };
        for (key, value) in text.split_ascii_whitespace().filter_map(|pair| pair.split_once('=')) {
            let on = value == "1";
            match key {
                "ver" => info.version = value,
                "mounted" => info.mounted = on,
                "suspended" => info.suspended = on,
                "enum" => info.configurations = value.parse().ok()?,
                "boot" => info.boot = (value.starts_with('1'), value.ends_with('1')),
                "leds" => info.leds = hex8(value)?,
                "kq" => info.waiting.0 = value.parse().ok()?,
                "pq" => info.waiting.1 = value.parse().ok()?,
                "mq" => info.waiting.2 = value.parse().ok()?,
                "up" => info.uptime_ms = value.parse().ok()?,
                "wire" => info.wire = Some(on),
                "fw" => {
                    info.trust = match value {
                        "trial" => Trust::Trial,
                        "reverted" => Trust::Reverted,
                        _ => Trust::Confirmed,
                    }
                }
                _ => {}
            }
        }
        (!info.version.is_empty()).then_some(info)
    }

    /// Major version of the firmware; 0 for the boards of before the frames and the updates.
    pub fn major(&self) -> u32 {
        self.version.split('.').next().and_then(|v| v.parse().ok()).unwrap_or(0)
    }
}

impl Display for Info<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ver={}", self.version)?;
        if let Some(wire) = self.wire {
            write!(f, " wire={}", u8::from(wire))?;
        } else {
            let (kq, pq, mq) = self.waiting;
            write!(
                f,
                " mounted={} suspended={} enum={} boot={}{} leds={:02x} kq={kq} pq={pq} mq={mq}",
                u8::from(self.mounted),
                u8::from(self.suspended),
                self.configurations,
                u8::from(self.boot.0),
                u8::from(self.boot.1),
                self.leds,
            )?;
        }
        let trust = match self.trust {
            Trust::Confirmed => "confirmed",
            Trust::Trial => "trial",
            Trust::Reverted => "reverted",
        };
        write!(f, " up={} fw={trust}", self.uptime_ms)
    }
}

/// CRC-32 (the one of zip files) of a firmware image, given piece by piece: start from 0.
pub fn crc32(crc: u32, bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!crc, |mut crc, &byte| {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { crc >> 1 ^ 0xedb8_8320 } else { crc >> 1 };
        }
        crc
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_written_is_read_back() {
        let strokes = Vec::from_slice(&[Stroke::new(2, 4), Stroke::new(0, 0x2c)]).unwrap();
        for command in [
            Command::Ping,
            Command::Info,
            Command::Echo("a b  c"),
            Command::Keys(KeyboardReport::default()),
            Command::Keys(KeyboardReport { mods: 1, keys: [0; 6] }),
            Command::Keys(KeyboardReport { mods: 0, keys: [4, 5, 0, 0, 0, 0] }),
            Command::Type(strokes),
            Command::Pointer { buttons: 1, x: 0, y: 32767 },
            Command::Mouse { buttons: 4, dx: -127, dy: 127 },
            Command::Wheel { dy: -3, dx: 0 },
            Command::Release,
            Command::Sync,
            Command::SelfTest,
            Command::UpdateBegin { size: 70000, crc: 0xdead_beef },
            Command::UpdateData { offset: 0x1100, data: Vec::from_slice(&[0, 0xff, 0x5a]).unwrap() },
            Command::UpdateEnd,
            Command::UpdateKeep,
            Command::Reboot,
            Command::Bootsel,
        ] {
            let line = command.to_string();
            assert_eq!(Command::parse(&line).as_ref(), Ok(&command), "{line}");
        }
    }

    #[test]
    fn the_longest_commands_fit_a_line() {
        let data = Vec::from_slice(&[0xff; CHUNK]).unwrap();
        for command in [
            Command::UpdateData { offset: 0xffff_ffff, data },
            Command::Type((0..STROKES_MAX).map(|_| Stroke::new(0xff, 0xff)).collect()),
        ] {
            assert!(crate::frame::frame(0xffff, command).to_string().len() <= crate::LINE_MAX);
        }
    }

    #[test]
    fn refusals_say_why() {
        for (line, why) in [
            ("", "unknown command"),
            ("x", "unknown command"),
            ("k zz", "bad mods"),
            ("k 0 1 2 3 4 5 6 7", "too many keys"),
            ("t", "no strokes"),
            ("t 04", "bad stroke"),
            ("t +004", "bad stroke"),
            ("p 1 2", "usage: p buttons x y"),
            ("p 1 2 40000", "usage: p buttons x y"),
            ("m 0 -128 0", "usage: m buttons dx dy"),
            ("m 8 0 0", "usage: m buttons dx dy"),
            ("w", "usage: w dy [dx]"),
            ("sync now", "too many words"),
            ("fw data 0 123", "bad data"),
        ] {
            assert_eq!(Command::parse(line), Err(why), "{line}");
        }
    }

    #[test]
    fn info_of_every_firmware_is_understood() {
        let old = "ver=0.5.0 cdc=0 mounted=1 suspended=0 enum=3 boot=01 leds=02 kq=0 pq=1 mq=0 kms=6 up=1234 hang=0 soft=0 failsafe=0";
        let info = Info::parse(old).unwrap();
        assert_eq!((info.version, info.major(), info.mounted, info.configurations), ("0.5.0", 0, true, 3));
        assert_eq!((info.leds, info.boot, info.waiting, info.uptime_ms), (2, (false, true), (0, 1, 0), 1234));

        let new = Info { version: "1.0.0", trust: Trust::Trial, mounted: true, leds: 1, ..Info::default() };
        assert_eq!(Info::parse(&new.to_string()), Some(new));
        let bridge = Info { version: "1.0.0", wire: Some(true), ..Info::default() };
        assert_eq!(Info::parse(&bridge.to_string()), Some(bridge));
        assert_eq!(Info::parse("nonsense"), None);
    }

    #[test]
    fn crc32_is_the_usual_one_and_can_be_split() {
        assert_eq!(crc32(0, b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(crc32(0, b"1234"), b"56789"), 0xcbf4_3926);
    }
}
