//! The run at power-on, as the first and only program of the image.
//!
//! Whatever happens, it ends with a restart. When it went well, the firmware knows
//! what to start, and the loader is told so. When it did not, the loader still
//! believes that the last run failed: at the next start it gives way to the
//! firmware, which starts the next system of its own list.
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::modules::{self, Index};
use crate::network::{self, Card, News, Way};
use crate::partition::{self, LABEL, Mounted, Start, mount};
use crate::settings::Settings;
use crate::{Result, efi, log, say};

/// Longest run, whatever happens.
const AT_MOST: Duration = Duration::from_secs(100);
const PARTITION: &str = "/mnt/selector";
/// The settings of the partition can be changed by hand. If they cannot be used, these take their place.
const BUILT_IN_SETTINGS: &str = "/etc/selector.toml";
const LOG: &str = "selector-last.log";

/// A system that is back here sooner than this has not really started. The restart itself takes most of it on a slow PC.
const TOO_SOON: Duration = Duration::from_secs(90);
/// It is given up after so many times in a row: updating a system may take several quick restarts.
const TRIES: u32 = 3;
/// A clock before that (December 2025) has lost the time: nothing can be told from it.
const CLOCK_IS_RIGHT_FROM: u64 = 1_764_547_200;

pub fn run() -> ! {
    let systems =
        [("/proc", "proc"), ("/sys", "sysfs"), ("/dev", "devtmpfs"), ("/run", "tmpfs"), (efi::VARIABLES, "efivarfs")];
    let mounted = systems.map(|(folder, kind)| mount(None, Path::new(folder), kind, ""));
    say!("boot selector {}", env!("CARGO_PKG_VERSION"));
    for why in mounted.into_iter().filter_map(Result::err) {
        say!("{why}");
    }
    std::panic::set_hook(Box::new(|panic| say!("internal error: {panic}")));
    std::thread::spawn(|| {
        std::thread::sleep(AT_MOST);
        say!("this has taken too long");
        restart();
    });
    // The panic, if there is one, has been said.
    std::panic::catch_unwind(select).ok();
    restart();
}

fn restart() -> ! {
    // SAFETY: plain calls. Nothing is left to save.
    unsafe {
        libc::sync();
        libc::reboot(libc::RB_AUTOBOOT);
    }
    // The first program must never end.
    loop {
        std::thread::park();
    }
}

fn select() {
    let index = Index::read(&modules::folder());
    if let Err(why) = &index {
        say!("no drivers: {why}");
    }
    let mut drivers = Drivers { index: index.ok(), seen: BTreeSet::new() };
    drivers.load_for_devices();

    let partition = open_partition();
    if let Err(why) = &partition {
        say!("{why}");
    }
    let partition = partition.ok();
    log::keep_in(partition.as_ref().map(|partition| partition.folder.join(LOG)));

    match choose(&mut drivers, partition.as_ref()) {
        Ok(start) => match partition.as_ref().map(|partition| partition.note_success(&start)) {
            Some(Err(why)) => say!("the success could not be noted: {why}"),
            _ => say!("done"),
        },
        // Without a note of success, the loader will give way to the firmware.
        Err(why) => say!("{why}: leaving it to the firmware"),
    }
    log::keep_in(None);
}

