//! The program: the service, and the commands to use it by hand.
use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use mcp_kvm::actions::{
    Action, Click, Drag, Flash, Key, Move, RecalibratePointer, Screenshot, Scroll, SetKeyboardLayout, TypeText, Zoom,
};
use mcp_kvm::client;
use mcp_kvm::flash::{self, Which};
use mcp_kvm::machines::{Destination, Machines};
use mcp_kvm::mcp::{Backend, Tools};
use mcp_kvm::operator::Operator;
use mcp_kvm::service::{self, Service};
use mcp_kvm::settings::Settings;
use rmcp::ServiceExt;
use tracing_subscriber::EnvFilter;

/// Lets an agent see and operate a physical computer: its screen by HDMI capture, its keyboard and mouse by USB.
///
/// Settings are options, or the environment variables named with them. The commands that look or act go through the
/// service of this machine when it runs, and use the hardware themselves otherwise.
#[derive(Parser)]
#[command(name = "mcp-kvm", version, arg_required_else_help = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
    #[command(flatten)]
    settings: Settings,
    #[command(flatten)]
    machine: Machine,
}

#[derive(Args)]
#[command(next_help_heading = "Service")]
struct Machine {
    /// Address of the service, on this machine only
    #[arg(long, env = "KVM_LISTEN", default_value = "127.0.0.1:8930", global = true, hide_env_values = true)]
    listen: SocketAddr,
    /// Name of this machine for the agents, when several carry a KVM [default: its host name]
    #[arg(long, env = "KVM_NAME", global = true, hide_env_values = true)]
    name: Option<String>,
    /// Other machines that carry a KVM, as `ssh` names them, separated by commas
    #[arg(long, env = "KVM_PEERS", value_delimiter = ',', global = true, hide_env_values = true)]
    peers: Vec<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Hold the hardware and serve every agent of this machine: MCP over HTTP, at http://127.0.0.1:8930/mcp
    Serve,
    /// Serve the one client that starts this program: MCP over its input and output
    Stdio,
    #[command(flatten)]
    Act(Act),
    /// Send the boards a line of their protocol (docs/protocol.md)
    Raw {
        /// The machine the boards are plugged into [default: this one]
        #[arg(long)]
        machine: Option<String>,
        #[arg(required = true, allow_negative_numbers = true)]
        line: Vec<String>,
    },
    /// Replace the firmware of a board, from a .uf2 file
    Flash {
        which: Which,
        file: PathBuf,
        /// The machine the board is plugged into, or whose bridge board leads to it [default: this one]
        #[arg(long)]
        machine: Option<String>,
    },
    /// Pass lines between this program's input and output and a board plugged in here: for a board used alone, whose
    /// serial port is on the target
    Relay,
    /// Install the service of this machine, from the clone this program was built in, and start it
    #[cfg(target_os = "linux")]
    Install {
        /// File of settings [default: ../data/env beside the clone]
        #[arg(long)]
        settings: Option<PathBuf>,
    },
    /// Fetch the latest version, build it, and restart the service on it
    #[cfg(target_os = "linux")]
    Update,
}

/// What the tools of the agents do, by hand.
#[derive(Subcommand)]
enum Act {
    /// Save the screen to a file
    Screenshot {
        file: PathBuf,
        #[command(flatten)]
        ask: Screenshot,
        #[command(flatten)]
        on: On,
    },
    /// Save a region of the screen to a file, at full resolution
    Zoom {
        #[command(flatten)]
        ask: Zoom,
        file: PathBuf,
        #[command(flatten)]
        on: On,
    },
    /// Click at a point of the screenshot
    Click {
        #[command(flatten)]
        ask: Click,
        #[command(flatten)]
        then: Then,
    },
    /// Move the pointer to a point
    Move {
        #[command(flatten)]
        ask: Move,
        #[command(flatten)]
        then: Then,
    },
    /// Press at a point, move to another, release
    Drag {
        #[command(flatten)]
        ask: Drag,
        #[command(flatten)]
        then: Then,
    },
    /// Turn the wheel at a point
    Scroll {
        #[command(flatten)]
        ask: Scroll,
        #[command(flatten)]
        then: Then,
    },
    /// Type a text
    Type {
        #[command(flatten)]
        ask: TypeText,
        #[command(flatten)]
        then: Then,
    },
    /// Press a key or a combination: enter, ctrl+c, f5
    Key {
        #[command(flatten)]
        ask: Key,
        #[command(flatten)]
        then: Then,
    },
    /// Show the state of the KVM, and the machines that carry one
    Status {
        #[command(flatten)]
        on: On,
    },
    /// Set the keyboard layout and the system of the target, until the service restarts
    Layout {
        #[command(flatten)]
        ask: SetKeyboardLayout,
        #[command(flatten)]
        on: On,
    },
    /// Find out again which mouse the target accepts
    Recalibrate {
        #[command(flatten)]
        ask: RecalibratePointer,
        #[command(flatten)]
        then: Then,
    },
}

