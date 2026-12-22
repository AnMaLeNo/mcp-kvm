//! Builds the image that the loader starts: this program, the drivers of this
//! machine's network cards and disk, and what the Wi-Fi needs.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;

use flate2::Compression;
use flate2::write::GzEncoder;

use crate::modules::{Index, folder, name_of, plain};
use crate::network::{self, Card, WIFI_PROGRAM, WIFI_SETTINGS};
use crate::{Result, partition};

const FIRMWARE: &str = "/lib/firmware";
/// Drivers for the partition, when it is not on this machine.
const DISKS: &[&str] = &["nvme", "ahci", "sd_mod"];
/// To read a FAT partition. As everywhere below, what is part of the kernel itself is simply not found.
const FAT: &[&str] = &["vfat", "nls_cp437", "nls_iso8859_1"];
/// What the kernel asks for during a Wi-Fi connection.
const CIPHERS: &[&str] = &["ccm", "cmac", "gcm", "ctr", "ghash_generic", "aes_generic", "sha256_generic"];

/// The files of the image, each at its place.
#[derive(Default)]
pub struct Image {
    entries: BTreeMap<String, Entry>,
}

enum Entry {
    Folder,
    File { mode: u32, bytes: Vec<u8> },
    Link(String),
}

impl Image {
    /// The image for this machine. Says what it takes.
    pub fn for_this_machine(settings: &str, wifi: Option<&str>, drivers: &[String]) -> Result<Self> {
        let mut image = Self::default();
        for place in ["proc", "sys", "dev", "run", "tmp", "mnt/selector"] {
            image.put(place, Entry::Folder);
        }
        image.put_file("init", 0o755, own_program()?);
        image.put("sbin/modprobe", Entry::Link("/init".into()));
        image.put_file("etc/selector.toml", 0o644, settings.into());

        let cards: Vec<Card> = network::cards().into_iter().filter(|card| !card.wireless || wifi.is_some()).collect();
        if cards.is_empty() && drivers.is_empty() {
            return Err("this machine has no network card that the selector could use".into());
        }
        image.put_drivers(&cards, drivers)?;
        if let Some(wifi) = wifi {
            image.put_file(WIFI_SETTINGS, 0o600, wifi.into());
            image.put_program(WIFI_PROGRAM)?;
            // Which channels each country allows.
            for name in ["regulatory.db", "regulatory.db.p7s"] {
                image.put_firmware(name)?;
            }
        }
        Ok(image)
    }

    fn put(&mut self, path: &str, entry: Entry) {
        let path = path.trim_start_matches('/');
        for (end, _) in path.match_indices('/') {
            self.entries.entry(path[..end].into()).or_insert(Entry::Folder);
        }
        self.entries.insert(path.into(), entry);
    }

    fn put_file(&mut self, path: &str, mode: u32, bytes: Vec<u8>) {
        self.put(path, Entry::File { mode, bytes });
    }

