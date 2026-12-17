//! WebSocket bridge — streams live NATS events to browser visualizers.
//!
//! hub-server spawns a WS listener on `--ws-addr` (e.g. 127.0.0.1:9191).
//! Each WS client gets a live feed of all `channel.>` envelopes as JSON.
//! Browser clients may also send control commands (message/stop/resume)
//! which are published onto the NATS bus via HubClient.
//!
//! The bridge is a privileged endpoint: it reads all bus traffic and can
//! publish commands that spawn workers. Hardening lives in four places —
//! an Origin allowlist and an optional `?token=` secret enforced during the
//! WS upgrade (see `ws.rs`), canonicalization + traversal checks on the
//! static file server (see `http.rs`), and one deadline, a strict request
//! head and a cap on every connection that has not been answered yet (see
//! `admission.rs`).

mod admission;
mod commands;
mod config;
mod http;
// Two lints clippy 1.100 reports in ws.rs (tungstenite's large handshake
// error type, a manual `contains`). ws.rs is being reworked on the
// enterprise-hardening branch, which fixes both in place; allowed here so
// `cargo clippy -D warnings` passes without touching the same lines.
#[allow(clippy::result_large_err, clippy::manual_contains)]
mod ws;

use anyhow::Result;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::RwLock;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::audit::{self, Fields, Reason};
use crate::HubClient;

/// Most bridge connections served at once (browser tabs, static requests).
/// Beyond it new connections are closed at once, so idle or slow clients
/// can't use up hub-server's file descriptors.
const MAX_CONNECTIONS: usize = 256;

/// How long a client may take to send its request head. The token is only
/// checked once the head is in, and the WebSocket handshake has no timeout
/// of its own, so without this an unauthenticated socket that sent nothing
/// (or half a request) stayed open forever.
const REQUEST_HEAD_TIMEOUT: Duration = Duration::from_secs(10);

pub use config::{
    check_ws_bind, default_allowed_origins, is_loopback_addr, normalize_origin, url_query_encode,
};
pub use http::resolve_static_path;

pub use admission::WsBridgeLimits;

/// Shared broadcast channel for envelope events (router → browsers).
pub type EventTx = tokio::sync::broadcast::Sender<String>;

/// Create a bounded broadcast channel for envelope events.
pub fn create_event_channel(capacity: usize) -> EventTx {
    tokio::sync::broadcast::channel(capacity).0
}

/// Configuration for the WS bridge.
pub struct WsBridgeConfig {
    /// Directory to serve static files from (visualizer HTML/JS/CSS).
    pub static_dir: Option<PathBuf>,
    /// NATS URL for browser → hub commands (message/stop/resume).
    /// None = read-only event feed.
    pub nats_url: Option<String>,
    /// `Origin` header values allowed on the WS upgrade (e.g.
    /// `http://127.0.0.1:9191`); entries are canonicalized with
    /// `normalize_origin` — case, trailing `/` and default ports don't matter.
    /// Requests carrying a different Origin are rejected with 403; requests
    /// with no Origin header are not checked (browsers always send one — use
    /// `token` to gate non-browser clients).
    pub allowed_origins: Vec<String>,
    /// Shared secret required as `?token=` on the WS upgrade URL.
    /// None = no token check (acceptable on loopback only).
    pub token: Option<String>,
    /// Identity the bridge connects and publishes as (`--ws-identity`).
    /// Must be a valid identity (`[A-Za-z0-9_-]+`); [`serve_ws_bridge`]
    /// refuses to start otherwise.
    pub identity: String,
}

/// Per-bridge state shared by every accepted connection.
struct BridgeState {
    event_tx: EventTx,
    /// Canonicalized static root; None disables static serving.
    static_root: Option<PathBuf>,
    /// One shared NATS client for all browser command channels, filled in
    /// by the retry loop once NATS is reachable.
    hub: RwLock<Option<Arc<HubClient>>>,
    /// `config.allowed_origins` put through `normalize_origin` once.
    allowed_origins: Vec<String>,
    token: Option<String>,
    identity: String,
    /// The connections that have not been answered yet, and their limits.
    admission: Arc<admission::Admission>,
}

/// Start the WebSocket bridge server on the given address.
///
/// - `event_tx`: broadcast sender that the router pushes JSON envelopes to
/// - `config`: static dir, NATS URL, Origin allowlist, token, identity
pub async fn start_ws_bridge(addr: &str, event_tx: EventTx, config: WsBridgeConfig) -> Result<()> {
    start_ws_bridge_until(addr, event_tx, config, CancellationToken::new()).await
}

