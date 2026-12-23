//! The way to the boards: one line out, one line back.
//!
//! [`Board`] speaks the protocol; a [`Channel`] carries its lines, over a serial
//! port of this machine (the bridge board) or through another program (a board
//! alone, whose serial port is on the target itself: see [`crate::relay`]).
use std::fmt;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::process::{Child, ChildStdin, Command as Process, Stdio};
use std::str::FromStr;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use kvm_protocol::BAUD;
use kvm_protocol::board::Report;
use kvm_protocol::command::{Command, Info, NOT_TAKEN, WAIT};
use kvm_protocol::frame::{self, Line};
use kvm_protocol::hid::{KeyboardReport, MouseReport, PID_BRIDGE, PID_TARGET_SERIAL, PointerReport, USB_VID};
use serialport::{ClearBuffer, SerialPort, SerialPortType};

use crate::{Error, Result};

/// Where the board is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkSpec {
    /// A serial port of this machine: the one named, or the one a board is on.
    Serial(Option<String>),
    /// A program whose input and output are the board's.
    Program(Vec<String>),
}

impl FromStr for LinkSpec {
    type Err = String;

    fn from_str(spec: &str) -> Result<Self, String> {
        let words = |line: &str| line.split_ascii_whitespace().map(str::to_owned).collect::<Vec<_>>();
        match spec.trim().split_once(':').unwrap_or((spec.trim(), "")) {
            ("" | "serial", "") => Ok(Self::Serial(None)),
            ("serial", port) => Ok(Self::Serial(Some(port.to_owned()))),
            ("ssh", target) if !target.is_empty() => {
                let ssh = "ssh -T -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15";
                Ok(Self::Program(words(&format!("{ssh} {target} mcp-kvm relay"))))
            }
            ("program", line) if !line.trim().is_empty() => Ok(Self::Program(words(line))),
            _ => Err("expected serial, serial:<port>, ssh:<user@target> or program:<command line>".into()),
        }
    }
}

impl LinkSpec {
    pub fn open(&self) -> Box<dyn Channel> {
        match self {
            Self::Serial(port) => Box::new(Serial { wanted: port.clone(), open: None }),
            Self::Program(line) => Box::new(Program { line: line.clone(), running: None }),
        }
    }

    /// False if the board is known not to be plugged in. Uses nothing, sends nothing.
    pub fn is_present(&self) -> bool {
        match self {
            Self::Serial(Some(port)) => cfg!(windows) || std::path::Path::new(port).exists(),
            Self::Serial(None) => find_port().is_some(),
            Self::Program(_) => true,
        }
    }
}

/// The serial port a board is on: the bridge board, or else a target board plugged in here.
pub fn find_port() -> Option<String> {
    let ports = serialport::available_ports().ok()?;
    let with_id = |pid| {
        ports.iter().find(|port| {
            // macOS lists each port twice; the "tty" one waits for a signal the board does not give.
            let twin = port.port_name.starts_with("/dev/tty.");
            !twin && matches!(&port.port_type, SerialPortType::UsbPort(usb) if usb.vid == USB_VID && usb.pid == pid)
        })
    };
    with_id(PID_BRIDGE).or_else(|| with_id(PID_TARGET_SERIAL)).map(|port| port.port_name.clone())
}

/// Carries lines to a board and back.
pub trait Channel: Send {
    /// Opens the channel if it is not open, and forgets what a late answer may
    /// have left in it. True if it has just been opened: another board, maybe.
    fn ready(&mut self) -> Result<bool>;
    fn send(&mut self, line: &str) -> Result<()>;
    /// The next line, or None if none came in time.
    fn receive(&mut self, timeout: Duration) -> Result<Option<String>>;
}

fn broken(what: impl fmt::Display) -> Error {
    Error::Board(format!("the link to the board failed: {what}"))
}

struct Serial {
    wanted: Option<String>,
    open: Option<(Box<dyn SerialPort>, Vec<u8>)>,
}

