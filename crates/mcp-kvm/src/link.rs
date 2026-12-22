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
use kvm_protocol::command::{Command, Info, NOT_TAKEN, WAIT};
use kvm_protocol::frame::{self, Line};
use kvm_protocol::hid::{PID_BRIDGE, PID_TARGET_SERIAL, USB_VID};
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

/// The target board, wherever it is.
pub struct Board {
    channel: Box<dyn Channel>,
    dialect: Option<Dialect>,
    number: u16,
    /// Reports sent since the target was last known to have taken everything.
    unsynced: u32,
}

impl Board {
    pub fn new(channel: Box<dyn Channel>) -> Self {
        // Not the number a previous server ended on: the board would take the
        // first command for a repetition.
        let clock = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        Self { channel, dialect: None, number: clock.subsec_micros() as u16, unsynced: 0 }
    }

    /// Has the board carry out a command. Returns what follows "ok" in its answer.
    pub fn command(&mut self, command: &Command) -> Result<String> {
        debug_assert!(*command != Command::Sync);
        self.unsynced += match command {
            Command::Type(strokes) => 3 * strokes.len() as u32 + 1,
            Command::Keys(_) | Command::Pointer { .. } | Command::Mouse { .. } | Command::Wheel { .. } => 1,
            Command::Release => 3,
            _ => 0,
        };
        // Writing a piece of firmware erases flash memory now and then.
        let slow = matches!(command, Command::UpdateBegin { .. } | Command::UpdateData { .. } | Command::UpdateEnd);
        let patience = Duration::from_millis(if slow { 2500 } else { 400 });
        let answer = self.exchange(command, patience, Duration::from_secs(3))?;
        read_answer(command.name(), &answer)
    }

    /// Waits until the target has taken everything sent. [`Error::NotTaken`] if it takes nothing.
    pub fn sync(&mut self) -> Result<()> {
        // The board gives up by itself when the target takes nothing for 5 s. What
        // is left to bound is a board that dies meanwhile: a report takes a boot
        // loader 0.13 s at worst.
        let reports = std::mem::take(&mut self.unsynced);
        let limit = Duration::from_secs(7) + Duration::from_millis(400) * reports;
        let answer = self.exchange(&Command::Sync, Duration::from_secs(1), limit)?;
        read_answer("sync", &answer).map(|_| ())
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
        if self.channel.ready()? {
            self.dialect = None;
        }
        let dialect = match self.dialect {
            Some(dialect) => dialect,
            None => self.find_dialect()?,
        };
        let answer = match dialect {
            Dialect::Plain => {
                self.channel.send(&command.to_string())?;
                self.channel.receive(limit)?
            }
            Dialect::Framed => self.exchange_framed(command, patience, limit)?,
        };
        answer.ok_or_else(|| self.explain_silence(command.name()))
    }

    /// Asks once in frames: an earlier board answers that it does not know the command.
    fn find_dialect(&mut self) -> Result<Dialect> {
        // End whatever half line a previous user of the channel may have left.
        self.channel.send("")?;
        for _ in 0..ATTEMPTS {
            self.number = self.number.wrapping_add(1);
            self.channel.send(&frame::frame(self.number, Command::Info).to_string())?;
            let deadline = Instant::now() + Duration::from_millis(500);
            while let Some(line) = self.channel.receive(deadline.saturating_duration_since(Instant::now()))? {
                match frame::parse(line.as_bytes()) {
                    Ok(Line::Framed { number, .. }) if number == self.number => {
                        self.dialect = Some(Dialect::Framed);
                        return Ok(Dialect::Framed);
                    }
                    Ok(Line::Plain("err unknown command")) => {
                        self.dialect = Some(Dialect::Plain);
                        return Ok(Dialect::Plain);
                    }
                    _ => {}
                }
            }
        }
        Err(self.explain_silence("info"))
    }

    fn exchange_framed(&mut self, command: &Command, patience: Duration, limit: Duration) -> Result<Option<String>> {
        self.number = self.number.wrapping_add(1);
        let line = frame::frame(self.number, command).to_string();
        let give_up = Instant::now() + limit.max(patience * ATTEMPTS);
        // In a row: a board that says something, even damaged, is worth another try.
        let mut silences = 0;
        while silences < ATTEMPTS && Instant::now() < give_up {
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
                    // The board says that the line reached it damaged, or its answer was.
                    Ok(Line::Plain("err damaged")) | Err(_) => {
                        silences = 0;
                        break;
                    }
                    // Another board, or another firmware, has taken its place.
                    Ok(Line::Plain("err unknown command")) => {
                        self.dialect = None;
                        return Err(Error::Board("the board changed during the command: try again".into()));
                    }
                    // The late answer to an earlier command.
                    Ok(_) => {}
                }
            }
        }
        Ok(None)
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
