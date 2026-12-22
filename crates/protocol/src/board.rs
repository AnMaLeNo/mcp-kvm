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
            _ => return Err("unknown command"),
        }
        Ok(())
    }
}

/// A report that says what is held.
pub trait Report: Copy + Default {
    /// The same with nothing held, or None if nothing is.
    fn released(&self) -> Option<Self>;
}

impl Report for KeyboardReport {
    fn released(&self) -> Option<Self> {
        (*self != Self::default()).then(Self::default)
    }
}

impl Report for PointerReport {
    fn released(&self) -> Option<Self> {
        (self.buttons != 0).then_some(Self { buttons: 0, wheel: 0, pan: 0, ..*self })
    }
}

impl Report for MouseReport {
    fn released(&self) -> Option<Self> {
        (self.buttons != 0).then(Self::default)
    }
}

/// The reports of one USB interface on their way to the target.
pub struct Outbox<R, const N: usize> {
    waiting: Deque<R, N>,
    /// Handed to USB, not taken by the target yet.
    leaving: Option<R>,
    /// Last report the target took.
    taken: R,
}

impl<R: Report, const N: usize> Outbox<R, N> {
    fn new(taken: R) -> Self {
        Self { waiting: Deque::new(), leaving: None, taken }
    }

    /// What the target will see once everything here has left.
    fn latest(&self) -> R {
        *self.waiting.back().or(self.leaving.as_ref()).unwrap_or(&self.taken)
    }

    fn room(&self) -> usize {
        N - self.waiting.len()
    }

    fn push(&mut self, report: R) -> Result<(), &'static str> {
        self.waiting.push_back(report).map_err(|_| "full")
    }

    fn release(&mut self) -> Result<(), &'static str> {
        self.latest().released().map_or(Ok(()), |report| self.push(report))
    }

    fn is_empty(&self) -> bool {
        self.waiting.is_empty() && self.leaving.is_none()
    }

    fn next(&mut self) -> Option<R> {
        if self.leaving.is_none() {
            self.leaving = self.waiting.pop_front();
            return self.leaving;
        }
        None
    }

    fn taken(&mut self) {
        if let Some(report) = self.leaving.take() {
            self.taken = report;
        }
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
    pub trust: Trust,
    version: &'static str,
    keyboard: Outbox<KeyboardReport, 512>,
    pointer: Outbox<PointerReport, 128>,
    mouse: Outbox<MouseReport, 256>,
    update: Update,
    /// When the next keyboard report may leave.
    key_at: u64,
    /// When the target last took something, or was last expected to.
    progress_at: u64,
    command_at: u64,
    /// A `sync` waits for its answer, with the number of its frame.
    syncing: Option<Option<u16>>,
    /// The last frame carried out, and what was answered.
    answered: Option<(u16, Text)>,
}

