//! The server's actions on a pretend computer, through pretend boards.
use std::time::{Duration, Instant};

use clap::Parser;
use kvm_bench::board::{Boards, Plugged};
use kvm_bench::desktop::{Computing, Desktop, HEIGHT, Mouse, TITLE, WIDTH};
use kvm_protocol::command::Command;
use kvm_protocol::hid::{leds, mods};
use mcp_kvm::actions::*;
use mcp_kvm::capture::Camera;
use mcp_kvm::hands::{Hands, Stop};
use mcp_kvm::keyboard::{Keyboard, LayoutName, TargetOs, Typing};
use mcp_kvm::kvm::Kvm;
use mcp_kvm::link::{Board, LinkSpec};
use mcp_kvm::settings::Settings;
use mcp_kvm::{Error, Result};

#[derive(Parser)]
struct Options {
    #[command(flatten)]
    settings: Settings,
}

/// Unplugged before the desktop goes away.
struct Bench {
    kvm: Kvm,
    desktop: Desktop,
    _boards: Plugged,
}

fn bench(computing: Computing, boards: Boards, options: &str) -> Bench {
    // RUST_LOG=debug tells how the cursor is searched for.
    let filter = tracing_subscriber::EnvFilter::from_default_env();
    tracing_subscriber::fmt().with_env_filter(filter).with_test_writer().try_init().ok();
    let desktop = Desktop::new(computing);
    let boards = boards.plug(desktop.clone());
    let size = format!("--capture-size={WIDTH}x{HEIGHT}");
    let settings = Options::parse_from(["test", &size].into_iter().chain(options.split_whitespace())).settings;
    let link = LinkSpec::Serial(Some(boards.port.display().to_string()));
    let kvm = Kvm::new(Board::new(link.open()), Camera::new(Box::new(desktop.clone())), &settings, Stop::default());
    Bench { kvm, desktop, _boards: boards }
}

impl Bench {
    fn perform(&mut self, action: Action) -> Result<Outcome> {
        self.kvm.perform(action, &|| false)
    }

    fn click(&mut self, x: i32, y: i32) -> Result<Outcome> {
        self.perform(Action::Click(Click {
            x,
            y,
            button: Button::Left,
            count: 1,
            modifiers: String::new(),
            screenshot: false,
        }))
    }

    fn type_text(&mut self, text: &str) -> Result<Outcome> {
        self.perform(Action::TypeText(TypeText { text: text.into(), screenshot: false }))
    }

    /// The keys pressed so far, each with its modifiers.
    fn strokes(&self) -> Vec<(u8, u8)> {
        let state = self.desktop.state();
        let mut before = 0;
        let mut strokes = Vec::new();
        for report in &state.keys {
            if report.keys[0] != 0 && report.keys[0] != before {
                strokes.push((report.mods, report.keys[0]));
            }
            before = report.keys[0];
        }
        strokes
    }
}

fn key(keys: &str) -> Key {
    Key { keys: keys.into(), repeat: 1, hold_seconds: 0.0, interval_seconds: 0.0, screenshot: false }
}

fn expected(layout: LayoutName, os: TargetOs, text: &str) -> Vec<(u8, u8)> {
    let plan = Keyboard::new(layout, os).typing(text).unwrap();
    plan.iter()
        .flat_map(|part| match part {
            Typing::Strokes(strokes) => strokes.iter().map(|s| (s.mods, s.key)).collect::<Vec<_>>(),
            Typing::AltCode(_) => panic!("not in this test"),
        })
        .collect()
}

