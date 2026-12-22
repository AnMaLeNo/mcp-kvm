//! How the boards behave, without their hardware.
//!
//! [`Target`] turns command lines into the reports the target receives. Every
//! press and every release is a report of its own, queued and sent in order,
//! one per USB poll: none is ever merged with the next. The firmware gives it
//! the lines and the clock, and hands its reports to USB; the tests do the same
//! with a pretend computer.
//!
//! [`Bridge`] answers the few lines meant for the bridge board itself.
use core::fmt::Write;

use heapless::{Deque, String};

use crate::command::{CHUNK, Command, Info, NOT_TAKEN, STROKES_MAX, Stroke, Trust, WAIT};
use crate::frame::{self, Damaged, Line};
use crate::hid::{KeyboardReport, MouseReport, POINTER_MAX, PointerReport};
use crate::{LINE_MAX, REPLY_MAX};

/// `sync` gives up when the target has taken nothing for this long. The limit is
/// on silence, not on the total: a boot loader may take one key every 130 ms.
pub const STALL_MS: u64 = 5_000;
/// Keys and buttons held are let go when no command has come for this long: a
/// server that stopped in the middle of an action would leave them held for ever.
pub const HELD_MS: u64 = 10_000;
/// Least time between two keyboard reports: some targets miss faster ones.
pub const KEY_INTERVAL_MS: u64 = 6;

/// An answer, ready to be sent with an end of line.
pub type Answer = String<{ REPLY_MAX + 12 }>;
type Text = String<REPLY_MAX>;

/// What a board does that is not input: restart, and receive a firmware.
pub trait Hardware {
    /// Restarts in a moment, once the answer has gone out.
    fn reboot(&mut self);
    /// The same, into the chip's own USB loader.
    fn bootsel(&mut self);
    /// How far the firmware that runs is trusted.
    fn trust(&self) -> Trust;
    /// The firmware that runs is to stay, if it was on trial.
    fn update_keep(&mut self) -> Result<(), &'static str>;
    /// Prepares to receive an image of that size.
    fn update_begin(&mut self, size: u32) -> Result<(), &'static str>;
    fn update_write(&mut self, offset: u32, data: &[u8]) -> Result<(), &'static str>;
    /// Checks the image against its CRC-32, and restarts on it in a moment.
    fn update_end(&mut self, size: u32, crc: u32) -> Result<(), &'static str>;
}

/// The image being received.
#[derive(Default)]
struct Update {
    expected: Option<(u32, u32)>,
    received: u32,
}

impl Update {
    /// The pieces come in order. One that was already written is accepted again:
    /// it is the server repeating a line whose answer it did not get.
    fn carry_out(&mut self, command: &Command, hardware: &mut impl Hardware) -> Result<(), &'static str> {
        match command {
            Command::UpdateBegin { size, crc } => {
                *self = Self::default();
                hardware.update_begin(*size)?;
                self.expected = Some((*size, *crc));
            }
            Command::UpdateData { offset, data } => {
                let (size, _) = self.expected.ok_or("no update begun")?;
                let end = offset + data.len() as u32;
                if end > size || *offset > self.received || (end != size && data.len() != CHUNK) {
                    return Err("piece out of place");
                }
                if *offset == self.received {
                    hardware.update_write(*offset, data)?;
                    self.received = end;
                }
            }
            Command::UpdateEnd => {
                let (size, crc) = self.expected.take().ok_or("no update begun")?;
                if self.received != size {
                    return Err("image incomplete");
                }
                hardware.update_end(size, crc)?;
            }
            Command::UpdateKeep => hardware.update_keep()?,
            _ => return Err("unknown command"),
        }
        Ok(())
    }
}

/// A report that says what is held.
pub trait Report: Copy + Default {
    /// The same with nothing held, or None if nothing is.
    fn released(&self) -> Option<Self>;
    /// After `before`, all it does is let go of something.
    fn only_lets_go(&self, before: &Self) -> bool;
}

impl Report for KeyboardReport {
    fn released(&self) -> Option<Self> {
        (*self != Self::default()).then(Self::default)
    }

    fn only_lets_go(&self, before: &Self) -> bool {
        self.mods & !before.mods == 0 && self.keys.iter().all(|key| *key == 0 || before.keys.contains(key))
    }
}

impl Report for PointerReport {
    fn released(&self) -> Option<Self> {
        (self.buttons != 0).then_some(Self { buttons: 0, wheel: 0, pan: 0, ..*self })
    }