/// Managed bridge: close the listener and all browser command intake on cancellation.
pub async fn start_ws_bridge_until(
    addr: &str,
    event_tx: EventTx,
    config: WsBridgeConfig,
    shutdown: CancellationToken,
) -> Result<()> {
    let listener = TcpListener::bind(addr).await?;
    info!("WS bridge listening on http://{addr}");
    serve_ws_bridge_until(
        listener,
        event_tx,
        config,
        WsBridgeLimits::default(),
        shutdown,
    )
    .await
}

/// Serve the WS bridge on an already-bound listener.
///
/// Callers bind `TcpListener::bind("127.0.0.1:0")` in tests to learn the port
/// before serving; `start_ws_bridge` is the usual entry point.
pub async fn serve_ws_bridge(
    listener: TcpListener,
    event_tx: EventTx,
    config: WsBridgeConfig,
) -> Result<()> {
    serve_ws_bridge_with_limits(listener, event_tx, config, WsBridgeLimits::default()).await
}

/// [`serve_ws_bridge`] with other limits on unanswered connections than the
/// defaults hub-server runs with (tests use short deadlines).
pub async fn serve_ws_bridge_with_limits(
    listener: TcpListener,
    event_tx: EventTx,
    config: WsBridgeConfig,
    limits: WsBridgeLimits,
) -> Result<()> {
    serve_ws_bridge_until(listener, event_tx, config, limits, CancellationToken::new()).await
}

async fn serve_ws_bridge_until(
    listener: TcpListener,
    event_tx: EventTx,
    config: WsBridgeConfig,
    limits: WsBridgeLimits,
    shutdown: CancellationToken,
) -> Result<()> {
    crate::protocol::require_valid_identity(&config.identity)?;
    let static_root = match &config.static_dir {
        Some(dir) => match dir.canonicalize() {
            Ok(canon) => Some(canon),
            Err(e) => {
                warn!(
                    "--static-dir {} cannot be resolved ({e}); static serving disabled",
                    dir.display()
                );
                None
            }
        },
        None => None,
    };

    let state = Arc::new(BridgeState {
        event_tx,
        static_root,
        hub: RwLock::new(None),
        allowed_origins: config
            .allowed_origins
            .iter()
            .map(|o| normalize_origin(o))
            .collect(),
        token: config.token,
        identity: config.identity,
        admission: admission::Admission::new(limits),
    });

    let mut tasks = JoinSet::new();

    // One NATS connection shared by all browser tabs, established in the
    // background with retries so the bridge can serve while NATS is down.
    if let Some(url) = config.nats_url.clone() {
        let st = state.clone();
        let identity = state.identity.clone();
        tasks.spawn(async move {
            let mut backoff = Duration::from_millis(500);
            loop {
                // Connect as the configured `--ws-identity` so bound sends
                // (`hub.pub.<identity>.>`) carry the identity the bridge
                // stamps; the router rewrites `meta.from` from the subject.
                match HubClient::connect(&url, identity.as_str()).await {
                    Ok(c) => {
                        *st.hub.write().await = Some(Arc::new(c));
                        info!("WS bridge connected shared HubClient for commands");
                        break;
                    }
                    Err(e) => {
                        warn!("WS bridge could not connect HubClient for commands: {e}; retrying in {backoff:?}");
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                    }
                }
            }
        });
    }

    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        let accepted = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            _ = tasks.join_next(), if !tasks.is_empty() => continue,
            accepted = admission::accept(&listener, &state.admission) => accepted,
        };
        let (conn, peer_addr) = match accepted {
            Ok(s) => s,
            Err(e) => {
                warn!("WS accept error: {e}");
                // Out of file descriptors keeps failing: don't spin on it.
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            debug!("WS bridge at {MAX_CONNECTIONS} connections, closing {peer_addr}");
            continue;
        };

        let st = state.clone();
        tasks.spawn(async move {
            if let Err(e) = admit_connection(conn, st, peer_addr).await {
                debug!("WS connection from {peer_addr} ended: {e}");
            }
            drop(slot);
        });
    }
    drop(listener);
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    if let Some(hub) = state.hub.write().await.take() {
        hub.drain().await?;
    }
    Ok(())
}

