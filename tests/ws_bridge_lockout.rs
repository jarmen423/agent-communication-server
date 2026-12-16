//! WS bridge admission: clients that have not been answered yet can't lock
//! the bridge, whatever they send or don't send (review R2).
//!
//! The attack these reproduce: the bridge serves at most 256 connections,
//! and a connection that sent `\r\n\r\n` followed by half an upgrade request
//! was held with no deadline. 256 such sockets, which need no token, took
//! every place, and every other client was closed on arrival until the
//! attacker let go.
//!
//! Each test runs an in-process bridge on port 0 and attacks it over real
//! sockets, with a legitimate client connecting while the attack is on.
//! Linux only: they rely on its socket buffer sizes and need about 600 file
//! descriptors, more than macOS gives a process by default. CI runs the
//! server's suite on Linux.
#![cfg(target_os = "linux")]

mod ws_bridge_support;

use nats_hub::ws_bridge::WsBridgeLimits;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpSocket;
use ws_bridge_support::*;

// ── R2: the blank-line lockout ──────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blank_line_flood_cannot_lock_the_bridge() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let bridge = bridge(WsBridgeLimits::default()).await;
    assert_serves(&bridge, "before the attack").await;

    // More sockets than the bridge has places, none with a token, all held.
    let started = Instant::now();
    let mut held = Vec::new();
    for _ in 0..BRIDGE_CONNECTIONS + 64 {
        held.push(hold(bridge.addr, BLANK_LINE_ATTACK).await);
    }

    // The attacker has closed nothing, and legitimate clients get in.
    assert_serves(&bridge, "during the attack").await;

    // Every attacking socket is closed by the bridge, long before the 10 s
    // handshake deadline: a request can't start with a blank line.
    let (closed, answered) = closed_count(&mut held, started + PROMPT).await;
    println!(
        "blank-line flood: {closed}/{} sockets closed by the bridge within {:?} \
         ({answered} answered 400, the rest evicted)",
        held.len(),
        started.elapsed()
    );
    assert_eq!(closed, held.len(), "attack sockets still held open");
    // (Under load some may be evicted before they are read; most are told.)
    assert!(answered > 0, "none of them was told why");
    drop(held);

    // Nothing leaked: every place is free again, and the cap still holds.
    let mut sessions = Vec::new();
    for n in 0..BRIDGE_CONNECTIONS {
        let ws = session(bridge.addr).await;
        sessions.push(ws.unwrap_or_else(|e| panic!("session {n} after the attack: {e}")));
    }
    let extra = session(bridge.addr).await;
    assert!(
        extra.is_err(),
        "the bridge serves {BRIDGE_CONNECTIONS} connections at once"
    );
    // A full bridge is full of clients that passed the token check, which
    // is the only way left to fill it. Two leave: a page and a session fit.
    sessions.truncate(BRIDGE_CONNECTIONS - 2);
    let freed = Instant::now() + PROMPT;
    while get(bridge.addr, "/index.html").await.is_err() {
        assert!(
            Instant::now() < freed,
            "places of closed sessions not freed"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_serves(&bridge, "after two sessions left").await;
}

// ── Slowloris: silent, partial and byte-at-a-time heads ─────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_and_silent_clients_are_cut_off_at_one_deadline_and_lock_nobody_out() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let handshake_timeout = Duration::from_millis(1500);
    let bridge = bridge(WsBridgeLimits {
        handshake_timeout,
        ..Default::default()
    })
    .await;

    // A third each: nothing at all, half a head, and a valid upgrade sent
    // one byte every 100 ms (which would take 20 s to finish).
    let upgrade = format!(
        "GET /ws?token={TOKEN} HTTP/1.1\r\nHost: {}\r\nConnection: Upgrade\r\n\
         Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        bridge.addr
    )
    .into_bytes();
    let started = Instant::now();
    let mut held = Vec::new();
    let mut trickled = Vec::new();
    for n in 0..BRIDGE_CONNECTIONS + 44 {
        match n % 3 {
            0 => held.push(hold(bridge.addr, b"").await),
            1 => held.push(hold(bridge.addr, b"GET /ws HTTP/1.1\r\nHost: x\r\n").await),
            _ => {
                let (read, write) = hold(bridge.addr, b"G").await.into_split();
                trickled.push((read, write));
            }
        }
    }
    let (mut trickle_reads, mut trickle_writes): (Vec<_>, Vec<_>) = trickled.into_iter().unzip();
    let trickle = tokio::spawn(async move {
        for byte in upgrade[1..].chunks(1) {
            tokio::time::sleep(Duration::from_millis(100)).await;
            for w in trickle_writes.iter_mut() {
                let _ = w.write_all(byte).await;
            }
        }
    });

    // While every one of them is still connected and sending:
    assert_serves(&bridge, "at the start of the slow attack").await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_serves(&bridge, "in the middle of the slow attack").await;

    // All of them are gone shortly after the deadline, counted from their
    // accept. The trickling ones sent a byte every 100 ms until then: new
    // bytes don't restart the clock.
    let deadline = started + handshake_timeout + PROMPT;
    let mut closed = closed_count(&mut held, deadline).await.0;
    for read in trickle_reads.iter_mut() {
        let mut buf = [0u8; 64];
        let left = deadline.saturating_duration_since(Instant::now());
        if let Ok(Ok(0) | Err(_)) = tokio::time::timeout(left, read.read(&mut buf)).await {
            closed += 1;
        }
    }
    let total = held.len() + trickle_reads.len();
    println!(
        "slow attack: {closed}/{total} sockets closed by the bridge {:?} after the first connect \
         (handshake deadline {handshake_timeout:?})",
        started.elapsed()
    );
    assert_eq!(
        closed, total,
        "slow sockets outlived the handshake deadline"
    );
    trickle.abort();
    assert_serves(&bridge, "after the slow attack").await;
}