#[test]
fn a_system_is_clicked_with_the_absolute_pointer() {
    let mut bench = bench(Computing::default(), Boards::default(), "");
    for (x, y) in [(300, 400), (5, 5), (1279, 719), (640, 360)] {
        let outcome = bench.click(x, y).unwrap();
        assert!(
            outcome.text.starts_with(&format!("Clicked left at ({x}, {y}). Mouse used: absolute pointer")),
            "{outcome:?}"
        );
        let click = bench.desktop.state().clicks.pop().unwrap();
        assert_eq!((click.at, click.buttons, click.mods), ((x, y), 1, 0));
    }
    assert_eq!(bench.desktop.state().releases.len(), 4);

    bench
        .perform(Action::Click(Click {
            x: 500,
            y: 300,
            button: Button::Right,
            count: 2,
            modifiers: "Ctrl+shift".into(),
            screenshot: false,
        }))
        .unwrap();
    let clicks: Vec<_> = std::mem::take(&mut bench.desktop.state().clicks);
    assert_eq!(clicks.len(), 2);
    assert!(clicks.iter().all(|c| (c.at, c.buttons, c.mods) == ((500, 300), 2, mods::CTRL | mods::SHIFT)));
    assert_eq!(bench.desktop.state().keys.last().unwrap().mods, 0, "Ctrl and Shift are let go");
}

#[test]
fn the_cursor_is_found_even_where_the_screen_reacts_to_it() {
    let lively = Computing { lively: true, ..Computing::default() };
    let mut bench = bench(lively, Boards::default(), "");
    let start = Instant::now();
    let outcome = bench.click(600, TITLE.start + 15).unwrap();
    assert!(outcome.text.contains("absolute pointer (just detected)"), "{}", outcome.text);
    assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
    assert_eq!(bench.desktop.state().clicks[0].at, (600, TITLE.start + 15));
}

#[test]
fn a_firmware_setup_is_clicked_with_the_relative_mouse() {
    // As measured on an MSI board: 1024x768 stretched over the capture.
    let firmware = Computing { mouse: Mouse::Firmware { x: 1.25, y: 0.94 }, ..Computing::default() };
    let mut bench = bench(firmware, Boards::default(), "");
    for (x, y) in [(300, 400), (900, 100), (30, 650)] {
        let outcome = bench.click(x, y).unwrap();
        assert!(outcome.text.contains("relative mouse, 1.25 x 0.94"), "{}", outcome.text);
        let at = bench.desktop.state().clicks.pop().unwrap().at;
        assert!((at.0 - x).abs() <= 3 && (at.1 - y).abs() <= 3, "{at:?} instead of ({x}, {y})");
    }
    // Slow, precise moves with the button held: the rounding of each step must not add up.
    bench
        .perform(Action::Drag(Drag {
            from_x: 200,
            from_y: 200,
            to_x: 737,
            to_y: 519,
            button: Button::Left,
            screenshot: false,
        }))
        .unwrap();
    let state = bench.desktop.state();
    let (from, to) = (state.clicks.last().unwrap().at, *state.releases.last().unwrap());
    assert!((from.0 - 200).abs() <= 3 && (from.1 - 200).abs() <= 3, "{from:?}");
    assert!((to.0 - 737).abs() <= 4 && (to.1 - 519).abs() <= 4, "{to:?}");
    drop(state);
    let refused = bench.perform(Action::Scroll(Scroll {
        x: 10,
        y: 10,
        direction: Direction::Down,
        amount: 3,
        screenshot: false,
    }));
    assert!(refused.unwrap_err().to_string().contains("no wheel here"));
}

#[test]
fn an_accelerated_mouse_is_corrected() {
    let system = Computing { mouse: Mouse::System { acceleration: 0.6 }, ..Computing::default() };
    let mut bench = bench(system, Boards::default(), "--pointer relative");
    let outcome = bench.click(700, 300).unwrap();
    assert!(outcome.text.contains("position correction"), "{}", outcome.text);
    let at = bench.desktop.state().clicks[0].at;
    assert!((at.0 - 700).abs() <= 3 && (at.1 - 300).abs() <= 3, "{at:?}");
}

#[test]
fn a_text_screen_is_said_to_have_no_cursor() {
    let mut bench = bench(Computing { mouse: Mouse::Text, ..Computing::default() }, Boards::default(), "");
    let start = Instant::now();
    let outcome = bench.click(300, 300).unwrap();
    assert!(outcome.text.contains("absolute pointer, cursor not found on the screen"), "{}", outcome.text);
    assert!(start.elapsed() < Duration::from_secs(9), "{:?}", start.elapsed());
    // It is not looked for again at each action.
    let start = Instant::now();
    bench.click(310, 300).unwrap();
    assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
}

