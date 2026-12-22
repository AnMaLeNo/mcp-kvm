//! Bridge board: joins the control machine to the target board.
//!
//! It shows up on the control machine as a serial port. Each line received there is
//! passed on to the target board over the wire, and what that one answers comes back.
//! Lines that start with `!` are for the bridge itself (docs/protocol.md).
#![no_std]
#![no_main]

use embassy_executor::Spawner;
use embassy_futures::select::{Either3, select3};
use embassy_rp::flash::Flash;
use embassy_rp::usb::Driver;
use embassy_time::{Duration, Timer, with_timeout};
use embassy_usb::{Builder, UsbDevice};
use kvm_board::life::Life;
use kvm_board::port::{Event, Port, run_sender};
use kvm_board::wire::Wire;
use kvm_board::{Interrupts, UsbDriver, VERSION, now, usb_identity};
use kvm_protocol::LINE_MAX;
use kvm_protocol::board::{Bridge, Handling, Hardware, LineReader};
use kvm_protocol::hid::PID_BRIDGE;
use static_cell::StaticCell;

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let p = embassy_rp::init(Default::default());
    let mut flash = Flash::new_blocking(p.FLASH);
    let identity = usb_identity(PID_BRIDGE, "mcp-kvm bridge", &mut flash);
    let mut life = Life::new(flash, p.WATCHDOG);
    let mut wire = Wire::new(p.PIO0, p.PIN_13);
    let mut bridge = Bridge::new(VERSION, life.trust());

    static DESCRIPTORS: StaticCell<([u8; 128], [u8; 32], [u8; 64])> = StaticCell::new();
    let (configuration, bos, control) = DESCRIPTORS.init(([0; 128], [0; 32], [0; 64]));
    let driver = Driver::new(p.USB, Interrupts);
    let mut builder = Builder::new(driver, identity, configuration, bos, &mut [], control);
    let (mut port, sender) = Port::new(&mut builder);
    spawner.spawn(run_usb(builder.build()).expect("spawned once"));
    spawner.spawn(run_sender(sender).expect("spawned once"));

    let mut lines = LineReader::new();
    let mut packet = [0; 64];
    loop {
        let event = select3(wire.receive(), port.next(&mut packet), Timer::after_millis(5)).await;
        life.tick(now());
        let received = match event {
            Either3::First(byte) => {
                port.send(&[byte]);
                continue;
            }
            Either3::Second(Event::Received(length)) => &packet[..length],
            Either3::Second(Event::AskedForLoader) => {
                life.bootsel();
                continue;
            }
            Either3::Third(()) => continue,
        };
        for byte in received {
            let line =
                lines.push(*byte, |line| line.map(|line| heapless::Vec::<u8, { LINE_MAX + 1 }>::from_slice(line)));
            let mut line = match line {
                None => continue,
                Some(Some(Ok(line))) => line,
                Some(_) => {
                    port.send_line("err line too long");
                    continue;
                }
            };
            let good = if line == b"!selftest" { self_test(&mut wire).await } else { 0 };
            match bridge.line(&line, now(), wire.level(), || good, &mut life) {
                Handling::Answer(answer) => {
                    port.send_line(&answer);
                    if answer.starts_with("ok") {
                        life.confirm();
                        bridge.trust = life.trust();
                    }
                }
                Handling::PassOn => {
                    line.push(b'\n').ok();
                    wire.send(&line).await;
                }
            }
        }
    }
}

/// Sends characters on the wire and counts those that come back intact.
async fn self_test(wire: &mut Wire) -> u8 {
    let mut test = [0; 32];
    for (i, byte) in test.iter_mut().enumerate() {
        // Never an end of line.
        *byte = 0x55 ^ (i as u8 * 7);
    }
    let good = wire.send(&test).await;
    // The target board took them for the start of a line: end it, and let its complaint go by.
    wire.send(b"\n").await;
    let complaint = async {
        loop {
            wire.receive().await;
        }
    };
    let _: Result<(), _> = with_timeout(Duration::from_millis(30), complaint).await;
    good as u8
}

#[embassy_executor::task]
async fn run_usb(mut device: UsbDevice<'static, UsbDriver>) -> ! {
    device.run().await
}
