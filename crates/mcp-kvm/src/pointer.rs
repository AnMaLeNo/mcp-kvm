//! Puts the target's cursor on a point of the screen, whatever mouse it accepts.
//!
//! The board on the target offers two mice:
//!
//! - an absolute pointer, which is told the point directly. Operating systems
//!   accept it; firmware setup screens ignore it.
//! - a relative mouse, which is told how far to move. Firmware setup screens
//!   accept it. A point is reached by pushing the cursor into the top-left
//!   corner and moving a known distance from there.
//!
//! Which one works is found by looking at the screen: the cursor is moved a few
//! pixels and back, and what changed and then changed back is the cursor. Its
//! place is known without any idea of what a cursor looks like. The same trick
//! measures how far one count of the relative mouse goes, and removes the error
//! that remains before a click.
use std::time::Duration;

use clap::ValueEnum;
use kvm_protocol::command::Command;
use kvm_protocol::hid::POINTER_MAX;

use crate::hands::Hands;
use crate::picture::Gray;
use crate::{Error, Result};

/// Size of the test move: pixels for the absolute pointer, counts for the relative mouse.
const NUDGE: i32 = 12;
/// Longest wait for the test move to show.
const PATIENCE: Duration = Duration::from_millis(550);
/// The largest box a cursor and its test move can cover. Anything bigger is the
/// screen reacting to the cursor, as a button that lights up under it.
const CURSOR_BOX: f64 = 70.0;
/// Moves of 127 counts up and left that take the cursor past the edge of any screen.
const HOME_MOVES: usize = 40;
/// Firmware setup adds up the moves it receives within one of its own ticks
/// before it keeps the cursor on screen: a move sent right behind the trip to the
/// corner is swallowed by it. Lost with no pause on an MSI board, kept from 50 ms.
const HOME_PAUSE: Duration = Duration::from_millis(150);
/// Distance to the point at which the relative mouse is there.
const ARRIVED: f64 = 2.0;
const MAX_CORRECTIONS: u32 = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum PointerMode {
    /// Whichever the target accepts
    #[default]
    Auto,
    Absolute,
    Relative,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mouse {
    Absolute,
    /// None: no cursor was seen to follow it, so its counts are taken for pixels.
    Relative(Option<Scale>),
}

/// Relative mouse: pixels = origin + scale × counts from the corner.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Scale {
    x: f64,
    y: f64,
    origin_x: f64,
    origin_y: f64,
}

impl Scale {
    const UNKNOWN: Self = Self { x: 1.0, y: 1.0, origin_x: 0.0, origin_y: 0.0 };
}

/// A drag under way: where it started, and the counts sent since (relative mouse).
#[derive(Debug, Clone, Copy)]
struct Drag {
    from: (i32, i32),
    sent: (i32, i32),
}

pub struct Pointer {
    mode: PointerMode,
    mouse: Option<Mouse>,
    /// The cursor was found on the screen, where it was sent.
    seen: bool,
    /// What the target's count of USB set-ups was when the mouse was chosen: it
    /// changes when the target restarts, or when its firmware hands over.
    chosen_for: Option<u32>,
    /// For the report of the last action.
    just_chosen: bool,
    corrections: u32,
    position: Option<(i32, i32)>,
    drag: Option<Drag>,
}

impl Pointer {
    pub fn new(mode: PointerMode) -> Self {
        Self {
            mode,
            mouse: None,
            seen: false,
            chosen_for: None,
            just_chosen: false,
            corrections: 0,
            position: None,
            drag: None,
        }
    }

    // -- actions ---------------------------------------------------------------

