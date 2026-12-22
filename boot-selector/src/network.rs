//! The network cards, an address for each, and the way from each to the broker.
use std::collections::BTreeSet;
use std::fs;
use std::io::{ErrorKind, Read};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use socket2::{Domain, Socket, Type};

use crate::dhcp::{self, Lease};
use crate::mqtt::Client;
use crate::settings::{HardwareAddress, Settings};
use crate::{Result, say};

pub const WIFI_PROGRAM: &str = "/usr/sbin/wpa_supplicant";
pub const WIFI_SETTINGS: &str = "/etc/wpa_supplicant.conf";
const WIFI_LOG: &str = "/run/wifi.log";
const CONNECTING: Duration = Duration::from_secs(3);

/// A network card.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Card {
    pub name: String,
    pub wireless: bool,
}

/// The cards there are now: those of USB, and the wireless ones, may come late.
pub fn cards() -> Vec<Card> {
    let Ok(all) = fs::read_dir("/sys/class/net") else { return Vec::new() };
    let mut cards: Vec<Card> = all
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            let name = path.file_name()?.to_str()?.to_owned();
            // Not a tunnel, a bridge or the machine itself.
            path.join("device").exists().then(|| Card { name, wireless: path.join("phy80211").exists() })
        })
        .collect();
    cards.sort();
    cards
}

/// What was learnt through one card.
pub enum News {
    /// The broker answered: the wish it keeps, if there is one, and the way to it.
    Answered { wish: Option<String>, way: Way },
    /// Nothing more will come this way.
    Failed { card: Card, why: String },
}

/// The way to the broker that answered.
#[derive(Clone)]
pub struct Way {
    card: String,
    broker: SocketAddr,
    /// The connection lasts as long as this.
    _wifi: Option<Arc<Wifi>>,
}

/// Looks for the broker through one card until the deadline, and says what comes of it.
pub fn explore(card: &Card, settings: &Settings, deadline: Instant, news: &Sender<News>) {
    let outcome = look(card, settings, deadline);
    let message = match outcome {
        Ok((wish, way)) => News::Answered { wish, way },
        Err(why) => News::Failed { card: card.clone(), why },
    };
    // Somebody else may have answered first.
    news.send(message).ok();
}