impl Channel for Serial {
    /// Unplugging the board kills the open port for good; plugged back in, it is
    /// another port. It shows here, before anything is sent.
    fn ready(&mut self) -> Result<bool> {
        if let Some((port, received)) = &mut self.open {
            received.clear();
            if port.clear(ClearBuffer::Input).is_ok() {
                return Ok(false);
            }
            self.open = None;
        }
        let name = self.wanted.clone().or_else(find_port).ok_or_else(|| {
            Error::Board("board not found: no serial port with the mcp-kvm USB identity on this machine".into())
        })?;
        let port = serialport::new(&name, BAUD).timeout(Duration::from_secs(2)).open().map_err(|e| {
            let hint = match e.kind() {
                serialport::ErrorKind::Io(ErrorKind::PermissionDenied) => {
                    " (this account may not use it: on Linux, it must be in the dialout group)"
                }
                serialport::ErrorKind::Io(ErrorKind::ResourceBusy) => " (another mcp-kvm may be using it)",
                _ => "",
            };
            Error::Board(format!("cannot open {name}: {e}{hint}"))
        })?;
        self.open = Some((port, Vec::new()));
        Ok(true)
    }

    fn send(&mut self, line: &str) -> Result<()> {
        let (port, _) = self.open.as_mut().ok_or_else(|| broken("not open"))?;
        let sent = port.set_timeout(Duration::from_secs(2)).map_err(std::io::Error::from);
        sent.and_then(|()| port.write_all(format!("{line}\n").as_bytes())).map_err(|e| {
            self.open = None;
            broken(e)
        })
    }

    fn receive(&mut self, timeout: Duration) -> Result<Option<String>> {
        let deadline = Instant::now() + timeout;
        let (port, received) = self.open.as_mut().ok_or_else(|| broken("not open"))?;
        loop {
            if let Some(end) = received.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = received.drain(..=end).collect();
                return Ok(Some(String::from_utf8_lossy(&line).trim().to_owned()));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            let mut chunk = [0; 256];
            let read = port.set_timeout(left).map_err(std::io::Error::from).and_then(|()| port.read(&mut chunk));
            match read {
                Ok(0) => {
                    self.open = None;
                    return Err(broken("the board was unplugged"));
                }
                Ok(n) => received.extend_from_slice(&chunk[..n]),
                Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
                Err(e) => {
                    self.open = None;
                    return Err(broken(e));
                }
            }
        }
    }
}

struct Program {
    line: Vec<String>,
    running: Option<Running>,
}

struct Running {
    child: Child,
    input: ChildStdin,
    lines: mpsc::Receiver<String>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

impl Program {
    fn start(&self) -> Result<Running> {
        let name = &self.line[0];
        let mut child = Process::new(name)
            .args(&self.line[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| Error::Board(format!("cannot start {name}: {e}")))?;
        let input = child.stdin.take().ok_or_else(|| broken("no input"))?;
        let output = child.stdout.take().ok_or_else(|| broken("no output"))?;
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if sender.send(line.trim().to_owned()).is_err() {
                    break;
                }
            }
        });
        let running = Running { child, input, lines };
        // The other end says when it holds the board.
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match running.lines.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(line) if line.starts_with("# connected") => return Ok(running),
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(Error::Board(format!("no board at the other end of `{}`", self.line.join(" "))));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(Error::Board(format!("`{}` stopped at once: see the log", self.line.join(" "))));
                }
            }
        }
    }
}

impl Channel for Program {
    fn ready(&mut self) -> Result<bool> {
        if let Some(running) = &mut self.running {
            let mut lost = !matches!(running.child.try_wait(), Ok(None));
            while let Ok(line) = running.lines.try_recv() {
                lost |= line.starts_with("# disconnected");
            }
            if !lost {
                return Ok(false);
            }
            self.running = None;
        }
        self.running = Some(self.start()?);
        Ok(true)
    }

    fn send(&mut self, line: &str) -> Result<()> {
        let running = self.running.as_mut().ok_or_else(|| broken("not started"))?;
        let sent = running.input.write_all(format!("{line}\n").as_bytes()).and_then(|()| running.input.flush());
        sent.map_err(|e| {
            self.running = None;
            broken(e)
        })
    }