    fn only_lets_go(&self, before: &Self) -> bool {
        self.buttons & !before.buttons == 0 && (self.x, self.y, self.wheel, self.pan) == (before.x, before.y, 0, 0)
    }
}

impl Report for MouseReport {
    fn released(&self) -> Option<Self> {
        (self.buttons != 0).then(Self::default)
    }

    fn only_lets_go(&self, before: &Self) -> bool {
        self.buttons & !before.buttons == 0 && (self.dx, self.dy) == (0, 0)
    }
}

/// The reports of one USB interface on their way to the target.
pub struct Outbox<R, const N: usize> {
    waiting: Deque<R, N>,
    /// Handed to USB, not taken by the target yet.
    leaving: Option<R>,
    /// It is too late for the one that is leaving: USB is to give it back.
    late: bool,
    /// Last report the target took, and when.
    taken: R,
    taken_at: u64,
    /// Least time between two reports, and when the next one may leave.
    interval: u64,
    next_at: u64,
}

impl<R: Report, const N: usize> Outbox<R, N> {
    fn new(taken: R, interval: u64) -> Self {
        Self { waiting: Deque::new(), leaving: None, late: false, taken, taken_at: 0, interval, next_at: 0 }
    }

    // -- the USB side ---------------------------------------------------------

    /// The next report, for an interface that has none any more.
    pub fn next(&mut self, now: u64) -> Option<R> {
        if self.leaving.is_some() || now < self.next_at {
            return None;
        }
        self.leaving = self.waiting.pop_front();
        if self.leaving.is_some() {
            self.next_at = now + self.interval;
        }
        self.leaving
    }

    /// The target has not come for the report handed to USB, and is not to have it any more.
    pub fn is_late(&self) -> bool {
        self.late
    }

    /// The report handed to USB has left it: taken by the target, or given back.
    pub fn left(&mut self, taken: bool, now: u64) {
        let Some(report) = self.leaving.take() else { return };
        if taken {
            (self.taken, self.taken_at) = (report, now);
        }
        if core::mem::take(&mut self.late) && self.waiting.is_empty() {
            self.release().ok();
        }
    }

    // -- the side of the commands ---------------------------------------------

    /// What the target will see once everything here has left.
    fn latest(&self) -> R {
        let leaving = self.leaving.as_ref().filter(|_| !self.late);
        *self.waiting.back().or(leaving).unwrap_or(&self.taken)
    }

    fn room(&self) -> usize {
        N - self.waiting.len()
    }

    /// How many reports the target has not taken.
    pub fn count(&self) -> u16 {
        self.waiting.len() as u16 + u16::from(self.leaving.is_some())
    }

    fn push(&mut self, report: R) -> Result<(), &'static str> {
        self.waiting.push_back(report).map_err(|_| "full")
    }

    fn release(&mut self) -> Result<(), &'static str> {
        self.latest().released().map_or(Ok(()), |report| self.push(report))
    }

    /// Forgets what the target has not taken, and lets go of what it last saw held.
    fn abandon(&mut self) {
        self.waiting.clear();
        self.late = self.leaving.is_some();
        if !self.late {
            self.release().ok();
        }
    }

    /// The target has set the board up anew, or lost it: what was on its way is gone,
    /// and it remembers nothing held. True if that was more than letting go.
    fn restart(&mut self) -> bool {
        let leaving = self.leaving.as_ref().filter(|_| !self.late);
        let mut before = &self.taken;
        let mut lost = false;
        for report in leaving.into_iter().chain(&self.waiting) {
            lost |= !report.only_lets_go(before);
            before = report;
        }
        *self = Self::new(self.taken.released().unwrap_or(self.taken), self.interval);
        lost
    }
}

/// Where the target is with the board, as USB tells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Usb {
    pub mounted: bool,
    pub suspended: bool,
    pub configurations: u32,
    pub boot: (bool, bool),
    pub leds: u8,
}

/// The target board.
pub struct Target {
    pub usb: Usb,
    pub keyboard: Outbox<KeyboardReport, 512>,
    pub pointer: Outbox<PointerReport, 128>,
    pub mouse: Outbox<MouseReport, 256>,
    version: &'static str,
    update: Update,
    command_at: u64,
    /// A `sync` waits for its answer, with the number of its frame, since then.
    syncing: Option<(Option<u16>, u64)>,
    /// The target restarted, or let the board down, with something on its way to it.
    lost: bool,
    /// The last frame carried out, and what was answered.
    answered: Option<(u16, Text)>,
}

