//! A QEMU virtual machine as the target: real systems and real boot menus.
//!
//! QEMU is started by hand, with a USB keyboard, tablet and mouse, and two control
//! sockets: one for the input, one for the screen, which takes longer.
use std::io::{BufRead, BufReader, Error, Result, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kvm_protocol::hid::{KeyboardReport, MouseReport, PointerReport};
use mcp_kvm::capture::{Data, Frame, Source};
use mcp_kvm::picture::Rgb;
use serde_json::{Value, json};

use crate::board::Computer;

/// What QEMU calls the keys, from the first letter on, in the order of USB.
const KEYS: &str = "a b c d e f g h i j k l m n o p q r s t u v w x y z 1 2 3 4 5 6 7 8 9 0 ret esc backspace tab spc \
                    minus equal bracket_left bracket_right backslash backslash semicolon apostrophe grave_accent \
                    comma dot slash caps_lock f1 f2 f3 f4 f5 f6 f7 f8 f9 f10 f11 f12 print scroll_lock pause insert \
                    home pgup delete end pgdn right left down up num_lock kp_divide kp_multiply kp_subtract kp_add \
                    kp_enter kp_1 kp_2 kp_3 kp_4 kp_5 kp_6 kp_7 kp_8 kp_9 kp_0 kp_decimal less compose";
const FIRST_KEY: u8 = 4;
const MODIFIERS: [&str; 8] = ["ctrl", "shift", "alt", "meta_l", "ctrl_r", "shift_r", "alt_r", "meta_r"];
const BUTTONS: [&str; 3] = ["left", "right", "middle"];

/// A control socket of QEMU.
struct Control {
    to: UnixStream,
    from: BufReader<UnixStream>,
}

impl Control {
    fn open(path: &Path) -> Result<Self> {
        let to = UnixStream::connect(path)?;
        let mut control = Self { from: BufReader::new(to.try_clone()?), to };
        // It introduces itself first.
        control.from.read_line(&mut String::new())?;
        control.ask("qmp_capabilities", json!({}))?;
        Ok(control)
    }

    fn ask(&mut self, command: &str, arguments: Value) -> Result<Value> {
        let line = json!({ "execute": command, "arguments": arguments }).to_string();
        self.to.write_all(format!("{line}\n").as_bytes())?;
        loop {
            let mut line = String::new();
            if self.from.read_line(&mut line)? == 0 {
                return Err(Error::other("the virtual machine has stopped"));
            }
            let mut answer: Value = serde_json::from_str(&line).map_err(Error::other)?;
            if let Some(error) = answer.get("error") {
                return Err(Error::other(format!("{command}: {error}")));
            }
            // Anything else is an event.
            if let Some(result) = answer.get_mut("return") {
                return Ok(result.take());
            }
        }
    }
}

/// The virtual machine. Clones are the same one.
#[derive(Clone)]
pub struct Vm {
    input: Arc<Mutex<Control>>,
    screen: Arc<Mutex<Control>>,
    /// Where QEMU leaves its pictures.
    picture: PathBuf,
    keyboard: KeyboardReport,
    buttons: u8,
}

impl Vm {
    pub fn open(input: &Path, screen: &Path) -> Result<Self> {
        Ok(Self {
            input: Arc::new(Mutex::new(Control::open(input)?)),
            screen: Arc::new(Mutex::new(Control::open(screen)?)),
            picture: std::env::temp_dir().join(format!("kvm-bench-{}.ppm", std::process::id())),
            keyboard: KeyboardReport::default(),
            buttons: 0,
        })
    }

    fn send(&self, events: Vec<Value>) {
        if !events.is_empty() {
            let mut input = self.input.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(e) = input.ask("input-send-event", json!({ "events": events })) {
                eprintln!("virtual machine: {e}");
            }
        }
    }

    fn press_buttons(&mut self, buttons: u8, events: &mut Vec<Value>) {
        for (bit, name) in BUTTONS.iter().enumerate() {
            if (self.buttons ^ buttons) >> bit & 1 == 1 {
                let down = buttons >> bit & 1 == 1;
                events.push(json!({ "type": "btn", "data": { "down": down, "button": name } }));
            }
        }
        self.buttons = buttons;
    }

    fn photograph(&self) -> Result<Rgb> {
        let mut screen = self.screen.lock().unwrap_or_else(|e| e.into_inner());
        screen.ask("screendump", json!({ "filename": self.picture }))?;
        read_ppm(&std::fs::read(&self.picture)?).ok_or_else(|| Error::other("not the picture that was expected"))
    }
}

fn key_event(name: &str, down: bool) -> Value {
    json!({ "type": "key", "data": { "down": down, "key": { "type": "qcode", "data": name } } })
}

impl Computer for Vm {
    fn keyboard(&mut self, report: KeyboardReport) {
        let before = std::mem::replace(&mut self.keyboard, report);
        let name = |key: u8| KEYS.split_whitespace().nth(usize::from(key.checked_sub(FIRST_KEY)?));
        let gone = before.keys.iter().filter(|key| !report.keys.contains(key)).filter_map(|key| name(*key));
        let mut events: Vec<Value> = gone.map(|name| key_event(name, false)).collect();
        for (bit, name) in MODIFIERS.iter().enumerate() {
            if (before.mods ^ report.mods) >> bit & 1 == 1 {
                events.push(key_event(name, report.mods >> bit & 1 == 1));
            }
        }
        let new = report.keys.iter().filter(|key| !before.keys.contains(key)).filter_map(|key| name(*key));
        events.extend(new.map(|name| key_event(name, true)));
        self.send(events);
    }

    fn pointer(&mut self, report: PointerReport) {
        let axis = |axis: &str, value: u16| json!({ "type": "abs", "data": { "axis": axis, "value": value } });
        let mut events = vec![axis("x", report.x), axis("y", report.y)];
        self.press_buttons(report.buttons, &mut events);
        let wheels = [(report.wheel, "wheel-up", "wheel-down"), (report.pan, "wheel-right", "wheel-left")];
        for (notches, forward, back) in wheels {
            let button = if notches > 0 { forward } else { back };
            for _ in 0..notches.unsigned_abs() {
                events.extend(
                    [true, false].map(|down| json!({ "type": "btn", "data": { "down": down, "button": button } })),
                );
            }
        }
        self.send(events);
    }

    fn mouse(&mut self, report: MouseReport) {
        let axis = |axis: &str, value: i8| json!({ "type": "rel", "data": { "axis": axis, "value": value } });
        let moves = [("x", report.dx), ("y", report.dy)].into_iter().filter(|(_, value)| *value != 0);
        let mut events: Vec<Value> = moves.map(|(name, value)| axis(name, value)).collect();
        self.press_buttons(report.buttons, &mut events);
        self.send(events);
    }

    /// QEMU passes a key on every few milliseconds, and forgets those that come faster.
    fn key_time(&self) -> Duration {
        Duration::from_millis(12)
    }

    /// It adds up the moves that come faster, which no real board does.
    fn mouse_time(&self) -> Duration {
        Duration::from_millis(12)
    }
}

impl Source for Vm {
    fn is_present(&self) -> bool {
        true
    }

    fn stream(&self, deliver: &mut dyn FnMut(Frame) -> bool) -> mcp_kvm::Result<()> {
        loop {
            let at = Instant::now();
            // Compressed, as a dongle does it.
            let picture = self.photograph().map_err(|e| mcp_kvm::Error::Screen(e.to_string()))?;
            let file = picture.to_jpeg(85)?;
            if !deliver(Frame { at, data: Arc::new(Data::Jpeg(file)) }) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

/// `P6`, the width, the height and 255, each followed by one space or line; then the pixels.
fn read_ppm(file: &[u8]) -> Option<Rgb> {
    let mut parts = file.splitn(5, u8::is_ascii_whitespace);
    let mut word = || std::str::from_utf8(parts.next()?).ok();
    let (kind, width, height, most) = (word()?, word()?.parse().ok()?, word()?.parse().ok()?, word()?);
    let pixels = parts.next()?.to_vec();
    (kind == "P6" && most == "255" && pixels.len() == width * height * 3).then_some(Rgb { width, height, pixels })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_have_the_names_that_qemu_gives_them() {
        let name = |key: usize| KEYS.split_whitespace().nth(key - usize::from(FIRST_KEY)).unwrap();
        let some = [(0x04, "a"), (0x1e, "1"), (0x28, "ret"), (0x39, "caps_lock"), (0x3a, "f1"), (0x4c, "delete")];
        for (key, expected) in
            some.into_iter().chain([(0x53, "num_lock"), (0x62, "kp_0"), (0x64, "less"), (0x65, "compose")])
        {
            assert_eq!(name(key), expected);
        }
    }

    #[test]
    fn pictures_are_read() {
        let picture = read_ppm(b"P6\n2 1\n255\n\x01\x02\x03\n\x20\x0a").unwrap();
        assert_eq!((picture.width, picture.height, &picture.pixels[..]), (2, 1, &[1, 2, 3, 10, 32, 10][..]));
        assert!(read_ppm(b"P6\n2 2\n255\nabc").is_none());
    }
}
