//! A pretend computer: a screen, a cursor that follows the mouse, and a record of
//! what was typed and clicked.
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use kvm_protocol::hid::{KeyboardReport, MouseReport, POINTER_MAX, PointerReport, leds};
use mcp_kvm::capture::{Data, Frame, Source};
use mcp_kvm::picture::Rgb;

use crate::board::Computer;

pub const WIDTH: usize = 1280;
pub const HEIGHT: usize = 720;

/// Which mouse the computer listens to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mouse {
    /// Both, as an operating system does. `acceleration` 0 is none.
    System { acceleration: f64 },
    /// The relative mouse only, with so many pixels per count, as a firmware setup does.
    Firmware { x: f64, y: f64 },
    /// None: a text screen.
    Text,
}

#[derive(Debug, Clone, Copy)]
pub struct Computing {
    pub mouse: Mouse,
    /// Time before the screen shows an input, dongle included.
    pub latency: Duration,
    /// Things on the screen that change by themselves or under the cursor.
    pub lively: bool,
}

impl Default for Computing {
    fn default() -> Self {
        Self { mouse: Mouse::System { acceleration: 0.0 }, latency: Duration::from_millis(110), lively: false }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClickSeen {
    pub at: (i32, i32),
    pub buttons: u8,
    pub mods: u8,
}

pub struct State {
    pub options: Computing,
    pub on: bool,
    pub listening: bool,
    pub key_time: Duration,
    pub leds: u8,
    /// The display is asleep: black until a key is pressed.
    pub asleep: bool,
    /// A panel appears on the screen this long after a click or a key.
    pub reacts_after: Option<Duration>,
    pub cursor: (f64, f64),
    pub keys: Vec<KeyboardReport>,
    pub clicks: Vec<ClickSeen>,
    pub releases: Vec<(i32, i32)>,
    pub wheel: (i32, i32),
    pub pointer_reports: usize,
    held: KeyboardReport,
    buttons: u8,
    /// The current tick of the firmware: when and where it began, and the moves since.
    tick: (Instant, (f64, f64), (i32, i32)),
    /// What the screen is to show, and from when.
    views: VecDeque<(Instant, View)>,
}

#[derive(Clone, Copy, PartialEq)]
struct View {
    cursor: Option<(i32, i32)>,
    panel: bool,
    asleep: bool,
}

/// The computer; clones share it.
#[derive(Clone)]
pub struct Desktop(Arc<Mutex<State>>);

impl Desktop {
    pub fn new(options: Computing) -> Self {
        let cursor = (640.0, 360.0);
        let view = View { cursor: (options.mouse != Mouse::Text).then_some((640, 360)), panel: false, asleep: false };
        Self(Arc::new(Mutex::new(State {
            options,
            on: true,
            listening: true,
            key_time: Duration::ZERO,
            leds: 0,
            asleep: false,
            reacts_after: None,
            cursor,
            keys: Vec::new(),
            clicks: Vec::new(),
            releases: Vec::new(),
            wheel: (0, 0),
            pointer_reports: 0,
            held: KeyboardReport::default(),
            buttons: 0,
            tick: (Instant::now(), cursor, (0, 0)),
            views: VecDeque::from([(Instant::now(), view)]),
        })))
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Changes what the screen shows, now.
    pub fn show_panel(&self, shown: bool) {
        let mut state = self.state();
        state.show(Duration::ZERO, |view| view.panel = shown);
    }

    pub fn wake_display(&self) {
        let mut state = self.state();
        state.asleep = false;
        state.show(Duration::ZERO, |view| view.asleep = false);
    }

    pub fn sleep_display(&self) {
        let mut state = self.state();
        state.asleep = true;
        state.show(Duration::ZERO, |view| view.asleep = true);
    }
}

impl State {
    fn show(&mut self, delay: Duration, change: impl Fn(&mut View)) {
        let from = Instant::now() + self.options.latency + delay;
        let mut view = self.views.iter().rev().find(|(at, _)| *at <= from).map_or(self.views[0].1, |(_, view)| *view);
        change(&mut view);
        for (at, later) in &mut self.views {
            if *at > from {
                change(later);
            }
        }
        let place = self.views.iter().position(|(at, _)| *at > from).unwrap_or(self.views.len());
        self.views.insert(place, (from, view));
    }

    fn moved(&mut self) {
        self.cursor.0 = self.cursor.0.clamp(0.0, WIDTH as f64 - 1.0);
        self.cursor.1 = self.cursor.1.clamp(0.0, HEIGHT as f64 - 1.0);
        let at = self.point();
        self.show(Duration::ZERO, move |view| view.cursor = view.cursor.map(|_| at));
    }

    fn point(&self) -> (i32, i32) {
        (self.cursor.0.round() as i32, self.cursor.1.round() as i32)
    }

    fn buttons(&mut self, buttons: u8) {
        if buttons & !self.buttons != 0 {
            let click = ClickSeen { at: self.point(), buttons, mods: self.held.mods };
            self.clicks.push(click);
            self.react();
        }
        if self.buttons != 0 && buttons == 0 {
            self.releases.push(self.point());
        }
        self.buttons = buttons;
    }

    fn react(&mut self) {
        if let Some(delay) = self.reacts_after {
            self.show(delay, |view| view.panel = !view.panel);
        }
    }

    fn view(&mut self, now: Instant) -> View {
        while self.views.len() > 1 && self.views[1].0 <= now {
            self.views.pop_front();
        }
        self.views[0].1
    }
}

impl Computer for Desktop {
    fn keyboard(&mut self, report: KeyboardReport) {
        const CAPS_LOCK: u8 = 0x39;
        const NUM_LOCK: u8 = 0x53;
        let mut state = self.state();
        let pressed = |key: u8| report.keys.contains(&key) && !state.held.keys.contains(&key);
        let toggled = (u8::from(pressed(CAPS_LOCK)) * leds::CAPS_LOCK) | (u8::from(pressed(NUM_LOCK)) * leds::NUM_LOCK);
        state.leds ^= toggled;
        if state.asleep {
            state.asleep = false;
            state.show(Duration::from_millis(1200), |view| view.asleep = false);
        } else if report.keys[0] != 0 {
            state.react();
        }
        state.held = report;
        state.keys.push(report);
    }

    fn pointer(&mut self, report: PointerReport) {
        let mut state = self.state();
        state.pointer_reports += 1;
        if !matches!(state.options.mouse, Mouse::System { .. }) {
            return;
        }
        let axis = |value: u16, size: usize| f64::from(value) / f64::from(POINTER_MAX) * size as f64 - 0.5;
        let cursor = (axis(report.x, WIDTH), axis(report.y, HEIGHT));
        if cursor != state.cursor {
            state.cursor = cursor;
            state.moved();
        }
        state.wheel.0 += i32::from(report.wheel);
        state.wheel.1 += i32::from(report.pan);
        state.buttons(report.buttons);
    }

    fn mouse(&mut self, report: MouseReport) {
        let mut state = self.state();
        let (dx, dy) = (i32::from(report.dx), i32::from(report.dy));
        match state.options.mouse {
            Mouse::Text => return,
            Mouse::System { acceleration } => {
                let speed = f64::from(dx).hypot(f64::from(dy));
                let factor = 1.0 + acceleration * (speed / 40.0).min(1.5);
                state.cursor.0 += f64::from(dx) * factor;
                state.cursor.1 += f64::from(dy) * factor;
            }
            Mouse::Firmware { x, y } => {
                // Moves are added up during a tick, and the cursor kept on screen after
                // that: one that comes right behind the trip to the corner is lost in it.
                if state.tick.0.elapsed() > Duration::from_millis(40) {
                    state.tick = (Instant::now(), state.cursor, (0, 0));
                }
                state.tick.2 = (state.tick.2.0 + dx, state.tick.2.1 + dy);
                let (_, start, sum) = state.tick;
                state.cursor = (start.0 + f64::from(sum.0) * x, start.1 + f64::from(sum.1) * y);
            }
        }
        state.moved();
        state.buttons(report.buttons);
    }

    fn leds(&self) -> u8 {
        self.state().leds
    }

    fn is_on(&self) -> bool {
        self.state().on
    }

    fn is_listening(&self) -> bool {
        self.state().listening
    }

    fn key_time(&self) -> Duration {
        self.state().key_time
    }
}

impl Source for Desktop {
    fn is_present(&self) -> bool {
        true
    }

    fn stream(&self, deliver: &mut dyn FnMut(Frame) -> bool) -> mcp_kvm::Result<()> {
        let lively = self.state().options.lively;
        let mut drawn: Option<(View, Arc<Data>)> = None;
        for count in 0u32.. {
            std::thread::sleep(Duration::from_millis(16));
            let at = Instant::now();
            let view =
                if self.state().on { self.state().view(at) } else { View { cursor: None, panel: false, asleep: true } };
            let data = match &drawn {
                Some((last, data)) if *last == view && !lively => data.clone(),
                _ => Arc::new(Data::Rgb(draw(view, lively.then_some(count)))),
            };
            drawn = Some((view, data.clone()));
            if !deliver(Frame { at, data }) {
                break;
            }
        }
        Ok(())
    }
}

/// The title bar of the window drawn on a lively screen: it lights up under the cursor.
pub const TITLE: std::ops::Range<i32> = 80..120;

fn draw(view: View, lively: Option<u32>) -> Rgb {
    let mut picture = Rgb::new(WIDTH, HEIGHT);
    if view.asleep {
        picture.pixels.fill(7);
        return picture;
    }
    let mut fill = |xs: std::ops::Range<i32>, ys: std::ops::Range<i32>, color: [u8; 3]| {
        for y in ys.start.max(0)..ys.end.min(HEIGHT as i32) {
            for x in xs.start.max(0)..xs.end.min(WIDTH as i32) {
                picture.pixels[(y as usize * WIDTH + x as usize) * 3..][..3].copy_from_slice(&color);
            }
        }
    };
    fill(0..WIDTH as i32, 0..HEIGHT as i32, [40, 60, 90]);
    let over_title = view.cursor.is_some_and(|(x, y)| (200..1100).contains(&x) && TITLE.contains(&y));
    fill(200..1100, TITLE, if lively.is_some() && over_title { [220, 90, 60] } else { [90, 90, 100] });
    fill(200..1100, TITLE.end..600, [235, 235, 235]);
    if view.panel {
        fill(400..900, 200..500, [30, 140, 60]);
    }
    if let Some(count) = lively {
        // A clock, a small thing that never stops turning, and the mark that blinks where text would go.
        let digit = (count / 10 % 10) as i32;
        fill(1200..1210 + digit * 5, 10..24, [255, 255, 255]);
        let turn = (count % 8) as i32;
        fill(1000 + turn * 3..1008 + turn * 3, 560..568, [20, 20, 200]);
        if count / 33 % 2 == 0 {
            fill(520..529, 400..403, [0, 0, 0]);
        }
    }
    if let Some((left, top)) = view.cursor {
        for y in 0..20 {
            fill(left..left + (y / 2 + 1).min(12 - y / 3), top + y..top + y + 1, [255, 255, 255]);
            fill(left..left + 1, top + y..top + y + 1, [0, 0, 0]);
        }
    }
    picture
}
