//! The service on a Linux machine: installed, and updated, from the clone of the
//! repository that this program was built in.
use std::fs;
use std::io::{Error, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const UNIT: &str = include_str!("../../../deploy/mcp-kvm.service");
const SETTINGS: &str = include_str!("../../../deploy/env.exemple");
const NAME: &str = "mcp-kvm.service";

type Result<T> = std::result::Result<T, String>;

/// Writes the unit of the service, starts it, and has it start with the machine.
pub fn install(settings: Option<PathBuf>) -> Result<()> {
    let repository = repository()?;
    // By convention, next to the clone: <app>/repo and <app>/data.
    let beside = || repository.parent().unwrap_or(&repository).join("data/env");
    let settings = settings.unwrap_or_else(beside);
    if !settings.exists() {
        if let Some(folder) = settings.parent() {
            fs::create_dir_all(folder).map_err(|e| failed("create", folder, &e))?;
        }
        let file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&settings);
        file.and_then(|mut file| file.write_all(SETTINGS.as_bytes())).map_err(|e| failed("write", &settings, &e))?;
        println!("settings: {} (new: read it, and set the layout and system of the target)", settings.display());
    } else {
        println!("settings: {}", settings.display());
    }
    write_unit(&repository, &settings)?;
    systemctl(&["enable", NAME])?;
    systemctl(&["restart", NAME])?;
    println!("service:  {NAME}, started; its log is in `journalctl --user -u mcp-kvm`");
    println!("agents:   claude mcp add --scope user --transport http kvm http://127.0.0.1:8930/mcp");
    let lingers = Command::new("loginctl").args(["show-user", "--property=Linger", "--value", &user()]).output();
    if lingers.is_ok_and(|output| output.stdout.starts_with(b"no")) {
        println!("note:     it stops when you log out, unless you run `loginctl enable-linger`");
    }
    Ok(())
}

/// Fetches the latest version, builds it, and starts the service on it.
pub fn update() -> Result<()> {
    let repository = repository()?;
    let unit = unit_path()?;
    let current =
        fs::read_to_string(&unit).map_err(|_| format!("{} is missing: run `mcp-kvm install` first", unit.display()))?;
    let settings = current.lines().find_map(|line| line.strip_prefix("EnvironmentFile=")).map(PathBuf::from);
    let settings = settings.ok_or_else(|| format!("{} names no settings", unit.display()))?;

    let version = || output(Command::new("git").current_dir(&repository).args(["rev-parse", "--short", "HEAD"]));
    let before = version()?;
    // On some machines, git reaches GitHub through a command of its own.
    let git = if output(Command::new("git-as-app").arg("--version")).is_ok() { "git-as-app" } else { "git" };
    run(Command::new(git).current_dir(&repository).args(["pull", "--ff-only"]))?;
    run(Command::new(cargo()).current_dir(&repository).args(["build", "--release", "--locked", "-p", "mcp-kvm"]))?;
    println!("version:  {before} -> {}", version()?);
    // By the new program, whose unit may differ from that of this one.
    let program = repository.join("target/release/mcp-kvm");
    run(Command::new(program).arg("install").arg("--settings").arg(settings))
}

/// The clone this program was built in: it is in `target/release` there.
fn repository() -> Result<PathBuf> {
    let program = std::env::current_exe().and_then(|path| path.canonicalize()).map_err(|e| e.to_string())?;
    let clone = program.ancestors().find(|folder| folder.join("Cargo.toml").exists() && folder.join(".git").exists());
    clone.map(Path::to_path_buf).ok_or_else(|| {
        format!(
            "{} is not in a clone of the repository: build it there with `cargo build --release`",
            program.display()
        )
    })
}

fn unit_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    Ok(PathBuf::from(home).join(".config/systemd/user").join(NAME))
}

fn write_unit(repository: &Path, settings: &Path) -> Result<()> {
    let path = unit_path()?;
    let unit = UNIT.replace("@REPO@", &repository.to_string_lossy()).replace("@ENV@", &settings.to_string_lossy());
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder).map_err(|e| failed("create", folder, &e))?;
    }
    fs::write(&path, unit).map_err(|e| failed("write", &path, &e))?;
    systemctl(&["daemon-reload"])
}

fn cargo() -> PathBuf {
    let own = std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo/bin/cargo"));
    match output(Command::new("cargo").arg("--version")) {
        Ok(_) => "cargo".into(),
        Err(_) => own.filter(|path| path.exists()).unwrap_or_else(|| "cargo".into()),
    }
}

fn user() -> String {
    output(Command::new("id").arg("-un")).unwrap_or_default()
}

fn systemctl(arguments: &[&str]) -> Result<()> {
    let mut command = Command::new("systemctl");
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        // As in a session opened by SSH or sudo.
        let id = output(Command::new("id").arg("-u"))?;
        command.env("XDG_RUNTIME_DIR", format!("/run/user/{id}"));
    }
    run(command.arg("--user").args(arguments))
}

fn run(command: &mut Command) -> Result<()> {
    match command.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("{command:?} failed ({status})")),
        Err(e) => Err(format!("cannot run {command:?}: {e}")),
    }
}

fn output(command: &mut Command) -> Result<String> {
    match command.output() {
        Ok(output) if output.status.success() => Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned()),
        Ok(output) => Err(format!("{command:?} failed ({})", output.status)),
        Err(e) => Err(format!("cannot run {command:?}: {e}")),
    }
}

fn failed(what: &str, path: &Path, error: &Error) -> String {
    format!("cannot {what} {}: {error}", path.display())
}