    /// Moves the cursor to a point, with no button held.
    pub fn go(&mut self, hands: &mut Hands, x: i32, y: i32) -> Result<()> {
        let configurations = hands.info(|info| info.configurations)?;
        self.just_chosen = self.mouse.is_none() || self.chosen_for != Some(configurations);
        self.corrections = 0;
        self.drag = None;
        if self.just_chosen {
            self.mouse = None;
            self.chosen_for = Some(configurations);
            self.mouse = Some(self.choose(hands, x, y)?);
        }
        match self.mouse {
            Some(Mouse::Relative(scale)) => self.go_relative(hands, scale.unwrap_or(Scale::UNKNOWN), x, y)?,
            _ => absolute(hands, 0, x, y)?,
        }
        self.position = Some((x, y));
        Ok(())
    }

    /// Moves to a point with a button held. The relative mouse does not go through the corner.
    pub fn drag(&mut self, hands: &mut Hands, buttons: u8, x: i32, y: i32) -> Result<()> {
        let from = self.position.unwrap_or((x, y));
        match self.mouse {
            Some(Mouse::Relative(scale)) => {
                let scale = scale.unwrap_or(Scale::UNKNOWN);
                let drag = self.drag.get_or_insert(Drag { from, sent: (0, 0) });
                // Counted from the start: rounding each step would add up the errors.
                let due = (
                    (f64::from(x - drag.from.0) / scale.x).round() as i32,
                    (f64::from(y - drag.from.1) / scale.y).round() as i32,
                );
                let step = (due.0 - drag.sent.0, due.1 - drag.sent.1);
                drag.sent = due;
                relative(hands, buttons, step.0, step.1)?;
            }
            _ => absolute(hands, buttons, x, y)?,
        }
        self.position = Some((x, y));
        Ok(())
    }

    /// Sets which buttons are down, without moving.
    pub fn press(&mut self, hands: &mut Hands, buttons: u8) -> Result<()> {
        match (self.mouse, self.position) {
            (Some(Mouse::Relative(_)), _) => hands.send(Command::Mouse { buttons, dx: 0, dy: 0 }),
            (_, Some((x, y))) => absolute(hands, buttons, x, y),
            _ => Ok(()),
        }
    }

    pub fn wheel(&self, hands: &mut Hands, dy: i8, dx: i8) -> Result<()> {
        if let Some(Mouse::Relative(_)) = self.mouse {
            return Err(Error::Invalid(
                "this screen only accepts the basic mouse, which has no wheel here: use the arrow, pageup and pagedown keys"
                    .into(),
            ));
        }
        hands.send(Command::Wheel { dy, dx })
    }

    /// Finds out again which mouse works. The cursor ends where it was last sent,
    /// or at the centre of the screen.
    pub fn recalibrate(&mut self, hands: &mut Hands) -> Result<()> {
        let (width, height) = hands.screen;
        let (x, y) = self.position.unwrap_or((width / 2, height / 2));
        self.mouse = None;
        self.go(hands, x, y)
    }

    /// The mouse in use, in words for the agent. After an action, also what that
    /// action had to do.
    pub fn describe(&self, after_action: bool) -> String {
        let mut text = match self.mouse {
            None => return "not chosen yet (it is on the first pointer action)".into(),
            Some(Mouse::Absolute) => "absolute pointer".to_owned(),
            Some(Mouse::Relative(None)) => "relative mouse, not calibrated".to_owned(),
            Some(Mouse::Relative(Some(scale))) => {
                format!("relative mouse, {:.2} x {:.2} screenshot pixels per count", scale.x, scale.y)
            }
        };
        if after_action && self.corrections > 0 {
            let plural = if self.corrections > 1 { "s" } else { "" };
            text += &format!(", {} position correction{plural}", self.corrections);
        }
        if !self.seen {
            text += ", cursor not found on the screen so its position is unchecked";
        }
        if after_action && self.just_chosen {
            text += " (just detected)";
        }
        text
    }

    // -- choosing --------------------------------------------------------------