#[test]
fn text_goes_through_a_bad_wire_unharmed() {
    let text =
        "The quick brown fox — no: \"Oui, ça c'est l'été !\" (être/naître) 0123456789 #{[|`\\^@]}\n".replace('—', "-");
    let noisy = Boards { noise: 0.002, ..Boards::default() };
    let mut bench = bench(Computing::default(), noisy, "--layout fr --target-os linux");
    let mut wanted = Vec::new();
    for _ in 0..6 {
        let outcome = bench.type_text(&text).unwrap();
        assert_eq!(outcome.text, format!("Typed {} characters.", text.chars().count()));
        wanted.extend(expected(LayoutName::Fr, TargetOs::Linux, &text));
    }
    assert_eq!(bench.strokes(), wanted);
}

#[test]
fn the_boards_of_before_still_work() {
    let old = Boards { before_frames: true, ..Boards::default() };
    let mut bench = bench(Computing::default(), old, "");
    assert!(bench.perform(Action::Status).unwrap().text.contains("\"firmware\":\"0.5.0\""));
    bench.type_text("Hello, world\n").unwrap();
    assert_eq!(bench.strokes(), expected(LayoutName::Us, TargetOs::Windows, "Hello, world\n"));
    bench.click(300, 400).unwrap();
    assert_eq!(bench.desktop.state().clicks[0].at, (300, 400));
    assert_eq!(bench.perform(Action::Raw("!ping".into())).unwrap().text, "ok mcp-kvm-bridge 1.0.0");
}

#[test]
fn alt_codes_use_the_keypad_and_leave_num_lock_as_it_was() {
    let mut bench = bench(Computing::default(), Boards::default(), "--layout us");
    bench.type_text("aÉb").unwrap();
    let alt = mods::ALT;
    // Num Lock, a, then Alt with 0201 on the keypad, b, Num Lock.
    let wanted = [(0, 0x53), (0, 0x04), (alt, 0x62), (alt, 0x5a), (alt, 0x62), (alt, 0x59), (0, 0x05), (0, 0x53)];
    assert_eq!(bench.strokes(), wanted);
    assert_eq!(bench.desktop.state().leds, 0);
    bench.desktop.state().leds = leds::NUM_LOCK;
    bench.desktop.state().keys.clear();
    bench.type_text("É").unwrap();
    assert_eq!(bench.strokes(), wanted[2..6]);
}

#[test]
fn caps_lock_is_turned_off_before_typing() {
    let mut bench = bench(Computing::default(), Boards::default(), "");
    bench.desktop.state().leds = leds::CAPS_LOCK;
    let outcome = bench.type_text("Secret1").unwrap();
    assert_eq!(outcome.text, "Typed 7 characters. Caps Lock was on: it was turned off first.");
    assert_eq!(bench.desktop.state().leds, 0);
    assert_eq!(bench.strokes()[1..], expected(LayoutName::Us, TargetOs::Windows, "Secret1"));
    // Digits do not depend on it: nothing is touched.
    bench.desktop.state().leds = leds::CAPS_LOCK;
    assert_eq!(bench.type_text("12").unwrap().text, "Typed 2 characters.");
}

#[test]
fn keys_are_held_and_repeated() {
    let mut bench = bench(Computing::default(), Boards::default(), "");
    let start = Instant::now();
    bench.perform(Action::Key(Key { repeat: 3, hold_seconds: 0.3, ..key("ctrl+shift+esc") })).unwrap();
    assert!(start.elapsed() > Duration::from_millis(900));
    assert_eq!(bench.strokes(), [(mods::CTRL | mods::SHIFT, 0x29); 3]);
    let state = bench.desktop.state();
    assert_eq!(state.keys[0].keys, [0; 6], "the modifiers go down first");
    assert_eq!(state.keys.last().unwrap(), &Default::default());
}