impl Target {
    pub fn new(version: &'static str) -> Self {
        let centre = PointerReport { x: POINTER_MAX / 2, y: POINTER_MAX / 2, ..PointerReport::default() };
        Self {
            usb: Usb::default(),
            keyboard: Outbox::new(KeyboardReport::default(), KEY_INTERVAL_MS),
            pointer: Outbox::new(centre, 0),
            mouse: Outbox::new(MouseReport::default(), 0),
            version,
            update: Update::default(),
            command_at: 0,
            syncing: None,
            lost: false,
            answered: None,
        }
    }

    /// Carries out one line. The answer is None for a `sync`, which [`Self::tick`]
    /// answers later, and for an empty line.
    pub fn line(&mut self, line: &[u8], now: u64, hardware: &mut impl Hardware) -> Option<Answer> {
        let (number, text) = match frame::parse(line) {
            Ok(Line::Plain(text)) if text.trim().is_empty() => return None,
            Ok(Line::Plain(text)) => (None, text),
            Ok(Line::Framed { number, text }) => (Some(number), text),
            Err(Damaged) => return Some(answer(None, "err damaged")),
        };
        if let Some(repeated) = number {
            // The server did not get the answer: the command must not be carried out twice.
            if self.syncing.is_some_and(|(syncing, _)| syncing == number) {
                return Some(answer(number, WAIT));
            }
            if let Some((last, text)) = &self.answered
                && *last == repeated
            {
                return Some(answer(number, text));
            }
        }
        self.syncing = None;
        self.command_at = now;
        let command = Command::parse(text);
        if command == Ok(Command::Sync) {
            self.syncing = Some((number, now));
            return self.tick(now);
        }
        let mut text = Text::new();
        match command.and_then(|command| self.carry_out(&command, now, hardware, &mut text)) {
            Ok(()) if text.is_empty() => _ = text.push_str("ok"),
            Ok(()) => {}
            Err(why) => {
                text.clear();
                _ = write!(text, "err {why}");
            }
        }
        Some(self.answer(number, text))
    }

    /// To be called now and then, and whenever the target takes a report. Gives
    /// the answer to a `sync` when its time has come.
    pub fn tick(&mut self, now: u64) -> Option<Answer> {
        let Some((number, since)) = self.syncing else {
            if now.saturating_sub(self.command_at) > HELD_MS {
                self.command_at = now;
                self.lost = false;
                self.release().ok();
            }
            return None;
        };
        let progress_at = since.max(self.keyboard.taken_at).max(self.pointer.taken_at).max(self.mouse.taken_at);
        let waiting = self.keyboard.count() + self.pointer.count() + self.mouse.count();
        let mut text = Text::new();
        if self.lost || (waiting > 0 && now.saturating_sub(progress_at) > STALL_MS) {
            self.lost = false;
            self.keyboard.abandon();
            self.pointer.abandon();
            self.mouse.abandon();
            _ = write!(text, "err {NOT_TAKEN}");
        } else if waiting == 0 {
            // Its age tells the server whether this board is the one that got what was sent before.
            _ = write!(text, "ok up={now}");
        } else {
            return None;
        }
        self.syncing = None;
        Some(self.answer(number, text))
    }

    /// Only a frame is remembered: a line damaged into something else must not make the board forget what it has
    /// carried out, since the server is about to send it again.
    fn answer(&mut self, number: Option<u16>, text: Text) -> Answer {
        let line = answer(number, &text);
        if let Some(number) = number {
            self.answered = Some((number, text));
        }
        line
    }