    fn choose(&mut self, hands: &mut Hands, x: i32, y: i32) -> Result<Mouse> {
        if self.mode != PointerMode::Relative {
            // Where the cursor changes what is under it (a title, a menu), it cannot
            // be told from the change: two other places are tried.
            let (width, height) = hands.screen;
            for (x, y) in [(x, y), (width * 2 / 5, height * 3 / 5), (width * 7 / 10, height * 3 / 10)] {
                if absolute_works(hands, x, y)? {
                    self.seen = true;
                    return Ok(Mouse::Absolute);
                }
            }
            if self.mode == PointerMode::Absolute {
                self.seen = false;
                return Ok(Mouse::Absolute);
            }
        }
        let scale = measure_relative(hands)?;
        self.seen = scale.is_some();
        // No cursor followed either mouse: a text screen, or a hidden cursor. The
        // absolute pointer is the one that operating systems take.
        let relative = self.seen || self.mode == PointerMode::Relative;
        Ok(if relative { Mouse::Relative(scale) } else { Mouse::Absolute })
    }

    // -- relative mouse --------------------------------------------------------

    fn go_relative(&mut self, hands: &mut Hands, scale: Scale, x: i32, y: i32) -> Result<()> {
        let (x, y) = (f64::from(x), f64::from(y));
        home(hands)?;
        let counts = |pixels: f64, origin: f64, scale: f64| ((pixels - origin) / scale).round() as i32;
        relative(hands, 0, counts(x, scale.origin_x, scale.x), counts(y, scale.origin_y, scale.y))?;
        hands.sync()?;
        // Where counts are pixels in proportion, as in a firmware setup, this is
        // enough; a system that accelerates the mouse needs a few corrections.
        let mut error = None;
        for _ in 0..=MAX_CORRECTIONS {
            let Some((at_x, at_y)) = locate(hands, &scale)? else { break };
            let (dx, dy) = (x - at_x, y - at_y);
            let distance = dx.abs().max(dy.abs());
            error = Some(distance);
            if distance <= ARRIVED {
                break;
            }
            relative(hands, 0, at_least_one(dx / scale.x), at_least_one(dy / scale.y))?;
            hands.sync()?;
            self.corrections += 1;
        }
        self.seen = error.is_some();
        match error {
            Some(distance) if distance > ARRIVED => Err(Error::Pointer(format!(
                "the cursor stopped {distance:.0} pixels away from ({x}, {y}) and could not be brought closer; nothing \
                 was clicked"
            ))),
            _ => Ok(()),
        }
    }
}

/// Rounds a correction, never to zero while there is an error to remove.
fn at_least_one(counts: f64) -> i32 {
    match counts.round() as i32 {
        0 if counts.abs() >= 0.3 => counts.signum() as i32,
        counts => counts,
    }
}

fn absolute(hands: &mut Hands, buttons: u8, x: i32, y: i32) -> Result<()> {
    let (width, height) = hands.screen;
    let axis = |pixel: i32, size: i32| {
        ((f64::from(pixel) + 0.5) / f64::from(size) * f64::from(POINTER_MAX)).round().clamp(0.0, f64::from(POINTER_MAX))
            as u16
    };
    hands.send(Command::Pointer { buttons, x: axis(x, width), y: axis(y, height) })
}

fn relative(hands: &mut Hands, buttons: u8, mut dx: i32, mut dy: i32) -> Result<()> {
    while dx != 0 || dy != 0 {
        let step = (dx.clamp(-127, 127), dy.clamp(-127, 127));
        hands.send(Command::Mouse { buttons, dx: step.0 as i8, dy: step.1 as i8 })?;
        dx -= step.0;
        dy -= step.1;
    }
    Ok(())
}

/// Pushes the cursor into the top-left corner.
fn home(hands: &mut Hands) -> Result<()> {
    for _ in 0..HOME_MOVES {
        hands.send(Command::Mouse { buttons: 0, dx: -127, dy: -127 })?;
    }
    hands.sync()?;
    hands.pause(HOME_PAUSE)
}

fn absolute_works(hands: &mut Hands, x: i32, y: i32) -> Result<bool> {
    let nudge = if x + NUDGE < hands.screen.0 { NUDGE } else { -NUDGE };
    absolute(hands, 0, x, y)?;
    hands.sync()?;
    let found = find_cursor(hands, |hands, there| absolute(hands, 0, if there { x + nudge } else { x }, y))?;
    Ok(found.is_some_and(|(left, top)| (left - f64::from(x)).abs() < 30.0 && (top - f64::from(y)).abs() < 30.0))
}