    fn receive(&mut self, timeout: Duration) -> Result<Option<String>> {
        let deadline = Instant::now() + timeout;
        loop {
            let running = self.running.as_mut().ok_or_else(|| broken("not started"))?;
            match running.lines.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(line) if line.starts_with("# disconnected") => {
                    self.running = None;
                    return Err(broken("the board was unplugged"));
                }
                Ok(line) if line.starts_with("# ") => {}
                Ok(line) => return Ok(Some(line)),
                Err(mpsc::RecvTimeoutError::Timeout) => return Ok(None),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.running = None;
                    return Err(broken("the program that carries it stopped"));
                }
            }
        }
    }
}

/// How the board on the target side wants its lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dialect {
    /// Numbered and checked: a line lost or damaged on the wire is sent again.
    Framed,
    /// As they are: the boards of before version 1.
    Plain,
}

/// Attempts to get a framed command through.
const ATTEMPTS: u32 = 4;
/// The longest answer takes less than that to come.
const QUIET: Duration = Duration::from_millis(20);
/// What a board says of a line that it can make nothing of.
const UNKNOWN: &str = "err unknown command";

/// The target board, wherever it is.
pub struct Board {
    channel: Box<dyn Channel>,
    dialect: Option<Dialect>,
    number: u16,
    unsynced: Unsynced,
    /// When the last command was sent, or sent again.
    asked_at: Instant,
}

/// What was sent since the target was last known to have taken everything.
#[derive(Default)]
struct Unsynced {
    reports: u32,
    /// When the first report was sent that does more than let go of something: it does not matter if the target loses
    /// the others by restarting, which may be what the key was pressed for.
    since: Option<Instant>,
    /// The last report to each interface.
    keyboard: KeyboardReport,
    pointer: PointerReport,
    mouse: MouseReport,
}

impl Unsynced {
    fn add(&mut self, command: &Command) {
        fn does_more<R: Report>(last: &mut R, report: R) -> bool {
            !report.only_lets_go(&std::mem::replace(last, report))
        }
        let (reports, matters) = match *command {
            Command::Type(ref strokes) => {
                self.keyboard = KeyboardReport::default();
                (3 * strokes.len() as u32 + 1, true)
            }
            Command::Wheel { .. } => (1, true),
            Command::Keys(report) => (1, does_more(&mut self.keyboard, report)),
            Command::Pointer { buttons, x, y } => {
                (1, does_more(&mut self.pointer, PointerReport { buttons, x, y, ..PointerReport::default() }))
            }
            Command::Mouse { buttons, dx, dy } => (1, does_more(&mut self.mouse, MouseReport { buttons, dx, dy })),
            _ => return,
        };
        self.reports += reports;
        if matters {
            self.since.get_or_insert_with(Instant::now);
        }
    }
}

impl Board {
    pub fn new(channel: Box<dyn Channel>) -> Self {
        // Not the number a previous server ended on: the board would take the
        // first command for a repetition.
        let clock = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        Self {
            channel,
            dialect: None,
            number: clock.subsec_micros() as u16,
            unsynced: Unsynced::default(),
            asked_at: Instant::now(),
        }
    }

    /// Has the board carry out a command. Returns what follows "ok" in its answer.
    pub fn command(&mut self, command: &Command) -> Result<String> {
        debug_assert!(*command != Command::Sync);
        let result = self.carry_out(command);
        if result.is_err() {
            self.begin();
        }
        result
    }

    fn carry_out(&mut self, command: &Command) -> Result<String> {
        // Before anything is counted: the board may only be starting.
        self.dialect()?;
        self.unsynced.add(command);
        // Writing a piece of firmware erases flash memory now and then.
        let slow = matches!(command, Command::UpdateBegin { .. } | Command::UpdateData { .. } | Command::UpdateEnd);
        let patience = Duration::from_millis(if slow { 2500 } else { 400 });
        let answer = self.exchange(command, patience, Duration::from_secs(3))?;
        read_answer(command.name(), &answer)
    }

