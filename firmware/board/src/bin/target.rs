//! Target board: turns command lines into USB keyboard and mouse input.
//!
//! The computer to operate sees a keyboard, a relative mouse and an absolute
//! pointer. The first two follow the boot protocol, the only one that firmware setup
//! screens and boot loaders understand, and come first. Commands arrive over the wire
//! from the bridge board; with the `serial` feature, also through a serial port on
//! the target itself. What they do is decided in `kvm_protocol::board`.
#![no_std]
#![no_main]

use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, Ordering};

use embassy_executor::Spawner;
use embassy_futures::select::{Either, Either3, select, select3};
use embassy_rp::flash::Flash;
use embassy_rp::pac;
use embassy_rp::usb::Driver;
use embassy_time::Timer;
use embassy_usb::class::hid::{
    Config, HidBootProtocol, HidProtocolMode, HidSubclass, HidWriter, ReportId, RequestHandler, State,
};
use embassy_usb::control::OutResponse;
use embassy_usb::{Builder, Handler, UsbDevice};
use kvm_board::life::Life;
use kvm_board::wire::Wire;
use kvm_board::{Interrupts, UsbDriver, VERSION, now, usb_identity};
use kvm_protocol::board::{Answer, LineReader, Target};
use kvm_protocol::hid;
use static_cell::StaticCell;

#[cfg(feature = "serial")]
use kvm_board::port::{Event, Port, run_sender};

/// Everything runs on one executor, and no borrow is kept across an `await`.
type Shared = &'static RefCell<Target>;
type Writer = HidWriter<'static, UsbDriver, 8>;

/// The target lets this board wake it up.
static MAY_WAKE: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, PartialEq)]
enum Interface {
    Keyboard,
    Mouse,
    Pointer,
}

/// Answers what the target asks of one interface.
struct Requests {
    interface: Interface,
    target: Shared,
}

impl RequestHandler for Requests {
    fn set_report(&mut self, _: ReportId, data: &[u8]) -> OutResponse {
        // The lights of the keyboard.
        if let (Interface::Keyboard, Some(leds)) = (self.interface, data.first()) {
            self.target.borrow_mut().usb.leds = *leds;
        }
        OutResponse::Accepted
    }

    fn get_protocol(&self) -> HidProtocolMode {
        let (keyboard, mouse) = self.target.borrow().usb.boot;
        let boot = match self.interface {
            Interface::Keyboard => keyboard,
            Interface::Mouse => mouse,
            Interface::Pointer => false,
        };
        if boot { HidProtocolMode::Boot } else { HidProtocolMode::Report }
    }

    fn set_protocol(&mut self, protocol: HidProtocolMode) -> OutResponse {
        let mut target = self.target.borrow_mut();
        let boot = protocol == HidProtocolMode::Boot;
        match self.interface {
            Interface::Keyboard => target.usb.boot.0 = boot,
            Interface::Mouse => target.usb.boot.1 = boot,
            Interface::Pointer => {}
        }
        OutResponse::Accepted
    }
}

/// Follows the state of the device.
struct Follow(Shared);

impl Handler for Follow {
    fn reset(&mut self) {
        self.0.borrow_mut().usb_reset();
        MAY_WAKE.store(false, Ordering::Relaxed);
    }

    fn configured(&mut self, configured: bool) {
        self.0.borrow_mut().usb_changed(configured);
    }

    fn suspended(&mut self, suspended: bool) {
        self.0.borrow_mut().usb.suspended = suspended;
    }

    fn remote_wakeup_enabled(&mut self, enabled: bool) {
        MAY_WAKE.store(enabled, Ordering::Relaxed);
    }
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    static TARGET: StaticCell<RefCell<Target>> = StaticCell::new();
    static DESCRIPTORS: StaticCell<([u8; 256], [u8; 32], [u8; 64])> = StaticCell::new();
    static FOLLOW: StaticCell<Follow> = StaticCell::new();