#[test]
fn requests_that_make_no_sense_touch_nothing() {
    let mut bench = bench(Computing::default(), Boards::default(), "--layout us --target-os linux");
    let click = Click { x: 1, y: 1, button: Button::Left, count: 1, modifiers: String::new(), screenshot: true };
    for (action, why) in [
        (Action::Click(Click { x: 1280, ..click.clone() }), "outside the screenshot, which is 1280x720"),
        (Action::Click(Click { count: 4, ..click.clone() }), "count is 1, 2 or 3"),
        (Action::Click(Click { modifiers: "hyper".into(), ..click }), "unknown modifier"),
        (Action::Key(Key { repeat: 0, ..key("a") }), "repeat is between 1 and 200"),
        (Action::Key(Key { hold_seconds: 1e9, ..key("a") }), "hold_seconds is between 0 and 20"),
        (Action::Key(Key { hold_seconds: f64::NAN, ..key("a") }), "hold_seconds is between"),
        (Action::Key(Key { repeat: 200, hold_seconds: 1.0, ..key("a") }), "more than 60 s"),
        (Action::Key(key("nokey")), "unknown key \"nokey\""),
        (Action::TypeText(TypeText { text: "abc→".into(), screenshot: true }), "nothing was typed"),
        (Action::Zoom(Zoom { x: 0, y: 0, width: 0, height: 5 }), "at least 1x1"),
        (Action::Screenshot(Screenshot { wait_seconds: -1.0 }), "wait_seconds is between"),
    ] {
        match bench.perform(action) {
            Err(Error::Invalid(text)) => assert!(text.contains(why), "{text}"),
            other => panic!("{why}: {other:?}"),
        }
    }
    let state = bench.desktop.state();
    assert!(state.keys.is_empty() && state.clicks.is_empty() && state.pointer_reports == 0);
}

#[test]
fn the_screen_is_returned_once_it_has_settled() {
    let mut bench = bench(Computing::default(), Boards::default(), "");
    let green = |outcome: &Outcome| {
        let picture =
            mcp_kvm::picture::read_jpeg::<3>(&outcome.image.as_ref().unwrap().data, mcp_kvm::picture::Detail::Full);
        let pixel = &picture.unwrap().pixels[(300 * WIDTH + 600) * 3..][..3].to_vec();
        pixel[1] > pixel[0].saturating_add(40) && pixel[1] > pixel[2].saturating_add(40)
    };
    let shot = bench.perform(Action::Screenshot(Screenshot::default())).unwrap();
    assert_eq!(shot.text, "Screen is 1280x720.");
    assert!(!green(&shot));
    // The target takes 0.4 s to react to a key: the picture shows the result.
    bench.desktop.state().reacts_after = Some(Duration::from_millis(400));
    let start = Instant::now();
    let after = bench.perform(Action::Key(Key { screenshot: true, ..key("enter") })).unwrap();
    assert_eq!(after.text, "Pressed enter.");
    assert!(green(&after));
    assert!(start.elapsed() < Duration::from_millis(1500), "{:?}", start.elapsed());
}