    fn put_drivers(&mut self, cards: &[Card], others: &[String]) -> Result<()> {
        let folder = folder();
        let index = Index::read(&folder)?;
        if let Some(unknown) = others.iter().find(|name| index.files_for(name).is_empty()) {
            return Err(format!("this kernel has no driver called {unknown:?}, or it is part of the kernel itself"));
        }
        let mut names: BTreeSet<String> = FAT.iter().map(|name| (*name).to_owned()).chain(others.to_vec()).collect();
        match partition::find(partition::LABEL)
            .and_then(|device| fs::canonicalize(Path::new("/sys/class/block").join(device.file_name()?)).ok())
        {
            Some(device) => names.extend(drivers_above(&device)),
            None => names.extend(DISKS.iter().map(|name| (*name).to_owned())),
        }
        for card in cards {
            let device = fs::canonicalize(Path::new("/sys/class/net").join(&card.name)).unwrap_or_default();
            let drivers = drivers_above(&device);
            println!("{}: {}", card.name, drivers.join(", "));
            names.extend(drivers);
            if card.wireless {
                names.extend(CIPHERS.iter().map(|name| (*name).to_owned()));
                names.extend(loaded_ciphers(&index));
            }
        }

        let files: BTreeSet<&str> = names.iter().flat_map(|name| index.files_for(name)).collect();
        let reported: Vec<String> = cards.iter().filter_map(|card| firmware_in_use(&card.name)).collect();
        for file in &files {
            let bytes = read(&folder.join(file))?;
            let listed = firmware_listed(&bytes);
            let present: Vec<String> = listed.iter().filter_map(|name| closest_firmware(name)).collect();
            let used: Vec<&String> =
                present.iter().filter(|name| reported.iter().any(|r| is_in_use(name, r))).collect();
            // A card that does not say what it runs gets all that its driver may ask for.
            for name in if used.is_empty() { present.iter().collect() } else { used } {
                println!("firmware: {name}");
                self.put_firmware(name)?;
            }
            // Uncompressed, as the image itself is compressed.
            let bare = file.split(".ko").next().unwrap_or(file);
            self.put_file(&format!("{}/{bare}.ko", folder.display()), 0o644, bytes);
        }
        println!("drivers: {} files for kernel {}", files.len(), folder.file_name().unwrap_or_default().display());
        // Only what is in the image, under the names it has there.
        let taken: BTreeSet<String> = files.iter().map(|file| name_of(file)).collect();
        // `alias <pattern> <module>`, `softdep <module> pre: <others>`
        for (name, word) in [("modules.alias", 2), ("modules.softdep", 1)] {
            let text = fs::read_to_string(folder.join(name)).unwrap_or_default();
            let about = |line: &&str| line.split(' ').nth(word).is_some_and(|module| taken.contains(&plain(module)));
            let kept: String = text.lines().filter(about).map(|line| format!("{line}\n")).collect();
            self.put_file(&format!("{}/{name}", folder.display()), 0o644, kept.into());
        }
        let dependencies = fs::read_to_string(folder.join("modules.dep")).unwrap_or_default();
        let bare = |file: &str| format!("{}.ko", file.split(".ko").next().unwrap_or(file));
        let kept =
            dependencies.lines().filter_map(|line| line.split_once(':')).filter(|(file, _)| files.contains(file));
        let kept: String = kept
            .map(|(file, needs)| {
                let needs: String = needs.split_whitespace().map(|need| format!(" {}", bare(need))).collect();
                format!("{}:{needs}\n", bare(file))
            })
            .collect();
        self.put_file(&format!("{}/modules.dep", folder.display()), 0o644, kept.into());
        Ok(())
    }

    fn put_firmware(&mut self, name: &str) -> Result<()> {
        let Some(path) = firmware_file(name) else { return Ok(()) };
        self.put_file(&format!("{FIRMWARE}/{name}"), 0o644, read(&path)?);
        Ok(())
    }

    /// A program, and the libraries it needs.
    fn put_program(&mut self, path: &str) -> Result<()> {
        let missing = |e: &dyn std::fmt::Display| format!("{path}: {e} (it connects to the Wi-Fi: see --no-wifi)");
        self.put_file(path, 0o755, fs::read(path).map_err(|e| missing(&e))?);
        let listed = Command::new("ldd").arg(path).output().map_err(|e| missing(&e))?;
        for line in String::from_utf8_lossy(&listed.stdout).lines() {
            // `name => /path (address)`, or `/path (address)` for the one that loads the others.
            let library = line.split_whitespace().find(|word| word.starts_with('/'));
            if let Some(library) = library {
                self.put_file(library, 0o755, fs::read(library).map_err(|e| format!("{library}: {e}"))?);
            }
        }
        Ok(())
    }

    /// The archive that the kernel unpacks in memory.
    pub fn pack(&self) -> Result<Vec<u8>> {
        let mut archive = GzEncoder::new(Vec::new(), Compression::default());
        let mut number = 0;
        let mut add = |name: &str, mode: u32, bytes: &[u8]| {
            number += 1;
            let fields = [number, mode, 0, 0, 1, 0, bytes.len() as u32, 0, 0, 0, 0, name.len() as u32 + 1, 0];
            let mut header = String::from("070701");
            header.extend(fields.map(|field| format!("{field:08X}")));
            header.push_str(name);
            header.push('\0');
            // The header and the file each fill whole words.
            header.extend(std::iter::repeat_n('\0', header.len().next_multiple_of(4) - header.len()));
            archive.write_all(header.as_bytes())?;
            archive.write_all(bytes)?;
            archive.write_all(&[0; 3][..bytes.len().next_multiple_of(4) - bytes.len()])
        };
        for (path, entry) in &self.entries {
            match entry {
                Entry::Folder => add(path, 0o040_755, &[]),
                Entry::File { mode, bytes } => add(path, 0o100_000 | mode, bytes),
                Entry::Link(target) => add(path, 0o120_777, target.as_bytes()),
            }
            .map_err(|e| format!("the image: {e}"))?;
        }
        add("TRAILER!!!", 0, &[]).map_err(|e| format!("the image: {e}"))?;
        archive.finish().map_err(|e| format!("the image: {e}"))
    }
}

