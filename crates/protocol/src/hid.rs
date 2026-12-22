//! The reports the target receives, and how the boards introduce themselves on USB.

/// pid.codes test identity: fine for development, to be replaced before any distribution.
pub const USB_VID: u16 = 0x1209;
/// Target board with its own serial port (single-board setup).
pub const PID_TARGET_SERIAL: u16 = 0x0001;
/// Bridge board.
pub const PID_BRIDGE: u16 = 0x0002;
/// Target board, keyboard and mice only.
pub const PID_TARGET: u16 = 0x0003;

/// Absolute coordinates run from 0 to this value on both axes.
pub const POINTER_MAX: u16 = 32767;

/// The whole state of the keyboard: modifier bits and up to six keys held.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeyboardReport {
    pub mods: u8,
    pub keys: [u8; 6],
}

impl KeyboardReport {
    /// The report of the boot protocol.
    pub fn bytes(&self) -> [u8; 8] {
        let [a, b, c, d, e, f] = self.keys;
        [self.mods, 0, a, b, c, d, e, f]
    }
}

/// The absolute pointer. The wheels are relative: they count for one report only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PointerReport {
    pub buttons: u8,
    pub x: u16,
    pub y: u16,
    /// Notches, positive up.
    pub wheel: i8,
    /// Notches, positive right.
    pub pan: i8,
}

impl PointerReport {
    pub fn bytes(&self) -> [u8; 7] {
        let ([xl, xh], [yl, yh]) = (self.x.to_le_bytes(), self.y.to_le_bytes());
        [self.buttons, xl, xh, yl, yh, self.wheel as u8, self.pan as u8]
    }
}

/// The relative mouse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MouseReport {
    pub buttons: u8,
    pub dx: i8,
    pub dy: i8,
}

impl MouseReport {
    /// The report of the boot protocol, which firmware setup screens ask for.
    pub fn boot_bytes(&self) -> [u8; 3] {
        [self.buttons, self.dx as u8, self.dy as u8]
    }

    /// The report described by [`MOUSE_DESCRIPTOR`], with its two wheels at rest.
    pub fn bytes(&self) -> [u8; 5] {
        [self.buttons, self.dx as u8, self.dy as u8, 0, 0]
    }
}

/// Keyboard: the 8 bytes of the boot protocol, so that a firmware setup screen
/// that speaks nothing else can use it, and the lights the target sets.
pub const KEYBOARD_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, // usage page: generic desktop
    0x09, 0x06, // usage: keyboard
    0xa1, 0x01, // collection: application
    0x05, 0x07, //   usage page: keyboard
    0x19, 0xe0, 0x29, 0xe7, // the eight modifiers, one bit each
    0x15, 0x00, 0x25, 0x01, 0x95, 0x08, 0x75, 0x01, 0x81, 0x02, //
    0x95, 0x01, 0x75, 0x08, 0x81, 0x01, // one reserved byte
    0x05, 0x08, //   usage page: lights
    0x19, 0x01, 0x29, 0x05, 0x95, 0x05, 0x75, 0x01, 0x91, 0x02, // five lights
    0x95, 0x01, 0x75, 0x03, 0x91, 0x01, // padding
    0x05, 0x07, //   usage page: keyboard
    0x19, 0x00, 0x2a, 0xff, 0x00, // six keys, one byte each
    0x15, 0x00, 0x26, 0xff, 0x00, 0x95, 0x06, 0x75, 0x08, 0x81, 0x00, //
    0xc0,
];

/// Relative mouse: the three bytes of the boot protocol come first, then two wheels.
pub const MOUSE_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, // usage page: generic desktop
    0x09, 0x02, // usage: mouse
    0xa1, 0x01, // collection: application
    0x09, 0x01, //   usage: pointer
    0xa1, 0x00, //   collection: physical
    0x05, 0x09, 0x19, 0x01, 0x29, 0x05, // five buttons
    0x15, 0x00, 0x25, 0x01, 0x95, 0x05, 0x75, 0x01, 0x81, 0x02, //
    0x95, 0x01, 0x75, 0x03, 0x81, 0x01, // padding
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, // X, Y, relative
    0x15, 0x81, 0x25, 0x7f, 0x95, 0x02, 0x75, 0x08, 0x81, 0x06, //
    0x09, 0x38, 0x15, 0x81, 0x25, 0x7f, 0x95, 0x01, 0x75, 0x08, 0x81, 0x06, // wheel
    0x05, 0x0c, 0x0a, 0x38, 0x02, 0x15, 0x81, 0x25, 0x7f, 0x95, 0x01, 0x75, 0x08, 0x81, 0x06, // pan
    0xc0, 0xc0,
];

/// Absolute pointer: five buttons, X and Y from 0 to [`POINTER_MAX`], two wheels.
pub const POINTER_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, // usage page: generic desktop
    0x09, 0x02, // usage: mouse
    0xa1, 0x01, // collection: application
    0x09, 0x01, //   usage: pointer
    0xa1, 0x00, //   collection: physical
    0x05, 0x09, 0x19, 0x01, 0x29, 0x05, // five buttons
    0x15, 0x00, 0x25, 0x01, 0x95, 0x05, 0x75, 0x01, 0x81, 0x02, //
    0x95, 0x01, 0x75, 0x03, 0x81, 0x01, // padding
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, // X, Y, absolute
    0x15, 0x00, 0x26, 0xff, 0x7f, 0x75, 0x10, 0x95, 0x02, 0x81, 0x02, //
    0x09, 0x38, 0x15, 0x81, 0x25, 0x7f, 0x95, 0x01, 0x75, 0x08, 0x81, 0x06, // wheel
    0x05, 0x0c, 0x0a, 0x38, 0x02, 0x15, 0x81, 0x25, 0x7f, 0x95, 0x01, 0x75, 0x08, 0x81, 0x06, // pan
    0xc0, 0xc0,
];

/// Modifier bits of [`KeyboardReport`].
pub mod mods {
    pub const CTRL: u8 = 0x01;
    pub const SHIFT: u8 = 0x02;
    pub const ALT: u8 = 0x04;
    pub const GUI: u8 = 0x08;
    pub const RIGHT_CTRL: u8 = 0x10;
    pub const RIGHT_SHIFT: u8 = 0x20;
    /// AltGr on the layouts that have one.
    pub const RIGHT_ALT: u8 = 0x40;
    pub const RIGHT_GUI: u8 = 0x80;
}

/// Lights of the keyboard, as the target sets them.
pub mod leds {
    pub const NUM_LOCK: u8 = 0x01;
    pub const CAPS_LOCK: u8 = 0x02;
}
