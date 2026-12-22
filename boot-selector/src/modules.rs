//! The kernel's drivers: which ones a device needs, in which order, and loading them.
//!
//! At power-on this program is also `/sbin/modprobe`: the kernel runs it to get what it
//! finds missing, such as a cipher for the Wi-Fi.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::Result;

/// What a kernel says of its modules, in `/lib/modules/<version>`.
pub struct Index {
    folder: PathBuf,
    /// Name of each module, its file, and the files it needs, the closest first.
    files: BTreeMap<String, (String, Vec<String>)>,
    /// Patterns of the devices and features that each module serves.
    aliases: Vec<(String, String)>,
    /// Modules to load before another, although nothing in its code needs them.
    before: BTreeMap<String, Vec<String>>,
}

/// The kernel makes no difference between the two dashes in the name of a module.
pub fn plain(name: &str) -> String {
    name.replace('-', "_")
}

pub fn name_of(file: &str) -> String {
    let name = file.rsplit('/').next().unwrap_or(file);
    plain(name.split(".ko").next().unwrap_or(name))
}

impl Index {
    pub fn read(folder: &Path) -> Result<Self> {
        let text = |name: &str| fs::read_to_string(folder.join(name));
        let dependencies = text("modules.dep").map_err(|e| format!("{}/modules.dep: {e}", folder.display()))?;
        let mut index = Self::parse(
            &dependencies,
            &text("modules.alias").unwrap_or_default(),
            &text("modules.softdep").unwrap_or_default(),
        );
        index.folder = folder.to_owned();
        Ok(index)
    }

    fn parse(dependencies: &str, aliases: &str, softdeps: &str) -> Self {
        let files = dependencies.lines().filter_map(|line| line.split_once(':')).map(|(file, needs)| {
            (name_of(file), (file.to_owned(), needs.split_whitespace().map(str::to_owned).collect()))
        });
        let aliases = aliases.lines().filter_map(|line| {
            let mut words = line.strip_prefix("alias ")?.split_whitespace();
            Some((plain(words.next()?), plain(words.next()?)))
        });
        let mut before: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for line in softdeps.lines().filter_map(|line| line.strip_prefix("softdep ")) {
            let mut words = line.split_whitespace();
            let Some(name) = words.next() else { continue };
            let mut counts = false;
            for word in words {
                match word {
                    "pre:" => counts = true,
                    "post:" => counts = false,
                    _ if counts => before.entry(plain(name)).or_default().push(plain(word)),
                    _ => {}
                }
            }
        }
        Self { folder: PathBuf::new(), files: files.collect(), aliases: aliases.collect(), before }
    }

    /// The modules that serve this name: the one called so, or those that say they do.
    pub fn serving<'a>(&'a self, name: &str) -> Vec<&'a str> {
        let name = plain(name);
        if let Some((name, _)) = self.files.get_key_value(&name) {
            return vec![name];
        }
        let serving = self.aliases.iter().filter(|(pattern, _)| matches(pattern.as_bytes(), name.as_bytes()));
        let mut found: Vec<&str> = serving.map(|(_, module)| module.as_str()).collect();
        found.dedup();
        found
    }

    /// The files to load to have this module, in order.
    pub fn files_for(&self, module: &str) -> Vec<&str> {
        let mut files = Vec::new();
        self.gather(&plain(module), &mut files, &mut BTreeSet::new());
        files
    }

    fn gather<'a>(&'a self, module: &str, files: &mut Vec<&'a str>, seen: &mut BTreeSet<String>) {
        let Some((file, needs)) = self.files.get(module) else { return };
        if !seen.insert(module.to_owned()) {
            return;
        }
        for name in self.before.get(module).into_iter().flatten() {
            for module in self.serving(name) {
                self.gather(module, files, seen);
            }
        }
        for need in needs.iter().rev().chain([file]) {
            if !files.contains(&need.as_str()) {
                files.push(need);
            }
        }
    }

    /// Loads what serves this name. Gives the names of the modules.
    pub fn load(&self, name: &str) -> Result<Vec<&str>> {
        let modules = self.serving(name);
        for module in &modules {
            for file in self.files_for(module) {
                load(&self.folder.join(file)).map_err(|e| format!("{file}: {e}"))?;
            }
        }
        Ok(modules)
    }
}

