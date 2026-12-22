//! The service: one process holds the hardware, and every agent of the machine
//! connects to it.
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::header::{CONNECTION, HOST, ORIGIN, UPGRADE};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use hyper_util::rt::TokioIo;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::machines::{Destination, LINK_PATH, LINK_PROTOCOL, Machines};
use crate::mcp::{Backend, Tools};
use crate::operator::Operator;

pub struct Service {
    pub listener: TcpListener,
    pub operator: Arc<Operator>,
    pub machines: Arc<Machines>,
    pub peers: Vec<Destination>,
}

/// Opens the port. It is refused anywhere but on the machine itself: whoever
/// reaches it holds the keyboard of the target, and is asked for nothing.
pub async fn listen(address: SocketAddr) -> Result<TcpListener, String> {
    if !address.ip().is_loopback() {
        return Err(format!(
            "{address} can be reached from the network, and this server asks for no identification: it only listens on \
             127.0.0.1. For another machine to use it, name that machine in KVM_PEERS"
        ));
    }
    TcpListener::bind(address).await.map_err(|e| format!("cannot listen on {address}: {e}"))
}

impl Service {
    /// Serves until `stop` ends, then lets go of the target.
    pub async fn run(self, stop: impl Future<Output = ()> + Send + 'static) -> std::io::Result<()> {
        // Ends the conversations with other machines too, however this one ends.
        let stopping = CancellationToken::new();
        let _end = stopping.clone().drop_guard();
        let tools = Tools { backend: Backend::Here(self.machines.clone()) };
        // Requests stand alone: a restart of the service breaks no client.
        let config = StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_cancellation_token(stopping.child_token());
        let mcp =
            StreamableHttpService::new(move || Ok(tools.clone()), Arc::new(NeverSessionManager::default()), config);
        let app = Router::new()
            .route_service("/mcp", mcp)
            .route(LINK_PATH, get(link).with_state((self.machines.clone(), stopping.clone())))
            .layer(middleware::from_fn(local_programs_only));
        self.machines.expect(&self.peers);
        for destination in self.peers {
            tokio::spawn(stopping.clone().run_until_cancelled_owned(self.machines.clone().keep_linked(destination)));
        }
        let left = CancellationToken::new();
        let ended = {
            let (left, operator) = (left.clone(), self.operator.clone());
            async move {
                stop.await;
                operator.leave().await;
                left.cancel();
            }
        };
        let server = axum::serve(self.listener, app).with_graceful_shutdown(ended).into_future();
        let hurry = async {
            left.cancelled().await;
            // Time to tell the client whose action was cut short. What is left after that has no end of its own.
            tokio::time::sleep(Duration::from_millis(500)).await;
            stopping.cancel();
            tokio::time::sleep(Duration::from_secs(2)).await;
        };
        tokio::select! {
            result = server => result,
            () = hurry => Ok(()),
        }
    }
}

/// A page open in a browser of this machine can send requests here too. The browser
/// tells: by `Origin`, or by the page's own name in `Host` if it has that name
/// lead to this machine.
async fn local_programs_only(request: Request, next: Next) -> Response {
    if is_from_a_web_page(request.headers()) {
        return (StatusCode::FORBIDDEN, "this server does not answer web pages\n").into_response();
    }
    next.run(request).await
}

fn is_from_a_web_page(headers: &HeaderMap) -> bool {
    let host = headers.get(HOST).and_then(|host| host.to_str().ok()).unwrap_or_default();
    let name = host
        .rsplit_once(':')
        .filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit()))
        .map_or(host, |(name, _)| name);
    headers.contains_key(ORIGIN) || !["127.0.0.1", "localhost", "[::1]"].contains(&name)
}

/// Another mcp-kvm asks for a conversation: see [`crate::peer`].
async fn link(
    State((machines, stopping)): State<(Arc<Machines>, CancellationToken)>,
    mut request: Request,
) -> Response {
    if request.headers().get(UPGRADE).is_none_or(|protocol| protocol != LINK_PROTOCOL) {
        return (StatusCode::UPGRADE_REQUIRED, [(UPGRADE, LINK_PROTOCOL)]).into_response();
    }
    let upgrade = hyper::upgrade::on(&mut request);
    tokio::spawn(stopping.run_until_cancelled_owned(async move {
        if let Ok(stream) = upgrade.await {
            machines.converse(TokioIo::new(stream), None).await;
        }
    }));
    (StatusCode::SWITCHING_PROTOCOLS, [(CONNECTION, "upgrade"), (UPGRADE, LINK_PROTOCOL)]).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_pages_are_told_apart() {
        let headers = |list: &[(&'static str, &'static str)]| {
            list.iter().map(|(name, value)| (name.parse().unwrap(), value.parse().unwrap())).collect::<HeaderMap>()
        };
        for host in ["127.0.0.1:8930", "localhost:8930", "[::1]:8930", "127.0.0.1", "localhost"] {
            assert!(!is_from_a_web_page(&headers(&[("host", host)])), "{host}");
        }
        assert!(is_from_a_web_page(&headers(&[("host", "127.0.0.1:8930"), ("origin", "https://example.com")])));
        assert!(is_from_a_web_page(&headers(&[("host", "127.0.0.1:8930"), ("origin", "null")])));
        for host in ["evil.example:8930", "127.0.0.1.evil.example", "localhost.evil.example:80", ""] {
            assert!(is_from_a_web_page(&headers(&[("host", host)])), "{host}");
        }
    }

    #[tokio::test]
    async fn the_network_is_refused() {
        for address in ["0.0.0.0:0", "192.168.1.10:0", "[::]:0"] {
            assert!(listen(address.parse().unwrap()).await.unwrap_err().contains("only listens on"), "{address}");
        }
        assert!(listen("127.0.0.1:0".parse().unwrap()).await.is_ok());
    }
}
