//! mcp-kvm without its hardware.
//!
//! - [`board`]: the two boards and the wire between them, behind a serial port
//!   that the server opens like any other. They run the firmware's own logic.
//! - [`desktop`]: a pretend computer, whose screen shows a cursor that follows
//!   the mouse in one of the ways real targets do.
//! - [`vm`]: a QEMU virtual machine in place of that computer, to try real systems:
//!   see `examples/vm.rs`.
pub mod board;
pub mod desktop;
pub mod vm;