/// True when a request targets the WebSocket endpoint. Only the exact
/// `/ws` path (query string ignored) counts, plus an `Upgrade: websocket`
/// request to a path that does not name a static file — so a static asset
/// whose path merely contains `/ws` (e.g. the visualizer's `js/ws.js`
/// module) is still served as a file.
fn is_websocket_request(path: &str, has_upgrade_header: bool) -> bool {
    let path_part = path.split(['?', '#']).next().unwrap_or(path);
    if path_part == "/ws" {
        return true;
    }
    let last_segment = path_part.rsplit('/').next().unwrap_or(path_part);
    has_upgrade_header && !last_segment.contains('.')
}

/// Serve one accepted connection under its ticket (see `admission.rs`).
///
/// The request head is waited for first, without reading it: complete,
/// well-formed and within the size limit before the handshake deadline, or
/// the connection is closed. Only then is the request routed, so nothing
/// after this point waits for the client's head again. A connection the
/// bridge gives up on is audited as `ws_handshake`.
async fn admit_connection(
    conn: admission::Accepted,
    state: Arc<BridgeState>,
    peer: std::net::SocketAddr,
) -> Result<()> {
    let served = async {
        let (stream, ticket) = conn.request_head().await?;
        handle_connection(ticket, stream, state, peer).await
    }
    .await;
    if let Err(e) = &served {
        if let Some(refusal) = e.downcast_ref::<admission::Refusal>() {
            audit::emit(
                Reason::WsHandshake,
                Fields {
                    client_ip: Some(&peer.ip().to_string()),
                    detail: Some(refusal.as_str()),
                    ..Default::default()
                },
            );
        }
    }
    served
}

/// Route a connection whose request head is waiting, complete, in the
/// socket: the peek below returns at once.
async fn handle_connection(
    ticket: admission::Ticket,
    stream: TcpStream,
    state: Arc<BridgeState>,
    peer: std::net::SocketAddr,
) -> Result<()> {
    let mut peek_buf = [0u8; 4096];
    let n = peek_request_head(&stream, &mut peek_buf, REQUEST_HEAD_TIMEOUT).await?;
    let request = String::from_utf8_lossy(&peek_buf[..n]);

    let has_upgrade =
        request.contains("Upgrade: websocket") || request.contains("upgrade: websocket");

    let path = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/");

    if is_websocket_request(path, has_upgrade) {
        ws::handle_websocket(stream, state, peer, ticket).await
    } else {
        ticket
            .response(http::handle_http(stream, path, &state))
            .await?
    }
}

/// Peek (without consuming) until the request head is complete (`\r\n\r\n`)
/// or `buf` is full; an error if that takes longer than `limit` or the peer
/// closes first.
async fn peek_request_head(stream: &TcpStream, buf: &mut [u8], limit: Duration) -> Result<usize> {
    tokio::time::timeout(limit, async {
        loop {
            let n = stream.peek(buf).await?;
            if n == 0 {
                anyhow::bail!("connection closed before a request");
            }
            if n == buf.len() || buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                return Ok(n);
            }
            // Peeked data stays readable, so wait a little before looking again.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("no complete request head within {limit:?}"))?
}

#[cfg(test)]
mod tests {
    use super::is_websocket_request;

    #[tokio::test]
    async fn request_heads_must_arrive_in_time() {
        use tokio::io::AsyncWriteExt;
        // Regression: the bridge waited forever for an unauthenticated
        // client's first bytes, and the handshake for the rest of its head.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let limit = std::time::Duration::from_millis(300);
        let mut buf = [0u8; 4096];

        for partial in [&b""[..], &b"GET /ws HTTP/1.1\r\nHost: x\r\n"[..]] {
            let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
            client.write_all(partial).await.unwrap();
            let (server, _) = listener.accept().await.unwrap();
            let started = std::time::Instant::now();
            assert!(super::peek_request_head(&server, &mut buf, limit)
                .await
                .is_err());
            assert!(started.elapsed() < std::time::Duration::from_secs(5));
        }

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let head = b"GET /ws HTTP/1.1\r\nHost: x\r\n\r\n";
        client.write_all(head).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let n = super::peek_request_head(&server, &mut buf, limit)
            .await
            .unwrap();
        assert_eq!(&buf[..n], &head[..]);
    }

    #[test]
    fn websocket_path_classification() {
        assert!(is_websocket_request("/ws", false));
        assert!(is_websocket_request("/ws?token=abc", false));
        // Static assets containing "/ws" are files, not upgrades.
        assert!(!is_websocket_request("/js/ws.js", false));
        assert!(!is_websocket_request("/js/ws.js", true));
        assert!(!is_websocket_request("/index.html", true));
        assert!(!is_websocket_request("/", false));
        // A bare upgrade to a non-file path still counts.
        assert!(is_websocket_request("/", true));
    }
}
