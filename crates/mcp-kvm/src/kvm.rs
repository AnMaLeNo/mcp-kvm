//! Carries out actions on the target, in screenshot coordinates.
use std::time::{Duration, Instant};

use kvm_protocol::command::{Command, Stroke};
use kvm_protocol::hid::{KeyboardReport, leds, mods};
use serde_json::json;

use crate::actions::{
    Action, Click, Direction, Drag, Image, Key, Move, Outcome, Screenshot, Scroll, SetKeyboardLayout, TypeText, Zoom,
};
use crate::capture::{Camera, Frame};
use crate::flash;
use crate::hands::{Hands, QUICKEST, Stop};
use crate::keyboard::{CAPS_LOCK, Keyboard, NUM_LOCK, Typing, keypad, modifier};
use crate::link::Board;
use crate::picture::{Area, Detail, Gray, Rgb};
use crate::pointer::Pointer;
use crate::settings::Settings;
use crate::{Error, Result};

/// Keystrokes sent before waiting for the target to take them.
const STROKES_AT_ONCE: usize = 60;
/// Mean difference between two small pictures of the screen, out of 255, below
/// which nothing has changed: a cursor that moves or blinks stays under it.
const STILL: f32 = 0.15;
/// The screen has settled when it has not changed for this long.
const SETTLED: Duration = Duration::from_millis(250);
/// Time given to the target to begin to react.
const TO_REACT: Duration = Duration::from_millis(700);
/// Time given to the screen to settle.
const TO_SETTLE: Duration = Duration::from_secs(3);
/// Looks at a black screen after the key that should wake it, a second apart.
const WAKE_LOOKS: u32 = 4;
/// The longest an action may be asked to last: the others wait meanwhile.
const LONGEST: f64 = 60.0;

pub struct Kvm {
    hands: Hands,
    pointer: Pointer,
    keyboard: Keyboard,
    /// The last screen returned, small: what "changed" is measured from.
    shown: Option<Gray>,
}

impl Kvm {
    pub fn new(board: Board, camera: Camera, settings: &Settings, stop: Stop) -> Self {
        Self {
            hands: Hands::new(board, camera, settings.screen(), stop),
            pointer: Pointer::new(settings.pointer),
            keyboard: Keyboard::new(settings.layout, settings.target_os),
            shown: None,
        }
    }

    /// Carries out an action to its end. `abandoned` tells that nobody waits for
    /// the result any more, which cuts short what only looks at the screen.
    pub fn perform(&mut self, action: Action, abandoned: &dyn Fn() -> bool) -> Result<Outcome> {
        self.hands.board.begin();
        // The screen as it is just before the action, if somebody has been looking.
        let before = self.hands.camera.latest().and_then(|frame| frame.data.gray(Detail::Eighth));
        let result = match action {
            Action::Screenshot(ask) => return self.screenshot(&ask, abandoned),
            Action::Zoom(area) => return self.zoom(&area),
            Action::Status => return self.status(),
            Action::SetKeyboardLayout(ask) => return self.set_keyboard_layout(&ask),
            Action::Raw(line) => return self.hands.board.raw(&line).map(Outcome::from),
            Action::Flash(ask) => {
                return flash::update(&mut self.hands.board, ask.which, &ask.image).map(Outcome::from);
            }
            Action::Click(ask) => self.click(&ask).map(|text| (text, ask.screenshot)),
            Action::Move(ask) => self.move_to(&ask).map(|text| (text, ask.screenshot)),
            Action::Drag(ask) => self.drag(&ask).map(|text| (text, ask.screenshot)),
            Action::Scroll(ask) => self.scroll(&ask).map(|text| (text, ask.screenshot)),
            Action::TypeText(ask) => self.type_text(&ask).map(|text| (text, ask.screenshot)),
            Action::Key(ask) => self.key(&ask, abandoned).map(|text| (text, ask.screenshot)),
            Action::RecalibratePointer(ask) => self
                .pointer
                .recalibrate(&mut self.hands)
                .and_then(|()| self.hands.sync())
                .map(|()| (format!("Pointer recalibrated.{}", self.mouse_used()), ask.screenshot)),
        };
        match result {
            Ok((text, false)) => Ok(text.into()),
            Ok((text, true)) => self.with_screen(text, before),
            Err(error) => {
                self.let_go_after(&error);
                Err(error)
            }
        }
    }