#[derive(Args)]
struct On {
    /// The machine whose KVM to use, when several have one ready
    #[arg(long)]
    machine: Option<String>,
}

#[derive(Args)]
struct Then {
    #[command(flatten)]
    on: On,
    /// Save the screen to this file once it has settled
    #[arg(long, value_name = "FILE")]
    shot: Option<PathBuf>,
}

impl Act {
    /// The action, the machine it is for, and where the picture goes.
    fn split(self) -> (Action, Option<String>, Option<PathBuf>) {
        let then = |mut action: Action, then: Then| {
            action.want_screenshot(then.shot.is_some());
            (action, then.on.machine, then.shot)
        };
        match self {
            Self::Screenshot { file, ask, on } => (Action::Screenshot(ask), on.machine, Some(file)),
            Self::Zoom { ask, file, on } => (Action::Zoom(ask), on.machine, Some(file)),
            Self::Status { on } => (Action::Status, on.machine, None),
            Self::Layout { ask, on } => (Action::SetKeyboardLayout(ask), on.machine, None),
            Self::Click { ask, then: t } => then(Action::Click(ask), t),
            Self::Move { ask, then: t } => then(Action::Move(ask), t),
            Self::Drag { ask, then: t } => then(Action::Drag(ask), t),
            Self::Scroll { ask, then: t } => then(Action::Scroll(ask), t),
            Self::Type { ask, then: t } => then(Action::TypeText(ask), t),
            Self::Key { ask, then: t } => then(Action::Key(ask), t),
            Self::Recalibrate { ask, then: t } => then(Action::RecalibratePointer(ask), t),
        }
    }
}

