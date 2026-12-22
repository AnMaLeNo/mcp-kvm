//! The two boards and the wire between them, behind a pseudo-terminal.
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kvm_protocol::board::{Bridge, Handling, Hardware, LineReader, Target};
use kvm_protocol::command::Trust;
use kvm_protocol::frame;
use kvm_protocol::hid::{KeyboardReport, MouseReport, PointerReport};

/// The computer the target board is plugged into.
pub trait Computer: Send {
    fn keyboard(&mut self, report: KeyboardReport);
    fn pointer(&mut self, report: PointerReport);
    fn mouse(&mut self, report: MouseReport);
    /// Lights of the keyboard, as this computer sets them.
    fn leds(&self) -> u8 {
        0
    }
    /// It has set the board up as a USB device.
    fn is_on(&self) -> bool {
        true
    }
    /// It takes the reports. A computer that is on may stop for a while.
    fn is_listening(&self) -> bool {
        true
    }
    /// Least time it takes for a keyboard report, as with a slow boot loader.
    fn key_time(&self) -> Duration {
        Duration::ZERO
    }
    /// The same for a report of the relative mouse.
    fn mouse_time(&self) -> Duration {
        Duration::ZERO
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Boards {
    /// The target board is one of before version 1: it knows no frames.
    pub before_frames: bool,
    /// Chance for each character on the wire to arrive damaged.
    pub noise: f64,
    /// The computer leaves its USB ports under power while it is off or restarts.
    pub keeps_power: bool,
}

impl Default for Boards {
    fn default() -> Self {
        Self { before_frames: false, noise: 0.0, keeps_power: false }
    }
}

/// Boards plugged in. Dropping it unplugs them.
pub struct Plugged {
    /// The serial port the server is to open.
    pub port: PathBuf,
    unplugged: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Plugged {
    fn drop(&mut self) {
        self.unplugged.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.join().ok();
        }
    }
}

impl Boards {
    pub fn plug(self, computer: impl Computer + 'static) -> Plugged {
        let (mut line, port) = pseudo_terminal().expect("a pseudo-terminal");
        let unplugged = Arc::new(AtomicBool::new(false));
        let stop = unplugged.clone();
        let thread = std::thread::spawn(move || self.run(&mut line, computer, &stop));
        Plugged { port, unplugged, thread: Some(thread) }
    }

    fn run(self, line: &mut File, mut computer: impl Computer, unplugged: &AtomicBool) {
        let mut noise = Noise { chance: self.noise, state: 0x9e37_79b9_7f4a_7c15 };
        let version = if self.before_frames { "0.5.0" } else { "1.0.0" };
        let (mut target, mut started, mut has_power) = (Target::new(version), Instant::now(), true);
        let mut bridge = Bridge::new("1.0.0");
        let (mut from_server, mut from_wire) = (LineReader::new(), LineReader::new());
        let (mut key_ready, mut mouse_ready) = (Instant::now(), Instant::now());
        while !unplugged.load(Ordering::Relaxed) {
            let is_on = computer.is_on();
            let had_power = std::mem::replace(&mut has_power, is_on || self.keeps_power);
            if has_power && !had_power {
                (target, started) = (Target::new(version), Instant::now());
            }
            if target.usb.mounted != is_on {
                if is_on { target.usb_changed(true) } else { target.usb_reset() }
            }
            target.usb.leds = computer.leds();
            let now = started.elapsed().as_millis() as u64 + 1;
            let mut received = [0; 1024];
            let count = match line.read(&mut received) {
                Ok(count) => count,
                Err(e) if e.kind() == ErrorKind::WouldBlock => 0,
                // Nobody has the port open.
                Err(_) => 0,
            };
            let mut answers: Vec<String> = Vec::new();
            for byte in &received[..count] {
                let passed = from_server.push(*byte, |text| {
                    let text = text.unwrap_or(b"");
                    match bridge.line(text, now, true, || 32, &mut NoFirmware) {
                        Handling::Answer(answer) => {
                            answers.push(answer.to_string());
                            None
                        }
                        Handling::PassOn => Some(noise.over(text)),
                    }
                });
                let Some(mut bytes) = passed.flatten().filter(|_| has_power) else { continue };
                bytes.push(b'\n');
                for byte in bytes {
                    let answer = from_wire.push(byte, |text| {
                        let text = text?;
                        if self.before_frames && matches!(frame::parse(text), Ok(frame::Line::Framed { .. })) {
                            return Some("err unknown command".try_into().unwrap_or_default());
                        }
                        target.line(text, now, &mut NoFirmware)
                    });
                    if let Some(answer) = answer.flatten() {
                        answers.push(String::from_utf8_lossy(&noise.over(answer.as_bytes())).into_owned());
                    }
                }
            }
            if is_on && computer.is_listening() {
                if Instant::now() >= key_ready
                    && let Some(report) = target.keyboard.next(now)
                {
                    computer.keyboard(report);
                    target.keyboard.left(true, now);
                    key_ready = Instant::now() + computer.key_time();
                }
                if let Some(report) = target.pointer.next(now) {
                    computer.pointer(report);
                    target.pointer.left(true, now);
                }
                if Instant::now() >= mouse_ready
                    && let Some(report) = target.mouse.next(now)
                {
                    computer.mouse(report);
                    target.mouse.left(true, now);
                    mouse_ready = Instant::now() + computer.mouse_time();
                }
            }
            if let Some(answer) = target.tick(now).filter(|_| has_power) {
                answers.push(String::from_utf8_lossy(&noise.over(answer.as_bytes())).into_owned());
            }
            for answer in answers {
                line.write_all(format!("{answer}\n").as_bytes()).ok();
            }
            if count == 0 {
                std::thread::sleep(Duration::from_micros(500));
            }
        }
    }
}

struct NoFirmware;

impl Hardware for NoFirmware {
    fn reboot(&mut self) {}
    fn bootsel(&mut self) {}
    fn trust(&self) -> Trust {
        Trust::Confirmed
    }
    fn update_keep(&mut self) -> Result<(), &'static str> {
        Ok(())
    }
    fn update_begin(&mut self, _: u32) -> Result<(), &'static str> {
        Err("a pretend board has no firmware")
    }
    fn update_write(&mut self, _: u32, _: &[u8]) -> Result<(), &'static str> {
        Err("a pretend board has no firmware")
    }
    fn update_end(&mut self, _: u32, _: u32) -> Result<(), &'static str> {
        Err("a pretend board has no firmware")
    }
}

