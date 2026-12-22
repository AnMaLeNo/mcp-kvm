//! What keeps a board reachable without a hand on it.
//!
//! - A watchdog restarts a board that hangs.
//! - A new firmware arrives by the same way as the commands, is checked, and put in
//!   place by the loader. It is on trial until the server, which has heard it answer,
//!   says to keep it: otherwise the previous one comes back within a minute, or as soon
//!   as the new one hangs.
use core::cell::RefCell;

use embassy_boot_rp::{AlignedBuffer, BlockingFirmwareState, FirmwareUpdaterConfig, State};
use embassy_embedded_hal::flash::partition::BlockingPartition;
use embassy_rp::Peri;
use embassy_rp::peripherals::WATCHDOG;
use embassy_rp::watchdog::Watchdog;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_time::Duration;
use embedded_storage::nor_flash::{NorFlash, ReadNorFlash};
use kvm_protocol::board::Hardware;
use kvm_protocol::command::{Trust, crc32};
use static_cell::StaticCell;

use crate::BoardFlash;

const HANG: Duration = Duration::from_secs(3);
const TRIAL_MS: u64 = 60_000;
/// Time for the answer to go out before a restart.
const FAREWELL_MS: u64 = 150;
const SECTOR: u32 = 4096;

type Partition = BlockingPartition<'static, NoopRawMutex, BoardFlash>;

#[derive(Clone, Copy)]
enum Restart {
    Firmware,
    UsbLoader,
}

pub struct Life {
    watchdog: Watchdog,
    /// Where a new firmware is received.
    spare: Partition,
    state: BlockingFirmwareState<'static, Partition>,
    trust: Trust,
    restart: Option<(u64, Restart)>,
}

impl Life {
    pub fn new(flash: BoardFlash, watchdog: Peri<'static, WATCHDOG>) -> Self {
        static FLASH: StaticCell<Mutex<NoopRawMutex, RefCell<BoardFlash>>> = StaticCell::new();
        static BUFFER: StaticCell<AlignedBuffer<1>> = StaticCell::new();
        let flash = FLASH.init(Mutex::new(RefCell::new(flash)));
        let places = FirmwareUpdaterConfig::from_linkerfile_blocking(flash, flash);
        let mut state = BlockingFirmwareState::new(places.state, &mut BUFFER.init(AlignedBuffer([0])).0);
        let trust = match state.get_state() {
            Ok(State::Swap) => Trust::Trial,
            Ok(State::Revert) => Trust::Reverted,
            _ => Trust::Confirmed,
        };
        let mut watchdog = Watchdog::new(watchdog);
        watchdog.start(HANG);
        Self { watchdog, spare: places.dfu, state, trust, restart: None }
    }

    /// To be called at every turn.
    pub fn tick(&mut self, now: u64) {
        self.watchdog.feed(HANG);
        if self.trust == Trust::Trial && now > TRIAL_MS {
            self.watchdog.trigger_reset();
        }
        match self.restart {
            Some((at, Restart::Firmware)) if now >= at => self.watchdog.trigger_reset(),
            Some((at, Restart::UsbLoader)) if now >= at => embassy_rp::rom_data::reset_to_usb_boot(0, 0),
            _ => {}
        }
    }

    fn restart(&mut self, how: Restart) {
        self.restart = Some((crate::now() + FAREWELL_MS, how));
    }
}

impl Hardware for Life {
    fn reboot(&mut self) {
        self.restart(Restart::Firmware);
    }

    fn bootsel(&mut self) {
        self.restart(Restart::UsbLoader);
    }

    fn trust(&self) -> Trust {
        self.trust
    }

    fn update_keep(&mut self) -> Result<(), &'static str> {
        if self.trust == Trust::Trial {
            self.state.mark_booted().map_err(|_| "cannot keep it")?;
            self.trust = Trust::Confirmed;
        }
        Ok(())
    }

    fn update_begin(&mut self, size: u32) -> Result<(), &'static str> {
        // The previous firmware is still in the spare place.
        if self.trust == Trust::Trial {
            return Err("this firmware is on trial: keep it first");
        }
        // The loader keeps one sector of the spare place for itself.
        if size == 0 || size > self.spare.capacity() as u32 - SECTOR {
            return Err("wrong size");
        }
        Ok(())
    }

    fn update_write(&mut self, offset: u32, data: &[u8]) -> Result<(), &'static str> {
        if offset.is_multiple_of(SECTOR) {
            self.spare.erase(offset, offset + SECTOR).map_err(|_| "cannot erase")?;
        }
        self.spare.write(offset, data).map_err(|_| "cannot write")
    }

    fn update_end(&mut self, size: u32, crc: u32) -> Result<(), &'static str> {
        let (mut sum, mut offset, mut piece) = (0, 0, [0; 256]);
        while offset < size {
            let length = (size - offset).min(piece.len() as u32) as usize;
            self.spare.read(offset, &mut piece[..length]).map_err(|_| "cannot read")?;
            sum = crc32(sum, &piece[..length]);
            offset += length as u32;
        }
        if sum != crc {
            return Err("image damaged");
        }
        self.state.mark_updated().map_err(|_| "cannot install")?;
        self.restart(Restart::Firmware);
        Ok(())
    }
}
