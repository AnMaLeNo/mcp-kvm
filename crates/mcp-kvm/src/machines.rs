//! The machines that carry a KVM, and which one an action goes to.
//!
//! Each has its own dongle, board and service. A service that can reach another
//! machine by SSH opens a conversation with the service there (see [`crate::peer`]),
//! and from then on each lends its KVM to the other. Nothing is opened on the
//! network, and the other machine needs no setting.
//!
//! The machine is chosen call by call: the service is shared by agents it cannot
//! tell apart, and a choice kept from one call to the next would send an agent's
//! keys to the computer that another agent has chosen.
use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::time::timeout;

use crate::actions::{Action, Outcome};
use crate::operator::Operator;
use crate::peer::{self, Answer, Answering, Ask, Failure, Peer};

/// Where the services listen, on the machine itself only.
pub const DEFAULT_PORT: u16 = 8930;
/// Where a service takes conversations.
pub const LINK_PATH: &str = "/link";
/// What the request that opens one asks to switch to.
pub const LINK_PROTOCOL: &str = "mcp-kvm";
/// Longest wait for a machine to say whether its hardware is there.
const PRESENCE: Duration = Duration::from_millis(1500);

pub struct Machines {
    /// Name of this one.
    pub name: String,
    here: Arc<Operator>,
    others: RwLock<BTreeMap<String, Link>>,
    opened: AtomicU64,
}

/// The conversation with another machine, or why there is none.
#[derive(Clone)]
enum Link {
    Open { peer: Peer, number: u64 },
    Down(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    Ready,
    Missing(Vec<String>),
    Unreachable(String),
}

impl std::fmt::Display for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ready => f.write_str("ready"),
            Self::Missing(parts) => write!(f, "not plugged in: {}", parts.join(", ")),
            Self::Unreachable(why) => write!(f, "unreachable: {why}"),
        }
    }
}

impl Machines {
    pub fn new(name: String, here: Arc<Operator>) -> Arc<Self> {
        Arc::new(Self { name, here, others: RwLock::default(), opened: AtomicU64::new(0) })
    }

    /// Carries out an action on the KVM of the machine named, or without a name on
    /// that of the only machine whose hardware is plugged in. The text says which one
    /// it was, once there are several.
    pub async fn run(&self, machine: Option<&str>, action: Action) -> Result<Outcome, String> {
        let machine = machine.map(str::trim).filter(|name| !name.is_empty());
        let known: Vec<String> = self.read().keys().cloned().collect();
        if known.is_empty() && machine.is_none_or(|name| name == self.name) {
            return self.here.perform(action).await.map_err(|e| e.to_string());
        }
        let is_status = action == Action::Status;
        let mut states = None;
        let machine = match machine {
            Some(name) if name == self.name || known.iter().any(|known| known == name) => name.to_owned(),
            Some(name) => {
                let names = [&self.name].into_iter().chain(&known).map(String::as_str).collect::<Vec<_>>();
                return Err(format!("unknown machine {name:?}; known: {}", names.join(", ")));
            }
            None => {
                let all = states.insert(self.states().await);
                let mut ready = all.iter().filter(|(_, state)| *state == State::Ready).map(|(name, _)| name);
                match (ready.next(), ready.next()) {
                    (Some(only), None) => only.clone(),
                    _ if is_status => return Ok(json!({ "machines": describe(all) }).to_string().into()),
                    (first, _) => {
                        let why = if first.is_some() {
                            "several machines have a usable KVM, name one with `machine`"
                        } else {
                            "no machine has a usable KVM"
                        };
                        let list = all.iter().map(|(name, state)| format!("{name}: {state}")).collect::<Vec<_>>();
                        return Err(format!("{why} ({})", list.join("; ")));
                    }
                }
            }
        };
        let outcome = if machine == self.name {
            self.here.perform(action).await.map_err(|e| e.to_string())
        } else {
            self.lend(&machine, action).await
        };
        let mut outcome = outcome.map_err(|why| format!("{machine}: {why}"))?;
        outcome.text = match serde_json::from_str(&outcome.text) {
            Ok(Value::Object(mut fields)) => {
                fields.insert("machine".into(), json!(machine));
                if let Some(states) = states.filter(|_| is_status) {
                    fields.insert("machines".into(), describe(&states));
                }
                Value::Object(fields).to_string()
            }
            _ => format!("[{machine}] {}", outcome.text),
        };
        Ok(outcome)
    }

    /// Has another machine carry out the action.
    async fn lend(&self, machine: &str, action: Action) -> Result<Outcome, String> {
        let link = self.read().get(machine).cloned();
        let peer = match link {
            Some(Link::Open { peer, .. }) => peer,
            Some(Link::Down(why)) => return Err(why),
            None => return Err("no longer linked".into()),
        };
        match peer.ask(Ask::Perform(action)).await {
            Ok(Answer::Outcome(outcome)) => Ok(outcome),
            Ok(_) => Err("it answered something else".into()),
            Err(Failure::Refused(why)) => Err(why),
            Err(Failure::Broken) => Err("the link broke during the action, which may have been carried out: look at \
                                         the screen before trying again"
                .into()),
        }
    }

