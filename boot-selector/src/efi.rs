//! The firmware's list of what can be started, and the one to start next.
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use crate::Result;

pub const VARIABLES: &str = "/sys/firmware/efi/efivars";
const FIRMWARE: &str = "8be4df61-93ca-11d2-aa0d-00e098032b8c";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub number: u16,
    pub name: String,
}

/// The entries, in the order the firmware tries them, then those it does not try.
pub fn entries() -> Result<Vec<Entry>> {
    entries_in(Path::new(VARIABLES))
}

fn entries_in(folder: &Path) -> Result<Vec<Entry>> {
    let files = fs::read_dir(folder).map_err(|e| format!("the firmware's variables cannot be read: {e}"))?;
    let mut entries: Vec<Entry> = files
        .filter_map(|file| {
            let name = file.ok()?.file_name().into_string().ok()?;
            let digits = name.strip_prefix("Boot")?.strip_suffix(FIRMWARE)?.strip_suffix('-')?;
            let number = u16::from_str_radix(digits, 16).ok().filter(|_| digits.len() == 4)?;
            Some(Entry { number, name: description(&value(folder, &format!("Boot{digits}"))?)? })
        })
        .collect();
    let order: Vec<u16> = value(folder, "BootOrder")
        .map(|bytes| bytes.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect())
        .unwrap_or_default();
    entries.sort_by_key(|entry| (order.iter().position(|n| *n == entry.number).unwrap_or(usize::MAX), entry.number));
    Ok(entries)
}

/// The entry that has started this very system.
pub fn current() -> Option<u16> {
    let bytes = value(Path::new(VARIABLES), "BootCurrent")?;
    Some(u16::from_le_bytes([*bytes.first()?, *bytes.get(1)?]))
}

/// What a variable holds, without the four bytes that say how it is kept.
fn value(folder: &Path, name: &str) -> Option<Vec<u8>> {
    let bytes = fs::read(folder.join(format!("{name}-{FIRMWARE}"))).ok()?;
    bytes.get(4..).map(<[u8]>::to_vec)
}

/// An entry starts with four bytes of flags and two of length, then its name in UTF-16, up to a zero.
fn description(entry: &[u8]) -> Option<String> {
    let units = entry.get(6..)?.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).take_while(|unit| *unit != 0);
    Some(String::from_utf16_lossy(&units.collect::<Vec<_>>()))
}

/// Has the firmware start this entry at the next start, once.
pub fn set_next(number: u16) -> Result<()> {
    // Kept without power, and readable by the systems; the whole in one write, as the kernel asks.
    let mut bytes = 7u32.to_le_bytes().to_vec();
    bytes.extend(number.to_le_bytes());
    let path = Path::new(VARIABLES).join(format!("BootNext-{FIRMWARE}"));
    let written = OpenOptions::new().write(true).create(true).truncate(false).open(&path);
    written.and_then(|mut file| file.write_all(&bytes)).map_err(|e| format!("the firmware refuses the choice: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_come_in_the_order_of_the_firmware() {
        let folder = std::env::temp_dir().join(format!("boot-selector-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let write = |name: &str, bytes: &[u8]| {
            fs::write(folder.join(format!("{name}-{FIRMWARE}")), [&[7, 0, 0, 0], bytes].concat()).unwrap();
        };
        let entry = |name: &str| {
            let mut bytes = vec![1, 0, 0, 0, 4, 0];
            bytes.extend(name.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
            bytes.extend([0x7f, 0xff, 4, 0]);
            bytes
        };
        write("Boot0000", &entry("Windows Boot Manager"));
        write("Boot0001", &entry("ubuntu"));
        write("Boot000A", &entry("Démarrage"));
        write("BootOrder", &[0x0a, 0, 1, 0]);
        write("BootCurrent", &[1, 0]);
        write("BootOptionSupport", &[1, 0, 0, 0]);
        let found: Vec<_> = entries_in(&folder).unwrap().into_iter().map(|entry| (entry.number, entry.name)).collect();
        fs::remove_dir_all(&folder).unwrap();
        assert_eq!(found, [(10, "Démarrage".into()), (1, "ubuntu".into()), (0, "Windows Boot Manager".into())]);
    }
}