    let p = embassy_rp::init(Default::default());
    let mut flash = Flash::new_blocking(p.FLASH);
    let product_id = if cfg!(feature = "serial") { hid::PID_TARGET_SERIAL } else { hid::PID_TARGET };
    let mut identity = usb_identity(product_id, "mcp-kvm HID", &mut flash);
    identity.supports_remote_wakeup = true;
    if !cfg!(feature = "serial") {
        // Plain interfaces: what a firmware setup screen handles best.
        identity.composite_with_iads = false;
        identity.device_class = 0;
        identity.device_sub_class = 0;
        identity.device_protocol = 0;
    }
    let mut life = Life::new(flash, p.WATCHDOG);
    let mut wire = Wire::new(p.PIO0, p.PIN_2);
    let target: Shared = TARGET.init(RefCell::new(Target::new(VERSION)));

    let (configuration, bos, control) = DESCRIPTORS.init(([0; 256], [0; 32], [0; 64]));
    let driver = Driver::new(p.USB, Interrupts);
    let mut builder = Builder::new(driver, identity, configuration, bos, &mut [], control);
    builder.handler(FOLLOW.init(Follow(target)));
    // The endpoints are numbered in this order, from 1.
    let keyboard = interface(&mut builder, target, Interface::Keyboard);
    let mouse = interface(&mut builder, target, Interface::Mouse);
    let pointer = interface(&mut builder, target, Interface::Pointer);
    #[cfg(feature = "serial")]
    let (mut port, sender) = Port::new(&mut builder);

    spawner.spawn(run_usb(builder.build(), target).expect("spawned once"));
    spawner.spawn(run_keyboard(keyboard, target).expect("spawned once"));
    spawner.spawn(run_mouse(mouse, target).expect("spawned once"));
    spawner.spawn(run_pointer(pointer, target).expect("spawned once"));
    #[cfg(feature = "serial")]
    spawner.spawn(run_sender(sender).expect("spawned once"));

    let mut from_wire = LineReader::new();
    let mut from_port = LineReader::new();
    #[cfg_attr(not(feature = "serial"), expect(unused_mut))]
    let mut packet = [0; 64];
    // Which way the last command came, for the answer to a `sync`.
    let mut by_port = false;
    loop {
        #[cfg(feature = "serial")]
        let by_usb =
            async { if let Event::Received(length) = port.next(&mut packet).await { length } else { usize::MAX } };
        #[cfg(not(feature = "serial"))]
        let by_usb = core::future::pending::<usize>();
        let event = select3(wire.receive(), by_usb, Timer::after_millis(1)).await;
        let now = now();
        life.tick(now);
        let mut answer = None;
        match event {
            Either3::First(byte) => {
                if let Some(line) = from_wire.push(byte, |line| hear(line, now, target, &mut life)) {
                    answer = line;
                    by_port = false;
                }
            }
            Either3::Second(usize::MAX) => kvm_protocol::board::Hardware::bootsel(&mut life),
            Either3::Second(length) => {
                for byte in &packet[..length.min(64)] {
                    if let Some(line) = from_port.push(*byte, |line| hear(line, now, target, &mut life)) {
                        answer = line;
                        by_port = true;
                    }
                }
            }
            Either3::Third(()) => {}
        }
        if answer.is_none() {
            answer = target.borrow_mut().tick(now);
        }
        if let Some(mut answer) = answer {
            #[cfg(feature = "serial")]
            if by_port {
                port.send_line(&answer);
                continue;
            }
            _ = by_port;
            answer.push('\n').ok();
            wire.send(answer.as_bytes()).await;
        }
    }
}

fn hear(line: Option<&[u8]>, now: u64, target: Shared, life: &mut Life) -> Option<Answer> {
    match line {
        Some(line) => target.borrow_mut().line(line, now, life),
        None => "err line too long".try_into().ok(),
    }
}

