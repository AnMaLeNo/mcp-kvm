//! The service, with a virtual machine as its target instead of the hardware.
//!
//!     qemu-system-x86_64 … -device qemu-xhci -device usb-kbd -device usb-tablet -device usb-mouse \
//!         -qmp unix:input.qmp,server=on,wait=off -qmp unix:screen.qmp,server=on,wait=off
//!     cargo run -p kvm-bench --example vm -- input.qmp screen.qmp --layout us
//!     mcp-kvm --listen 127.0.0.1:18930 screenshot screen.jpg
//!
//! Without the tablet, only the relative mouse works, as in a firmware setup. With both, QEMU has the tablet press the
//! buttons, wherever the mouse is.
use std::net::SocketAddr;
use std::path::PathBuf;

use clap::Parser;
use kvm_bench::board::Boards;
use kvm_bench::vm::Vm;
use mcp_kvm::link::LinkSpec;
use mcp_kvm::machines::Machines;
use mcp_kvm::operator::Operator;
use mcp_kvm::service::{Service, listen};
use mcp_kvm::settings::Settings;

#[derive(Parser)]
struct Options {
    /// Control socket of QEMU for the keyboard and the mice
    input: PathBuf,
    /// Another one, for the screen
    screen: PathBuf,
    #[arg(long, default_value = "127.0.0.1:18930")]
    listen: SocketAddr,
    #[command(flatten)]
    settings: Settings,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).init();
    let Options { input, screen, listen: address, mut settings } = Options::parse();
    let vm = Vm::open(&input, &screen)?;
    let boards = Boards::default().plug(vm.clone());
    settings.link = LinkSpec::Serial(Some(boards.port.display().to_string()));
    let operator = Operator::with_source(&settings, Box::new(vm));
    let machines = Machines::new("vm".into(), operator.clone());
    println!("serving http://{address}/mcp");
    let service = Service { listener: listen(address).await?, operator, machines, peers: Vec::new() };
    service.run(async { drop(tokio::signal::ctrl_c().await) }).await?;
    Ok(())
}