    /// Starts anew: what was sent before is not asked about any more.
    pub fn begin(&mut self) {
        self.unsynced = Unsynced::default();
    }

    /// Waits until the target has taken everything sent. [`Error::NotTaken`] if it takes nothing.
    pub fn sync(&mut self) -> Result<()> {
        // The board gives up by itself when the target takes nothing for 5 s. What
        // is left to bound is a board that dies meanwhile: a report takes a boot
        // loader 0.13 s at worst.
        let reports = std::mem::take(&mut self.unsynced.reports);
        let since = self.unsynced.since.take();
        let limit = Duration::from_secs(7) + Duration::from_millis(400) * reports;
        let answer = self.exchange(&Command::Sync, Duration::from_secs(1), limit)?;
        let state = read_answer("sync", &answer)?;
        // A board that has started meanwhile knows nothing of what was sent before. Those of before version 1 do not
        // give their age.
        let age = state.strip_prefix("up=").and_then(|age| age.parse().ok()).map(Duration::from_millis);
        let has_restarted =
            age.zip(since).is_some_and(|(age, since)| age < self.asked_at.saturating_duration_since(since));
        if has_restarted {
            // It may have been told to hold something since: its predecessor did not answer, and it was said again.
            self.command(&Command::Release).ok();
            return Err(Error::NotTaken);
        }
        Ok(())
    }

    pub fn info(&mut self) -> Result<String> {
        self.command(&Command::Info)
    }

    /// Sends a line as it is and returns the answer as it is: for the bridge
    /// board, whose lines start with `!`, and to try things by hand.
    pub fn raw(&mut self, line: &str) -> Result<String> {
        if self.channel.ready()? {
            self.dialect = None;
        }
        self.channel.send(line)?;
        let first = line.split(' ').next().unwrap_or(line);
        let limit = if first == "sync" { 30 } else { 3 };
        self.channel.receive(Duration::from_secs(limit))?.ok_or_else(|| self.explain_silence(first))
    }

    /// Sends a command and waits for its answer: `patience` before sending it
    /// again where that is safe, `limit` in all.
    fn exchange(&mut self, command: &Command, patience: Duration, limit: Duration) -> Result<String> {
        let answer = match self.dialect()? {
            Dialect::Plain => {
                self.asked_at = Instant::now();
                self.channel.send(&command.to_string())?;
                let answer = self.channel.receive(limit)?;
                // It may have been given a newer firmware since it was asked. The channel does not tell.
                let is_newer = |answer: &String| Info::parse(answer).is_some_and(|info| info.major() > 0);
                if *command == Command::Info && answer.as_ref().is_some_and(is_newer) {
                    self.dialect = None;
                }
                answer
            }
            Dialect::Framed => self.exchange_framed(command, patience, limit)?,
        };
        answer.ok_or_else(|| self.explain_silence(command.name()))
    }

    /// The one of the board there: as before, unless the channel had to be opened again.
    fn dialect(&mut self) -> Result<Dialect> {
        if self.channel.ready()? {
            self.dialect = None;
        }
        self.dialect.map_or_else(|| self.find_dialect(), Ok)
    }

    /// Asks in frames. A board of before version 1 does not know them, and says which one it is when asked without.
    fn find_dialect(&mut self) -> Result<Dialect> {
        // End whatever half line a previous user of the channel may have left.
        self.channel.send("")?;
        for _ in 0..ATTEMPTS {
            self.number = self.number.wrapping_add(1);
            self.channel.send(&frame::frame(self.number, Command::Info).to_string())?;
            let deadline = Instant::now() + Duration::from_millis(500);
            while let Some(line) = self.channel.receive(deadline.saturating_duration_since(Instant::now()))? {
                let is_early = |answer: &str| Info::parse(answer).is_some_and(|info| info.major() == 0);
                let dialect = match frame::parse(line.as_bytes()) {
                    Ok(Line::Framed { number, .. }) if number == self.number => Dialect::Framed,
                    // This does not tell: any board may say so of a line that the wire has damaged.
                    Ok(Line::Plain(UNKNOWN)) => {
                        self.channel.send(&Command::Info.to_string())?;
                        continue;
                    }
                    Ok(Line::Plain(answer)) if is_early(answer) => Dialect::Plain,
                    _ => continue,
                };
                self.dialect = Some(dialect);
                return Ok(dialect);
            }
        }
        Err(self.explain_silence("info"))
    }