    /// Whatever step failed, nothing stays held on the target.
    fn let_go_after(&mut self, error: &Error) {
        // Nothing was sent in the first case, and the board has already done it in the second.
        if !matches!(error, Error::Invalid(_) | Error::NotTaken) {
            self.hands.release();
        }
    }

    // -- screen ----------------------------------------------------------------

    /// The text, and the screen once it has settled. An action that was carried
    /// out is not reported as failed because the screen cannot be read.
    fn with_screen(&mut self, text: String, before: Option<Gray>) -> Result<Outcome> {
        match self.settled(before.as_ref(), TO_REACT) {
            Ok((picture, true)) => self.show(text, &picture),
            Ok((picture, false)) => {
                self.show(format!("{text} The screen was still changing when this was taken."), &picture)
            }
            Err(error) => Ok(format!("{text} The screen could not be read: {error}").into()),
        }
    }

    fn show(&mut self, text: String, picture: &Rgb) -> Result<Outcome> {
        self.shown = Some(small(picture));
        let (width, height) = self.hands.screen;
        let data = picture.scaled(None, width as usize, height as usize).to_jpeg(88)?;
        Ok(Outcome { text, image: Some(Image { mime: "image/jpeg".into(), data }) })
    }

    /// The screen once it has stopped changing after the last input. `before` is
    /// what it was before that input: as long as nothing has changed, the target is
    /// given `to_react` to begin. The flag is false if it never held still.
    fn settled(&self, before: Option<&Gray>, to_react: Duration) -> Result<(Rgb, bool)> {
        let since = self.hands.last_input();
        let (mut frame, mut reference) = self.look_small(since + QUICKEST)?;
        let mut still_since = frame.at;
        let mut changed = before.is_some_and(|before| differs(before, &reference));
        loop {
            // Compared with the first still frame rather than the previous one: a
            // slow fade changes little from one frame to the next.
            let held = frame.at - still_since;
            if held >= SETTLED && (changed || frame.at >= since + to_react) {
                break;
            }
            if frame.at >= since + TO_SETTLE.max(to_react) {
                return Ok((read(&frame)?, false));
            }
            let (next, small) = self.look_small(frame.at + Duration::from_millis(30))?;
            if differs(&reference, &small) {
                (reference, still_since, changed) = (small, next.at, true);
            }
            frame = next;
        }
        Ok((read(&frame)?, true))
    }

    /// The first frame later than `after` that is not damaged, and a small picture of it.
    fn look_small(&self, mut after: Instant) -> Result<(Frame, Gray)> {
        for _ in 0..30 {
            let frame = self.hands.camera.frame(after)?;
            if let Some(small) = frame.data.gray(Detail::Eighth) {
                return Ok((frame, small));
            }
            after = frame.at;
        }
        Err(Error::Screen("the capture dongle only sends damaged pictures".into()))
    }

    fn screenshot(&mut self, ask: &Screenshot, abandoned: &dyn Fn() -> bool) -> Result<Outcome> {
        let mut note = String::new();
        let wait = seconds("wait_seconds", ask.wait_seconds, LONGEST)?;
        if !wait.is_zero() {
            note = match self.wait_for_change(wait, abandoned)? {
                Some(time) => format!(" It changed after {:.0} s.", time.as_secs_f32()),
                None => format!(" It has not changed in {} s.", ask.wait_seconds),
            };
        }
        let after = self.hands.last_input() + QUICKEST;
        let (mut picture, _) = self.hands.camera.rgb(after)?;
        if picture.gray().is_black() {
            match self.wake()? {
                Ok(woken) => {
                    picture = woken;
                    note += " It was all black: Shift was pressed to wake the display.";
                }
                Err(why) => {
                    self.shown = Some(small(&picture));
                    return Ok(format!("No picture: the screen is all black, {why}").into());
                }
            }
        }
        let (width, height) = self.hands.screen;
        self.show(format!("Screen is {width}x{height}.{note}"), &picture)
    }