fn load(path: &Path) -> std::io::Result<()> {
    let file = File::open(path)?;
    // SAFETY: the descriptor is open, and the text of the parameters ends with a zero.
    if unsafe { libc::syscall(libc::SYS_finit_module, file.as_raw_fd(), c"".as_ptr(), 0) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    // Loaded already, or by another thread at this very moment.
    if error.raw_os_error() == Some(libc::EEXIST) { Ok(()) } else { Err(error) }
}

/// Where the modules of the kernel that runs are.
pub fn folder() -> PathBuf {
    let version = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    Path::new("/lib/modules").join(version.trim())
}

pub fn modprobe(names: impl Iterator<Item = String>) -> ExitCode {
    let Ok(index) = Index::read(&folder()) else { return ExitCode::FAILURE };
    let mut found = false;
    for name in names {
        found |= index.load(&name).is_ok_and(|modules| !modules.is_empty());
    }
    if found { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

/// Whether the text fits the pattern, where `*`, `?` and `[a-f]` have the meaning they have for file names.
fn matches(pattern: &[u8], text: &[u8]) -> bool {
    let Some((&first, rest)) = pattern.split_first() else { return text.is_empty() };
    match first {
        b'*' => (0..=text.len()).any(|skipped| matches(rest, &text[skipped..])),
        b'[' => {
            let Some(end) = rest.iter().position(|b| *b == b']') else { return false };
            let Some((letter, text)) = text.split_first() else { return false };
            let (set, rest) = (&rest[..end], &rest[end + 1..]);
            let mut i = 0;
            let mut inside = false;
            while i < set.len() {
                // The dash of a range was changed with those of the names.
                let range = i + 2 < set.len() && matches!(set[i + 1], b'-' | b'_');
                let last = if range { set[i + 2] } else { set[i] };
                inside |= (set[i]..=last).contains(letter);
                i += if range { 3 } else { 1 };
            }
            inside && matches(rest, text)
        }
        _ => {
            text.split_first().is_some_and(|(letter, text)| (first == b'?' || first == *letter) && matches(rest, text))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index() -> Index {
        Index::parse(
            "kernel/net/r8169.ko.zst: kernel/net/phylink.ko.zst kernel/lib/base.ko.zst\n\
             kernel/net/realtek.ko.zst: kernel/net/phylink.ko.zst kernel/lib/base.ko.zst\n\
             kernel/net/phylink.ko.zst: kernel/lib/base.ko.zst\n\
             kernel/lib/base.ko.zst:\n\
             kernel/crypto/ccm.ko.zst:\n",
            "alias pci:v000010ECd00008125sv*sd*bc*sc*i* r8169\nalias crypto-ccm ccm\nalias mdio:00000000000111001100100[01]???????? realtek\n",
            "softdep r8169 pre: realtek\n",
        )
    }

    #[test]
    fn a_device_finds_its_driver() {
        let index = index();
        assert_eq!(index.serving("pci:v000010ECd00008125sv00001462sd00007C94bc02sc00i00"), ["r8169"]);
        assert_eq!(index.serving("crypto-ccm"), ["ccm"]);
        assert_eq!(index.serving("mdio:00000000000111001100100110000000"), ["realtek"]);
        assert!(index.serving("pci:v00008086d00001234sv0sd0bc02sc00i00").is_empty());
    }

    #[test]
    fn what_a_driver_needs_comes_before_it() {
        let order = [
            "kernel/lib/base.ko.zst",
            "kernel/net/phylink.ko.zst",
            "kernel/net/realtek.ko.zst",
            "kernel/net/r8169.ko.zst",
        ];
        assert_eq!(index().files_for("r8169"), order);
    }

    #[test]
    fn patterns() {
        for (pattern, text, expected) in [
            ("a*c", "abbbc", true),
            ("a*c", "abbbd", false),
            ("a?c", "abc", true),
            ("a[b-d]e", "ace", true),
            ("a[bd]e", "ace", false),
            ("*", "", true),
            ("a", "ab", false),
        ] {
            assert_eq!(matches(pattern.as_bytes(), text.as_bytes()), expected, "{pattern} {text}");
        }
    }
}