/// Damages characters, always the same ones.
struct Noise {
    chance: f64,
    state: u64,
}

impl Noise {
    fn over(&mut self, text: &[u8]) -> Vec<u8> {
        let mut damage = |byte: u8| {
            self.state ^= self.state << 13;
            self.state ^= self.state >> 7;
            self.state ^= self.state << 17;
            let hit = (self.state >> 11) as f64 / ((1u64 << 53) as f64) < self.chance;
            if hit { byte ^ 1 << (self.state % 7) } else { byte }
        };
        text.iter().map(|byte| damage(*byte)).collect()
    }
}

/// A pair of ends: the one to read and write here, and the name of the other.
fn pseudo_terminal() -> std::io::Result<(File, PathBuf)> {
    let (mut master, mut slave) = (0, 0);
    use std::ptr::{null, null_mut};
    // SAFETY: two integers to fill; the three other arguments may be null.
    if unsafe { libc::openpty(&mut master, &mut slave, null_mut(), null(), null()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: both have just been opened, and belong to nobody else.
    let (master, slave) = unsafe { (File::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    // SAFETY: a plain structure that the kernel fills, on a descriptor that is open.
    unsafe {
        let mut mode: libc::termios = std::mem::zeroed();
        libc::tcgetattr(slave.as_raw_fd(), &mut mode);
        libc::cfmakeraw(&mut mode);
        libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &mode);
        libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK);
    }
    let port = std::fs::read_link(Path::new("/proc/self/fd").join(slave.as_raw_fd().to_string()))?;
    Ok((master, port))
}