    fn release(&mut self) -> Result<(), &'static str> {
        self.keyboard.release()?;
        self.pointer.release()?;
        self.mouse.release()
    }

    fn carry_out(
        &mut self,
        command: &Command,
        now: u64,
        hardware: &mut impl Hardware,
        text: &mut Text,
    ) -> Result<(), &'static str> {
        match command {
            Command::Ping => _ = write!(text, "ok mcp-kvm {}", self.version),
            Command::Echo(words) => {
                write!(text, "ok {words}").map_err(|_| "too long")?;
            }
            Command::Info => {
                let info = Info {
                    version: self.version,
                    mounted: self.usb.mounted,
                    suspended: self.usb.suspended,
                    configurations: self.usb.configurations,
                    boot: self.usb.boot,
                    leds: self.usb.leds,
                    waiting: (self.keyboard.count(), self.pointer.count(), self.mouse.count()),
                    uptime_ms: now,
                    trust: hardware.trust(),
                    wire: None,
                };
                _ = write!(text, "ok {info}");
            }
            Command::Keys(report) => self.keyboard.push(*report)?,
            Command::Type(strokes) => self.type_strokes(strokes)?,
            Command::Pointer { buttons, x, y } => {
                self.pointer.push(PointerReport { buttons: *buttons, x: *x, y: *y, wheel: 0, pan: 0 })?;
            }
            Command::Mouse { buttons, dx, dy } => {
                self.mouse.push(MouseReport { buttons: *buttons, dx: *dx, dy: *dy })?;
            }
            Command::Wheel { dy, dx } => {
                self.pointer.push(PointerReport { wheel: *dy, pan: *dx, ..self.pointer.latest() })?;
            }
            Command::Release => {
                self.lost = false;
                self.release()?;
            }
            Command::UpdateBegin { .. } | Command::UpdateData { .. } | Command::UpdateEnd | Command::UpdateKeep => {
                self.update.carry_out(command, hardware)?;
            }
            Command::Reboot => hardware.reboot(),
            Command::Bootsel => hardware.bootsel(),
            Command::Sync | Command::SelfTest => return Err("unknown command"),
        }
        Ok(())
    }

    fn type_strokes(&mut self, strokes: &[Stroke]) -> Result<(), &'static str> {
        const { assert!(3 * STROKES_MAX < 512) };
        if self.keyboard.room() < 3 * strokes.len() + 1 {
            return Err("full");
        }
        for stroke in strokes {
            // Modifiers go down before the key and stay down across the strokes
            // that share them, as a person holding Shift would do.
            let held = KeyboardReport { mods: stroke.mods, ..KeyboardReport::default() };
            if self.keyboard.latest() != held {
                self.keyboard.push(held)?;
            }
            if stroke.key != 0 {
                self.keyboard.push(KeyboardReport { keys: [stroke.key, 0, 0, 0, 0, 0], ..held })?;
                self.keyboard.push(held)?;
            }
        }
        self.keyboard.release()
    }

    // -- the USB side ---------------------------------------------------------

    /// The target has set the board up, or lost it.
    pub fn usb_changed(&mut self, mounted: bool) {
        self.usb.mounted = mounted;
        self.usb.configurations += u32::from(mounted);
        self.lost |= self.keyboard.restart() | self.pointer.restart() | self.mouse.restart();
    }

    /// The bus was reset: whoever is at the other end has everything to ask again.
    pub fn usb_reset(&mut self) {
        if self.usb.mounted {
            self.usb_changed(false);
        }
        self.usb = Usb { configurations: self.usb.configurations, ..Usb::default() };
    }

    /// Something is to be sent.
    pub fn is_waiting(&self) -> bool {
        !(self.keyboard.waiting.is_empty() && self.pointer.waiting.is_empty() && self.mouse.waiting.is_empty())
    }
}

/// The bridge board: passes lines on, and answers those that start with `!`.
pub struct Bridge {
    version: &'static str,
    update: Update,
}

/// What the bridge board does with a line from the server.
#[derive(Debug, PartialEq, Eq)]
#[expect(
    clippy::large_enum_variant,
    reason = "nothing can be allocated on the boards, and there is only one at a time"
)]
pub enum Handling {
    /// Send it on the wire, as it is.
    PassOn,
    /// It was for the bridge.
    Answer(Answer),
}

impl Bridge {
    pub fn new(version: &'static str) -> Self {
        Self { version, update: Update::default() }
    }

    /// `wire` is the level of the wire; `self_test` sends characters on it and
    /// counts those that come back, out of 32.
    pub fn line(
        &mut self,
        line: &[u8],
        now: u64,
        wire: bool,
        self_test: impl FnOnce() -> u8,
        hardware: &mut impl Hardware,
    ) -> Handling {
        let Some(own) = line.strip_prefix(b"!") else {
            return Handling::PassOn;
        };
        let mut text = Text::new();
        let command = core::str::from_utf8(own).map_err(|_| "unknown command").and_then(Command::parse);
        let done = command.and_then(|command| {
            match command {
                Command::Ping => _ = write!(text, "ok mcp-kvm-bridge {}", self.version),
                Command::Info => {
                    let info = Info {
                        version: self.version,
                        wire: Some(wire),
                        uptime_ms: now,
                        trust: hardware.trust(),
                        ..Info::default()
                    };
                    _ = write!(text, "ok {info}");
                }
                Command::SelfTest => _ = write!(text, "ok {}/32", self_test()),
                Command::Reboot => hardware.reboot(),
                Command::Bootsel => hardware.bootsel(),
                command => self.update.carry_out(&command, hardware)?,
            }
            Ok(())
        });
        match done {
            Ok(()) if text.is_empty() => _ = text.push_str("ok"),
            Ok(()) => {}
            Err(why) => {
                text.clear();
                _ = write!(text, "err {why}");
            }
        }
        Handling::Answer(answer(None, &text))
    }
}

