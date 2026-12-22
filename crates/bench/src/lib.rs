//! mcp-kvm without its hardware.
//!
//! - [`board`]: the two boards and the wire between them, behind a serial port
//!   that the server opens like any other. They run the firmware's own logic.
//! - [`desktop`]: a pretend computer, whose screen shows a cursor that follows
//!   the mouse in one of the ways real targets do.
pub mod board;
pub mod desktop;
