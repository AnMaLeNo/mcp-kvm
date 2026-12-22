//! Boot selector: a tiny Linux that starts first at every power-on, asks a MQTT
//! broker which system is wanted, has the firmware start that one next, and restarts.
//!
//! This program is the whole of it. In the image that the loader starts, it is
//! `/init`, the first program, and `/sbin/modprobe`, which the kernel calls when it
//! needs a driver. On an installed system it builds that image and installs it.
#[cfg(target_os = "linux")]
mod dhcp;
#[cfg(target_os = "linux")]
mod efi;
#[cfg(target_os = "linux")]
mod host;
#[cfg(target_os = "linux")]
mod image;
#[cfg(target_os = "linux")]
mod log;
#[cfg(target_os = "linux")]
mod modules;
#[cfg(target_os = "linux")]
mod mqtt;
#[cfg(target_os = "linux")]
mod network;
#[cfg(target_os = "linux")]
mod partition;
#[cfg(target_os = "linux")]
mod power_on;
#[cfg(target_os = "linux")]
mod settings;

/// Why something could not be done, in words for the log or the person.
#[cfg(target_os = "linux")]
type Result<T, E = String> = std::result::Result<T, E>;

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    let mut arguments = std::env::args();
    let called = arguments.next().unwrap_or_default();
    if called.ends_with("modprobe") {
        // The kernel calls it as `modprobe -q -- <name>`.
        return modules::modprobe(arguments.filter(|word| !word.starts_with('-')));
    }
    if std::process::id() == 1 {
        power_on::run();
    }
    host::run()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("boot-selector runs on Linux only");
}
