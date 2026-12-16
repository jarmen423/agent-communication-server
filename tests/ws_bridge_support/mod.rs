//! Shared by the WS bridge flood tests: an in-process bridge on port 0, and
//! the attacking and the legitimate client.

use futures_util::StreamExt;
use nats_hub::ws_bridge::{
    create_event_channel, serve_ws_bridge_with_limits, EventTx, WsBridgeConfig, WsBridgeLimits,
};
use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub const TOKEN: &str = "lockout-test-token";
/// The bridge's connection cap (`MAX_CONNECTIONS` in `src/ws_bridge/mod.rs`).
pub const BRIDGE_CONNECTIONS: usize = 256;
/// What the review's attack sends: blank lines, then an upgrade request
/// that never ends.
pub const BLANK_LINE_ATTACK: &[u8] = b"\r\n\r\nGET /ws HTTP/1.1\r\nUpgrade: websocket\r\n";
/// How long a legitimate client waits before the test calls it locked out.
pub const PROMPT: Duration = Duration::from_secs(5);

/// These tests open hundreds of sockets each: one at a time.
pub static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub struct Bridge {
    pub addr: SocketAddr,
    pub events: EventTx,
    pub static_dir: tempfile::TempDir,
}

/// A bridge with a token and a static root holding `index.html`.
pub async fn bridge(limits: WsBridgeLimits) -> Bridge {
    let needed = 1024;
    let soft = open_file_limit();
    assert!(
        soft >= needed,
        "these tests need `ulimit -n` of at least {needed}, and it is {soft}"
    );
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("index.html"), "<h1>viz</h1>").unwrap();
    let config = WsBridgeConfig {
        static_dir: Some(dir.path().to_path_buf()),
        nats_url: None,
        allowed_origins: vec![],
        token: Some(TOKEN.into()),
        identity: "human".into(),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let events = create_event_channel(16);
    let tx = events.clone();
    tokio::spawn(async move {
        let _ = serve_ws_bridge_with_limits(listener, tx, config, limits).await;
    });
    Bridge {
        addr,
        events,
        static_dir: dir,
    }
}

pub fn open_file_limit() -> u64 {
    let limits = std::fs::read_to_string(Path::new("/proc/self/limits")).unwrap();
    let line = limits
        .lines()
        .find(|l| l.starts_with("Max open files"))
        .unwrap();
    match line.split_whitespace().nth(3).unwrap() {
        "unlimited" => u64::MAX,
        soft => soft.parse().unwrap(),
    }
}

/// Connect and send `bytes`, then leave the socket open.
pub async fn hold(addr: SocketAddr, bytes: &[u8]) -> TcpStream {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(bytes).await.unwrap();
    s
}

/// What the server sent before it closed the connection, or `None` if the
/// connection is still open at `deadline`. Never writes.
pub async fn closed_by_server(s: &mut TcpStream, deadline: Instant) -> Option<Vec<u8>> {
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let left = deadline.checked_duration_since(Instant::now())?;
        match tokio::time::timeout(left, s.read(&mut buf)).await {
            Err(_) => return None,
            Ok(Ok(0)) | Ok(Err(_)) => return Some(got),
            Ok(Ok(n)) => got.extend_from_slice(&buf[..n]),
        }
    }
}

/// How many of `held` the server has closed by `deadline`, and how many of
/// those it answered with a 400 first.
pub async fn closed_count(held: &mut [TcpStream], deadline: Instant) -> (usize, usize) {
    let (mut closed, mut answered) = (0, 0);
    for s in held.iter_mut() {
        if let Some(reply) = closed_by_server(s, deadline).await {
            closed += 1;
            if reply.starts_with(b"HTTP/1.1 400 ") {
                answered += 1;
            }
        }
    }
    (closed, answered)
}

/// A legitimate static request: the status and body, or why there was none.
pub async fn get(addr: SocketAddr, path: &str) -> Result<(u16, Vec<u8>), String> {
    let exchange = async {
        let mut s = TcpStream::connect(addr).await.map_err(|e| e.to_string())?;
        s.write_all(format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        let mut reply = Vec::new();
        s.read_to_end(&mut reply).await.map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&reply).into_owned();
        let status = text
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .ok_or_else(|| format!("closed after {} bytes", reply.len()))?;
        let body = text.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
        Ok((status, body.as_bytes().to_vec()))
    };
    match tokio::time::timeout(PROMPT, exchange).await {
        Ok(result) => result,
        Err(_) => Err(format!("no answer in {PROMPT:?}")),
    }
}

pub type Session =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A legitimate WebSocket session, with the token.
pub async fn session(addr: SocketAddr) -> Result<Session, String> {
    let url = format!("ws://{addr}/ws?token={TOKEN}");
    match tokio::time::timeout(PROMPT, tokio_tungstenite::connect_async(url)).await {
        Ok(Ok((ws, _))) => Ok(ws),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!("no upgrade in {PROMPT:?}")),
    }
}

/// The bridge serves a page and a live session right now.
pub async fn assert_serves(bridge: &Bridge, when: &str) {
    let page = get(bridge.addr, "/index.html").await;
    assert_eq!(
        page,
        Ok((200, b"<h1>viz</h1>".to_vec())),
        "static page {when}"
    );
    let listening = bridge.events.receiver_count();
    let mut ws = session(bridge.addr)
        .await
        .unwrap_or_else(|e| panic!("WebSocket session {when}: {e}"));
    // The bridge answers the upgrade before it subscribes the session to
    // the feed: send the event once it has.
    let subscribed = Instant::now() + PROMPT;
    while bridge.events.receiver_count() <= listening {
        assert!(
            Instant::now() < subscribed,
            "session {when} never subscribed"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    bridge
        .events
        .send(format!("{{\"at\":\"{when}\"}}"))
        .unwrap();
    let event = tokio::time::timeout(PROMPT, ws.next()).await;
    let text = event.unwrap().unwrap().unwrap().into_text().unwrap();
    assert!(text.contains(when), "event {when}: {text}");
}