fn answer(number: Option<u16>, text: &str) -> Answer {
    let mut line = Answer::new();
    let written = match number {
        Some(number) => write!(line, "{}", frame::frame(number, text)),
        None => line.write_str(text),
    };
    debug_assert!(written.is_ok());
    line
}

/// Gathers the characters received into lines. A line too long is dropped whole.
pub struct LineReader {
    line: heapless::Vec<u8, LINE_MAX>,
    too_long: bool,
}

impl Default for LineReader {
    fn default() -> Self {
        Self::new()
    }
}

impl LineReader {
    pub const fn new() -> Self {
        Self { line: heapless::Vec::new(), too_long: false }
    }

    /// Adds a character; calls `ready` with the line it completes, or with None
    /// for a line that did not fit.
    pub fn push<T>(&mut self, byte: u8, ready: impl FnOnce(Option<&[u8]>) -> T) -> Option<T> {
        if byte != b'\n' && byte != b'\r' {
            self.too_long |= self.line.push(byte).is_err();
            return None;
        }
        let complete = !self.line.is_empty() || self.too_long;
        let result = complete.then(|| ready((!self.too_long).then_some(&self.line)));
        self.line.clear();
        self.too_long = false;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::frame;

    #[derive(Default)]
    struct Fake {
        image: std::vec::Vec<u8>,
        installed: bool,
        rebooted: bool,
        kept: bool,
    }

    impl Hardware for Fake {
        fn reboot(&mut self) {
            self.rebooted = true;
        }
        fn bootsel(&mut self) {}
        fn trust(&self) -> Trust {
            if self.kept { Trust::Confirmed } else { Trust::Trial }
        }
        fn update_keep(&mut self) -> Result<(), &'static str> {
            self.kept = true;
            Ok(())
        }
        fn update_begin(&mut self, size: u32) -> Result<(), &'static str> {
            self.image.clear();
            if size > 100_000 { Err("too big") } else { Ok(()) }
        }
        fn update_write(&mut self, offset: u32, data: &[u8]) -> Result<(), &'static str> {
            assert_eq!(offset as usize, self.image.len());
            self.image.extend(data);
            Ok(())
        }
        fn update_end(&mut self, size: u32, crc: u32) -> Result<(), &'static str> {
            assert_eq!(size as usize, self.image.len());
            self.installed = crate::command::crc32(0, &self.image) == crc;
            if self.installed { Ok(()) } else { Err("bad image") }
        }
    }

    fn board() -> Target {
        let mut board = Target::new("1.0.0");
        board.usb_changed(true);
        board
    }

    fn say(board: &mut Target, line: &str) -> std::string::String {
        board.line(line.as_bytes(), 1, &mut Fake::default()).map_or("(later)".into(), |a| a.to_string())
    }

    /// Lets the target take everything; returns the keyboard reports.
    fn drain(board: &mut Target, now: &mut u64) -> std::vec::Vec<KeyboardReport> {
        let mut reports = vec![];
        while board.is_waiting() {
            *now += KEY_INTERVAL_MS;
            if let Some(report) = board.keyboard.next(*now) {
                reports.push(report);
                board.keyboard.left(true, *now);
            }
            if board.pointer.next(0).is_some() {
                board.pointer.left(true, *now);
            }
            if board.mouse.next(0).is_some() {
                board.mouse.left(true, *now);
            }
        }
        reports
    }

    fn keys(mods: u8, key: u8) -> KeyboardReport {
        KeyboardReport { mods, keys: [key, 0, 0, 0, 0, 0] }
    }

    #[test]
    fn shift_is_held_across_the_letters_that_share_it() {
        let mut board = board();
        // "ABa": Shift goes down once and comes up before the small letter.
        assert_eq!(say(&mut board, "t 0204 0205 0004"), "ok");
        let sent = drain(&mut board, &mut 0);
        assert_eq!(
            sent,
            [keys(2, 0), keys(2, 4), keys(2, 0), keys(2, 5), keys(2, 0), keys(0, 0), keys(0, 4), keys(0, 0)]
        );
        // Without a modifier there is nothing to do before the key nor after it.
        say(&mut board, "t 0004 0004");
        assert_eq!(drain(&mut board, &mut 0), [keys(0, 4), keys(0, 0), keys(0, 4), keys(0, 0)]);
    }

    #[test]
    fn keyboard_reports_are_spaced() {
        let mut board = board();
        say(&mut board, "t 0004");
        assert_eq!(board.keyboard.next(100), Some(keys(0, 4)));
        assert_eq!(board.keyboard.next(200), None, "the first one has not been taken");
        board.keyboard.left(true, 101);
        assert_eq!(board.keyboard.next(100 + KEY_INTERVAL_MS - 1), None);
        assert_eq!(board.keyboard.next(100 + KEY_INTERVAL_MS), Some(keys(0, 0)));
    }

    #[test]
    fn sync_waits_for_the_target() {
        let mut board = board();
        assert_eq!(say(&mut board, "sync"), "ok up=1");
        say(&mut board, "k 0 4");
        assert_eq!(say(&mut board, "sync"), "(later)");
        assert_eq!(board.keyboard.next(2), Some(keys(0, 4)));
        assert_eq!(board.tick(3), None, "sent, not taken yet");
        board.keyboard.left(true, 4);
        assert_eq!(board.tick(4).unwrap(), "ok up=4");
        assert_eq!(board.tick(5), None, "answered once");
    }

    #[test]
    fn a_target_that_takes_nothing_is_given_up() {
        let mut board = board();
        say(&mut board, "k 1 4");
        let held = board.keyboard.next(1).unwrap();
        board.keyboard.left(true, 1);
        say(&mut board, "t 0005 0006");
        assert_eq!(say(&mut board, "sync"), "(later)");
        assert_eq!(board.tick(STALL_MS), None);
        assert_eq!(board.tick(STALL_MS + 2).unwrap(), "err timeout");
        // The keys that waited are forgotten, and the one it saw held is let go.
        assert_eq!(held, keys(1, 4));
        assert_eq!(drain(&mut board, &mut 6000), [keys(0, 0)]);
    }

    #[test]
    fn release_touches_only_what_is_held() {
        let mut board = board();
        assert_eq!(say(&mut board, "r"), "ok");
        assert!(!board.is_waiting(), "nothing was held: the cursor of the target must not move");
        say(&mut board, "p 1 100 200");
        say(&mut board, "m 2 5 5");
        say(&mut board, "r");
        assert_eq!(board.pointer.next(0), Some(PointerReport { buttons: 1, x: 100, y: 200, wheel: 0, pan: 0 }));
        board.pointer.left(true, 0);
        assert_eq!(board.pointer.next(0), Some(PointerReport { buttons: 0, x: 100, y: 200, wheel: 0, pan: 0 }));
        assert_eq!(board.mouse.next(0), Some(MouseReport { buttons: 2, dx: 5, dy: 5 }));
        board.mouse.left(true, 0);
        assert_eq!(board.mouse.next(0), Some(MouseReport::default()));
        assert_eq!(board.keyboard.next(9), None);
    }

    #[test]
    fn a_silent_server_does_not_leave_a_key_held() {
        let mut board = board();
        say(&mut board, "k 0 4");
        assert_eq!(drain(&mut board, &mut 0), [keys(0, 4)]);
        assert_eq!(board.tick(HELD_MS), None);
        assert!(!board.is_waiting());
        board.tick(HELD_MS + 2);
        assert_eq!(drain(&mut board, &mut 20_000), [keys(0, 0)]);
    }

    #[test]
    fn wheels_count_once_where_the_pointer_is() {
        let mut board = board();
        say(&mut board, "p 0 10 20");
        say(&mut board, "w -1 2");
        say(&mut board, "w 3");
        let mut next = || {
            let report = board.pointer.next(0).unwrap();
            board.pointer.left(true, 0);
            (report.x, report.y, report.wheel, report.pan)
        };
        assert_eq!([next(), next(), next()], [(10, 20, 0, 0), (10, 20, -1, 2), (10, 20, 3, 0)]);
    }

    #[test]
    fn a_command_sent_again_is_carried_out_once() {
        let mut board = board();
        let line = frame(5, "t 0004").to_string();
        let first = say(&mut board, &line);
        assert_eq!(first, frame(5, "ok").to_string());
        assert_eq!(say(&mut board, &line), first);
        assert_eq!(drain(&mut board, &mut 0).len(), 2);
        // Nor when the wire has made something else of the line meanwhile.
        for damaged in ["0005 t 0004", &line[1..], &line.replace("t", "u")] {
            assert!(say(&mut board, damaged).starts_with("err"));
            assert_eq!(say(&mut board, &line), first);
        }
        assert!(!board.is_waiting());
        // The same text under another number is another command.
        say(&mut board, &frame(6, "t 0004").to_string());
        assert_eq!(drain(&mut board, &mut 0).len(), 2);
    }

    #[test]
    fn a_sync_sent_again_is_told_to_wait() {
        let mut board = board();
        say(&mut board, &frame(1, "k 0 4").to_string());
        let sync = frame(2, "sync").to_string();
        assert_eq!(say(&mut board, &sync), "(later)");
        assert_eq!(say(&mut board, &sync), frame(2, "wait").to_string());
        board.keyboard.next(1);
        board.keyboard.left(true, 1);
        let answer = board.tick(1).unwrap();
        assert_eq!(answer, frame(2, "ok up=1").to_string().as_str());
        assert_eq!(say(&mut board, &sync), answer.as_str(), "its answer was lost: the same again");
    }

    #[test]
    fn a_damaged_line_is_not_carried_out() {
        let mut board = board();
        let line = frame(5, "t 0004").to_string().replace("0004", "0005");
        assert_eq!(say(&mut board, &line), "err damaged");
        assert!(!board.is_waiting());
    }

    #[test]
    fn a_report_that_comes_too_late_is_taken_back() {
        let mut board = board();
        say(&mut board, "t 0004 0005");
        assert_eq!(board.keyboard.next(1), Some(keys(0, 4)));
        assert_eq!(say(&mut board, "sync"), "(later)");
        assert!(!board.keyboard.is_late());
        assert_eq!(board.tick(STALL_MS + 2).unwrap(), "err timeout");
        assert!(board.keyboard.is_late(), "it is still in the hands of USB");
        board.keyboard.left(false, 6000);
        assert_eq!(drain(&mut board, &mut 6000), [], "nothing was typed: there is nothing to let go");

        // The target may come for it at that very moment: the key is then held, and has to be let go.
        say(&mut board, "t 0004 0005");
        board.keyboard.next(6000);
        assert_eq!(board.line(b"sync", 6001, &mut Fake::default()), None);
        assert_eq!(board.tick(6002 + STALL_MS).unwrap(), "err timeout");
        board.keyboard.left(true, 12_000);
        assert_eq!(drain(&mut board, &mut 12_000), [keys(0, 0)]);
        // What follows is not touched.
        say(&mut board, "t 0006");
        assert_eq!(drain(&mut board, &mut 13_000), [keys(0, 6), keys(0, 0)]);
    }

    #[test]
    fn a_restarted_target_remembers_nothing_held() {
        let mut board = board();
        say(&mut board, "k 1 4");
        board.keyboard.next(1);
        board.keyboard.left(true, 1);
        board.usb_changed(false);
        board.usb_changed(true);
        assert_eq!(board.usb.configurations, 2);
        assert!(!board.is_waiting());
        assert_eq!(say(&mut board, "sync"), "ok up=1");
        assert_eq!(say(&mut board, "r"), "ok");
        assert!(!board.is_waiting());
    }

    #[test]
    fn a_restart_of_the_target_is_not_taken_for_success() {
        let mut board = board();
        let take = |board: &mut Target| {
            board.keyboard.next(100).unwrap();
            board.keyboard.left(true, 100);
        };
        say(&mut board, "t 0004 0005");
        take(&mut board);
        board.usb_reset();
        board.usb_changed(true);
        assert_eq!(say(&mut board, "sync"), "err timeout", "the second key is lost");
        assert_eq!(say(&mut board, "sync"), "ok up=1", "it has been said");

        // Ctrl+Alt+Del restarts the target before it takes the end of it: nothing is missing.
        say(&mut board, "k 5");
        say(&mut board, "k 5 4c");
        say(&mut board, "k 5");
        say(&mut board, "k");
        board.keyboard.next_at = 0;
        take(&mut board);
        board.keyboard.next_at = 0;
        take(&mut board);
        board.usb_reset();
        board.usb_changed(true);
        assert_eq!(say(&mut board, "sync"), "ok up=1");

        // The same with the mouse: a button let go does not count, a move does.
        say(&mut board, "m 1 0 0");
        say(&mut board, "m 0 0 0");
        board.mouse.next(0);
        board.mouse.left(true, 0);
        board.usb_reset();
        assert_eq!(say(&mut board, "sync"), "ok up=1");
        say(&mut board, "p 0 1 1");
        board.usb_reset();
        board.usb_changed(true);
        assert_eq!(say(&mut board, "sync"), "err timeout");

        // What a server left without asking about it does not count against the next one.
        for forgiven in ["r", ""] {
            say(&mut board, "t 0004");
            board.usb_changed(true);
            say(&mut board, forgiven);
            if forgiven.is_empty() {
                board.tick(HELD_MS + 2);
            }
            assert_eq!(say(&mut board, "sync"), "ok up=1");
        }
    }

    #[test]
    fn a_reset_of_the_bus_wakes_the_board_up() {
        let mut board = board();
        board.usb = Usb { suspended: true, boot: (true, true), leds: 2, ..board.usb };
        board.usb_reset();
        assert_eq!(board.usb, Usb { configurations: 1, ..Usb::default() });
    }

    #[test]
    fn a_full_queue_is_refused_whole() {
        let mut board = board();
        let strokes = "t".to_string() + &" 0004".repeat(120);
        assert_eq!(say(&mut board, &strokes), "ok");
        assert_eq!(say(&mut board, &strokes), "err full");
        assert_eq!(drain(&mut board, &mut 0).len(), 240, "nothing of the refused line was queued");
        for _ in 0..256 {
            assert_eq!(say(&mut board, "m 0 1 1"), "ok");
        }
        assert_eq!(say(&mut board, "m 0 1 1"), "err full");
    }

    #[test]
    fn a_new_firmware_arrives_whole_or_not_at_all() {
        let image: std::vec::Vec<u8> = (0..1000u32).map(|i| (i * 7) as u8).collect();
        let crc = crate::command::crc32(0, &image);
        let mut hardware = Fake::default();
        let mut board = board();
        let mut tell =
            |command: Command| board.line(command.to_string().as_bytes(), 1, &mut hardware).unwrap().to_string();
        assert_eq!(tell(Command::UpdateEnd), "err no update begun");
        assert_eq!(tell(Command::UpdateBegin { size: 200_000, crc }), "err too big");
        assert_eq!(tell(Command::UpdateBegin { size: 1000, crc }), "ok");
        let piece = |i: usize| Command::UpdateData {
            offset: (i * CHUNK) as u32,
            data: image[i * CHUNK..(i * CHUNK + CHUNK).min(1000)].iter().copied().collect(),
        };
        assert_eq!(tell(piece(0)), "ok");
        assert_eq!(tell(piece(2)), "err piece out of place");
        assert_eq!(tell(piece(1)), "ok");
        assert_eq!(tell(piece(1)), "ok", "repeated, written once");
        assert_eq!(tell(Command::UpdateEnd), "err image incomplete");
        assert_eq!(tell(piece(2)), "err no update begun", "an update refused starts again from the beginning");
        for command in [Command::UpdateBegin { size: 1000, crc }, piece(0), piece(1), piece(2), piece(3)] {
            assert_eq!(tell(command), "ok");
        }
        assert_eq!(tell(Command::UpdateEnd), "ok");
        assert!(tell(Command::Info).ends_with("fw=trial"));
        assert_eq!(tell(Command::UpdateKeep), "ok");
        assert!(tell(Command::Info).ends_with("fw=confirmed"));
        assert!(hardware.installed);
        assert_eq!(hardware.image, image);
    }

    #[test]
    fn the_bridge_answers_for_itself_only() {
        let mut bridge = Bridge::new("1.0.0");
        let mut say = |line: &str| bridge.line(line.as_bytes(), 7, true, || 32, &mut Fake::default());
        assert_eq!(say("info"), Handling::PassOn);
        assert_eq!(say(&frame(1, "k").to_string()), Handling::PassOn);
        let told = |text: &str| Handling::Answer(text.try_into().unwrap());
        assert_eq!(say("!ping"), told("ok mcp-kvm-bridge 1.0.0"));
        assert_eq!(say("!info"), told("ok ver=1.0.0 wire=1 up=7 fw=trial"));
        assert_eq!(say("!selftest"), told("ok 32/32"));
        assert_eq!(say("!k 0 4"), told("err unknown command"));
        assert_eq!(say("!"), told("err unknown command"));
    }

    #[test]
    fn lines_are_cut_where_they_end() {
        let mut reader = LineReader::new();
        let mut lines = vec![];
        let long = "x".repeat(LINE_MAX + 1);
        for byte in format!("info\r\n\n{long}\nk\n").bytes() {
            reader.push(byte, |line| lines.push(line.map(|l| std::string::String::from_utf8_lossy(l).into_owned())));
        }
        assert_eq!(lines, [Some("info".to_string()), None, Some("k".to_string())]);
    }
}