impl Target {
    pub fn new(version: &'static str, trust: Trust) -> Self {
        let centre = PointerReport { x: POINTER_MAX / 2, y: POINTER_MAX / 2, ..PointerReport::default() };
        Self {
            usb: Usb::default(),
            trust,
            version,
            keyboard: Outbox::new(KeyboardReport::default()),
            pointer: Outbox::new(centre),
            mouse: Outbox::new(MouseReport::default()),
            update: Update::default(),
            key_at: 0,
            progress_at: 0,
            command_at: 0,
            syncing: None,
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
            if self.syncing == Some(number) {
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
            self.syncing = Some(number);
            self.progress_at = now;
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

    /// True once a command has been understood: this firmware can be reached.
    pub fn heard(&self) -> bool {
        self.command_at != 0
    }

    /// To be called now and then, and whenever the target takes a report. Gives
    /// the answer to a `sync` when its time has come.
    pub fn tick(&mut self, now: u64) -> Option<Answer> {
        if now.saturating_sub(self.command_at) > HELD_MS {
            self.command_at = now;
            self.release().ok();
        }
        let number = self.syncing?;
        let text = if self.keyboard.is_empty() && self.pointer.is_empty() && self.mouse.is_empty() {
            "ok"
        } else if now.saturating_sub(self.progress_at) > STALL_MS {
            // Forget what is waiting, then let go of what the target last saw held.
            self.forget();
            self.release().ok();
            "err timeout"
        } else {
            return None;
        };
        debug_assert!(text == "ok" || &text[4..] == NOT_TAKEN);
        self.syncing = None;
        Some(self.answer(number, Text::try_from(text).unwrap_or_default()))
    }

    fn answer(&mut self, number: Option<u16>, text: Text) -> Answer {
        let line = answer(number, &text);
        self.answered = number.map(|number| (number, text));
        line
    }

    fn forget(&mut self) {
        self.keyboard.waiting.clear();
        self.pointer.waiting.clear();
        self.mouse.waiting.clear();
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
                let count = |n: usize, leaving: bool| n as u16 + u16::from(leaving);
                let info = Info {
                    version: self.version,
                    mounted: self.usb.mounted,
                    suspended: self.usb.suspended,
                    configurations: self.usb.configurations,
                    boot: self.usb.boot,
                    leds: self.usb.leds,
                    waiting: (
                        count(self.keyboard.waiting.len(), self.keyboard.leaving.is_some()),
                        count(self.pointer.waiting.len(), self.pointer.leaving.is_some()),
                        count(self.mouse.waiting.len(), self.mouse.leaving.is_some()),
                    ),
                    uptime_ms: now,
                    trust: self.trust,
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
            Command::Release => self.release()?,
            Command::UpdateBegin { .. } | Command::UpdateData { .. } | Command::UpdateEnd => {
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

    /// The target has set the board up, or lost it: what was on its way is gone,
    /// and the target remembers nothing held.
    pub fn usb_changed(&mut self, mounted: bool) {
        self.usb.mounted = mounted;
        self.usb.configurations += u32::from(mounted);
        self.forget();
        self.keyboard = Outbox::new(KeyboardReport::default());
        self.pointer = Outbox::new(self.pointer.taken.released().unwrap_or(self.pointer.taken));
        self.mouse = Outbox::new(MouseReport::default());
    }

    /// Something waits to be sent.
    pub fn is_waiting(&self) -> bool {
        !(self.keyboard.waiting.is_empty() && self.pointer.waiting.is_empty() && self.mouse.waiting.is_empty())
    }

    /// The next report for a free interface; [`Self::keyboard_taken`] says when the target has it.
    pub fn next_keyboard(&mut self, now: u64) -> Option<KeyboardReport> {
        if now < self.key_at {
            return None;
        }
        let report = self.keyboard.next()?;
        self.key_at = now + KEY_INTERVAL_MS;
        Some(report)
    }

    pub fn next_pointer(&mut self) -> Option<PointerReport> {
        self.pointer.next()
    }

    pub fn next_mouse(&mut self) -> Option<MouseReport> {
        self.mouse.next()
    }

    pub fn keyboard_taken(&mut self, now: u64) {
        self.keyboard.taken();
        self.progress_at = now;
    }

    pub fn pointer_taken(&mut self, now: u64) {
        self.pointer.taken();
        self.progress_at = now;
    }

    pub fn mouse_taken(&mut self, now: u64) {
        self.mouse.taken();
        self.progress_at = now;
    }
}

/// The bridge board: passes lines on, and answers those that start with `!`.
pub struct Bridge {
    pub trust: Trust,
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
    pub fn new(version: &'static str, trust: Trust) -> Self {
        Self { trust, version, update: Update::default() }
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
                        trust: self.trust,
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
    }

    impl Hardware for Fake {
        fn reboot(&mut self) {
            self.rebooted = true;
        }
        fn bootsel(&mut self) {}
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
        let mut board = Target::new("1.0.0", Trust::Confirmed);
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
            if let Some(report) = board.next_keyboard(*now) {
                reports.push(report);
                board.keyboard_taken(*now);
            }
            if board.next_pointer().is_some() {
                board.pointer_taken(*now);
            }
            if board.next_mouse().is_some() {
                board.mouse_taken(*now);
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
        assert_eq!(board.next_keyboard(100), Some(keys(0, 4)));
        assert_eq!(board.next_keyboard(200), None, "the first one has not been taken");
        board.keyboard_taken(101);
        assert_eq!(board.next_keyboard(100 + KEY_INTERVAL_MS - 1), None);
        assert_eq!(board.next_keyboard(100 + KEY_INTERVAL_MS), Some(keys(0, 0)));
    }

    #[test]
    fn sync_waits_for_the_target() {
        let mut board = board();
        assert_eq!(say(&mut board, "sync"), "ok");
        say(&mut board, "k 0 4");
        assert_eq!(say(&mut board, "sync"), "(later)");
        assert_eq!(board.next_keyboard(2), Some(keys(0, 4)));
        assert_eq!(board.tick(3), None, "sent, not taken yet");
        board.keyboard_taken(4);
        assert_eq!(board.tick(4).unwrap(), "ok");
        assert_eq!(board.tick(5), None, "answered once");
    }

    #[test]
    fn a_target_that_takes_nothing_is_given_up() {
        let mut board = board();
        say(&mut board, "k 1 4");
        let held = board.next_keyboard(1).unwrap();
        board.keyboard_taken(1);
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
        assert_eq!(board.next_pointer(), Some(PointerReport { buttons: 1, x: 100, y: 200, wheel: 0, pan: 0 }));
        board.pointer_taken(0);
        assert_eq!(board.next_pointer(), Some(PointerReport { buttons: 0, x: 100, y: 200, wheel: 0, pan: 0 }));
        assert_eq!(board.next_mouse(), Some(MouseReport { buttons: 2, dx: 5, dy: 5 }));
        board.mouse_taken(0);
        assert_eq!(board.next_mouse(), Some(MouseReport::default()));
        assert_eq!(board.next_keyboard(9), None);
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
            let report = board.next_pointer().unwrap();
            board.pointer_taken(0);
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
        board.next_keyboard(1);
        board.keyboard_taken(1);
        let answer = board.tick(1).unwrap();
        assert_eq!(answer, frame(2, "ok").to_string().as_str());
        assert_eq!(say(&mut board, &sync), answer.as_str(), "its answer was lost: the same again");
    }

    #[test]
    fn a_damaged_line_is_not_carried_out() {
        let mut board = board();
        let line = frame(5, "t 0004").to_string().replace("0004", "0005");
        assert_eq!(say(&mut board, &line), "err damaged");
        assert!(!board.is_waiting());
        assert!(!board.heard());
    }

    #[test]
    fn a_restarted_target_remembers_nothing_held() {
        let mut board = board();
        say(&mut board, "k 1 4");
        board.next_keyboard(1);
        board.keyboard_taken(1);
        say(&mut board, "t 0005");
        board.usb_changed(false);
        board.usb_changed(true);
        assert_eq!(board.usb.configurations, 2);
        assert!(!board.is_waiting());
        assert_eq!(say(&mut board, "sync"), "ok");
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
        assert!(hardware.installed);
        assert_eq!(hardware.image, image);
    }

    #[test]
    fn the_bridge_answers_for_itself_only() {
        let mut bridge = Bridge::new("1.0.0", Trust::Confirmed);
        let mut say = |line: &str| bridge.line(line.as_bytes(), 7, true, || 32, &mut Fake::default());
        assert_eq!(say("info"), Handling::PassOn);
        assert_eq!(say(&frame(1, "k").to_string()), Handling::PassOn);
        let told = |text: &str| Handling::Answer(text.try_into().unwrap());
        assert_eq!(say("!ping"), told("ok mcp-kvm-bridge 1.0.0"));
        assert_eq!(say("!info"), told("ok ver=1.0.0 wire=1 up=7 fw=confirmed"));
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