    /// Waits until the screen differs from the last one returned, then holds
    /// still. Gives the time it took, or None if nothing changed.
    fn wait_for_change(&mut self, limit: Duration, abandoned: &dyn Fn() -> bool) -> Result<Option<Duration>> {
        let start = Instant::now();
        let (mut frame, now) = self.look_small(start)?;
        let reference = self.shown.take().filter(|shown| shown.pixels.len() == now.pixels.len()).unwrap_or(now.clone());
        let mut small = now;
        while !differs(&reference, &small) {
            if frame.at >= start + limit || abandoned() {
                return Ok(None);
            }
            if self.hands.stop.is_asked() {
                return Err(Error::Stopping);
            }
            (frame, small) = self.look_small(frame.at + Duration::from_millis(100))?;
        }
        let time = frame.at - start;
        let settle_by = frame.at + TO_SETTLE;
        let mut still_since = frame.at;
        while frame.at - still_since < SETTLED && frame.at < settle_by {
            let (next, next_small) = self.look_small(frame.at + Duration::from_millis(50))?;
            if differs(&small, &next_small) {
                (small, still_since) = (next_small, next.at);
            }
            frame = next;
        }
        Ok(Some(time))
    }

    /// Presses a key that types nothing, then watches a black screen for a few
    /// seconds. Gives the picture that came back, or why there is none.
    fn wake(&mut self) -> Result<Result<Rgb, String>> {
        let press = |hands: &mut Hands| {
            hands.keys(KeyboardReport { mods: mods::SHIFT, keys: [0; 6] })?;
            hands.sync()?;
            hands.keys(KeyboardReport::default())?;
            hands.sync()
        };
        let pressed = press(&mut self.hands);
        if let Err(error) = &pressed {
            self.let_go_after(error);
        }
        let taken = match pressed {
            Ok(()) => "after Shift was pressed to wake it",
            // It may well be waking up: many computers set their USB devices up anew then, and lose the key.
            Err(Error::NotTaken) => "without taking the Shift key pressed to wake it",
            Err(Error::Stopping) => return Err(Error::Stopping),
            Err(error) => return Ok(Err(format!("and Shift could not be pressed to wake it: {error}"))),
        };
        for _ in 0..WAKE_LOOKS {
            self.hands.pause(Duration::from_secs(1))?;
            let (gray, _) = self.hands.camera.gray(Instant::now(), Detail::Full)?;
            if !gray.is_black() {
                // The picture may come back as a fade from black.
                return Ok(Ok(self.settled(None, Duration::ZERO)?.0));
            }
        }
        Ok(Err(format!(
            "and stayed black for {WAKE_LOOKS} s {taken}. The target may be off, in deep sleep, or really showing a \
             black screen."
        )))
    }

    fn zoom(&mut self, ask: &Zoom) -> Result<Outcome> {
        self.hands.check_point(ask.x, ask.y)?;
        if ask.width < 1 || ask.height < 1 {
            return Err(Error::Invalid("a region is at least 1x1".into()));
        }
        let (picture, _) = self.hands.camera.rgb(self.hands.last_input() + QUICKEST)?;
        let (screen_width, screen_height) = self.hands.screen;
        // The region at the full resolution of the capture.
        let to_frame = |value: i32, screen: i32, frame: usize| {
            (f64::from(value.clamp(0, screen)) * frame as f64 / f64::from(screen)).round() as usize
        };
        let left = to_frame(ask.x, screen_width, picture.width);
        let top = to_frame(ask.y, screen_height, picture.height);
        let right = to_frame(ask.x.saturating_add(ask.width), screen_width, picture.width).max(left + 1);
        let bottom = to_frame(ask.y.saturating_add(ask.height), screen_height, picture.height).max(top + 1);
        let area = Area { x: left, y: top, width: right - left, height: bottom - top };
        // Small regions are enlarged, since it is small text that one zooms on.
        let (most_width, most_height) = (f64::from(screen_width), f64::from(screen_height));
        let factor = (most_width / area.width as f64).min(most_height / area.height as f64).min(3.0);
        let size = |length: usize| ((length as f64 * factor).round() as usize).max(1);
        let picture = picture.scaled(Some(area), size(area.width), size(area.height));
        let (mut mime, mut data) = ("image/png", picture.to_png()?);
        if data.len() > 1_000_000 {
            (mime, data) = ("image/jpeg", picture.to_jpeg(92)?);
        }
        Ok(Outcome {
            text: format!(
                "Region {}x{} at ({}, {}), shown {}x{}.",
                ask.width, ask.height, ask.x, ask.y, picture.width, picture.height
            ),
            image: Some(Image { mime: mime.into(), data }),
        })
    }

