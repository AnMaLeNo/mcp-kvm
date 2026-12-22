//! Gives a board a new firmware, by the same way as its commands.
//!
//! Nothing has to be unplugged, and nothing is needed on the target. The image is
//! checked by the board before it is installed, and the previous firmware comes back
//! by itself if the new one cannot be spoken to.
use std::thread::sleep;
use std::time::{Duration, Instant};

use clap::ValueEnum;
use kvm_protocol::command::{CHUNK, Command, Info, Trust, crc32};
use serde::{Deserialize, Serialize};

use crate::link::Board;
use crate::{Error, Result};

/// Where the loader expects the firmware in the flash memory (firmware/layout.x).
const FIRMWARE: std::ops::Range<u32> = 0x1000_7000..0x1001_f000;
/// Longest time for a board to swap its firmware and be back.
const BACK_WITHIN: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Which {
    /// The one plugged into the computer to operate
    Target,
    /// The one plugged into this machine
    Bridge,
}

/// The firmware held in a UF2 file, without the loader that comes with it.
pub fn firmware_of(file: &[u8]) -> Result<Vec<u8>> {
    let wrong = |why: &str| Error::Invalid(format!("not a firmware of these boards: {why}"));
    if file.is_empty() || !file.len().is_multiple_of(512) {
        return Err(wrong("it is not a UF2 file"));
    }
    let word = |block: &[u8], at: usize| u32::from_le_bytes([block[at], block[at + 1], block[at + 2], block[at + 3]]);
    let mut image = Vec::new();
    for block in file.chunks(512) {
        if (word(block, 0), word(block, 4), word(block, 508)) != (0x0a32_4655, 0x9e5d_5157, 0x0ab1_6f30) {
            return Err(wrong("it is not a UF2 file"));
        }
        let (place, length) = (word(block, 12), word(block, 16) as usize);
        if !FIRMWARE.contains(&place) {
            continue;
        }
        if place != FIRMWARE.start + image.len() as u32 || length > 476 {
            return Err(wrong("its pieces are not in order"));
        }
        image.extend_from_slice(&block[32..32 + length]);
    }
    // What fills its last sector is what the board has there anyway.
    let end = image.iter().rposition(|byte| *byte != 0xff).map_or(0, |last| last + 1);
    image.truncate(end.next_multiple_of(CHUNK));
    // The first two words of a program: its stack, in memory, and its start, in the program itself.
    let starts_well = image.len() > 256 && word(&image, 0) >> 20 == 0x200 && FIRMWARE.contains(&(word(&image, 4) & !1));
    if starts_well { Ok(image) } else { Err(wrong("no program where the loader expects one")) }
}

/// Sends the image to the board, has it restart on it, and keeps it if it answers.
pub fn update(board: &mut Board, which: Which, image: &[u8]) -> Result<String> {
    let before = Running::ask(board, which)?;
    if before.major == 0 {
        return Err(Error::Invalid(format!(
            "this board runs firmware {}, which cannot be replaced from here. The first time, plug the board into a \
             computer while holding its BOOT button, and copy the .uf2 file to the RPI-RP2 drive that appears",
            before.version
        )));
    }
    if before.trust == Trust::Trial {
        // An earlier update was interrupted after it had restarted. It has just answered: it may stay.
        send(board, which, &Command::UpdateKeep)?;
    }
    send(board, which, &Command::UpdateBegin { size: image.len() as u32, crc: crc32(0, image) })?;
    for (i, piece) in image.chunks(CHUNK).enumerate() {
        let data = piece.iter().copied().collect();
        send(board, which, &Command::UpdateData { offset: (i * CHUNK) as u32, data })?;
    }
    send(board, which, &Command::UpdateEnd)?;

    let start = Instant::now();
    sleep(Duration::from_secs(2));
    let after = loop {
        let why = match Running::ask(board, which) {
            Ok(after) if after.trust == Trust::Trial => break after,
            Ok(after) if after.trust == Trust::Reverted => {
                return Err(Error::Board(format!(
                    "the new firmware did not start: the board is back on {}",
                    after.version
                )));
            }
            Ok(_) => "it still runs the former firmware".into(),
            Err(error) => error.to_string(),
        };
        if start.elapsed() > BACK_WITHIN {
            return Err(Error::Board(format!(
                "the board has not come back with the new firmware ({why}). If it cannot be spoken to, the previous one \
                 is back within two minutes"
            )));
        }
        sleep(Duration::from_millis(500));
    };
    // It hears, and is heard: the board does not go back to the previous one.
    send(board, which, &Command::UpdateKeep)?;
    Ok(format!(
        "Firmware {} replaced by {} in {:.0} s; the board answers.",
        before.version,
        after.version,
        start.elapsed().as_secs_f32()
    ))
}

fn send(board: &mut Board, which: Which, command: &Command) -> Result<String> {
    match which {
        Which::Target => board.command(command),
        Which::Bridge => match board.raw(&format!("!{command}"))? {
            answer if answer == "ok" => Ok(String::new()),
            answer if answer.starts_with("ok ") => Ok(answer[3..].to_owned()),
            answer => Err(Error::Board(format!("the bridge board refused {:?}: {answer}", command.name()))),
        },
    }
}

/// The firmware that a board runs now.
struct Running {
    major: u32,
    version: String,
    trust: Trust,
}

impl Running {
    fn ask(board: &mut Board, which: Which) -> Result<Self> {
        let text = send(board, which, &Command::Info)?;
        let info = Info::parse(&text).ok_or_else(|| Error::Board(format!("the board describes itself as {text:?}")))?;
        Ok(Self { major: info.major(), version: info.version.to_owned(), trust: info.trust })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uf2(blocks: &[(u32, Vec<u8>)]) -> Vec<u8> {
        let mut file = Vec::new();
        for (i, (place, data)) in blocks.iter().enumerate() {
            let words = [
                0x0a32_4655,
                0x9e5d_5157,
                0x2000,
                *place,
                data.len() as u32,
                i as u32,
                blocks.len() as u32,
                0xe48b_ff56,
            ];
            let mut block: Vec<u8> = words.iter().flat_map(|w: &u32| w.to_le_bytes()).collect();
            block.extend(data);
            block.resize(508, 0);
            block.extend(0x0ab1_6f30_u32.to_le_bytes());
            file.extend(block);
        }
        file
    }

    #[test]
    fn the_firmware_is_taken_out_of_its_file() {
        let start = FIRMWARE.start;
        let mut first = vec![0; 256];
        first[..8].copy_from_slice(&[0, 0, 4, 0x20, 0xc1, 0x70, 0, 0x10]);
        let second = vec![7; 256];
        let loader = vec![1; 256];
        let filling = vec![0xff; 256];
        let blocks = [loader.clone(), first.clone(), second.clone(), filling];
        let places = [0x1000_0000, start, start + 256, start + 512];
        let file = uf2(&places.into_iter().zip(blocks).collect::<Vec<_>>());
        assert_eq!(firmware_of(&file).unwrap(), [first.clone(), second].concat());
        let refused = |file: &[u8]| firmware_of(file).unwrap_err().to_string();
        assert!(refused(b"hello").contains("not a UF2"));
        assert!(refused(&uf2(&[(0x1000_0000, loader)])).contains("no program"));
        assert!(refused(&uf2(&[(start + 256, first)])).contains("not in order"));
    }
}