#[test]
fn a_wait_ends_when_the_screen_changes() {
    let mut bench = bench(Computing::default(), Boards::default(), "");
    let wait = |bench: &mut Bench, wait_seconds| {
        let start = Instant::now();
        let text = bench.perform(Action::Screenshot(Screenshot { wait_seconds })).unwrap().text;
        (text, start.elapsed())
    };
    bench.perform(Action::Screenshot(Screenshot::default())).unwrap();
    let (text, time) = wait(&mut bench, 1.0);
    assert!(text.contains("It has not changed in 1 s."), "{text}");
    assert!(time < Duration::from_secs(2), "{time:?}");

    let desktop = bench.desktop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        desktop.show_panel(true);
    });
    let (text, time) = wait(&mut bench, 30.0);
    assert!(text.contains("It changed after 2 s."), "{text}");
    assert!(time < Duration::from_secs(4), "{time:?}");

    // What changed since the last screenshot counts, even before the call.
    bench.desktop.show_panel(false);
    std::thread::sleep(Duration::from_millis(400));
    let (text, time) = wait(&mut bench, 30.0);
    assert!(text.contains("It changed after 0 s."), "{text}");
    assert!(time < Duration::from_secs(1), "{time:?}");

    // Nobody waits any more: the others have their turn.
    let start = Instant::now();
    bench.kvm.perform(Action::Screenshot(Screenshot { wait_seconds: 30.0 }), &|| true).unwrap();
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn a_sleeping_display_is_woken() {
    let mut bench = bench(Computing::default(), Boards::default(), "");
    bench.desktop.sleep_display();
    std::thread::sleep(Duration::from_millis(300));
    let outcome = bench.perform(Action::Screenshot(Screenshot::default())).unwrap();
    assert!(outcome.text.contains("Shift was pressed to wake the display"), "{}", outcome.text);
    assert!(outcome.image.is_some());
    let state = bench.desktop.state();
    assert_eq!(state.keys.iter().map(|k| (k.mods, k.keys[0])).collect::<Vec<_>>(), [(mods::SHIFT, 0), (0, 0)]);
}

#[test]
fn a_computer_that_loses_the_key_as_it_wakes_is_waited_for() {
    let mut bench = bench(Computing::default(), Boards { keeps_power: true, ..Boards::default() }, "");
    bench.desktop.sleep_display();
    bench.desktop.state().listening = false;
    std::thread::sleep(Duration::from_millis(300));
    let desktop = bench.desktop.clone();
    std::thread::spawn(move || {
        // It sets its USB devices up anew, then lights its display.
        std::thread::sleep(Duration::from_millis(700));
        desktop.state().on = false;
        std::thread::sleep(Duration::from_millis(100));
        desktop.state().on = true;
        std::thread::sleep(Duration::from_millis(1000));
        desktop.wake_display();
    });
    let outcome = bench.perform(Action::Screenshot(Screenshot::default())).unwrap();
    assert!(outcome.text.contains("Shift was pressed to wake the display"), "{}", outcome.text);
    assert!(outcome.image.is_some());
}

#[test]
fn a_target_that_is_off_is_told_from_a_fault() {
    let mut bench = bench(Computing::default(), Boards::default(), "");
    bench.perform(Action::Status).unwrap();
    // It is on, and takes nothing.
    bench.desktop.state().listening = false;
    assert_eq!(bench.type_text("abc").err(), Some(Error::NotTaken));
    bench.desktop.state().listening = true;
    bench.type_text("d").unwrap();
    assert_eq!(bench.strokes(), [(0, 0x07)], "what was refused is not typed later");
    // Off, its board has no power any more: the one on this side says so.
    bench.desktop.state().on = false;
    let error = bench.type_text("abc").unwrap_err().to_string();
    assert!(
        error.contains("the board on the target does not answer") && error.contains("the target may be off"),
        "{error}"
    );
    let outcome = bench.perform(Action::Screenshot(Screenshot::default())).unwrap();
    assert!(
        outcome.text.starts_with("No picture: the screen is all black, and Shift could not be pressed"),
        "{}",
        outcome.text
    );
    bench.desktop.state().on = true;
    bench.type_text("d").unwrap();
}

#[test]
fn a_key_is_tapped_through_a_restart() {
    let mut bench = bench(Computing::default(), Boards::default(), "");
    let desktop = bench.desktop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(800));
        desktop.state().on = false;
        std::thread::sleep(Duration::from_millis(1500));
        desktop.state().on = true;
    });
    let tap = Key { repeat: 20, interval_seconds: 0.25, ..key("delete") };
    let outcome = bench.perform(Action::Key(tap)).unwrap();
    assert!(outcome.text.contains("The target did not take"), "{}", outcome.text);
    let taken = bench.strokes().len();
    assert!((5..20).contains(&taken), "{taken}: {}", outcome.text);
    // Asked for once, a key that cannot be pressed is an error.
    bench.desktop.state().on = false;
    assert!(bench.perform(Action::Key(key("delete"))).is_err());
}