    // -- pointer ---------------------------------------------------------------

    fn mouse_used(&self) -> String {
        format!(" Mouse used: {}.", self.pointer.describe(true))
    }

    fn move_to(&mut self, ask: &Move) -> Result<String> {
        self.hands.check_point(ask.x, ask.y)?;
        self.pointer.go(&mut self.hands, ask.x, ask.y)?;
        self.hands.sync()?;
        Ok(format!("Moved to ({}, {}).{}", ask.x, ask.y, self.mouse_used()))
    }

    fn click(&mut self, ask: &Click) -> Result<String> {
        let what = match ask.count {
            1 => "Clicked",
            2 => "Double-clicked",
            3 => "Triple-clicked",
            _ => return Err(Error::Invalid("count is 1, 2 or 3".into())),
        };
        self.hands.check_point(ask.x, ask.y)?;
        let mut held = 0;
        for name in ask.modifiers.split('+').map(|name| name.trim().to_lowercase()).filter(|name| !name.is_empty()) {
            held |= modifier(&name)
                .ok_or_else(|| Error::Invalid(format!("unknown modifier {name:?}: use ctrl, shift, alt or win")))?;
        }
        let hands = &mut self.hands;
        self.pointer.go(hands, ask.x, ask.y)?;
        if held != 0 {
            hands.keys(KeyboardReport { mods: held, keys: [0; 6] })?;
        }
        // Let the target notice the cursor before the press.
        hands.sync()?;
        hands.pause(Duration::from_millis(40))?;
        for i in 0..ask.count {
            if i > 0 {
                hands.pause(Duration::from_millis(70))?;
            }
            self.pointer.press(hands, ask.button.bit())?;
            hands.pause(Duration::from_millis(40))?;
            self.pointer.press(hands, 0)?;
        }
        if held != 0 {
            hands.sync()?;
            hands.keys(KeyboardReport::default())?;
        }
        hands.sync()?;
        Ok(format!("{what} {} at ({}, {}).{}", ask.button.name(), ask.x, ask.y, self.mouse_used()))
    }

    fn drag(&mut self, ask: &Drag) -> Result<String> {
        const STEPS: i32 = 16;
        self.hands.check_point(ask.from_x, ask.from_y)?;
        self.hands.check_point(ask.to_x, ask.to_y)?;
        let (hands, button) = (&mut self.hands, ask.button.bit());
        self.pointer.go(hands, ask.from_x, ask.from_y)?;
        hands.sync()?;
        hands.pause(Duration::from_millis(50))?;
        self.pointer.press(hands, button)?;
        hands.pause(Duration::from_millis(100))?;
        for i in 1..=STEPS {
            let at = |from: i32, to: i32| from + (f64::from((to - from) * i) / f64::from(STEPS)).round() as i32;
            self.pointer.drag(hands, button, at(ask.from_x, ask.to_x), at(ask.from_y, ask.to_y))?;
            hands.pause(Duration::from_millis(20))?;
        }
        hands.sync()?;
        hands.pause(Duration::from_millis(100))?;
        self.pointer.press(hands, 0)?;
        hands.sync()?;
        let (from, to) = ((ask.from_x, ask.from_y), (ask.to_x, ask.to_y));
        // The cursor cannot be searched for while a button is held: moving it would drag something about.
        let doubt = if self.pointer.is_uneven() {
            " This target makes the mouse go faster or slower with speed: the end of the drag may be off, check it."
        } else {
            ""
        };
        Ok(format!("Dragged from {from:?} to {to:?}.{}{doubt}", self.mouse_used()))
    }

