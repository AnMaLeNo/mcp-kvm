//! The USB driver of the chip, with an eye for the computer that is awake again.
//!
//! The chip tells of a computer that wakes up by itself, but not of one that the board
//! has woken up: taken at its word, the board would believe for ever that the computer
//! sleeps, and give it nothing any more. The computer shows it in another way: awake, it
//! numbers the milliseconds on the bus.
use embassy_futures::select::{Either, select};
use embassy_rp::Peri;
use embassy_rp::pac;
use embassy_rp::peripherals::USB;
use embassy_time::Timer;
use embassy_usb::driver::{self, EndpointAddress, EndpointAllocError, EndpointType, Event, Unsupported};

use crate::Interrupts;

type Chip = embassy_rp::usb::Driver<'static, USB>;

pub struct UsbDriver(Chip);

impl UsbDriver {
    pub fn new(usb: Peri<'static, USB>) -> Self {
        Self(Chip::new(usb, Interrupts))
    }
}

impl driver::Driver<'static> for UsbDriver {
    type EndpointOut = <Chip as driver::Driver<'static>>::EndpointOut;
    type EndpointIn = <Chip as driver::Driver<'static>>::EndpointIn;
    type ControlPipe = <Chip as driver::Driver<'static>>::ControlPipe;
    type Bus = Bus;

    fn alloc_endpoint_out(
        &mut self,
        kind: EndpointType,
        address: Option<EndpointAddress>,
        size: u16,
        interval: u8,
    ) -> Result<Self::EndpointOut, EndpointAllocError> {
        self.0.alloc_endpoint_out(kind, address, size, interval)
    }

    fn alloc_endpoint_in(
        &mut self,
        kind: EndpointType,
        address: Option<EndpointAddress>,
        size: u16,
        interval: u8,
    ) -> Result<Self::EndpointIn, EndpointAllocError> {
        self.0.alloc_endpoint_in(kind, address, size, interval)
    }

    fn start(self, control_size: u16) -> (Bus, Self::ControlPipe) {
        let (chip, control) = self.0.start(control_size);
        (Bus { chip, asleep: false }, control)
    }
}

pub struct Bus {
    chip: <Chip as driver::Driver<'static>>::Bus,
    /// The last event was that the bus fell asleep.
    asleep: bool,
}

impl driver::Bus for Bus {
    async fn poll(&mut self) -> Event {
        let event = if self.asleep {
            match select(self.chip.poll(), milliseconds_go_by()).await {
                Either::First(event) => event,
                Either::Second(()) => Event::Resume,
            }
        } else {
            self.chip.poll().await
        };
        self.asleep = event == Event::Suspend;
        event
    }

    async fn enable(&mut self) {
        self.chip.enable().await;
    }

    async fn disable(&mut self) {
        self.chip.disable().await;
    }

    fn endpoint_set_enabled(&mut self, address: EndpointAddress, enabled: bool) {
        self.chip.endpoint_set_enabled(address, enabled);
    }

    fn endpoint_set_stalled(&mut self, address: EndpointAddress, stalled: bool) {
        self.chip.endpoint_set_stalled(address, stalled);
    }

    fn endpoint_is_stalled(&mut self, address: EndpointAddress) -> bool {
        self.chip.endpoint_is_stalled(address)
    }

    async fn remote_wakeup(&mut self) -> Result<(), Unsupported> {
        self.chip.remote_wakeup().await
    }
}

/// Ends once the computer numbers the milliseconds, which it does unless the bus is asleep.
async fn milliseconds_go_by() {
    let last = || pac::USB.sof_rd().read().count();
    let before = last();
    while last() == before {
        Timer::after_millis(5).await;
    }
}
