//! On an installed system: builds the image, installs it, or tells what it would do.
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use clap::{Args, Parser, Subcommand};

use crate::image::Image;
use crate::network::{self, Way};
use crate::partition::{self, LABEL, Mounted};
use crate::settings::Settings;
use crate::{Result, efi};

/// Starts first at every power-on, asks a MQTT broker which system is wanted, and has the firmware start it.
///
/// This command builds the image that does so, from the signed kernel and loader of the system it runs on.
#[derive(Parser)]
#[command(name = "boot-selector", version, arg_required_else_help = true)]
struct Cli {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Build the image and put it in a folder, with the kernel
    Build {
        /// Settings, as in selector.example.toml
        #[arg(long)]
        settings: PathBuf,
        #[command(flatten)]
        contents: Contents,
        folder: PathBuf,
    },
    /// Build the image and install it on the partition labelled SELECTOR
    Install {
        /// Settings, as in selector.example.toml [default: those already on the partition]
        #[arg(long)]
        settings: Option<PathBuf>,
        #[command(flatten)]
        contents: Contents,
    },
    /// Read the wish and tell which entry of the firmware would be started, without changing anything
    Check {
        #[arg(long)]
        settings: PathBuf,
    },
}

#[derive(Args)]
struct Contents {
    /// Settings of wpa_supplicant [default: the Wi-Fi network that NetworkManager uses now]
    #[arg(long, value_name = "FILE")]
    wifi_config: Option<PathBuf>,
    /// Use the wired network only
    #[arg(long, conflicts_with = "wifi_config")]
    no_wifi: bool,
    /// Also take this driver, such as that of a network card that is not plugged in now
    #[arg(long = "driver", value_name = "MODULE")]
    drivers: Vec<String>,
}

pub fn run() -> ExitCode {
    let result = match Cli::parse().action {
        Action::Build { settings, contents, folder } => build_in(&settings, &contents, &folder),
        Action::Install { settings, contents } => install(settings.as_deref(), &contents),
        Action::Check { settings } => check(&settings),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("boot-selector: {why}");
            ExitCode::FAILURE
        }
    }
}

fn check(settings: &Path) -> Result<()> {
    let settings = Settings::read(settings)?;
    let topic = format!("{}/target", settings.topic);
    for broker in &settings.brokers {
        let wish = Way::from_here(SocketAddr::from((*broker, settings.port))).open().and_then(|mut client| {
            let wish = client.retained(&topic)?;
            client.end();
            Ok(wish)
        });
        match wish {
            Ok(Some(wish)) => println!("{broker}: {topic} is {wish:?}"),
            Ok(None) => println!("{broker}: nothing on {topic}"),
            Err(why) => println!("{broker}: {why}"),
        }
    }
    let entries = efi::entries()?;
    for (target, name) in &settings.systems {
        let fallback = if *target == settings.fallback { " (fallback)" } else { "" };
        match entries.iter().find(|entry| entry.name == *name) {
            Some(entry) => println!("{target}{fallback}: Boot{:04X}, {name:?}", entry.number),
            None => println!("{target}{fallback}: the firmware has no entry called {name:?}"),
        }
    }
    Ok(())
}

fn build(settings: &str, contents: &Contents) -> Result<(Vec<u8>, PathBuf)> {
    let parsed = Settings::parse(settings)?;
    let has_wifi = network::cards().iter().any(|card| card.wireless);
    let network = match &contents.wifi_config {
        _ if contents.no_wifi || !has_wifi => None,
        Some(file) => Some(fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?),
        None => Some(wifi_in_use(parsed.wifi_country.as_deref())?),
    };
    let image = Image::for_this_machine(settings, network.as_deref(), &contents.drivers)?.pack()?;
    let version = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let kernel = Path::new("/boot").join(format!("vmlinuz-{}", version.trim()));
    if !kernel.exists() {
        return Err(format!("{} is missing", kernel.display()));
    }
    println!("image: {} MB", image.len().div_ceil(1 << 20));
    Ok((image, kernel))
}

