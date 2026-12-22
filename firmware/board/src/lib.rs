//! What the two boards have in common: the wire between them, their USB identity,
//! and their life: watchdog, restart, new firmware.
#![no_std]

pub mod life;
pub mod port;
pub mod wire;

use embassy_rp::bind_interrupts;
use embassy_rp::flash::{Blocking, Flash};
use embassy_rp::peripherals::{FLASH, PIO0, USB};
use embassy_time::Instant;
use embassy_usb::UsbVersion;
use kvm_protocol::hid::USB_VID;
use static_cell::StaticCell;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Flash memory of the board.
pub const FLASH_SIZE: usize = 2 * 1024 * 1024;

pub type UsbDriver = embassy_rp::usb::Driver<'static, USB>;
pub type BoardFlash = Flash<'static, FLASH, Blocking, FLASH_SIZE>;

bind_interrupts!(pub struct Interrupts {
    PIO0_IRQ_0 => embassy_rp::pio::InterruptHandler<PIO0>;
    USBCTRL_IRQ => embassy_rp::usb::InterruptHandler<USB>;
});

/// Milliseconds since the start, never 0.
pub fn now() -> u64 {
    Instant::now().as_millis() + 1
}

/// How a board introduces itself. The serial number is that of its flash chip.
pub fn usb_identity(product_id: u16, product: &'static str, flash: &mut BoardFlash) -> embassy_usb::Config<'static> {
    static SERIAL: StaticCell<[u8; 16]> = StaticCell::new();
    let mut id = [0; 8];
    flash.blocking_unique_id(&mut id).ok();
    let digits = SERIAL.init([0; 16]);
    for (i, digit) in digits.iter_mut().enumerate() {
        let half = id[i / 2] >> (4 * (1 - i % 2)) & 0xf;
        *digit = b"0123456789ABCDEF"[half as usize];
    }
    let mut config = embassy_usb::Config::new(USB_VID, product_id);
    config.bcd_usb = UsbVersion::Two;
    config.device_release = 0x0300;
    config.manufacturer = Some("mcp-kvm");
    config.product = Some(product);
    config.serial_number = core::str::from_utf8(digits).ok();
    config.max_power = 100;
    config.max_packet_size_0 = 64;
    config
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    // The loader decides what runs next: this firmware again, or the previous one.
    cortex_m::peripheral::SCB::sys_reset()
}
