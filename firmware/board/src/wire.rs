//! The serial link between the two boards, over one signal wire and the ground.
//!
//! 8 data bits, no parity, 1 stop bit. The wire rests high through the pull-ups of
//! the two chips, and a transmitter only ever pulls it low: two boards that talk at
//! once garble each other, but cannot short.
//!
//! Every character sent comes back through the receiver. It is taken off right
//! there, one for one, so that what is received next is what the other board says.
use embassy_rp::clocks::clk_sys_freq;
use embassy_rp::gpio::{Level, Pull};
use embassy_rp::peripherals::PIO0;
use embassy_rp::pio::{Config, Direction, FifoJoin, Pio, PioPin, ShiftConfig, ShiftDirection, StateMachine};
use embassy_rp::{Peri, pio::Pin};
use embassy_time::{Duration, with_timeout};
use fixed::FixedU32;
use fixed::types::extra::U8;
use kvm_protocol::BAUD;

use crate::Interrupts;

/// Time for two characters. The echo of a character follows that of the one before by the time of one: past that, it is
/// lost. Waiting any longer would take the first characters of the other board for it.
const ECHO: Duration = Duration::from_micros(2 * 10 * 1_000_000 / BAUD as u64);

pub struct Wire {
    transmitter: StateMachine<'static, PIO0, 0>,
    receiver: StateMachine<'static, PIO0, 1>,
    pin: Pin<'static, PIO0>,
}

impl Wire {
    pub fn new(pio: Peri<'static, PIO0>, pin: Peri<'static, impl PioPin>) -> Self {
        let Pio { mut common, sm0: mut transmitter, sm1: mut receiver, .. } = Pio::new(pio, Interrupts);
        let mut pin = common.make_pio_pin(pin);
        pin.set_pull(Pull::Up);
        // The level of the pin is fixed at 0 and its direction carries the bits:
        // output pulls the wire low, input lets it go.
        transmitter.set_pins(Level::Low, &[&pin]);
        transmitter.set_pin_dirs(Direction::In, &[&pin]);

        // Both run at 8 cycles per bit. A character is given inverted to the first.
        let transmit = pio::pio_asm!(
            ".side_set 1 opt pindirs",
            "    pull       side 0 [7]", // stop bit, then rest until there is a character
            "    set x, 7   side 1 [7]", // start bit
            "bit:",
            "    out pindirs, 1", // lowest bit first
            "    jmp x-- bit    [6]",
        );
        let receive = pio::pio_asm!(
            "start:",
            "    wait 0 pin 0",     // start bit
            "    set x, 7    [10]", // to the middle of the first bit
            "bit:",
            "    in pins, 1",
            "    jmp x-- bit [6]",
            "    jmp pin good", // the stop bit is high
            "    wait 1 pin 0", // otherwise drop the character, and wait for rest
            "    jmp start",
            "good:",
            "    push",
        );
        let shift = ShiftConfig { auto_fill: false, direction: ShiftDirection::Right, threshold: 32 };
        let clock_divider = FixedU32::<U8>::from_bits((u64::from(clk_sys_freq()) * 256 / u64::from(8 * BAUD)) as u32);

        let mut config = Config::default();
        config.use_program(&common.load_program(&transmit.program), &[&pin]);
        config.set_out_pins(&[&pin]);
        config.shift_out = shift;
        config.fifo_join = FifoJoin::TxOnly;
        config.clock_divider = clock_divider;
        transmitter.set_config(&config);
        transmitter.set_enable(true);

        let mut config = Config::default();
        config.use_program(&common.load_program(&receive.program), &[]);
        config.set_in_pins(&[&pin]);
        config.set_jmp_pin(&pin);
        config.shift_in = shift;
        config.fifo_join = FifoJoin::RxOnly;
        config.clock_divider = clock_divider;
        receiver.set_config(&config);
        receiver.set_enable(true);

        Self { transmitter, receiver, pin }
    }

    /// The next character the other board sends. Giving up in the middle loses nothing.
    pub async fn receive(&mut self) -> u8 {
        (self.receiver.rx().wait_pull().await >> 24) as u8
    }

    /// Sends characters, and returns once they are all on the wire. Gives how many
    /// came back intact: fewer if the other board was talking too.
    pub async fn send(&mut self, bytes: &[u8]) -> usize {
        let (mut back, mut intact) = (0, 0);
        let mut check = |character: u32| {
            intact += usize::from(bytes.get(back) == Some(&((character >> 24) as u8)));
            back += 1;
        };
        for byte in bytes {
            self.transmitter.tx().wait_push(u32::from(!byte)).await;
            while let Some(character) = self.receiver.rx().try_pull() {
                check(character);
            }
        }
        for _ in 0..bytes.len() {
            if back >= bytes.len() {
                break;
            }
            // One that does not come was lost to a collision: there is nothing more to wait for.
            match with_timeout(ECHO, self.receiver.rx().wait_pull()).await {
                Ok(character) => {
                    intact += usize::from(bytes.get(back) == Some(&((character >> 24) as u8)));
                    back += 1;
                }
                Err(_) => break,
            }
        }
        intact
    }

    /// Level of the wire: high at rest.
    pub fn level(&self) -> bool {
        embassy_rp::pac::SIO.gpio_in(0).read() >> self.pin.pin() & 1 != 0
    }
}