fn main() -> ExitCode {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn,mcp_kvm=info".into());
    // The output belongs to the client of `stdio` and to the lines of `relay`.
    let log = tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).without_time();
    log.with_ansi(std::io::stderr().is_terminal()).init();
    let result = tokio::runtime::Runtime::new().map_err(|e| e.to_string()).and_then(|runtime| {
        let result = runtime.block_on(run(Cli::parse()));
        // Not to its end: a read of the standard input cannot be given up, and would hold the hardware meanwhile.
        runtime.shutdown_background();
        result
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("mcp-kvm: {why}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<(), String> {
    let Cli { command, settings, machine: this } = cli;
    match command {
        Command::Serve => serve(&settings, this).await,
        Command::Stdio => stdio(&settings, this).await,
        Command::Act(act) => {
            let (action, on, file) = act.split();
            perform(&settings, this, action, on, file.as_deref()).await
        }
        Command::Raw { machine, line } => perform(&settings, this, Action::Raw(line.join(" ")), machine, None).await,
        Command::Flash { which, file, machine } => {
            let content = std::fs::read(&file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
            let image = flash::firmware_of(&content).map_err(|e| e.to_string())?;
            eprintln!("sending {} KB, which takes less than a minute…", image.len().div_ceil(1024));
            perform(&settings, this, Action::Flash(Flash { which, image }), machine, None).await
        }
        Command::Relay => mcp_kvm::relay::run().map_err(|e| e.to_string()),
        #[cfg(target_os = "linux")]
        Command::Install { settings } => mcp_kvm::install::install(settings),
        #[cfg(target_os = "linux")]
        Command::Update => mcp_kvm::install::update(),
    }
}

fn name(machine: &Machine) -> String {
    let given = machine.name.as_deref().map(str::trim).filter(|name| !name.is_empty());
    given.map_or_else(|| gethostname::gethostname().to_string_lossy().into_owned(), str::to_owned)
}

async fn serve(settings: &Settings, machine: Machine) -> Result<(), String> {
    let destinations = machine.peers.iter().filter(|peer| !peer.trim().is_empty()).map(|peer| peer.parse());
    let peers: Vec<Destination> = destinations.collect::<Result<_, String>>().map_err(|e| format!("KVM_PEERS: {e}"))?;
    let listener = service::listen(machine.listen).await?;
    let operator = Operator::start(settings);
    let machines = Machines::new(name(&machine), operator.clone());
    tracing::info!("{} serves http://{}/mcp", machines.name, machine.listen);
    let service = Service { listener, operator, machines, peers };
    service.run(asked_to_stop()).await.map_err(|e| e.to_string())
}

async fn stdio(settings: &Settings, machine: Machine) -> Result<(), String> {
    let (backend, operator) = backend(settings, &machine).await?;
    let server = Tools { backend }.serve(rmcp::transport::stdio()).await.map_err(|e| e.to_string())?;
    tokio::select! {
        _ = server.waiting() => {}
        () = asked_to_stop() => {}
    }
    if let Some(operator) = operator {
        operator.leave().await;
    }
    Ok(())
}

/// The service of this machine if it runs, since it holds the hardware; this
/// process otherwise.
async fn backend(
    settings: &Settings,
    machine: &Machine,
) -> Result<(Backend, Option<std::sync::Arc<Operator>>), String> {
    if let Some(service) = client::Service::find(machine.listen).await? {
        return Ok((Backend::Service(service), None));
    }
    let operator = Operator::start(settings);
    Ok((Backend::Here(Machines::new(name(machine), operator.clone())), Some(operator)))
}

async fn perform(
    settings: &Settings,
    machine: Machine,
    action: Action,
    on: Option<String>,
    file: Option<&Path>,
) -> Result<(), String> {
    let (backend, operator) = backend(settings, &machine).await?;
    let outcome = tokio::select! {
        outcome = backend.run(on.as_deref(), action) => outcome,
        () = asked_to_stop() => Err("interrupted".into()),
    };
    if let Some(operator) = operator {
        operator.leave().await;
    }
    let outcome = outcome?;
    println!("{}", outcome.text);
    if let (Some(file), Some(image)) = (file, outcome.image) {
        std::fs::write(file, image.data).map_err(|e| format!("cannot write {}: {e}", file.display()))?;
        println!("{}", file.display());
    }
    Ok(())
}

async fn asked_to_stop() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut terminated) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminated.recv() => {}
            }
            return;
        }
    }
    tokio::signal::ctrl_c().await.ok();
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn the_commands_make_sense() {
        Cli::command().debug_assert();
        let act = |line: &str| match Cli::try_parse_from(line.split(' ')).unwrap().command {
            Command::Act(act) => act.split(),
            _ => panic!("{line}"),
        };
        let (action, machine, file) =
            act("mcp-kvm click 640 -3 --button right --modifiers ctrl --machine pi --shot a.jpg");
        let Action::Click(click) = action else { panic!("{action:?}") };
        assert_eq!((click.x, click.y, click.modifiers.as_str(), click.screenshot), (640, -3, "ctrl", true));
        assert_eq!((machine.as_deref(), file), (Some("pi"), Some("a.jpg".into())));
        let (action, ..) = act("mcp-kvm key delete --repeat 60 --interval-seconds 0.5");
        assert!(matches!(action, Action::Key(Key { repeat: 60, screenshot: false, .. })), "{action:?}");
        for line in ["mcp-kvm raw --machine pi m 0 -5 3", "mcp-kvm raw m 0 -5 3 --machine pi"] {
            let raw = Cli::try_parse_from(line.split(' ')).unwrap().command;
            let Command::Raw { machine, line } = raw else { panic!("not a raw line") };
            assert_eq!((machine.as_deref(), line.join(" ")), (Some("pi"), "m 0 -5 3".into()));
        }
        let (action, ..) = act("mcp-kvm layout fr linux");
        assert!(matches!(action, Action::SetKeyboardLayout(SetKeyboardLayout { target_os: Some(_), .. })));
    }
}