fn look(card: &Card, settings: &Settings, deadline: Instant) -> Result<(Option<String>, Way)> {
    let interface = Interface::new(&card.name)?;
    let wifi = card.wireless.then(|| Wifi::start(&card.name)).transpose()?.map(Arc::new);
    interface.bring_up()?;
    while !interface.has_carrier() {
        if Instant::now() > deadline {
            let why = if card.wireless { "the Wi-Fi does not connect" } else { "no cable" };
            return Err(format!("{why}{}", card.wireless.then(Wifi::last_words).unwrap_or_default()));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let lease = dhcp::lease(interface.index()?, interface.hardware()?, deadline)?;
    interface.settle(lease)?;
    say!("{}: {} from DHCP", card.name, lease.address);
    let mut said = BTreeSet::new();
    loop {
        for (broker, hardware) in &settings.neighbours {
            interface.introduce(*broker, *hardware)?;
        }
        for broker in &settings.brokers {
            let broker = SocketAddr::from((*broker, settings.port));
            let way = Way { card: card.name.clone(), broker, _wifi: wifi.clone() };
            let wish = way.open().and_then(|mut client| {
                let wish = client.retained(&format!("{}/target", settings.topic))?;
                client.end();
                Ok(wish)
            });
            match wish {
                Ok(wish) => return Ok((wish, way)),
                Err(why) => {
                    let why = format!("no answer from the broker {broker}: {why}");
                    if Instant::now() > deadline {
                        return Err(why);
                    }
                    if said.insert(why.clone()) {
                        say!("{}: {why}", card.name);
                    }
                }
            }
        }
        // Over Wi-Fi, the way to another machine is not always there at the first try.
        std::thread::sleep(Duration::from_millis(500));
    }
}

impl Way {
    pub fn open(&self) -> Result<Client<TcpStream>> {
        let failed = |e: std::io::Error| match e.kind() {
            ErrorKind::TimedOut | ErrorKind::WouldBlock => "it does not answer".to_owned(),
            _ => e.to_string(),
        };
        let socket = Socket::new(Domain::IPV4, Type::STREAM, None).map_err(failed)?;
        if !self.card.is_empty() {
            // Both cards may lead to the same network: this conversation stays on its own.
            socket.bind_device(Some(self.card.as_bytes())).map_err(failed)?;
        }
        socket.connect_timeout(&self.broker.into(), CONNECTING).map_err(failed)?;
        let stream = TcpStream::from(socket);
        stream.set_write_timeout(Some(CONNECTING)).map_err(failed)?;
        // A broker ends the conversation of a client when another comes under the same name.
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().subsec_nanos();
        Client::connect(stream, &format!("selector-{now:08x}"))
    }

    /// The way from a system that is already on the network.
    pub fn from_here(broker: SocketAddr) -> Self {
        Self { card: String::new(), broker, _wifi: None }
    }
}

// -- Wi-Fi -----------------------------------------------------------------------

/// The program that connects to the Wi-Fi: it stops with this.
struct Wifi(Child);

impl Wifi {
    fn start(card: &str) -> Result<Self> {
        if !Path::new(WIFI_SETTINGS).exists() {
            return Err("this image knows no Wi-Fi network".into());
        }
        let log = fs::File::create(WIFI_LOG).and_then(|log| Ok((log.try_clone()?, log)));
        let (output, errors) = log.map_err(|e| format!("{WIFI_LOG}: {e}"))?;
        let program = Command::new(WIFI_PROGRAM)
            .args(["-D", "nl80211", "-i", card, "-c", WIFI_SETTINGS])
            .stdin(Stdio::null())
            .stdout(output)
            .stderr(errors)
            .spawn();
        program.map(Self).map_err(|e| format!("cannot start {WIFI_PROGRAM}: {e}"))
    }

    /// The end of what it said, to understand a failure.
    fn last_words() -> String {
        let text = fs::read_to_string(WIFI_LOG).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(12)..].iter().map(|line| format!("\n    {line}")).collect()
    }
}

impl Drop for Wifi {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

// -- one interface ---------------------------------------------------------------

struct Interface {
    name: String,
    socket: Socket,
}

impl Interface {
    fn new(name: &str) -> Result<Self> {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, None).map_err(|e| format!("{name}: {e}"))?;
        Ok(Self { name: name.into(), socket })
    }

    fn fact(&self, name: &str) -> Option<String> {
        let mut text = String::new();
        fs::File::open(format!("/sys/class/net/{}/{name}", self.name)).ok()?.read_to_string(&mut text).ok()?;
        Some(text.trim().to_owned())
    }

    fn index(&self) -> Result<u32> {
        self.fact("ifindex").and_then(|text| text.parse().ok()).ok_or_else(|| format!("{}: it has gone", self.name))
    }

    fn hardware(&self) -> Result<[u8; 6]> {
        let address = HardwareAddress::try_from(self.fact("address").unwrap_or_default())?;
        Ok(address.0)
    }

    /// A cable, or a Wi-Fi connection that is ready to be used.
    fn has_carrier(&self) -> bool {
        self.fact("carrier").as_deref() == Some("1") && self.fact("operstate").as_deref() != Some("dormant")
    }

    fn request(&self, code: libc::Ioctl, set: impl FnOnce(&mut libc::ifreq)) -> Result<()> {
        // SAFETY: all zeros is a valid value of this structure.
        let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
        write_name(&mut request.ifr_name, &self.name);
        set(&mut request);
        self.ioctl(code, &mut request)
    }

    fn ioctl<T>(&self, code: libc::Ioctl, argument: &mut T) -> Result<()> {
        use std::os::fd::AsRawFd;
        // SAFETY: every code used here takes a pointer to the structure it is called with, alive during the call.
        if unsafe { libc::ioctl(self.socket.as_raw_fd(), code, std::ptr::from_mut(argument)) } == 0 {
            return Ok(());
        }
        Err(format!("{}: {}", self.name, std::io::Error::last_os_error()))
    }

    fn bring_up(&self) -> Result<()> {
        self.request(libc::SIOCSIFFLAGS, |r| r.ifr_ifru.ifru_flags = (libc::IFF_UP | libc::IFF_RUNNING) as i16)
    }

    /// Takes the address, and the way out.
    fn settle(&self, lease: Lease) -> Result<()> {
        self.request(libc::SIOCSIFADDR, |r| r.ifr_ifru.ifru_addr = address(lease.address))?;
        self.request(libc::SIOCSIFNETMASK, |r| r.ifr_ifru.ifru_netmask = address(lease.mask))?;
        // With two cards on one network, each answers for its own address only.
        fs::write(format!("/proc/sys/net/ipv4/conf/{}/arp_ignore", self.name), "1").ok();
        let Some(router) = lease.router else { return Ok(()) };
        let mut name = [0; libc::IFNAMSIZ];
        write_name(&mut name, &self.name);
        // SAFETY: all zeros is a valid value of this structure.
        let mut route: libc::rtentry = unsafe { std::mem::zeroed() };
        route.rt_dst = address(Ipv4Addr::UNSPECIFIED);
        route.rt_genmask = address(Ipv4Addr::UNSPECIFIED);
        route.rt_gateway = address(router);
        route.rt_flags = libc::RTF_UP | libc::RTF_GATEWAY;
        route.rt_dev = name.as_mut_ptr();
        // Another card may already hold the way out: the broker is usually nearer than that.
        self.ioctl(libc::SIOCADDRT, &mut route).ok();
        Ok(())
    }

    /// Tells the kernel the hardware address of a neighbour. It checks it by asking that neighbour directly, which
    /// also introduces this machine: some access points do not relay the usual question between two Wi-Fi machines.
    fn introduce(&self, neighbour: Ipv4Addr, hardware: HardwareAddress) -> Result<()> {
        // SAFETY: all zeros is a valid value of this structure.
        let mut request: libc::arpreq = unsafe { std::mem::zeroed() };
        request.arp_pa = address(neighbour);
        request.arp_ha.sa_family = libc::ARPHRD_ETHER;
        for (to, from) in request.arp_ha.sa_data.iter_mut().zip(hardware.0) {
            *to = from as libc::c_char;
        }
        request.arp_flags = libc::ATF_COM;
        write_name(&mut request.arp_dev, &self.name);
        self.ioctl(libc::SIOCSARP, &mut request)
    }
}

fn write_name(to: &mut [libc::c_char], name: &str) {
    let last = to.len() - 1;
    for (to, from) in to[..last].iter_mut().zip(name.bytes()) {
        *to = from as libc::c_char;
    }
}

fn address(ip: Ipv4Addr) -> libc::sockaddr {
    let mut address = libc::sockaddr { sa_family: libc::AF_INET as u16, sa_data: [0; 14] };
    // After the port.
    for (to, from) in address.sa_data[2..6].iter_mut().zip(ip.octets()) {
        *to = from as libc::c_char;
    }
    address
}