/// This very program, which must need nothing to run: there is nothing else in the image.
fn own_program() -> Result<Vec<u8>> {
    let bytes = fs::read("/proc/self/exe").map_err(|e| format!("cannot read this program: {e}"))?;
    if needs_a_loader(&bytes) {
        return Err("this program needs the libraries of this system: build it with `cargo xtask selector`".into());
    }
    Ok(bytes)
}

/// Whether an ELF program has an "interpreter", which finds its libraries.
fn needs_a_loader(program: &[u8]) -> bool {
    let number = |at: usize, size: usize| {
        program.get(at..at + size).map_or(0, |b| b.iter().rev().fold(0, |sum, byte| sum << 8 | usize::from(*byte)))
    };
    let (table, size, count) = (number(32, 8), number(54, 2), number(56, 2));
    (0..count).any(|i| number(table + i * size, 4) == 3)
}

/// The drivers of a device and of all it is plugged into.
fn drivers_above(device: &Path) -> Vec<String> {
    let module = |path: PathBuf| {
        let name = fs::canonicalize(path).ok()?.file_name()?.to_str()?.to_owned();
        Some(name)
    };
    let mut names = Vec::new();
    for folder in device.ancestors().take_while(|folder| folder.starts_with("/sys/devices")) {
        // The chip that drives the cable may have a driver of its own.
        for link in ["driver/module", "phydev/driver/module"] {
            let Some(name) = module(folder.join(link)) else { continue };
            // Some drivers bring in a second one, that nothing announces.
            let holders = fs::read_dir(format!("/sys/module/{name}/holders")).into_iter().flatten().flatten();
            names.extend(holders.filter_map(|holder| holder.file_name().into_string().ok()));
            names.push(name);
        }
    }
    names.sort();
    names.dedup();
    names
}

/// The ciphers this machine has loaded: with its Wi-Fi in use, those it needs are among them.
fn loaded_ciphers(index: &Index) -> Vec<String> {
    let loaded = fs::read_to_string("/proc/modules").unwrap_or_default();
    let names = loaded.lines().filter_map(|line| line.split(' ').next());
    // Not `kernel/drivers/crypto`: those are the drivers of chips that do it.
    let is_cipher = |file: &str| file.contains("/crypto/") && !file.contains("/drivers/");
    names.filter(|name| index.files_for(name).last().is_some_and(|file| is_cipher(file))).map(str::to_owned).collect()
}

// -- firmware of the cards -------------------------------------------------------

/// The files that a driver says it may ask for.
fn firmware_listed(module: &[u8]) -> Vec<String> {
    const MARK: &[u8] = b"\0firmware=";
    let mut names = Vec::new();
    let mut rest = module;
    while let Some(at) = rest.windows(MARK.len()).position(|window| window == MARK) {
        rest = &rest[at + MARK.len()..];
        let end = rest.iter().position(|b| *b == 0).unwrap_or(rest.len());
        names.push(String::from_utf8_lossy(&rest[..end]).into_owned());
        // The zero that ends this one starts the next.
        rest = &rest[end..];
    }
    names
}

fn firmware_file(name: &str) -> Option<PathBuf> {
    ["", ".zst"].iter().map(|suffix| Path::new(FIRMWARE).join(format!("{name}{suffix}"))).find(|path| path.exists())
}

/// The file of that name or, when a driver names a version that is not out yet, the closest one before it.
fn closest_firmware(name: &str) -> Option<String> {
    if firmware_file(name).is_some() {
        return Some(name.into());
    }
    let (start, version, end) = numbered(name)?;
    (0..version)
        .rev()
        .take(200)
        .map(|version| format!("{start}{version}{end}"))
        .find(|name| firmware_file(name).is_some())
}

/// Splits `name-12.bin` into `name-`, 12 and `.bin`.
fn numbered(name: &str) -> Option<(&str, u32, &str)> {
    let dot = name.rfind('.')?;
    let start = name[..dot].trim_end_matches(|c: char| c.is_ascii_digit()).len();
    Some((&name[..start], name[start..dot].parse().ok()?, &name[dot..]))
}

/// Whether what a card says of its firmware speaks of this file.
fn is_in_use(file: &str, reported: &str) -> bool {
    let name = file.rsplit('/').next().unwrap_or(file);
    let name = name.rsplit_once('.').map_or(name, |(name, _)| name);
    reported.split_whitespace().filter(|word| word.len() > 5 && word.contains(char::is_alphabetic)).any(|word| {
        // Such as `ty-a0-gf-a0-89.uc`, for files called `iwlwifi-ty-a0-gf-a0-89.ucode` and `iwlwifi-ty-a0-gf-a0.pnvm`.
        let word = word.rsplit_once(".uc").map_or(word, |(word, _)| word);
        let family = word.trim_end_matches(|c: char| c.is_ascii_digit()).trim_end_matches('-');
        name.contains(word) || word.starts_with(name) || (family.len() > 5 && name.ends_with(family))
    })
}