#[tokio::test]
async fn a_slow_but_honest_client_is_still_served() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let bridge = bridge(WsBridgeLimits {
        handshake_timeout: Duration::from_secs(3),
        ..Default::default()
    })
    .await;
    // A request that arrives in three pieces over 600 ms.
    let mut s = hold(bridge.addr, b"GET /index").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    s.write_all(b".html HTTP/1.1\r\nHost: x").await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    s.write_all(b"\r\n\r\n").await.unwrap();
    let reply = closed_by_server(&mut s, Instant::now() + PROMPT).await;
    let reply = String::from_utf8(reply.expect("an answer")).unwrap();
    assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"), "{reply}");
    assert!(reply.ends_with("<h1>viz</h1>"), "{reply}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flood_from_one_address_evicts_its_own_connections_not_a_slow_client() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let bridge = bridge(WsBridgeLimits::default()).await;

    // A client on a slow link: the first half of its request is in.
    let mut slow = hold(bridge.addr, b"GET /index.html HTTP/1.1\r\nHost").await;

    // Then another address (127.0.0.2: all of 127/8 is this machine) opens
    // three times as many connections as may be unanswered, all valid so
    // far, all held open.
    let mut flood = Vec::new();
    for _ in 0..192 {
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.2:0".parse().unwrap()).unwrap();
        let mut s = socket.connect(bridge.addr).await.unwrap();
        s.write_all(b"GET /ws HTTP/1.1\r\nHost: x\r\n")
            .await
            .unwrap();
        flood.push(s);
    }

    // The slow client was the oldest unanswered connection throughout, and
    // it still has its place: the flood made room out of its own.
    tokio::time::sleep(Duration::from_millis(300)).await;
    slow.write_all(b": x\r\n\r\n").await.unwrap();
    let reply = closed_by_server(&mut slow, Instant::now() + PROMPT).await;
    let reply = String::from_utf8(reply.expect("an answer")).unwrap();
    assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"), "{reply:?}");
    assert!(reply.ends_with("<h1>viz</h1>"), "{reply:?}");

    // All but the newest 64 of the flood were closed, long before their
    // 10 s deadline: for each other, not for the slow client.
    let (closed, _) = closed_count(&mut flood, Instant::now() + PROMPT).await;
    assert!(
        (128..192).contains(&closed),
        "{closed} of 192 flood sockets closed"
    );
}