#[test]
fn the_mouse_is_chosen_again_after_a_restart() {
    for keeps_power in [true, false] {
        let mut bench = bench(Computing::default(), Boards { keeps_power, ..Boards::default() }, "");
        for _ in 0..2 {
            let outcome = bench.click(300, 400).unwrap();
            assert!(outcome.text.contains("absolute pointer"), "{}", outcome.text);
        }
        // It restarts, and stops in its firmware setup.
        bench.desktop.state().on = false;
        std::thread::sleep(Duration::from_millis(300));
        bench.desktop.state().options.mouse = Mouse::Firmware { x: 1.25, y: 0.94 };
        bench.desktop.state().on = true;
        std::thread::sleep(Duration::from_millis(100));
        let outcome = bench.click(500, 200).unwrap();
        assert!(outcome.text.contains("relative mouse, 1.25 x 0.94"), "{keeps_power}: {}", outcome.text);
    }
}

#[test]
fn a_text_cut_by_a_restart_is_not_said_to_be_typed() {
    for keeps_power in [true, false] {
        let mut bench = bench(Computing::default(), Boards { keeps_power, ..Boards::default() }, "");
        bench.type_text("a").unwrap();
        bench.desktop.state().key_time = Duration::from_millis(15);
        let desktop = bench.desktop.clone();
        let restart = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            desktop.state().on = false;
            std::thread::sleep(Duration::from_millis(200));
            desktop.state().on = true;
        });
        let outcome = bench.type_text("the quick brown fox jumps over the lazy dog");
        assert_eq!(outcome.err(), Some(Error::NotTaken), "power kept: {keeps_power}");
        restart.join().unwrap();
        bench.type_text("b").unwrap();
    }
}

/// A board of before version 1, on a link that fails once, when the fourth press is to be let go.
struct Failing {
    said: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    failed: bool,
    suspended: bool,
}

impl mcp_kvm::link::Channel for Failing {
    fn ready(&mut self) -> Result<bool> {
        Ok(false)
    }

    fn send(&mut self, line: &str) -> Result<()> {
        let mut said = self.said.lock().unwrap();
        let presses = said.iter().filter(|line| line.ends_with(" 4c")).count();
        if presses == 4 && line == "k" && !self.failed {
            self.failed = true;
            return Err(Error::Board("the link to the board failed".into()));
        }
        said.push(line.into());
        Ok(())
    }

    fn receive(&mut self, _: Duration) -> Result<Option<String>> {
        let answer = match self.said.lock().unwrap().last().map(String::as_str) {
            Some("info") if self.suspended => "ok ver=0.5.0 mounted=1 suspended=1 enum=1 boot=00 leds=00 up=1000",
            Some("info") => "ok ver=0.5.0 mounted=1 suspended=0 enum=1 boot=00 leds=00 up=1000",
            Some(line) if line.starts_with('#') => "err unknown command",
            _ => "ok",
        };
        Ok(Some(answer.into()))
    }
}

impl Failing {
    /// A server that has just started with this board, and what it says to it.
    fn plug(suspended: bool) -> (Kvm, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let said = std::sync::Arc::<std::sync::Mutex<Vec<String>>>::default();
        let settings = Options::parse_from(["test"]).settings;
        let board = Board::new(Box::new(Self { said: said.clone(), failed: false, suspended }));
        let camera = Camera::new(Box::new(Desktop::new(Computing::default())));
        (Kvm::new(board, camera, &settings, Stop::default()), said)
    }
}

#[test]
fn a_key_tapped_does_not_stay_down_when_the_link_fails() {
    let (mut kvm, said) = Failing::plug(false);
    let tap = Key { repeat: 4, interval_seconds: 0.01, ..key("delete") };
    let outcome = kvm.perform(Action::Key(tap), &|| false).unwrap();
    assert!(outcome.text.contains("did not take 1 of them"), "{}", outcome.text);
    assert_eq!(said.lock().unwrap().last().map(String::as_str), Some("r"), "{:?}", said.lock().unwrap());
}