/// Measures the pixels per count of the relative mouse. None if no cursor follows it.
fn measure_relative(hands: &mut Hands) -> Result<Option<Scale>> {
    // From the corner, stop at a few places and note where the cursor is seen.
    const STOPS: [(i32, i32); 4] = [(150, 150), (330, 250), (520, 330), (700, 420)];
    let mut seen: Vec<((f64, f64), (f64, f64))> = Vec::new();
    let mut at = (0, 0);
    home(hands)?;
    for (i, stop) in STOPS.into_iter().enumerate() {
        relative(hands, 0, stop.0 - at.0, stop.1 - at.1)?;
        hands.sync()?;
        at = stop;
        if let Some(place) = locate(hands, &Scale::UNKNOWN)? {
            seen.push(((f64::from(stop.0), f64::from(stop.1)), place));
        } else if i == 1 && seen.is_empty() {
            return Ok(None);
        }
    }
    // The median over every pair of sightings, so that a bad one cannot bend the result.
    let pairs = || seen.iter().enumerate().flat_map(|(i, a)| seen[i + 1..].iter().map(move |b| (a, b)));
    let Some(x) = median(pairs().map(|(a, b)| (b.1.0 - a.1.0) / (b.0.0 - a.0.0))) else { return Ok(None) };
    let Some(y) = median(pairs().map(|(a, b)| (b.1.1 - a.1.1) / (b.0.1 - a.0.1))) else { return Ok(None) };
    if x < 0.05 || y < 0.05 {
        return Ok(None);
    }
    let origin_x = median(seen.iter().map(|(counts, place)| place.0 - x * counts.0)).unwrap_or(0.0);
    let origin_y = median(seen.iter().map(|(counts, place)| place.1 - y * counts.1)).unwrap_or(0.0);
    Ok(Some(Scale { x, y, origin_x, origin_y }))
}

fn median(values: impl Iterator<Item = f64>) -> Option<f64> {
    let mut values: Vec<f64> = values.collect();
    values.sort_by(f64::total_cmp);
    let (low, high) = (values.get(values.len().wrapping_sub(1) / 2)?, values.get(values.len() / 2)?);
    Some((low + high) / 2.0)
}

/// Where the tip of the cursor is, or None if it cannot be seen.
fn locate(hands: &mut Hands, scale: &Scale) -> Result<Option<(f64, f64)>> {
    // Something else changing on the screen at that moment can hide the cursor: a
    // second look usually finds it. Against the right edge it can only move left.
    for nudge in [NUDGE, NUDGE, -NUDGE] {
        let found = find_cursor(hands, |hands, there| relative(hands, 0, if there { nudge } else { -nudge }, 0))?;
        if let Some((left, top)) = found {
            let left = if nudge < 0 { left + f64::from(NUDGE) * scale.x } else { left };
            return Ok(Some((left, top)));
        }
    }
    Ok(None)
}

/// Moves the cursor away and back, and gives the top-left corner, in screenshot
/// pixels, of what changed and then changed back. A clock on the screen changes
/// once and stays changed.
fn find_cursor(hands: &mut Hands, mut nudge: impl FnMut(&mut Hands, bool) -> Result<()>) -> Result<Option<(f64, f64)>> {
    let before = hands.look()?;
    nudge(hands, true)?;
    hands.sync()?;
    let (_, changed) = hands.watch(PATIENCE, |now| count_changed(&before, now) >= ENOUGH)?;
    // One more frame: this one may have been taken while the cursor was being drawn.
    let moved = if changed { hands.look()? } else { before.clone() };
    nudge(hands, false)?;
    hands.sync()?;
    if !changed {
        return Ok(None);
    }
    let (back, _) = hands.watch(PATIENCE, |now| count_changed(&before, now) == 0)?;
    Ok(cursor_corner(&before, &moved, &back, hands.screen))
}

