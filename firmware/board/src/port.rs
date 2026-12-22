//! A USB serial port, seen from the board.
use embassy_futures::select::{Either3, select3};
use embassy_sync::blocking_mutex::raw::ThreadModeRawMutex;
use embassy_sync::pipe::Pipe;
use embassy_time::Timer;
use embassy_usb::Builder;
use embassy_usb::class::cdc_acm::{CdcAcmClass, ControlChanged, Receiver, Sender, State};
use static_cell::StaticCell;

use crate::UsbDriver;

/// What waits to leave, so that nobody has to wait for the computer to take it.
type Outgoing = Pipe<ThreadModeRawMutex, 1024>;

pub struct Port {
    from_computer: Receiver<'static, UsbDriver>,
    settings: ControlChanged<'static>,
    outgoing: &'static Outgoing,
}

/// What the computer did with the port.
pub enum Event {
    Received(usize),
    /// It opened it at 1200 baud, which asks for the chip's USB loader without going through any command.
    AskedForLoader,
}

/// The half that sends, to be given to [`run_sender`].
pub struct PortSender(Sender<'static, UsbDriver>, &'static Outgoing);

impl Port {
    pub fn new(builder: &mut Builder<'static, UsbDriver>) -> (Self, PortSender) {
        static STATE: StaticCell<State> = StaticCell::new();
        static OUTGOING: StaticCell<Outgoing> = StaticCell::new();
        let class = CdcAcmClass::new(builder, STATE.init(State::new()), 64);
        let (to_computer, from_computer, settings) = class.split_with_control();
        let outgoing: &'static Outgoing = OUTGOING.init(Pipe::new());
        (Self { from_computer, settings, outgoing }, PortSender(to_computer, outgoing))
    }

    /// Waits for something to happen. Giving up in the middle loses nothing.
    pub async fn next(&mut self, packet: &mut [u8; 64]) -> Event {
        loop {
            let received = async {
                // Until the computer has set the port up, reading gives nothing, at once and for ever.
                self.from_computer.wait_connection().await;
                self.from_computer.read_packet(packet).await
            };
            match select3(received, self.settings.control_changed(), Timer::after_secs(1)).await {
                Either3::First(Ok(length)) => return Event::Received(length),
                Either3::First(Err(_)) => Timer::after_millis(5).await,
                Either3::Second(()) if self.from_computer.line_coding().data_rate() == 1200 => {
                    return Event::AskedForLoader;
                }
                Either3::Second(()) | Either3::Third(()) => {}
            }
        }
    }

    /// Sends characters. Those that do not fit are lost: nobody has been reading for a while.
    pub fn send(&self, mut bytes: &[u8]) {
        while let Ok(sent) = self.outgoing.try_write(bytes) {
            bytes = &bytes[sent..];
            if bytes.is_empty() {
                break;
            }
        }
    }

    pub fn send_line(&self, line: &str) {
        self.send(line.as_bytes());
        self.send(b"\n");
    }
}

#[embassy_executor::task]
pub async fn run_sender(mut sender: PortSender) -> ! {
    // A full packet would have to be followed by an empty one.
    let mut packet = [0; 63];
    loop {
        let length = sender.1.read(&mut packet).await;
        sender.0.wait_connection().await;
        // An error means that the port has just been unplugged: nobody is left to read this.
        sender.0.write_packet(&packet[..length]).await.ok();
    }
}
