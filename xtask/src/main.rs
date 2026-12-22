//! What cargo alone does not build.
//!
//! - `cargo xtask firmware`: the firmwares, each packed with its loader in a .uf2 file:
//!   to be copied to a board the first time, then sent by `mcp-kvm flash`.
//! - `cargo xtask selector`: the boot selector, as a program that needs no library.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

type Result<T> = std::result::Result<T, String>;

const TRIPLE: &str = "thumbv6m-none-eabi";
/// Where the loader keeps its state, and the firmware starts (firmware/layout.x).
const STATE: u32 = 0x1000_6000;
const FIRMWARE: u32 = 0x1000_7000;
const FIRMWARE_MOST: usize = 96 * 1024;
const PAGE: usize = 256;
const SECTOR: usize = 4096;

fn main() -> ExitCode {
    let result = match std::env::args().nth(1).as_deref() {
        Some("firmware") => firmware(),
        Some("selector") => selector(),
        _ => Err("usage: cargo xtask firmware | selector".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("xtask: {why}");
            ExitCode::FAILURE
        }
    }
}

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap_or(Path::new("."))
}

/// The selector is the only program of the image it makes: its libraries go in it.
fn selector() -> Result<()> {
    let output = root().join("target/selector");
    let triple = format!("{}-unknown-linux-gnu", std::env::consts::ARCH);
    // Named, so that the flags are not those of the programs that run during the build. Apart, so that the next
    // ordinary build does not start from nothing.
    let status = Command::new("cargo")
        .current_dir(root())
        .args(["build", "--release", "--locked", "--package", "boot-selector", "--target", &triple])
        .args(["--config", &format!("target.{triple}.rustflags=['-Ctarget-feature=+crt-static']")])
        .arg("--target-dir")
        .arg(output.join("build"))
        .status()
        .map_err(|e| format!("cannot run cargo: {e}"))?;
    if !status.success() {
        return Err("the selector does not build".into());
    }
    let (built, program) =
        (output.join("build").join(&triple).join("release/boot-selector"), output.join("boot-selector"));
    std::fs::copy(&built, &program).map_err(|e| format!("cannot write {}: {e}", program.display()))?;
    println!("{}", program.display());
    Ok(())
}

fn firmware() -> Result<()> {
    let root = root();
    let source = root.join("firmware");
    let output = root.join("target/firmware");
    std::fs::create_dir_all(&output).map_err(|e| format!("cannot create {}: {e}", output.display()))?;

    // Name of the file, package, program, features.
    let programs = [
        ("bridge", "bridge", ""),
        ("target", "target", ""),
        // For a board used alone: it also has a serial port, on the target.
        ("target-serial", "target", "serial"),
    ];
    let loader = build(&source, "kvm-boot", "kvm-boot", "")?;
    for (name, program, features) in programs {
        let image = build(&source, "kvm-board", program, features)?;
        let [(start, bytes)] = &image[..] else { return Err(format!("{name}: expected one block of memory")) };
        if *start != FIRMWARE || bytes.len() > FIRMWARE_MOST {
            return Err(format!("{name}: {} bytes at {start:#x} do not fit their place", bytes.len()));
        }
        // An erased state: the loader takes what a former program left there for its own notes otherwise.
        let state = (STATE, vec![0xff; SECTOR]);
        let pieces: Vec<_> = loader.iter().chain([&state]).chain(&image).collect();
        let file = output.join(format!("{name}.uf2"));
        std::fs::write(&file, pack(&pieces)).map_err(|e| format!("cannot write {}: {e}", file.display()))?;
        println!("{} ({} KB)", file.display(), bytes.len().div_ceil(1024));
    }
    Ok(())
}

/// Builds a program for the boards, and gives what it puts in their flash memory.
fn build(source: &Path, package: &str, program: &str, features: &str) -> Result<Vec<(u32, Vec<u8>)>> {
    // With rustup, its own cargo reads rust-toolchain.toml there and fetches what is missing.
    let home = std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo/bin/cargo"));
    let cargo = home.filter(|cargo| cargo.exists()).unwrap_or_else(|| "cargo".into());
    let status = Command::new(&cargo)
        .current_dir(source)
        // Those of the cargo that runs this program would impose its own compiler.
        .env_remove("CARGO")
        .env_remove("RUSTUP_TOOLCHAIN")
        .env_remove("RUSTC")
        .args(["build", "--release", "--locked", "--package", package, "--bin", program, "--features", features])
        .arg("--target-dir")
        .arg(source.join("target"))
        .status()
        .map_err(|e| format!("cannot run {}: {e}", cargo.display()))?;
    if !status.success() {
        return Err(format!("{program} does not build. It needs the target {TRIPLE}: see the README"));
    }
    let path = source.join("target").join(TRIPLE).join("release").join(program);
    let file = std::fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    loaded(&file).ok_or_else(|| format!("{} is not a program for the boards", path.display()))
}