    fn scroll(&mut self, ask: &Scroll) -> Result<String> {
        if !(1..=100).contains(&ask.amount) {
            return Err(Error::Invalid("amount is between 1 and 100 notches".into()));
        }
        self.hands.check_point(ask.x, ask.y)?;
        let (dy, dx) = match ask.direction {
            Direction::Up => (1, 0),
            Direction::Down => (-1, 0),
            Direction::Right => (0, 1),
            Direction::Left => (0, -1),
        };
        let hands = &mut self.hands;
        self.pointer.go(hands, ask.x, ask.y)?;
        hands.sync()?;
        hands.pause(Duration::from_millis(40))?;
        for _ in 0..ask.amount {
            self.pointer.wheel(hands, dy, dx)?;
            hands.pause(Duration::from_millis(15))?;
        }
        hands.sync()?;
        let direction = ask.direction.name();
        Ok(format!("Scrolled {direction} {} at ({}, {}).{}", ask.amount, ask.x, ask.y, self.mouse_used()))
    }

    // -- keyboard --------------------------------------------------------------

    fn key(&mut self, ask: &Key, abandoned: &dyn Fn() -> bool) -> Result<String> {
        if !(1..=200).contains(&ask.repeat) {
            return Err(Error::Invalid("repeat is between 1 and 200".into()));
        }
        let hold = seconds("hold_seconds", ask.hold_seconds, 20.0)?;
        let interval = seconds("interval_seconds", ask.interval_seconds, 20.0)?;
        if (ask.hold_seconds + ask.interval_seconds) * f64::from(ask.repeat) > LONGEST {
            return Err(Error::Invalid(format!("that would last more than {LONGEST} s: do it in several calls")));
        }
        let report = self.keyboard.combination(&ask.keys)?;
        // Tapping a key while the target restarts, to enter its firmware setup:
        // there are moments when it takes nothing, and the board itself may restart.
        let tapping = ask.repeat > 1 && !interval.is_zero();
        let end = Instant::now() + (interval + hold) * ask.repeat + Duration::from_secs(5);
        let (mut missed, mut failure) = (0, None);
        for i in 0..ask.repeat {
            if i > 0 {
                self.hands.pause(interval)?;
            }
            if tapping && (Instant::now() > end || abandoned()) {
                missed += ask.repeat - i;
                break;
            }
            failure = match self.press(report, hold, tapping) {
                Err(error @ (Error::Board(_) | Error::NotTaken)) if tapping => {
                    missed += 1;
                    Some(error)
                }
                other => {
                    other?;
                    None
                }
            };
        }
        if let Some(error) = failure {
            if missed == ask.repeat {
                return Err(error);
            }
            self.let_go_after(&error);
        }
        let times = if ask.repeat > 1 { format!(" x{}", ask.repeat) } else { String::new() };
        let note = if missed > 0 { format!(" The target did not take {missed} of them.") } else { String::new() };
        Ok(format!("Pressed {}{times}.{note}", ask.keys))
    }

    fn press(&mut self, report: KeyboardReport, hold: Duration, only_if_listening: bool) -> Result<()> {
        let hands = &mut self.hands;
        if only_if_listening && !hands.info(|info| info.mounted && !info.suspended)? {
            return Err(Error::NotTaken);
        }
        // Modifiers go down first and come up last, as with fingers.
        let modifiers = KeyboardReport { keys: [0; 6], ..report };
        let both = report.mods != 0 && modifiers != report;
        if both {
            hands.keys(modifiers)?;
        }
        hands.keys(report)?;
        hands.sync()?;
        hands.pause(hold.max(Duration::from_millis(30)))?;
        if both {
            hands.keys(modifiers)?;
        }
        hands.keys(KeyboardReport::default())?;
        hands.sync()
    }

    fn type_text(&mut self, ask: &TypeText) -> Result<String> {
        let plan = self.keyboard.typing(&ask.text)?;
        let mut note = "";
        if ask.text.chars().any(char::is_alphabetic) {
            note = self.leave_caps_lock()?;
        }
        let needs_num_lock = plan.iter().any(|part| matches!(part, Typing::AltCode(_)));
        let num_lock_was_off = needs_num_lock && self.hands.info(|info| info.leds & leds::NUM_LOCK == 0)?;
        let hands = &mut self.hands;
        if num_lock_was_off {
            hands.strokes(&[Stroke::new(0, NUM_LOCK)])?;
        }
        for part in &plan {
            match part {
                Typing::Strokes(strokes) => {
                    for strokes in strokes.chunks(STROKES_AT_ONCE) {
                        hands.strokes(strokes)?;
                        hands.sync()?;
                    }
                }
                Typing::AltCode(code) => {
                    let alt = KeyboardReport { mods: mods::ALT, keys: [0; 6] };
                    hands.keys(alt)?;
                    for digit in [0, code / 100, code / 10 % 10, code % 10] {
                        hands.keys(KeyboardReport { keys: [keypad(digit), 0, 0, 0, 0, 0], ..alt })?;
                        hands.keys(alt)?;
                    }
                    hands.keys(KeyboardReport::default())?;
                    hands.sync()?;
                }
            }
        }
        if num_lock_was_off {
            hands.strokes(&[Stroke::new(0, NUM_LOCK)])?;
            hands.sync()?;
        }
        let count = ask.text.chars().count();
        Ok(format!("Typed {count} character{}.{note}", if count == 1 { "" } else { "s" }))
    }