    fn exchange_framed(&mut self, command: &Command, patience: Duration, limit: Duration) -> Result<Option<String>> {
        self.number = self.number.wrapping_add(1);
        let line = frame::frame(self.number, command).to_string();
        let give_up = Instant::now() + limit.max(patience * ATTEMPTS);
        // In a row: a board that says something, even damaged, is worth another try.
        let (mut silences, mut refusals) = (0, 0);
        while silences < ATTEMPTS && refusals < ATTEMPTS && Instant::now() < give_up {
            self.asked_at = Instant::now();
            self.channel.send(&line)?;
            let deadline = Instant::now() + patience;
            silences += 1;
            while let Some(line) = self.channel.receive(deadline.saturating_duration_since(Instant::now()))? {
                match frame::parse(line.as_bytes()) {
                    Ok(Line::Framed { number, text }) if number == self.number => {
                        if text != WAIT {
                            return Ok(Some(text.to_owned()));
                        }
                        // Busy, but alive.
                        silences = 0;
                    }
                    // The late answer to an earlier command.
                    Ok(Line::Framed { .. }) => {}
                    // The line reached the board damaged, or its answer came back so.
                    damaged => {
                        (silences, refusals) = (0, if damaged == Ok(Line::Plain(UNKNOWN)) { refusals + 1 } else { 0 });
                        self.let_go_by()?;
                        break;
                    }
                }
            }
        }
        if refusals == ATTEMPTS {
            // It knows no frames: another board, or another firmware, has taken its place.
            self.dialect = None;
            return Err(Error::Board("the board changed during the command: try again".into()));
        }
        Ok(None)
    }

    /// Waits for the end of what is still on the wire. A line sent across it would be damaged in turn, then its answer
    /// by the next one, without end.
    fn let_go_by(&mut self) -> Result<()> {
        while self.channel.receive(QUIET)?.is_some() {}
        if self.channel.ready()? {
            self.dialect = None;
        }
        Ok(())
    }

    /// Nothing came back. The bridge board, if there is one, tells which half is silent.
    fn explain_silence(&mut self, name: &str) -> Error {
        self.dialect = None;
        let bridge = self.channel.ready().and_then(|_| {
            self.channel.send("!info")?;
            self.channel.receive(Duration::from_millis(700))
        });
        let text = match bridge {
            Ok(Some(answer)) if answer.starts_with("ok") => {
                let held = Info::parse(answer.trim_start_matches("ok ")).and_then(|info| info.wire) == Some(false);
                let wire =
                    if held { " The wire between the two boards is held low: check its two connections." } else { "" };
                format!(
                    "the board on the target does not answer ({name}), while the one on this machine does: the target \
                     may be off (its USB port powers the board), or the board unplugged.{wire}"
                )
            }
            _ => format!("the board does not answer ({name})"),
        };
        Error::Board(text)
    }
}

