//! Lets an agent see and operate a computer as a person sitting in front of it
//! would: its screen comes from its HDMI output, its keyboard and mouse are USB.
//!
//! From the hardware up: [`link`] speaks to the boards and [`capture`] reads the
//! screen; [`hands`] puts both on one clock, for [`mod@pointer`] and [`keyboard`]; [`kvm`]
//! carries out the [`actions`]. An [`operator`] does them one at a time,
//! [`machines`] sends each to the right machine, and [`mcp`] is what agents see of it.
pub mod actions;
pub mod capture;
pub mod client;
pub mod flash;
pub mod hands;
#[cfg(target_os = "linux")]
pub mod install;
pub mod keyboard;
pub mod kvm;
mod layouts;
pub mod link;
pub mod machines;
pub mod mcp;
pub mod operator;
pub mod peer;
pub mod picture;
pub mod pointer;
pub mod relay;
pub mod service;
pub mod settings;

/// Why something could not be done, in words for the agent or the person who asked.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// The request itself makes no sense.
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Board(String),
    /// The board works, and the target takes nothing from it.
    #[error(
        "the target takes no keyboard or mouse input: it is off, asleep, or restarting. What it had not taken is \
         dropped, and nothing is held"
    )]
    NotTaken,
    #[error("{0}")]
    Screen(String),
    #[error("{0}")]
    Pointer(String),
    #[error("the server is stopping: the action was cut short, look at the screen before trying again")]
    Stopping,
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