/// What a network card says of its firmware.
fn firmware_in_use(card: &str) -> Option<String> {
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None).ok()?;
    // struct ethtool_drvinfo: the question, then five texts, of which the third is the firmware.
    const GET_DRIVER_INFO: u32 = 3;
    let mut answer = [0u8; 196];
    answer[..4].copy_from_slice(&GET_DRIVER_INFO.to_ne_bytes());
    // SAFETY: all zeros is a valid value of this structure.
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    for (to, from) in request.ifr_name[..15].iter_mut().zip(card.bytes()) {
        *to = from as libc::c_char;
    }
    request.ifr_ifru.ifru_data = answer.as_mut_ptr().cast();
    // SAFETY: the answer has the size of the structure that the kernel writes for this question.
    if unsafe { libc::ioctl(socket.as_raw_fd(), libc::SIOCETHTOOL, &raw mut request) } != 0 {
        return None;
    }
    let text = &answer[4 + 32 + 32..][..32];
    let end = text.iter().position(|b| *b == 0).unwrap_or(text.len());
    Some(String::from_utf8_lossy(&text[..end]).into_owned())
}

/// Reads a file of the system, uncompressed.
fn read(path: &Path) -> Result<Vec<u8>> {
    let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    match path.extension().and_then(|extension| extension.to_str()) {
        Some("zst") => {
            let mut plain = Vec::new();
            let mut stream =
                ruzstd::decoding::StreamingDecoder::new(&bytes[..]).map_err(|e| format!("{}: {e}", path.display()))?;
            stream.read_to_end(&mut plain).map_err(|e| format!("{}: {e}", path.display()))?;
            Ok(plain)
        }
        Some("xz" | "gz") => Err(format!("{}: this compression is not supported", path.display())),
        _ => Ok(bytes),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_firmware_in_use_is_recognised() {
        let wifi = "89.123cf747.0 ty-a0-gf-a0-89.uc";
        assert!(is_in_use("iwlwifi-ty-a0-gf-a0-89.ucode", wifi));
        assert!(is_in_use("iwlwifi-ty-a0-gf-a0.pnvm", wifi));
        assert!(!is_in_use("iwlwifi-so-a0-gf-a0-89.ucode", wifi));
        assert!(is_in_use("rtl_nic/rtl8125b-2.fw", "rtl8125b-2_0.0.2 07/13/20"));
        assert!(!is_in_use("rtl_nic/rtl8168h-2.fw", "rtl8125b-2_0.0.2 07/13/20"));
        assert!(!is_in_use("anything.bin", "") && !is_in_use("anything.bin", "1.2.3"));
    }

    #[test]
    fn a_driver_lists_its_firmware() {
        let module = b"code\0license=GPL\0firmware=a/b-12.bin\0firmware=c.fw\0author=x\0";
        assert_eq!(firmware_listed(module), ["a/b-12.bin", "c.fw"]);
        assert_eq!(numbered("a/b-12.bin"), Some(("a/b-", 12, ".bin")));
        assert_eq!(numbered("a.bin"), None);
    }

    #[test]
    fn the_archive_is_one_that_cpio_reads() {
        let mut image = Image::default();
        image.put_file("a/b/hello", 0o600, b"hello\n".to_vec());
        image.put("a/link", Entry::Link("/a/b/hello".into()));
        let mut archive = Vec::new();
        flate2::read::GzDecoder::new(&image.pack().unwrap()[..]).read_to_end(&mut archive).unwrap();
        assert_eq!(archive.len() % 4, 0);
        let Ok(mut cpio) = Command::new("cpio")
            .arg("-itv")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
        else {
            return;
        };
        cpio.stdin.take().unwrap().write_all(&archive).unwrap();
        let listed = String::from_utf8(cpio.wait_with_output().unwrap().stdout).unwrap();
        let lines: Vec<Vec<&str>> = listed.lines().map(|line| line.split_whitespace().collect()).collect();
        assert_eq!(lines.len(), 4, "{listed}");
        assert_eq!((lines[0][0], lines[0][8]), ("drwxr-xr-x", "a"));
        assert_eq!((lines[2][0], lines[2][4], lines[2][8]), ("-rw-------", "6", "a/b/hello"));
        assert_eq!(lines[3][8..], ["a/link", "->", "/a/b/hello"]);
    }
}