    /// With Caps Lock on, capitals and small letters come out swapped, and the
    /// digits of an AZERTY keyboard too.
    fn leave_caps_lock(&mut self) -> Result<&'static str> {
        let on = |hands: &mut Hands| hands.info(|info| info.leds & leds::CAPS_LOCK != 0);
        if !on(&mut self.hands)? {
            return Ok("");
        }
        // A Mac ignores a press that is too short.
        let press = KeyboardReport { mods: 0, keys: [CAPS_LOCK, 0, 0, 0, 0, 0] };
        self.press(press, Duration::from_millis(150), false)?;
        for _ in 0..10 {
            self.hands.pause(Duration::from_millis(50))?;
            if !on(&mut self.hands)? {
                return Ok(" Caps Lock was on: it was turned off first.");
            }
        }
        Ok(" Caps Lock is on and could not be turned off: capitals and small letters may be swapped.")
    }

    // -- state -----------------------------------------------------------------

    fn keyboard_state(&self) -> serde_json::Value {
        json!({ "layout": self.keyboard.layout, "target_os": self.keyboard.target_os })
    }

    fn set_keyboard_layout(&mut self, ask: &SetKeyboardLayout) -> Result<Outcome> {
        self.keyboard = Keyboard::new(ask.layout, ask.target_os.unwrap_or(self.keyboard.target_os));
        Ok(json!({ "keyboard": self.keyboard_state() }).to_string().into())
    }

    fn status(&mut self) -> Result<Outcome> {
        let (width, height) = self.hands.screen;
        let pointer = self.pointer.describe(false);
        let keyboard = self.keyboard_state();
        let state = self.hands.info(|info| {
            json!({
                "firmware": info.version,
                "target_takes_input": info.mounted && !info.suspended,
                "caps_lock": info.leds & leds::CAPS_LOCK != 0,
                "num_lock": info.leds & leds::NUM_LOCK != 0,
                "screen": { "width": width, "height": height },
                "pointer": pointer,
                "keyboard": keyboard,
            })
        })?;
        Ok(state.to_string().into())
    }

    /// Before leaving: nothing stays held on the target.
    pub fn leave(&mut self) {
        self.hands.release();
    }

    /// For a board that a previous server may have left with something held. Does
    /// not touch the absolute pointer: setting it moves the target's cursor.
    pub fn arrive(&mut self) {
        // Any input would wake up a target that sleeps.
        if !self.hands.info(|info| info.mounted && !info.suspended).unwrap_or(false) {
            return;
        }
        let release = [Command::Keys(KeyboardReport::default()), Command::Mouse { buttons: 0, dx: 0, dy: 0 }];
        for command in release {
            if self.hands.board.command(&command).is_err() {
                break;
            }
        }
    }
}

fn small(picture: &Rgb) -> Gray {
    // As the capture gives them, an eighth of the size: the two are compared.
    picture.gray().scaled(None, picture.width.div_ceil(8), picture.height.div_ceil(8))
}

fn differs(a: &Gray, b: &Gray) -> bool {
    (a.width, a.height) != (b.width, b.height) || a.difference(b) > STILL
}

fn read(frame: &Frame) -> Result<Rgb> {
    frame.data.rgb().ok_or_else(|| Error::Screen("the capture dongle sent a damaged picture: try again".into()))
}

fn seconds(name: &str, value: f64, most: f64) -> Result<Duration> {
    if (0.0..=most).contains(&value) {
        return Ok(Duration::from_secs_f64(value));
    }
    Err(Error::Invalid(format!("{name} is between 0 and {most}")))
}