// ── Clients that never read their response ──────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clients_that_never_read_a_static_response_are_cut_off_too() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let response_timeout = Duration::from_millis(1500);
    let bridge = bridge(WsBridgeLimits {
        response_timeout,
        max_unfinished: 4,
        ..Default::default()
    })
    .await;
    // Four times what Linux lets a send buffer grow to by default (4 MiB),
    // so the response can't just be parked in the kernel.
    const BIG: usize = 16 << 20;
    std::fs::write(bridge.static_dir.path().join("big.bin"), vec![b'x'; BIG]).unwrap();

    // A complete request for that file, from a client with a tiny receive
    // buffer that never reads: the response can't be written.
    let request = format!("GET /big.bin HTTP/1.1\r\nHost: {}\r\n\r\n", bridge.addr);
    let started = Instant::now();
    let mut held = Vec::new();
    for _ in 0..6 {
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        let mut s = socket.connect(bridge.addr).await.unwrap();
        s.write_all(request.as_bytes()).await.unwrap();
        held.push(s);
    }
    assert_serves(&bridge, "while responses are stuck").await;

    // Only now do the clients read. What they get is what fitted in the
    // socket buffers, far short of the file, and then the end.
    tokio::time::sleep(response_timeout + Duration::from_millis(500)).await;
    for s in held.iter_mut() {
        let reply = closed_by_server(s, started + response_timeout + PROMPT).await;
        let reply = reply.expect("a stuck response is closed at the response deadline");
        assert!(reply.len() < BIG, "the whole file arrived");
    }
    assert_serves(&bridge, "after the stuck responses").await;
}

// ── Malformed and oversized heads ───────────────────────────────

#[tokio::test]
async fn malformed_and_oversized_heads_are_answered_and_closed_at_once() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let bridge = bridge(WsBridgeLimits::default()).await;
    let mut oversized = b"GET /ws HTTP/1.1\r\nX-Pad: ".to_vec();
    oversized.resize(17 * 1024, b'a');

    for (what, bytes, status) in [
        ("one blank line", &b"\r\n"[..], "400"),
        ("the review's attack", BLANK_LINE_ATTACK, "400"),
        (
            "eight blank lines",
            b"\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n",
            "400",
        ),
        (
            "bare line feeds",
            b"\n\nGET /ws HTTP/1.1\nUpgrade: websocket\n",
            "400",
        ),
        ("a single space", b" ", "400"),
        (
            "a TLS hello",
            b"\x16\x03\x01\x02\x00\x01\x00\x01\xfc\x03\x03",
            "400",
        ),
        (
            "a bare line feed in a header",
            b"GET /ws HTTP/1.1\r\nX: a\nb\r\n\r\n",
            "400",
        ),
        ("a head with no end in 16 KiB", &oversized[..], "431"),
    ] {
        // The client stays connected and never sends another byte.
        let started = Instant::now();
        let mut s = hold(bridge.addr, bytes).await;
        let reply = closed_by_server(&mut s, started + PROMPT).await;
        let reply = reply.unwrap_or_else(|| panic!("{what}: still open after {PROMPT:?}"));
        let reply = String::from_utf8_lossy(&reply);
        assert!(
            reply.starts_with(&format!("HTTP/1.1 {status} ")),
            "{what}: {reply}"
        );
    }

    // A head that is merely big (a browser with many cookies for
    // `localhost`) is served, page and session alike.
    let cookie = "c=".to_string() + &"v".repeat(12 * 1024);
    let page = format!("GET /index.html HTTP/1.1\r\nHost: x\r\nCookie: {cookie}\r\n\r\n");
    let mut s = hold(bridge.addr, page.as_bytes()).await;
    let reply = closed_by_server(&mut s, Instant::now() + PROMPT)
        .await
        .unwrap();
    assert!(reply.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert!(reply.ends_with(b"<h1>viz</h1>"));

    let upgrade = format!(
        "GET /ws?token={TOKEN} HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\n\
         Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\nCookie: {cookie}\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    );
    let mut s = hold(bridge.addr, upgrade.as_bytes()).await;
    let mut reply = [0u8; 12];
    tokio::time::timeout(PROMPT, s.read_exact(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&reply, b"HTTP/1.1 101");
}