fn read_answer(name: &str, answer: &str) -> Result<String> {
    match answer.split_once(' ').unwrap_or((answer, "")) {
        ("ok", data) => Ok(data.to_owned()),
        ("err", NOT_TAKEN) => Err(Error::NotTaken),
        ("err", why) => Err(Error::Board(format!("the board refused {name:?}: {why}"))),
        _ => Err(Error::Board(format!("the board answered {answer:?} to {name:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_protocol::board::{Hardware, LineReader, Target};
    use kvm_protocol::command::{Stroke, Trust};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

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
            Err("no")
        }
        fn update_write(&mut self, _: u32, _: &[u8]) -> Result<(), &'static str> {
            Err("no")
        }
        fn update_end(&mut self, _: u32, _: u32) -> Result<(), &'static str> {
            Err("no")
        }
    }

    /// The two boards on a wire that changes characters, loses some, and where what is lost of an answer makes the
    /// target board miss the start of what comes next.
    struct BadWire {
        target: Target,
        to_target: LineReader,
        to_server: Vec<u8>,
        /// One character in so many is damaged.
        one_in: u64,
        random: u64,
        deaf: bool,
        /// Milliseconds since the target board started.
        now: u64,
        starts_in: Duration,
        typed: Arc<Mutex<Vec<u8>>>,
        /// What happens to the target board before it hears the next line.
        next: Arc<Mutex<Option<Change>>>,
        knows_frames: bool,
    }

    enum Change {
        Restart,
        /// A board of before version 1, or one of today.
        Firmware(&'static str),
    }

    impl BadWire {
        fn new(one_in: u64, seed: u64) -> (Self, Arc<Mutex<Vec<u8>>>) {
            let typed = Arc::<Mutex<Vec<u8>>>::default();
            let mut target = Target::new("1.0.0");
            target.usb_changed(true);
            let (to_target, to_server) = (LineReader::new(), Vec::new());
            let random = 0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(seed);
            (
                Self {
                    target,
                    to_target,
                    to_server,
                    one_in,
                    random,
                    deaf: false,
                    now: 60_000,
                    starts_in: Duration::ZERO,
                    typed: typed.clone(),
                    next: Arc::default(),
                    knows_frames: true,
                },
                typed,
            )
        }

        fn cross(&mut self, byte: u8) -> Option<u8> {
            for shift in [13, -7, 17] {
                self.random ^= if shift > 0 { self.random << shift } else { self.random >> -shift };
            }
            let dice = self.random >> 8;
            if self.one_in == 0 || !dice.is_multiple_of(self.one_in) {
                return Some(byte);
            }
            (dice >> 20 & 1 == 0).then(|| byte ^ 1 << (dice >> 24 & 7))
        }

        fn answer(&mut self, line: &[u8]) {
            for byte in line.iter().chain(b"\n") {
                match self.cross(*byte) {
                    Some(byte) => self.to_server.push(byte),
                    None => self.deaf = true,
                }
            }
        }
    }

    impl Channel for BadWire {
        fn ready(&mut self) -> Result<bool> {
            std::thread::sleep(std::mem::take(&mut self.starts_in));
            Ok(false)
        }

        fn send(&mut self, line: &str) -> Result<()> {
            match self.next.lock().unwrap().take() {
                Some(Change::Restart) => {
                    (self.target, self.now) = (Target::new("1.0.0"), 0);
                    self.target.usb_changed(true);
                }
                Some(Change::Firmware(version)) => {
                    (self.target, self.knows_frames) = (Target::new(version), !version.starts_with('0'));
                    self.target.usb_changed(true);
                }
                None => {}
            }
            if !self.knows_frames && line.starts_with('#') {
                self.answer(UNKNOWN.as_bytes());
                return Ok(());
            }
            for byte in line.bytes().chain(*b"\n") {
                let Some(byte) = self.cross(byte).filter(|_| !std::mem::take(&mut self.deaf)) else { continue };
                let (target, now) = (&mut self.target, self.now);
                let answer = self.to_target.push(byte, |line| target.line(line?, now, &mut NoFirmware)).flatten();
                if let Some(answer) = answer {
                    self.answer(answer.as_bytes());
                }
            }
            Ok(())
        }

        /// Nobody waits here: what has not come by now will not.
        fn receive(&mut self, _: Duration) -> Result<Option<String>> {
            loop {
                if let Some(end) = self.to_server.iter().position(|byte| *byte == b'\n') {
                    let line: Vec<u8> = self.to_server.drain(..=end).collect();
                    return Ok(Some(String::from_utf8_lossy(&line).trim().to_owned()));
                }
                self.now += 10;
                if let Some(report) = self.target.keyboard.next(self.now) {
                    self.typed.lock().unwrap().extend(report.keys.iter().filter(|key| **key != 0));
                    self.target.keyboard.left(true, self.now);
                }
                match self.target.tick(self.now) {
                    Some(answer) => self.answer(answer.as_bytes()),
                    None if self.target.keyboard.count() == 0 => return Ok(None),
                    None => {}
                }
            }
        }
    }

    fn stroke(key: u8) -> Command<'static> {
        Command::Type([Stroke::new(0, key)].into_iter().collect())
    }

    #[test]
    fn whatever_the_wire_does_nothing_is_typed_wrong_or_twice() {
        let (mut failures, count) = (0, 3000);
        for seed in 1..=8 {
            let (wire, typed) = BadWire::new(60, seed);
            let mut board = Board::new(Box::new(wire));
            let mut sent = VecDeque::new();
            for i in 0..count {
                let key = 4 + (i % 97) as u8;
                sent.push_back((key, board.command(&stroke(key)).is_ok()));
                if i % 7 == 0 {
                    failures += u32::from(board.sync().is_err());
                }
            }
            // All that was sent is there once and in order, but for what the server knows that it may have missed.
            for key in typed.lock().unwrap().iter() {
                while let Some((other, sure)) = sent.pop_front()
                    && other != *key
                {
                    assert!(!sure, "{other} was not typed");
                }
            }
            failures += sent.iter().filter(|(_, sure)| !sure).count() as u32;
        }
        assert!(failures < 40, "{failures} commands did not get through");
    }

    #[test]
    fn one_damaged_line_does_not_pass_for_an_early_board() {
        for seed in 1..=200 {
            let (wire, _) = BadWire::new(12, seed);
            let mut board = Board::new(Box::new(wire));
            if board.info().is_ok() {
                assert_eq!(board.dialect, Some(Dialect::Framed));
            }
        }
    }

    #[test]
    fn a_board_that_started_meanwhile_took_nothing() {
        let (mut wire, typed) = BadWire::new(0, 1);
        (wire.now, wire.starts_in) = (0, Duration::from_millis(300));
        let next = wire.next.clone();
        let mut board = Board::new(Box::new(wire));
        // It has just started, but before it was sent anything.
        board.command(&stroke(4)).unwrap();
        assert_eq!(board.sync(), Ok(()));

        // Its predecessor was told to hold a key two seconds ago, did not answer, and it was told again.
        let enter = Command::Keys(KeyboardReport { mods: 0, keys: [0x28, 0, 0, 0, 0, 0] });
        *next.lock().unwrap() = Some(Change::Restart);
        board.command(&enter).unwrap();
        board.unsynced.since = Some(Instant::now() - Duration::from_secs(2));
        assert_eq!(board.sync(), Err(Error::NotTaken));
        // It has let go of it: there is nothing left to do so.
        let waiting = |board: &mut Board| Info::parse(&board.info().unwrap()).unwrap().waiting.0;
        assert_eq!((typed.lock().unwrap().last(), waiting(&mut board)), (Some(&0x28), 1));
        assert_eq!(board.sync(), Ok(()));
        assert_eq!(waiting(&mut board), 0);

        // The key that restarts the target was taken, and its release was lost with the power.
        board.command(&enter).unwrap();
        assert_eq!(board.sync(), Ok(()));
        *next.lock().unwrap() = Some(Change::Restart);
        board.command(&Command::Keys(KeyboardReport::default())).unwrap();
        assert!(board.unsynced.since.is_none());
        assert_eq!(board.sync(), Ok(()));
    }

    #[test]
    fn a_board_given_a_newer_firmware_is_spoken_to_in_frames() {
        let (wire, _) = BadWire::new(0, 1);
        let next = wire.next.clone();
        *next.lock().unwrap() = Some(Change::Firmware("0.5.0"));
        let mut board = Board::new(Box::new(wire));
        board.command(&stroke(4)).unwrap();
        assert_eq!(board.dialect, Some(Dialect::Plain));
        *next.lock().unwrap() = Some(Change::Firmware("1.0.0"));
        assert!(board.info().unwrap().contains("ver=1.0.0"));
        board.command(&stroke(5)).unwrap();
        assert_eq!(board.dialect, Some(Dialect::Framed));
    }
}
