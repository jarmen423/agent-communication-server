//! Hostile envelopes against a real `hub-server --durable`: nothing a sender
//! puts in a subject or an envelope may cost hub-server its NATS connection
//! or leave a message stuck on the shared router consumer.
//!
//! Uses a private nats-server with its monitoring port open, so the test can
//! read why connections were closed (`/connz?state=closed`). Before the fixes
//! this test pins, a DM to a 5 KB `meta.to` made the router publish a subject
//! longer than NATS's 4096-byte control line (nats-server closed hub-server's
//! connection, "Maximum Control Line Exceeded", again on every redelivery),
//! and a legacy send whose `meta.channel` held a space was NAKed forever.
//! Run via scripts/dev/with_stack.sh.
#![cfg(all(unix, feature = "storage-surreal"))]

mod delivery_support;

use std::time::Duration;

use delivery_support::{free_port, stop, unique, wait_routing, DurableStack, STACK_LOCK};
use nats_hub::delivery::config::{DEFAULT_INGRESS_STREAM, DEFAULT_ROUTER_CONSUMER};
use nats_hub::{Envelope, MessageKind};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// GET `path` from the nats-server monitoring port; the response body.
async fn monitor(port: u16, path: &str) -> String {
    let mut conn = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("monitoring port");
    conn.write_all(format!("GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut response = String::new();
    conn.read_to_string(&mut response).await.unwrap();
    response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_string())
        .unwrap_or_default()
}

async fn ack_pending(js: &async_nats::jetstream::Context) -> u64 {
    let mut consumer: async_nats::jetstream::consumer::PullConsumer = js
        .get_consumer_from_stream(DEFAULT_ROUTER_CONSUMER, DEFAULT_INGRESS_STREAM)
        .await
        .expect("router consumer");
    let info = consumer.info().await.expect("consumer info");
    info.num_ack_pending as u64 + info.num_pending
}

#[tokio::test]
async fn hostile_envelopes_neither_drop_hub_connection_nor_wedge_router() {
    if std::env::var_os("NATS_URL").is_none() {
        eprintln!("Skipping: run with scripts/dev/with_stack.sh");
        return;
    }
    let _guard = STACK_LOCK.lock().await;
    let (port, http) = (free_port(), free_port());
    let dir = tempfile::tempdir().unwrap();
    let conf = dir.path().join("nats.conf");
    std::fs::write(
        &conf,
        format!(
            "listen: \"127.0.0.1:{port}\"\nhttp: \"127.0.0.1:{http}\"\njetstream {{ store_dir: {:?} }}\n",
            dir.path().join("js")
        ),
    )
    .unwrap();
    let Some(stack) = DurableStack::with_config(&conf, port).await else {
        eprintln!("Skipping: no nats-server (make setup)");
        return;
    };
    let hub = stack.durable_hub().await;
    let raw = async_nats::connect(&stack.url).await.unwrap();
    let mallory = unique("mallory");
    let send = |subject: String, env: &Envelope| {
        let raw = raw.clone();
        let bytes = env.to_json_bytes().unwrap();
        async move { raw.publish(subject, bytes.into()).await.unwrap() }
    };

    // A DM to a 5 KB identity: `channel.inbox.<5 KB>` overflowed the line.
    let dm = Envelope::new(&mallory, "chat", MessageKind::Message, json!({})).to("x".repeat(5000));
    send(format!("hub.pub.{mallory}.chat"), &dm).await;
    // Wildcard and control bytes in a bound channel token.
    let plain = Envelope::new(&mallory, "chat", MessageKind::Message, json!({}));
    for channel in ["*", "task.>", "a\u{1}b"] {
        send(format!("hub.pub.{mallory}.{channel}"), &plain).await;
    }
    // A legacy send whose `meta.channel` NATS can't publish (dropped earlier
    // anyway when the stack enforces bound identity).
    let legacy = Envelope::new(&mallory, "a b", MessageKind::Message, json!({}));
    send("hub.send.chat".to_string(), &legacy).await;
    raw.flush().await.unwrap();

    // The router keeps routing, and nothing it pulled stays unacked.
    wait_routing(&stack.url).await;
    let js = async_nats::jetstream::new(raw.clone());
    let mut pending = u64::MAX;
    for _ in 0..50 {
        pending = ack_pending(&js).await;
        if pending == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        pending, 0,
        "hostile envelopes left stuck on the router consumer"
    );

    // hub-server never lost a connection to an over-long protocol line.
    let closed = monitor(http, "/connz?state=closed&limit=1024").await;
    assert!(
        !closed.to_ascii_lowercase().contains("control line"),
        "nats-server closed a connection for an over-long line: {closed}"
    );
    stop(hub).await;
}