#[test]
fn a_server_that_stops_lets_go_only_of_what_is_held() {
    let (mut kvm, said) = Failing::plug(false);
    kvm.perform(Action::Key(key("ctrl+a")), &|| false).unwrap();
    kvm.perform(Action::TypeText(TypeText { text: "Abc".into(), screenshot: false }), &|| false).unwrap();
    said.lock().unwrap().clear();
    kvm.leave();
    assert!(said.lock().unwrap().is_empty(), "{:?}: this would wake up the target", said.lock().unwrap());

    let said = std::sync::Arc::<std::sync::Mutex<Vec<String>>>::default();
    let board = Board::new(Box::new(Failing { said: said.clone(), failed: false, suspended: false }));
    let camera = Camera::new(Box::new(Desktop::new(Computing::default())));
    let mut hands = Hands::new(board, camera, (1280, 720), Stop::default());
    for (lines, held) in [
        ("k 01 04", true),
        ("k 01 04, k", false),
        ("k 01 04, t 0004", false),
        ("k 01, m 0 5 5", true),
        ("m 1 0 0", true),
        ("m 1 0 0, m 0 0 0", false),
        ("p 1 10 10, w 1", true),
        ("p 1 10 10, p 0 10 10", false),
        ("p 1 10 10, k", true),
        ("w 1", false),
    ] {
        for line in lines.split(", ") {
            hands.send(Command::parse(line).unwrap()).unwrap();
        }
        said.lock().unwrap().clear();
        hands.release();
        let let_go = said.lock().unwrap().iter().any(|line| line == "r");
        assert_eq!(let_go, held, "after {lines}");
    }
}

#[test]
fn a_server_that_starts_lets_go_of_everything_but_wakes_nobody_up() {
    for (suspended, expected) in [(false, ["k", "m 0 0 0"].as_slice()), (true, &[])] {
        let (mut kvm, said) = Failing::plug(suspended);
        kvm.arrive();
        let said = said.lock().unwrap();
        let input: Vec<&str> = said.iter().map(String::as_str).filter(|line| line.starts_with(['k', 'm'])).collect();
        assert_eq!(input, expected, "asleep: {suspended}");
    }
}

#[test]
fn a_board_unplugged_is_found_again() {
    let folder = tempfile::tempdir().unwrap();
    let port = folder.path().join("board");
    let desktop = Desktop::new(Computing::default());
    let plug = || {
        let boards = Boards::default().plug(desktop.clone());
        std::fs::remove_file(&port).ok();
        std::os::unix::fs::symlink(&boards.port, &port).unwrap();
        boards
    };
    let link = LinkSpec::Serial(Some(port.display().to_string()));
    let mut board = Board::new(link.open());
    let type_a = |board: &mut Board| {
        board.command(&kvm_protocol::command::Command::parse("t 0004").unwrap()).and_then(|_| board.sync())
    };
    let boards = plug();
    type_a(&mut board).unwrap();
    drop(boards);
    std::fs::remove_file(&port).unwrap();
    assert!(!link.is_present());
    assert!(type_a(&mut board).unwrap_err().to_string().contains("cannot open"));
    // Plugged back in, it is another port under the same name.
    let _boards = plug();
    assert!(link.is_present());
    type_a(&mut board).unwrap();
    assert_eq!(desktop.state().keys.iter().filter(|k| k.keys[0] == 4).count(), 2, "nothing is typed twice");
}

#[test]
fn a_blinking_text_mark_is_not_taken_for_the_cursor() {
    let screen = Computing { lively: true, mouse: Mouse::Firmware { x: 1.25, y: 0.94 }, ..Computing::default() };
    let mut bench = bench(screen, Boards::default(), "");
    for (x, y) in [(560, 420), (300, 560), (700, 300)] {
        let outcome = bench.click(x, y).unwrap();
        assert!(outcome.text.contains("relative mouse, 1.2"), "{}", outcome.text);
        let at = bench.desktop.state().clicks.pop().unwrap().at;
        assert!((at.0 - x).abs() <= 3 && (at.1 - y).abs() <= 3, "{at:?} for {:?}", (x, y));
    }
}
