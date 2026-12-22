//! The selector's own partition: the only one it ever opens for writing.
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::Result;

pub const LABEL: &str = "SELECTOR";
/// What GRUB reads and writes: whether the last run went to its end. It is exactly this long.
const NOTE_SIZE: usize = 1024;

/// The partition with this label, among those the kernel sees.
pub fn find(label: &str) -> Option<PathBuf> {
    let blocks = fs::read_dir("/sys/class/block").ok()?;
    let mut partitions: Vec<PathBuf> = blocks
        .filter_map(|block| {
            let block = block.ok()?;
            block.path().join("partition").exists().then(|| Path::new("/dev").join(block.file_name()))
        })
        .collect();
    partitions.sort();
    partitions.into_iter().find(|path| File::open(path).is_ok_and(|disk| fat_label(disk).as_deref() == Some(label)))
}

/// The label of a FAT file system: the entry of the root folder that carries it, or
/// the copy of it in the first sector.
fn fat_label(mut disk: impl Read + Seek) -> Option<String> {
    let mut boot = [0; 512];
    disk.read_exact(&mut boot).ok()?;
    let word = |at: usize| u64::from(u16::from_le_bytes([boot[at], boot[at + 1]]));
    let long = |at: usize| u64::from(u32::from_le_bytes([boot[at], boot[at + 1], boot[at + 2], boot[at + 3]]));
    let (sector, per_cluster, reserved, copies) = (word(11), u64::from(boot[13]), word(14), u64::from(boot[16]));
    let has_fat32 = &boot[82..87] == b"FAT32";
    if boot[510..] != [0x55, 0xaa] || !(has_fat32 || &boot[54..57] == b"FAT") || sector < 512 {
        return None;
    }
    let (copy, own_label, root) = if has_fat32 {
        (long(36), &boot[71..82], long(44).saturating_sub(2) * per_cluster)
    } else {
        (word(22), &boot[43..54], 0)
    };
    let text = |raw: &[u8]| String::from_utf8_lossy(raw).trim_end().to_owned();
    let start = (reserved + copies * copy + root) * sector;
    let mut folder = vec![0; 4096];
    if disk.seek(SeekFrom::Start(start)).is_ok() && disk.read_exact(&mut folder).is_ok() {
        // Entries of 32 bytes: name, then attributes. 0x08 alone is the label, 0xe5 a deleted entry.
        let labels = folder.as_chunks::<32>().0.iter().take_while(|entry| entry[0] != 0);
        if let Some(entry) = labels.into_iter().find(|entry| entry[11] & 0x3f == 0x08 && entry[0] != 0xe5) {
            return Some(text(&entry[..11]));
        }
    }
    Some(text(own_label)).filter(|label| label != "NO NAME")
}

/// A mounted file system, until this is dropped.
pub struct Mounted {
    pub folder: PathBuf,
}

impl Mounted {
    pub fn fat(device: &Path, folder: &Path) -> Result<Self> {
        mount(Some(device), folder, "vfat", "")?;
        Ok(Self { folder: folder.into() })
    }

    /// Tells the loader that this run went to its end: it would not start the selector next time otherwise.
    pub fn note_success(&self) -> Result<()> {
        let note = self.folder.join(loader_folder(&self.folder)?).join("grubenv");
        write_note(&note, false).map_err(|e| format!("{}: {e}", note.display()))
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        let Ok(folder) = CString::new(self.folder.as_os_str().as_bytes()) else { return };
        // SAFETY: a path that ends with a zero, alive during the call.
        unsafe {
            libc::sync();
            libc::umount2(folder.as_ptr(), 0);
        }
    }
}

pub fn mount(device: Option<&Path>, folder: &Path, kind: &str, options: &str) -> Result<()> {
    fs::create_dir_all(folder).ok();
    let text = |bytes: &[u8]| CString::new(bytes).map_err(|_| "a path holds a zero".to_owned());
    let device = text(device.map_or(kind.as_bytes(), |device| device.as_os_str().as_bytes()))?;
    let (target, kind, options) =
        (text(folder.as_os_str().as_bytes())?, text(kind.as_bytes())?, text(options.as_bytes())?);
    // SAFETY: four texts that end with a zero, alive during the call.
    let result = unsafe { libc::mount(device.as_ptr(), target.as_ptr(), kind.as_ptr(), 0, options.as_ptr().cast()) };
    if result == 0 {
        return Ok(());
    }
    Err(format!("{}: {}", folder.display(), std::io::Error::last_os_error()))
}

/// Where the loader is on the partition: a signed GRUB only looks in the folder of the system it comes from.
fn loader_folder(partition: &Path) -> Result<PathBuf> {
    let vendors = fs::read_dir(partition.join("EFI")).map_err(|e| format!("no loader: {e}"))?;
    let folders = vendors.filter_map(|entry| Some(Path::new("EFI").join(entry.ok()?.file_name())));
    folders.into_iter().find(|folder| partition.join(folder).join("grubenv").exists()).ok_or_else(|| "no loader".into())
}

/// Writes GRUB's note. It is rewritten in place: GRUB itself writes to the same blocks of the disk.
pub fn write_note(path: &Path, failed: bool) -> std::io::Result<()> {
    let mut note = format!("# GRUB Environment Block\nfailed={}\n", u8::from(failed)).into_bytes();
    note.resize(NOTE_SIZE, b'#');
    let mut file = File::options().write(true).create(true).truncate(false).open(path)?;
    file.write_all(&note)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn labels_are_read() {
        let folder = std::env::temp_dir().join(format!("boot-selector-fat-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        for (size, bits) in [(40_000, "32"), (20_000, "16")] {
            let disk = folder.join(bits);
            let made = Command::new("/usr/sbin/mkfs.vfat")
                .args(["-F", bits, "-n", "SELECTOR", "-C"])
                .arg(&disk)
                .arg(size.to_string())
                .output();
            // A machine without that program: nothing to compare with.
            let Ok(made) = made else { return };
            assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
            assert_eq!(fat_label(File::open(&disk).unwrap()).as_deref(), Some("SELECTOR"), "FAT{bits}");
        }
        assert_eq!(fat_label(std::io::Cursor::new(vec![0; 4096])), None);
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn the_note_is_what_grub_expects() {
        let path = std::env::temp_dir().join(format!("boot-selector-note-{}", std::process::id()));
        write_note(&path, true).unwrap();
        write_note(&path, false).unwrap();
        let note = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(note.len(), 1024);
        assert!(note.starts_with(b"# GRUB Environment Block\nfailed=0\n####"));
    }
}
