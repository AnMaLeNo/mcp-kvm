//! The service of this machine, as seen by the commands and by a client that
//! starts its own server: it already holds the hardware, so they go through it.
use std::net::SocketAddr;
use std::sync::Arc;

use tokio::net::TcpStream;
use tokio::sync::Mutex;

use crate::actions::{Action, Outcome};
use crate::machines::switch;
use crate::peer::{self, Answer, Answering, Ask, Failure, Peer};

pub struct Service {
    address: SocketAddr,
    peer: Mutex<Option<Peer>>,
}

/// This side only asks.
struct Silent;

impl Answering for Silent {
    async fn answer(self: Arc<Self>, _: Ask) -> Result<Answer, String> {
        Err("this is a command, not a machine".into())
    }
}

impl Service {
    /// The service that listens at this address, if there is one.
    pub async fn find(address: SocketAddr) -> Result<Option<Arc<Self>>, String> {
        let service = Self { address, peer: Mutex::new(None) };
        let Ok(stream) = TcpStream::connect(address).await else { return Ok(None) };
        *service.peer.lock().await = Some(Self::talk(stream).await?);
        Ok(Some(Arc::new(service)))
    }

    async fn talk(stream: TcpStream) -> Result<Peer, String> {
        let (peer, talk) = peer::open(switch(stream).await?, None, Arc::new(Silent)).await?;
        tokio::spawn(talk);
        Ok(peer)
    }

    /// The conversation, opened again if the service has restarted meanwhile.
    async fn peer(&self) -> Result<Peer, String> {
        let mut peer = self.peer.lock().await;
        if let Some(open) = peer.as_ref().filter(|peer| peer.is_open()) {
            return Ok(open.clone());
        }
        let stream =
            TcpStream::connect(self.address).await.map_err(|e| format!("the mcp-kvm service has stopped: {e}"))?;
        Ok(peer.insert(Self::talk(stream).await?).clone())
    }

    pub async fn run(&self, machine: Option<&str>, action: Action) -> Result<Outcome, String> {
        match self.peer().await?.ask(Ask::Route { machine: machine.map(str::to_owned), action }).await {
            Ok(Answer::Outcome(outcome)) => Ok(outcome),
            Ok(_) => Err("the service answered something else".into()),
            Err(Failure::Refused(why)) => Err(why),
            Err(Failure::Broken) => Err("the mcp-kvm service stopped during the action, which may have been carried \
                                         out: look at the screen before trying again"
                .into()),
        }
    }
}