    async fn states(&self) -> Vec<(String, State)> {
        let state = |missing: Vec<String>| if missing.is_empty() { State::Ready } else { State::Missing(missing) };
        let others: Vec<(String, Link)> = self.read().iter().map(|(name, link)| (name.clone(), link.clone())).collect();
        let ask = others.into_iter().map(async |(name, link)| {
            let state = match link {
                Link::Down(why) => State::Unreachable(why),
                Link::Open { peer, .. } => match timeout(PRESENCE, peer.ask(Ask::Missing)).await {
                    Ok(Ok(Answer::Missing(missing))) => state(missing),
                    Ok(_) => State::Unreachable("the link has just broken".into()),
                    Err(_) => State::Unreachable("it does not answer".into()),
                },
            };
            (name, state)
        });
        let (here, others) = tokio::join!(self.here.missing(), join_all(ask));
        [(self.name.clone(), state(here))].into_iter().chain(others).collect()
    }

    // -- conversations -----------------------------------------------------------

    /// Holds a conversation with whoever is at the other end of the stream, until it
    /// ends. Gives the reason, and the name of the machine if it was one.
    pub async fn converse(
        self: &Arc<Self>,
        stream: impl AsyncRead + AsyncWrite + Send + 'static,
    ) -> (Option<String>, String) {
        let (peer, talk) = match peer::open(stream, Some(self.name.clone()), self.clone()).await {
            Ok(opened) => opened,
            Err(why) => return (None, why),
        };
        let Some(name) = peer.name.clone() else {
            return (None, talk.await);
        };
        if name == self.name {
            return (None, format!("both machines are called {name:?}: set KVM_NAME on one of them"));
        }
        tracing::info!("linked with {name}");
        // A machine that comes back may do so before its previous link is known to
        // be dead: the newest one counts.
        let number = self.opened.fetch_add(1, Ordering::Relaxed);
        self.write().insert(name.clone(), Link::Open { peer, number });
        let end = talk.await;
        tracing::info!("no longer linked with {name}: {end}");
        let mut others = self.write();
        if matches!(others.get(&name), Some(Link::Open { number: current, .. }) if *current == number) {
            others.insert(name.clone(), Link::Down(format!("the link is down ({end})")));
        }
        (Some(name), end)
    }