fn open_partition() -> Result<Mounted> {
    let start = Instant::now();
    loop {
        if let Some(device) = partition::find(LABEL) {
            return Mounted::fat(&device, Path::new(PARTITION));
        }
        if start.elapsed() > Duration::from_secs(5) {
            return Err(format!("no partition is called {LABEL}: this run leaves no trace"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn read_settings(partition: Option<&Mounted>) -> Result<Settings> {
    if let Some(partition) = partition {
        match Settings::read(&partition.folder.join("selector.toml")) {
            Ok(settings) => return Ok(settings),
            Err(why) => say!("{why}: using the settings of the image"),
        }
    }
    Settings::read(Path::new(BUILT_IN_SETTINGS))
}

/// Finds which system is wanted, and has the firmware start it next.
fn choose(drivers: &mut Drivers, partition: Option<&Mounted>) -> Result<Start> {
    let settings = read_settings(partition)?;
    let (wish, way) = match ask(drivers, &settings) {
        Ok((Some(wish), way)) => (Ok(wish), Some(way)),
        Ok((None, way)) => (Err("no wish on the broker".into()), Some(way)),
        Err(why) => (Err(why), None),
    };
    let last = partition.and_then(Mounted::last_start);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    // The search for the broker, which may be long, is not time that the system started last has lasted.
    let began = now.saturating_sub(log::uptime()).as_secs();
    let (choice, times) = Choice::that_starts(wish, &settings, &efi::entries()?, efi::current(), last.as_ref(), began)?;
    say!("target: {}", choice.describe());
    efi::set_next(choice.entry)?;
    say!("next start: Boot{:04X}", choice.entry);
    if let Some(way) = way {
        let told = way.open().and_then(|mut client| {
            client.leave(&format!("{}/status", settings.topic), &choice.report())?;
            client.end();
            Ok(())
        });
        if let Err(why) = told {
            say!("the broker was not told: {why}");
        }
    }
    Ok(Start { entry: choice.entry, at: now.as_secs(), times })
}

/// Looks for the broker through every card at once: the first answer counts.
fn ask(drivers: &mut Drivers, settings: &Settings) -> Result<(Option<String>, Way)> {
    let deadline = Instant::now() + settings.patience();
    let (sender, news) = mpsc::channel();
    let mut known: Vec<Card> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    loop {
        for card in network::cards() {
            if known.contains(&card) {
                continue;
            }
            known.push(card.clone());
            let (settings, sender) = (settings.clone(), sender.clone());
            std::thread::spawn(move || network::explore(&card, &settings, deadline, &sender));
        }
        match news.recv_timeout(Duration::from_millis(200)) {
            Ok(News::Answered { wish, way }) => return Ok((wish, way)),
            Ok(News::Failed { card, why }) => {
                say!("{}: {why}", card.name);
                failures.push(why.lines().next().unwrap_or_default().to_owned());
            }
            // Some devices take their time to show up.
            Err(RecvTimeoutError::Timeout) => drivers.load_for_devices(),
            Err(RecvTimeoutError::Disconnected) => unreachable!("this function holds a sender"),
        }
        // Each card gives up at the deadline, once the exchange it has begun ends.
        let all_failed = failures.len() == known.len() && Instant::now() > deadline;
        if all_failed || Instant::now() > deadline + Duration::from_secs(8) {
            let why = if known.is_empty() { "no network card" } else { "no answer from the broker" };
            return Err(failures.pop().unwrap_or_else(|| why.into()));
        }
    }
}

/// Loads the driver of every device that has one in the image.
struct Drivers {
    index: Option<Index>,
    seen: BTreeSet<String>,
}

impl Drivers {
    fn load_for_devices(&mut self) {
        let Some(index) = &self.index else { return };
        for bus in ["pci", "usb", "virtio", "platform", "mdio_bus", "nvme"] {
            let Ok(devices) = fs::read_dir(format!("/sys/bus/{bus}/devices")) else { continue };
            for device in devices.flatten() {
                let Ok(name) = fs::read_to_string(device.path().join("modalias")) else { continue };
                if !self.seen.insert(name.clone()) {
                    continue;
                }
                match index.load(name.trim()) {
                    Ok(modules) if modules.is_empty() => {}
                    Ok(modules) => say!("driver: {}", modules.join(", ")),
                    Err(why) => say!("{why}"),
                }
            }
        }
    }
}

/// The system to start next.
#[derive(Debug, PartialEq, Eq)]
struct Choice {
    target: String,
    entry: u16,
    /// Why it is the fallback, if it is.
    reason: Option<String>,
}

impl Choice {
    fn make(wish: Result<String>, settings: &Settings, entries: &[efi::Entry], current: Option<u16>) -> Result<Self> {
        let entry_of = |target: &str| {
            let name = settings.systems.get(target).ok_or_else(|| format!("unknown system {target}"))?;
            // Never the selector itself: it would run again and again.
            let entry = entries.iter().find(|entry| entry.name == *name && Some(entry.number) != current);
            entry.map(|entry| entry.number).ok_or_else(|| format!("no firmware entry for {target}"))
        };
        let reason = match wish.and_then(|target| Ok((entry_of(&target)?, target))) {
            Ok((entry, target)) => return Ok(Self { target, entry, reason: None }),
            Err(why) => why,
        };
        let target = settings.fallback.clone();
        let entry = entry_of(&target).map_err(|why| format!("{reason}, and {why}"))?;
        Ok(Self { target, entry, reason: Some(reason) })
    }

    /// The same, unless it is a system that has just been started several times, and was back here each time at once: the
    /// firmware passes over an entry that it cannot start, and comes to the next one, the selector. `began` is when this
    /// run did. Gives how many times in a row the choice will have been started.
    fn that_starts(
        wish: Result<String>,
        settings: &Settings,
        entries: &[efi::Entry],
        current: Option<u16>,
        last: Option<&Start>,
        began: u64,
    ) -> Result<(Self, u32)> {
        let choice = Self::make(wish, settings, entries, current)?;
        let is_back = |last: &&Start| {
            let soon = last.at..last.at + TOO_SOON.as_secs();
            last.entry == choice.entry && last.at >= CLOCK_IS_RIGHT_FROM && soon.contains(&began)
        };
        let times = last.filter(is_back).map_or(0, |last| last.times) + 1;
        if times <= TRIES {
            return Ok((choice, times));
        }
        let why = format!("{} does not start", choice.target);
        let fallback = Self::make(Err(why.clone()), settings, entries, current)?;
        if fallback.entry == choice.entry { Err(why) } else { Ok((fallback, 1)) }
    }

    fn describe(&self) -> String {
        match &self.reason {
            None => self.target.clone(),
            Some(reason) => format!("{} (fallback: {reason})", self.target),
        }
    }

    /// For the application that made the wish.
    fn report(&self) -> String {
        let text = |text: &str| {
            let escaped = text.chars().flat_map(|c| match c {
                '"' | '\\' => vec!['\\', c],
                c if c.is_control() => vec![' '],
                c => vec![c],
            });
            format!("\"{}\"", escaped.collect::<String>())
        };
        let target = text(&self.target);
        match &self.reason {
            None => format!(r#"{{"event":"selected","target":{target},"source":"mqtt"}}"#),
            Some(reason) => {
                format!(r#"{{"event":"selected","target":{target},"source":"fallback","reason":{}}}"#, text(reason))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice(wish: Result<&str, &str>, names: &[&str], current: Option<u16>) -> Result<Choice> {
        let settings = Settings::parse(include_str!("../selector.example.toml")).unwrap();
        let entries: Vec<_> =
            names.iter().zip(1..).map(|(name, number)| efi::Entry { number, name: (*name).into() }).collect();
        Choice::make(wish.map(str::to_owned).map_err(str::to_owned), &settings, &entries, current)
    }

    #[test]
    fn the_wish_is_followed() {
        let all = ["selector", "ubuntu", "Windows Boot Manager", "agent"];
        let chosen = choice(Ok("windows"), &all, Some(1)).unwrap();
        assert_eq!((chosen.entry, chosen.reason.as_deref()), (3, None));
        assert_eq!(chosen.report(), r#"{"event":"selected","target":"windows","source":"mqtt"}"#);
        // Two entries of the same name: the first in the order of the firmware.
        assert_eq!(choice(Ok("ubuntu"), &["ubuntu", "ubuntu", "agent"], None).unwrap().entry, 1);
        assert_eq!(choice(Ok("ubuntu"), &["ubuntu", "ubuntu", "agent"], Some(1)).unwrap().entry, 2);
    }

    #[test]
    fn what_cannot_be_followed_leads_to_the_fallback() {
        for (wish, names, reason) in [
            (Err("no wish on the broker"), &["ubuntu", "agent"][..], "no wish on the broker"),
            (Ok("beos\"; reboot"), &["ubuntu", "agent"], "unknown system beos\"; reboot"),
            (Ok("windows"), &["ubuntu", "agent"], "no firmware entry for windows"),
        ] {
            let chosen = choice(wish, names, None).unwrap();
            assert_eq!((chosen.target.as_str(), chosen.entry, chosen.reason.as_deref()), ("agent", 2, Some(reason)));
        }
        let report = choice(Ok("a\"b"), &["agent"], None).unwrap().report();
        assert_eq!(
            report,
            r#"{"event":"selected","target":"agent","source":"fallback","reason":"unknown system a\"b"}"#
        );
        assert!(choice(Err("no network"), &["ubuntu"], None).unwrap_err().contains("no firmware entry for agent"));
        assert!(choice(Ok("agent"), &["agent"], Some(1)).is_err(), "never itself");
    }

    /// Starts the PC again and again with the same wish, so many seconds after the end of the last run. Gives what each
    /// run chooses.
    fn starts(wish: &str, seconds_away: i64, count: usize) -> Vec<Result<String>> {
        let settings = Settings::parse(include_str!("../selector.example.toml")).unwrap();
        let entries: Vec<_> = [(1, "selector"), (2, "Windows Boot Manager"), (3, "agent")]
            .map(|(number, name)| efi::Entry { number, name: name.into() })
            .into();
        let (mut last, mut now) = (None, 1_766_400_000);
        let mut run = || {
            now += seconds_away;
            let (wish, last_start) = (Ok(wish.into()), last.as_ref());
            let made = Choice::that_starts(wish, &settings, &entries, Some(1), last_start, now as u64);
            // It has looked for the broker.
            now += 38;
            made.map(|(choice, times)| {
                last = Some(Start { entry: choice.entry, at: now as u64, times });
                choice.describe()
            })
        };
        (0..count).map(|_| run()).collect()
    }

    #[test]
    fn a_system_that_does_not_start_is_given_up() {
        let windows = || Ok("windows".to_owned());
        let instead = Ok("agent (fallback: windows does not start)".to_owned());
        assert_eq!(starts("windows", 60, 5), [windows(), windows(), windows(), instead, windows()]);
        // When it is the fallback itself, the firmware takes over.
        let agent = || Ok("agent".to_owned());
        assert_eq!(starts("agent", 60, 4), [agent(), agent(), agent(), Err("agent does not start".into())]);
        // A system that someone restarts, however often. A clock that goes back tells nothing.
        assert_eq!(starts("windows", 91, 6), [windows(), windows(), windows(), windows(), windows(), windows()]);
        assert_eq!(starts("windows", -3600, 5), [windows(), windows(), windows(), windows(), windows()]);
    }
}