/// The blocks of memory that an ELF file asks to load, joined when they touch.
fn loaded(file: &[u8]) -> Option<Vec<(u32, Vec<u8>)>> {
    let word = |at: usize| Some(u32::from_le_bytes(file.get(at..at + 4)?.try_into().ok()?));
    let half = |at: usize| Some(u16::from_le_bytes(file.get(at..at + 2)?.try_into().ok()?) as usize);
    // 32 bits, lowest byte first.
    if file.get(..6)? != b"\x7fELF\x01\x01" {
        return None;
    }
    let (table, size, count) = (word(28)? as usize, half(42)?, half(44)?);
    let mut blocks: Vec<(u32, Vec<u8>)> = Vec::new();
    for entry in (0..count).map(|i| table + i * size) {
        let (kind, offset, place, length) = (word(entry)?, word(entry + 4)?, word(entry + 12)?, word(entry + 16)?);
        if kind != 1 || length == 0 {
            continue;
        }
        let bytes = file.get(offset as usize..(offset + length) as usize)?;
        match blocks.last_mut() {
            // Alignment may leave a few bytes between two blocks.
            Some((start, before))
                if (0..64).contains(&(i64::from(place) - i64::from(*start) - before.len() as i64)) =>
            {
                before.resize((place - *start) as usize, 0xff);
                before.extend_from_slice(bytes);
            }
            _ => blocks.push((place, bytes.to_vec())),
        }
    }
    Some(blocks)
}

/// A UF2 file: pages of 256 bytes, each in a block that says where it goes.
///
/// The boot ROM of the chip (revision B1, at 0x1368) erases one sector for every 16 blocks it receives: the one that the
/// first of them goes to. A sector has 16 pages, so that only works with whole sectors, in order; otherwise it erases
/// what it has just written.
fn pack(pieces: &[&(u32, Vec<u8>)]) -> Vec<u8> {
    let mut sectors: BTreeMap<u32, [u8; SECTOR]> = BTreeMap::new();
    for (start, bytes) in pieces {
        for (place, byte) in (*start..).zip(bytes) {
            let offset = place as usize % SECTOR;
            sectors.entry(place - offset as u32).or_insert([0xff; SECTOR])[offset] = *byte;
        }
    }
    let pages = sectors.iter().flat_map(|(place, sector)| (*place..).step_by(PAGE).zip(sector.chunks(PAGE)));
    let count = sectors.len() * SECTOR / PAGE;
    let mut file = Vec::with_capacity(count * 512);
    for (i, (place, page)) in pages.enumerate() {
        const RP2040: u32 = 0xe48b_ff56;
        let header = [0x0a32_4655, 0x9e5d_5157, 0x2000, place, PAGE as u32, i as u32, count as u32, RP2040];
        file.extend(header.iter().flat_map(|word: &u32| word.to_le_bytes()));
        let end = file.len() + 476;
        file.extend_from_slice(page);
        file.resize(end, 0);
        file.extend(0x0ab1_6f30_u32.to_le_bytes());
    }
    file
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// What the chip has in its flash memory after a file was copied to its drive.
    fn copied(file: &[u8]) -> Vec<u8> {
        let mut flash = vec![0x5a; 2 << 20];
        let mut erased = HashSet::new();
        for block in file.chunks(512) {
            let word = |at: usize| u32::from_le_bytes(block[at..at + 4].try_into().unwrap()) as usize;
            let (place, length, number) = (word(12) - 0x1000_0000, word(16), word(20));
            if erased.insert(number / 16) {
                let sector = place - place % SECTOR;
                flash[sector..sector + SECTOR].fill(0xff);
            }
            // Writing only turns ones into zeros.
            for (cell, byte) in flash[place..place + length].iter_mut().zip(&block[32..]) {
                *cell &= byte;
            }
        }
        flash
    }

    #[test]
    fn the_chip_ends_up_with_what_was_packed() {
        // As the loader comes: its end first, then its start, neither of them on whole sectors.
        let pieces: [(u32, Vec<u8>); 4] = [
            (0x1000_0100, (0..8000).map(|i| (i * 7) as u8).collect()),
            (0x1000_0000, vec![0x12; 256]),
            (STATE, vec![0xff; SECTOR]),
            (FIRMWARE, (0..34_000).map(|i| (i * 13 / 5) as u8).collect()),
        ];
        let flash = copied(&pack(&pieces.iter().collect::<Vec<_>>()));
        for (place, bytes) in &pieces {
            let start = (*place - 0x1000_0000) as usize;
            assert!(flash[start..start + bytes.len()] == bytes[..], "{place:#x}");
        }
    }
}