    /// Keeps a conversation with the service of the machine `ssh` knows as
    /// `destination`, for as long as this one runs.
    pub async fn keep_linked(self: Arc<Self>, destination: Destination) {
        let mut pause = Duration::from_secs(1);
        // Known by the name SSH gives it, until it says its own.
        let mut known_as = destination.host.clone();
        loop {
            let start = Instant::now();
            let (name, why) = match destination.connect().await {
                Ok(connection) => {
                    let (name, end) = self.converse(connection.stream).await;
                    // A failure of ssh explains more than the stream it closes.
                    (name, connection.complaint.await.unwrap_or(None).unwrap_or(end))
                }
                Err(why) => (None, why),
            };
            {
                let mut others = self.write();
                if let Some(name) = name {
                    if name != known_as {
                        others.remove(&known_as);
                    }
                    known_as = name;
                }
                if !matches!(others.get(&known_as), Some(Link::Open { peer, .. }) if peer.is_open()) {
                    others.insert(known_as.clone(), Link::Down(format!("the link is down ({why})")));
                }
            }
            if start.elapsed() > Duration::from_secs(60) {
                pause = Duration::from_secs(1);
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(Duration::from_secs(30));
        }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, BTreeMap<String, Link>> {
        self.others.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, BTreeMap<String, Link>> {
        self.others.write().unwrap_or_else(|e| e.into_inner())
    }
}

fn describe(states: &[(String, State)]) -> Value {
    states
        .iter()
        .map(|(name, state)| (name.clone(), json!(state.to_string())))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

impl Answering for Machines {
    async fn answer(self: Arc<Self>, ask: Ask) -> Result<Answer, String> {
        match ask {
            Ask::Missing => Ok(Answer::Missing(self.here.missing().await)),
            Ask::Perform(action) => self.here.perform(action).await.map(Answer::Outcome).map_err(|e| e.to_string()),
            Ask::Route { machine, action } => self.run(machine.as_deref(), action).await.map(Answer::Outcome),
        }
    }
}

/// Another machine, as in KVM_PEERS: what `ssh` calls it, and the port of its
/// service if it is not the usual one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Destination {
    pub host: String,
    pub port: u16,
    /// For the tests: the port is on this machine.
    pub without_ssh: bool,
}

impl std::str::FromStr for Destination {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let text = text.trim();
        if text.contains("://") || text.contains('=') {
            return Err(format!(
                "{text:?} is a setting of an earlier version: give only the name that ssh knows the machine by"
            ));
        }
        let (host, port) = match text.rsplit_once(':') {
            Some((host, port)) => (host, port.parse().map_err(|_| format!("{port:?} is not a port"))?),
            None => (text, DEFAULT_PORT),
        };
        // A name that starts with a dash would be an option of ssh.
        if host.is_empty() || host.starts_with('-') || host.contains(char::is_whitespace) {
            return Err(format!("{host:?} is not a name that ssh can know a machine by"));
        }
        Ok(Self { host: host.into(), port, without_ssh: false })
    }
}

struct Connection {
    stream: Box<dyn Stream>,
    /// The last thing ssh had to say.
    complaint: tokio::task::JoinHandle<Option<String>>,
}

pub trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

impl Destination {
    /// Reaches the service of that machine, and has it take the stream for a conversation.
    async fn connect(&self) -> Result<Connection, String> {
        if self.without_ssh {
            let stream = TcpStream::connect(("127.0.0.1", self.port)).await.map_err(|e| e.to_string())?;
            return Ok(Connection { stream: Box::new(switch(stream).await?), complaint: tokio::spawn(async { None }) });
        }
        let mut ssh = Command::new("ssh");
        ssh.args(["-T", "-o", "BatchMode=yes", "-o", "ControlPath=none", "-o", "ConnectTimeout=10"])
            .args(["-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3"])
            .args(["-W", &format!("127.0.0.1:{}", self.port), &self.host])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = ssh.spawn().map_err(|e| format!("cannot start ssh: {e}"))?;
        let pipes = (child.stdout.take(), child.stdin.take(), child.stderr.take());
        let (Some(from), Some(to), Some(errors)) = pipes else { return Err("cannot talk to ssh".into()) };
        let complaint = tokio::spawn(async move {
            let mut lines = BufReader::new(errors).lines();
            let mut last = None;
            while let Ok(Some(line)) = lines.next_line().await {
                if !line.trim().is_empty() {
                    last = Some(line.trim().to_owned());
                }
            }
            last
        });
        let stream = Owned { stream: tokio::io::join(from, to), _child: child };
        match switch(stream).await {
            Ok(stream) => Ok(Connection { stream: Box::new(stream), complaint }),
            Err(why) => Err(complaint.await.unwrap_or(None).unwrap_or(why)),
        }
    }
}

/// Asks a service to take the stream for a conversation instead of web requests.
pub async fn switch<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S) -> Result<S, String> {
    let request = format!(
        "GET {LINK_PATH} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: Upgrade\r\nUpgrade: {LINK_PROTOCOL}\r\n\r\n"
    );
    let exchange = async {
        stream.write_all(request.as_bytes()).await?;
        stream.flush().await?;
        // Byte by byte: what follows the answer already belongs to the conversation.
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") && head.len() < 8192 {
            head.push(stream.read_u8().await?);
        }
        Ok::<_, std::io::Error>(String::from_utf8_lossy(&head).into_owned())
    };
    let head = match timeout(Duration::from_secs(15), exchange).await {
        Ok(Ok(head)) => head,
        Ok(Err(_)) => return Err("no mcp-kvm service answers there".into()),
        Err(_) => return Err("the mcp-kvm service there does not answer".into()),
    };
    let first = head.lines().next().unwrap_or_default();
    if first.split(' ').nth(1) == Some("101") {
        return Ok(stream);
    }
    Err(format!("its service is not an mcp-kvm of this version (it answered {first:?})"))
}

/// The two ends of a process, which dies with them.
struct Owned<S> {
    stream: S,
    _child: tokio::process::Child,
}

mod owned {
    use super::Owned;
    use std::io::Result;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    impl<S: AsyncRead + Unpin> AsyncRead for Owned<S> {
        fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<Result<()>> {
            Pin::new(&mut self.stream).poll_read(cx, buf)
        }
    }

    impl<S: AsyncWrite + Unpin> AsyncWrite for Owned<S> {
        fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<Result<usize>> {
            Pin::new(&mut self.stream).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
            Pin::new(&mut self.stream).poll_flush(cx)
        }
        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
            Pin::new(&mut self.stream).poll_shutdown(cx)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machines_are_named_as_ssh_names_them() {
        let named = |host: &str, port| Ok(Destination { host: host.into(), port, without_ssh: false });
        assert_eq!("raspberrypi".parse(), named("raspberrypi", 8930));
        assert_eq!(" agent@pi:9000 ".parse(), named("agent@pi", 9000));
        for wrong in ["", "-oProxyCommand=x", "a b", "pi:x"] {
            assert!(wrong.parse::<Destination>().is_err(), "{wrong}");
        }
        let earlier = "raspberrypi=http://127.0.0.1:8931/mcp".parse::<Destination>().unwrap_err();
        assert!(earlier.contains("earlier version"), "{earlier}");
    }
}