/// Pixels that must change for it to be a cursor.
const ENOUGH: usize = 6;
/// Change of level that counts, and the one that is only noise of the capture.
const CHANGED: u8 = 40;
const SAME: u8 = 20;

fn count_changed(a: &Gray, b: &Gray) -> usize {
    a.pixels.iter().zip(&b.pixels).filter(|(a, b)| a.abs_diff(**b) > CHANGED).count()
}

fn cursor_corner(before: &Gray, moved: &Gray, back: &Gray, screen: (i32, i32)) -> Option<(f64, f64)> {
    let mut places: Vec<(usize, usize)> = Vec::new();
    for y in 0..before.height {
        let rows = before.row(y).iter().zip(moved.row(y)).zip(back.row(y));
        places.extend(rows.enumerate().filter_map(|(x, ((&before, &moved), &back))| {
            let cursor =
                moved.abs_diff(before) > CHANGED && moved.abs_diff(back) > CHANGED && before.abs_diff(back) < SAME;
            cursor.then_some((x, y))
        }));
    }
    if places.len() < ENOUGH {
        return None;
    }
    // Stray pixels far from the bulk of the change do not count.
    let middle_x = median(places.iter().map(|p| p.0 as f64))?;
    let middle_y = median(places.iter().map(|p| p.1 as f64))?;
    places.retain(|(x, y)| (*x as f64 - middle_x).abs() < 80.0 && (*y as f64 - middle_y).abs() < 80.0);
    if places.len() < ENOUGH {
        return None;
    }
    let range = |values: &mut dyn Iterator<Item = usize>| {
        let (low, high) = values.fold((usize::MAX, 0), |(low, high), v| (low.min(v), high.max(v)));
        (low as f64, high as f64)
    };
    let (left, right) = range(&mut places.iter().map(|p| p.0));
    let (top, bottom) = range(&mut places.iter().map(|p| p.1));
    let (kx, ky) = (before.width as f64 / f64::from(screen.0), before.height as f64 / f64::from(screen.1));
    let fits = (right - left) / kx <= CURSOR_BOX && (bottom - top) / ky <= CURSOR_BOX;
    fits.then_some((left / kx, top / ky))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrections_never_round_to_nothing() {
        assert_eq!([0.0, 0.2, 0.4, -0.4, 0.6, -2.4].map(at_least_one), [0, 0, 1, -1, 1, -2]);
    }

    #[test]
    fn the_median_ignores_one_bad_value() {
        assert_eq!(median([1.0, 100.0, 1.2].into_iter()), Some(1.2));
        assert_eq!(median([1.0, 2.0].into_iter()), Some(1.5));
        assert_eq!(median(std::iter::empty()), None);
    }

    #[test]
    fn the_cursor_is_what_comes_back() {
        let background = Gray::new(1920, 1080);
        let with = |cursor: Option<(usize, usize)>, clock: u8| {
            let mut picture = background.clone();
            for y in 0..30 {
                for x in 0..20 {
                    if let Some((left, top)) = cursor {
                        picture.pixels[(top + y) * 1920 + left + x] = 255;
                    }
                    picture.pixels[y * 1920 + 1800 + x] = clock;
                }
            }
            picture
        };
        let (before, moved, back) =
            (with(Some((300, 150)), 0), with(Some((318, 150)), 200), with(Some((300, 150)), 200));
        assert_eq!(cursor_corner(&before, &moved, &back, (1280, 720)), Some((200.0, 100.0)));
        // Nothing moved but the clock.
        let still = with(Some((300, 150)), 200);
        assert_eq!(cursor_corner(&before, &still, &still, (1280, 720)), None);
        // A whole button lights up under the cursor.
        let mut lit = background.clone();
        lit.pixels[150 * 1920..190 * 1920].fill(120);
        assert_eq!(cursor_corner(&background, &lit, &background, (1280, 720)), None);
    }
}
