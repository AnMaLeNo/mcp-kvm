//! The hands and the eyes: input to the target, and its screen, on one clock.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use kvm_protocol::command::{Command, Info, Stroke};
use kvm_protocol::hid::KeyboardReport;

use crate::capture::Camera;
use crate::link::Board;
use crate::picture::{Detail, Gray};
use crate::{Error, Result};

/// Time for an input to show in a frame here: the target draws, sends its
/// picture, and the dongle passes it on.
pub const REACTION: Duration = Duration::from_millis(250);
/// The same at best: a frame older than that cannot show it.
pub const QUICKEST: Duration = Duration::from_millis(70);
/// The boards let go of what is held when they hear nothing for 10 s.
const REMINDER: Duration = Duration::from_secs(3);

/// Tells whatever is under way to end quickly.
#[derive(Clone, Default)]
pub struct Stop(Arc<AtomicBool>);

impl Stop {
    pub fn now(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_asked(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// What may be held on the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Held {
    keys: bool,
    buttons: bool,
}

pub struct Hands {
    pub board: Board,
    pub camera: Camera,
    /// Size of the screenshots, in which every point is given.
    pub screen: (i32, i32),
    pub stop: Stop,
    /// When the target took the last input.
    last_input: Instant,
    held: Held,
}

impl Hands {
    pub fn new(board: Board, camera: Camera, screen: (i32, i32), stop: Stop) -> Self {
        Self { board, camera, screen, stop, last_input: Instant::now(), held: Held::default() }
    }

    pub fn last_input(&self) -> Instant {
        self.last_input
    }

    pub fn send(&mut self, command: Command) -> Result<()> {
        if self.stop.is_asked() {
            return Err(Error::Stopping);
        }
        let held = match &command {
            Command::Keys(report) => Held { keys: *report != KeyboardReport::default(), ..self.held },
            Command::Type(_) => Held { keys: false, ..self.held },
            Command::Pointer { buttons, .. } | Command::Mouse { buttons, .. } => {
                Held { buttons: *buttons != 0, ..self.held }
            }
            _ => self.held,
        };
        // Until it is answered: it may have been carried out, and its answer lost.
        self.held = Held { keys: true, buttons: true };
        self.board.command(&command)?;
        self.held = held;
        Ok(())
    }

    pub fn keys(&mut self, report: KeyboardReport) -> Result<()> {
        self.send(Command::Keys(report))
    }

    pub fn strokes(&mut self, strokes: &[Stroke]) -> Result<()> {
        self.send(Command::Type(strokes.iter().copied().collect()))
    }

    /// Waits until the target has taken everything sent.
    pub fn sync(&mut self) -> Result<()> {
        let result = self.board.sync();
        self.last_input = Instant::now();
        if result == Err(Error::NotTaken) {
            // The board has let go of everything.
            self.held = Held::default();
        }
        result
    }

    /// Lets go of what may be held. Does nothing when nothing is: it would wake up a target that sleeps, and move the
    /// cursor with a board of before version 1.
    pub fn release(&mut self) {
        if self.held != Held::default() {
            if self.board.command(&Command::Release).is_ok() {
                self.held = Held::default();
            }
            self.last_input = Instant::now();
        }
    }

    /// Does nothing for a while; what is held stays held.
    pub fn pause(&mut self, time: Duration) -> Result<()> {
        let end = Instant::now() + time;
        let mut reminder = Instant::now() + REMINDER;
        loop {
            let now = Instant::now();
            if now >= end {
                return Ok(());
            }
            if self.stop.is_asked() {
                return Err(Error::Stopping);
            }
            if now >= reminder {
                self.board.command(&Command::Ping).ok();
                reminder = now + REMINDER;
            }
            std::thread::sleep((end - now).min(Duration::from_millis(100)));
        }
    }

    /// The board's account of the target. The callback receives it, since it borrows the answer.
    pub fn info<T>(&mut self, read: impl FnOnce(&Info) -> T) -> Result<T> {
        let text = self.board.info()?;
        let info = Info::parse(&text).ok_or_else(|| Error::Board(format!("the board describes itself as {text:?}")))?;
        Ok(read(&info))
    }

    /// The screen in shades of grey, once it shows the last input.
    pub fn look(&self) -> Result<Gray> {
        Ok(self.camera.gray(self.last_input + REACTION, Detail::Full)?.0)
    }

    /// Watches the screen after the last input until `seen` says that the
    /// expected has happened, and gives that frame; the last one if it never does.
    pub fn watch(&self, limit: Duration, mut seen: impl FnMut(&Gray) -> bool) -> Result<(Gray, bool)> {
        let end = self.last_input + limit;
        let mut after = self.last_input + QUICKEST;
        loop {
            let (frame, at) = self.camera.gray(after, Detail::Full)?;
            let found = seen(&frame);
            if found || at >= end {
                return Ok((frame, found));
            }
            after = at;
        }
    }

    pub fn check_point(&self, x: i32, y: i32) -> Result<()> {
        let (width, height) = self.screen;
        if (0..width).contains(&x) && (0..height).contains(&y) {
            return Ok(());
        }
        Err(Error::Invalid(format!("point ({x}, {y}) is outside the screenshot, which is {width}x{height}")))
    }
}
