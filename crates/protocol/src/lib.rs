//! What the server and the two boards say to each other, shared by the three
//! programs so that they cannot disagree (docs/protocol.md describes it).
//!
//! - [`frame`]: how a line crosses the wire: numbered and checked.
//! - [`command`]: the commands and the answers.
//! - [`hid`]: the reports the target receives, and how a board introduces itself.
//! - [`board`]: how the target board behaves, without the hardware: the same code
//!   runs on the board and in the tests on a computer.
#![cfg_attr(not(test), no_std)]

pub mod board;
pub mod command;
pub mod frame;
pub mod hid;

/// Longest line either side sends, end of line excluded.
pub const LINE_MAX: usize = 700;
/// Longest answer.
pub const REPLY_MAX: usize = 240;
/// Speed of the wire between the boards.
pub const BAUD: u32 = 115_200;