fn interface(builder: &mut Builder<'static, UsbDriver>, target: Shared, interface: Interface) -> Writer {
    static STATES: [StaticCell<(State, Requests)>; 3] = [const { StaticCell::new() }; 3];
    let (state, requests) = STATES[interface as usize].init((State::new(), Requests { interface, target }));
    let (report_descriptor, hid_subclass, hid_boot_protocol) = match interface {
        Interface::Keyboard => (hid::KEYBOARD_DESCRIPTOR, HidSubclass::Boot, HidBootProtocol::Keyboard),
        Interface::Mouse => (hid::MOUSE_DESCRIPTOR, HidSubclass::Boot, HidBootProtocol::Mouse),
        Interface::Pointer => (hid::POINTER_DESCRIPTOR, HidSubclass::No, HidBootProtocol::None),
    };
    let config = Config {
        report_descriptor,
        request_handler: Some(requests),
        poll_ms: 1,
        max_packet_size: 8,
        hid_subclass,
        hid_boot_protocol,
    };
    HidWriter::new(builder, state, config)
}

/// Sends the reports of an interface one by one. Each waits for the target to have
/// taken the one before: that is what makes `sync` mean something.
macro_rules! run_interface {
    ($name:ident, $interface:expr, $outbox:ident, |$target:ident, $report:ident| $bytes:expr) => {
        #[embassy_executor::task]
        async fn $name(mut writer: Writer, target: Shared) -> ! {
            loop {
                writer.ready().await;
                let report = {
                    let $target = &mut *target.borrow_mut();
                    let next =
                        if $target.usb.mounted && !$target.usb.suspended { $target.$outbox.next(now()) } else { None };
                    next.map(|$report| $bytes)
                };
                let Some(report) = report else {
                    Timer::after_micros(500).await;
                    continue;
                };
                writer.write(&report).await.ok();
                let buffer = pac::USB_DPRAM.ep_in_buffer_control($interface as usize + 1);
                let taken = loop {
                    if !buffer.read().available(0) {
                        break true;
                    }
                    // The target has not come for it for so long that it is not to have it any more.
                    if target.borrow().$outbox.is_late() {
                        take_back(buffer);
                        break false;
                    }
                    Timer::after_micros(100).await;
                };
                target.borrow_mut().$outbox.left(taken, now());
            }
        }
    };
}

/// Takes a report back from USB, which has not sent it. Its number, 0 or 1 in turn, goes to the next one: the target
/// drops a report whose number it does not expect.
fn take_back(buffer: pac::common::Reg<pac::usb_dpram::regs::EpBufferControl, pac::common::RW>) {
    buffer.modify(|w| {
        w.set_available(0, false);
        w.set_full(0, false);
        w.set_pid(0, !w.pid(0));
    });
}

run_interface!(run_keyboard, Interface::Keyboard, keyboard, |target, report| report.bytes());
run_interface!(run_pointer, Interface::Pointer, pointer, |target, report| report.bytes());
run_interface!(run_mouse, Interface::Mouse, mouse, |target, report| {
    if target.usb.boot.1 {
        heapless::Vec::<u8, 5>::from_iter(report.boot_bytes())
    } else {
        report.bytes().into_iter().collect()
    }
});

#[embassy_executor::task]
async fn run_usb(mut device: UsbDevice<'static, UsbDriver>, target: Shared) -> ! {
    loop {
        device.run_until_suspend().await;
        // Input for a sleeping target: ask it to wake up, if it allowed that before going to sleep.
        let wanted = async {
            while !target.borrow().is_waiting() {
                Timer::after_millis(5).await;
            }
        };
        if let Either::Second(()) = select(device.wait_resume(), wanted).await {
            if MAY_WAKE.load(Ordering::Relaxed) {
                pac::USB.sie_ctrl().modify(|w| w.set_resume(true));
            }
            select(device.wait_resume(), Timer::after_secs(1)).await;
        }
    }
}