fn build_in(settings: &Path, contents: &Contents, folder: &Path) -> Result<()> {
    let text = fs::read_to_string(settings).map_err(|e| format!("{}: {e}", settings.display()))?;
    let (image, kernel) = build(&text, contents)?;
    fs::create_dir_all(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    write_private(&folder.join("selector.img"), &image)?;
    copy(&kernel, &folder.join("vmlinuz"))?;
    println!("built in {}", folder.display());
    Ok(())
}

fn install(settings: Option<&Path>, contents: &Contents) -> Result<()> {
    let device = partition::find(LABEL).ok_or_else(|| {
        format!("no partition is labelled {LABEL}, or this account cannot read the disks: run this as root")
    })?;
    let folder = std::env::temp_dir().join(format!("boot-selector-{}", std::process::id()));
    let partition = Mounted::fat(&device, &folder)?;
    let result = install_on(&partition, settings, contents);
    drop(partition);
    fs::remove_dir(&folder).ok();
    result?;
    println!("installed on {}", device.display());
    let has_entry = efi::entries().is_ok_and(|entries| entries.iter().any(|entry| entry.name == "selector"));
    if !has_entry {
        println!("the firmware has no entry called \"selector\" yet: see the README to create it");
    }
    Ok(())
}

fn install_on(partition: &Mounted, settings: Option<&Path>, contents: &Contents) -> Result<()> {
    let place = |name: &str| partition.folder.join(name);
    let own = place("selector.toml");
    let source = settings.unwrap_or(&own);
    let text = fs::read_to_string(source).map_err(|e| format!("{}: {e}", source.display()))?;
    let (image, kernel) = build(&text, contents)?;

    // The signed loader of this system, which only reads its own folder.
    let (vendor, loader) = signed_loader()?;
    let folder = format!("/EFI/{vendor}");
    fs::create_dir_all(place(&folder[1..])).map_err(|e| format!("{folder}: {e}"))?;
    for name in ["shimx64.efi", "grubx64.efi", "mmx64.efi"] {
        copy(&loader.join(name), &place(&format!("EFI/{vendor}/{name}")))?;
    }
    let grub = include_str!("../grub.cfg").replace("@FOLDER@", &folder);
    write(&place(&format!("EFI/{vendor}/grub.cfg")), grub.as_bytes())?;
    let note = place(&format!("EFI/{vendor}/grubenv"));
    partition::write_note(&note, false).map_err(|e| format!("{}: {e}", note.display()))?;

    // The kernel and the image go together. The previous pair stays at hand.
    write(&place("vmlinuz.new"), &fs::read(&kernel).map_err(|e| format!("{}: {e}", kernel.display()))?)?;
    write(&place("selector.new"), &image)?;
    fs::create_dir_all(place("previous")).map_err(|e| format!("previous: {e}"))?;
    for name in ["vmlinuz", "selector.img"] {
        fs::rename(place(name), place(&format!("previous/{name}"))).ok();
    }
    for (new, name) in [("vmlinuz.new", "vmlinuz"), ("selector.new", "selector.img")] {
        fs::rename(place(new), place(name)).map_err(|e| format!("{name}: {e}"))?;
    }
    if settings.is_some() {
        write(&own, text.as_bytes())?;
    }
    Ok(())
}

/// The folder of the signed loader that this system starts with, and its name.
fn signed_loader() -> Result<(String, PathBuf)> {
    let systems = Path::new("/boot/efi/EFI");
    let own = fs::read_to_string("/etc/os-release").unwrap_or_default();
    let own = own.lines().find_map(|line| line.strip_prefix("ID=")).unwrap_or_default().trim_matches('"').to_owned();
    let folder = systems.join(&own);
    if folder.join("shimx64.efi").exists() && folder.join("grubx64.efi").exists() {
        return Ok((own, folder));
    }
    Err(format!("{} holds no signed loader (shimx64.efi and grubx64.efi)", folder.display()))
}

/// The settings of wpa_supplicant for the network that NetworkManager uses now.
fn wifi_in_use(country: Option<&str>) -> Result<String> {
    let other = "give the settings of wpa_supplicant with --wifi-config, or --no-wifi";
    let nmcli = |arguments: &[&str]| {
        let output = Command::new("nmcli").args(arguments).output().map_err(|e| format!("nmcli: {e}; {other}"))?;
        Ok::<_, String>(String::from_utf8_lossy(&output.stdout).into_owned())
    };
    let active = nmcli(&["-t", "-f", "TYPE,UUID", "connection", "show", "--active"])?;
    let id = active.lines().find_map(|line| line.strip_prefix("802-11-wireless:"));
    let id = id.ok_or_else(|| format!("no Wi-Fi network is in use; {other}"))?;
    let fields = "802-11-wireless.ssid,802-11-wireless-security.psk";
    let answer = nmcli(&["--escape", "no", "--show-secrets", "-g", fields, "connection", "show", id])?;
    let mut lines = answer.lines();
    let (name, password) = (lines.next().unwrap_or_default(), lines.next().unwrap_or_default());
    if password.is_empty() {
        return Err(format!(
            "NetworkManager does not give the password of the Wi-Fi network: run this as root, or {other}"
        ));
    }
    wifi_settings(name, password, country)
}

fn wifi_settings(name: &str, password: &str, country: Option<&str>) -> Result<String> {
    // Hexadecimal for the name, which may hold anything; the password is made of the characters of a keyboard.
    let name: String = name.bytes().map(|byte| format!("{byte:02x}")).collect();
    if !password.bytes().all(|b| (32..127).contains(&b)) || !(8..=64).contains(&password.len()) {
        return Err("this is not the password of a home Wi-Fi network: give --wifi-config".into());
    }
    let is_key = password.len() == 64 && password.bytes().all(|b| b.is_ascii_hexdigit());
    let password = if is_key { password.to_owned() } else { format!("\"{password}\"") };
    let country = country.map(|country| format!("country={country}\n")).unwrap_or_default();
    Ok(format!(
        "{country}network={{\n  ssid={name}\n  psk={password}\n  key_mgmt=WPA-PSK WPA-PSK-SHA256 SAE\n  ieee80211w=1\n  \
         scan_ssid=1\n}}\n"
    ))
}

fn copy(from: &Path, to: &Path) -> Result<()> {
    write(to, &fs::read(from).map_err(|e| format!("{}: {e}", from.display()))?)
}

fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    fs::write(path, bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// The image holds the password of the Wi-Fi.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    fs::remove_file(path).ok();
    let file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path);
    file.and_then(|mut file| file.write_all(bytes)).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_network_name_cannot_change_the_settings() {
        let settings = wifi_settings("Chez \"moi\"\n}", "a\"b\\c d}efgh", Some("FR")).unwrap();
        assert!(
            settings.starts_with("country=FR\nnetwork={\n  ssid=4368657a20226d6f69220a7d\n  psk=\"a\"b\\c d}efgh\"\n")
        );
        let key = "0123456789abcdef".repeat(4);
        assert!(wifi_settings("a", &key, None).unwrap().contains(&format!("psk={key}\n")));
        for wrong in ["short", "with\nnewline", "été à la mer"] {
            assert!(wifi_settings("a", wrong, None).is_err(), "{wrong:?}");
        }
    }
}
