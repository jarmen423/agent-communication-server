//! Unit tests for the router core (no NATS server needed).

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use super::mirror::{MirrorOp, StorageMirror};
use super::RouterCore;
use crate::protocol::{Envelope, MessageKind};
use crate::storage::{HistoryQuery, Storage};
use crate::{MetricsCollector, SurrealStorage};

fn bytes(env: &Envelope) -> Vec<u8> {
    env.to_json_bytes().unwrap()
}

fn register_payload(identity: &str, caps: &[&str]) -> Vec<u8> {
    bytes(&Envelope::new(
        identity,
        "hub.register",
        MessageKind::Control,
        json!({"identity": identity, "capabilities": caps}),
    ))
}

fn presence_payload(identity: &str) -> Vec<u8> {
    bytes(&Envelope::new(
        identity,
        "hub.presence",
        MessageKind::Status,
        json!({"identity": identity}),
    ))
}

async fn memory_storage() -> Arc<dyn Storage> {
    let s = SurrealStorage::connect_memory().await.unwrap();
    s.migrate().await.unwrap();
    Arc::new(s)
}

#[tokio::test]
async fn heartbeat_preserves_capabilities() {
    let core = RouterCore::new();
    core.on_register("hub.register", &register_payload("w1", &["code", "review"]))
        .await;
    core.on_presence("hub.presence", &presence_payload("w1"))
        .await;
    core.on_presence("hub.presence", &presence_payload("w1"))
        .await;

    let agents = core.registry.list().await;
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].capabilities, vec!["code", "review"]);
    assert_eq!(
        core.registry
            .find_by_capability(&["code".into()])
            .await
            .len(),
        1
    );
}

#[tokio::test]
async fn heartbeat_from_unknown_agent_adds_it_without_caps() {
    let core = RouterCore::new();
    core.on_presence("hub.presence", &presence_payload("ghost"))
        .await;
    let agents = core.registry.list().await;
    assert_eq!(agents.len(), 1);
    assert!(agents[0].capabilities.is_empty());
}

#[tokio::test]
async fn reregistration_dedupes_and_replaces_routing_entries() {
    let core = RouterCore::new();
    core.on_register("hub.register", &register_payload("w1", &["code", "code"]))
        .await;
    core.on_register("hub.register", &register_payload("w1", &["code"]))
        .await;
    assert_eq!(core.routing.subscribers("code").await, vec!["w1"]);

    // New capability set replaces the old one.
    core.on_register("hub.register", &register_payload("w1", &["review"]))
        .await;
    assert!(core.routing.subscribers("code").await.is_empty());
    assert_eq!(core.routing.subscribers("review").await, vec!["w1"]);
}

#[tokio::test]
async fn on_send_routes_dm_and_broadcast() {
    let core = RouterCore::new();
    let dm = Envelope::new("a", "tasks", MessageKind::Message, json!({})).to("b");
    let (dest, _, _) = core.on_send("hub.send.tasks", &bytes(&dm)).unwrap();
    assert_eq!(dest, "channel.inbox.b");

    let bc = Envelope::new("a", "tasks", MessageKind::Message, json!({}));
    let (dest, _, _) = core.on_send("hub.send.tasks", &bytes(&bc)).unwrap();
    assert_eq!(dest, "channel.tasks");

    assert!(core.on_send("hub.send.tasks", b"not json").is_none());
}

#[tokio::test]
async fn mirror_overflow_drops_and_counts() {
    let metrics = Arc::new(MetricsCollector::default());
    let mirror = StorageMirror::new(memory_storage().await, 2, Some(metrics.clone()));

    // Writer not started: the queue holds 2, the rest are dropped.
    let mut accepted = 0;
    for i in 0..5 {
        let env = Envelope::new("a", "c", MessageKind::Message, json!({ "i": i }));
        if mirror.enqueue(MirrorOp::Envelope(Box::new(env))) {
            accepted += 1;
        }
    }
    assert_eq!(accepted, 2);
    assert_eq!(mirror.dropped(), 3);
    assert_eq!(metrics.mirror_dropped(), 3);
    assert!(metrics
        .render_prometheus()
        .contains("natshub_storage_mirror_dropped_total 3"));
}

#[tokio::test]
async fn mirror_writer_persists_in_order() {
    let storage = memory_storage().await;
    let core = RouterCore::new();
    let _ = core
        .mirror
        .set(StorageMirror::new(storage.clone(), 64, None));
    core.mirror.get().unwrap().start().await;

    core.on_register("hub.register", &register_payload("w1", &["code"]))
        .await;
    core.on_presence("hub.presence", &presence_payload("w1"))
        .await;
    for i in 0..10 {
        let env = Envelope::new("w1", "mirror.test", MessageKind::Message, json!({ "i": i }));
        let (_, env, _) = core.on_send("hub.send.mirror.test", &bytes(&env)).unwrap();
        core.mirror_envelope(env);
    }

    // Single writer drains asynchronously; poll until it catches up.
    let q = HistoryQuery::new().channel("mirror.test");
    let mut stored = 0;
    for _ in 0..100 {
        stored = storage.query_history(&q).await.unwrap().len();
        if stored == 10 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(stored, 10);

    // Heartbeat (touch) after register kept the persisted capabilities.
    let agent = storage.get_agent("w1").await.unwrap().unwrap();
    assert_eq!(agent.capabilities, vec!["code"]);
}

#[tokio::test]
async fn mirror_shutdown_flushes_accepted_writes_and_closes_input() {
    let storage = memory_storage().await;
    let metrics = Arc::new(MetricsCollector::default());
    let mirror = StorageMirror::new(storage.clone(), 64, Some(metrics.clone()));
    for i in 0..64 {
        assert!(mirror.enqueue(MirrorOp::Envelope(Box::new(Envelope::new(
            "a",
            "shutdown.test",
            MessageKind::Message,
            json!({"i": i}),
        )))));
    }
    assert_eq!(
        metrics
            .storage_mirror_pending
            .load(std::sync::atomic::Ordering::Relaxed),
        64
    );
    mirror.start().await;
    tokio::time::timeout(Duration::from_secs(5), mirror.drain())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        storage
            .query_history(&HistoryQuery::new().channel("shutdown.test"))
            .await
            .unwrap()
            .len(),
        64
    );
    assert_eq!(
        metrics
            .storage_mirror_pending
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    assert!(!mirror.enqueue(MirrorOp::Touch("late".into())));
    assert_eq!(mirror.dropped(), 1);
    assert_eq!(
        metrics
            .storage_mirror_pending
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
}

// ── Identity binding (iteration-2 T1) ──────────────────────────────

#[tokio::test]
async fn bound_subject_overwrites_meta_from_and_rebytes() {
    let core = RouterCore::new();
    let mut env = Envelope::new("mallory", "chat", MessageKind::Message, json!({"t": 1})).to("bob");
    // forged claim in the body; subject says alice
    env.meta.from = "mallory".into();
    let original = bytes(&env);

    let (dest, routed, publish) = core
        .on_send("hub.pub.alice.chat", &original)
        .expect("bound subject should route");
    assert_eq!(dest, "channel.inbox.bob");
    assert_eq!(routed.meta.from, "alice", "subject identity must win");
    // downstream consumers get the rewritten bytes, not the forged original
    let on_wire = Envelope::from_json_bytes(&publish).unwrap();
    assert_eq!(on_wire.meta.from, "alice");
    assert_ne!(publish, original, "publish bytes must be re-serialized");
}

#[tokio::test]
async fn bound_subject_invalid_identity_drops() {
    let core = RouterCore::new();
    let env = Envelope::new("alice", "chat", MessageKind::Message, json!({}));
    // identity token present but not [A-Za-z0-9_-]+
    assert!(core.on_send("hub.pub.a b.chat", &bytes(&env)).is_none());
    assert!(core.on_send("hub.pub.a*.chat", &bytes(&env)).is_none());
    assert!(core.on_send("hub.pub..chat", &bytes(&env)).is_none());
    // multi-token channel is legal: identity 'a', channel 'b.chat'
    assert!(core.on_send("hub.pub.a.b.chat", &bytes(&env)).is_some());
}

#[tokio::test]
async fn legacy_subject_passthrough_in_permissive_mode() {
    let core = RouterCore::new();
    let env = Envelope::new("self-asserted", "chat", MessageKind::Message, json!({}));
    let payload = bytes(&env);
    let (dest, routed, publish) = core.on_send("hub.send.chat", &payload).unwrap();
    assert_eq!(dest, "channel.chat");
    assert_eq!(routed.meta.from, "self-asserted", "compat: from untouched");
    let on_wire = Envelope::from_json_bytes(&publish).unwrap();
    assert_eq!(on_wire.meta.from, "self-asserted");
    assert_eq!(on_wire.meta.id, env.meta.id);
    assert_eq!(on_wire.payload, env.payload);
}

#[tokio::test]
async fn require_bound_drops_legacy_subjects() {
    let mut core = RouterCore::new();
    core.require_bound = true;

    let env = Envelope::new("alice", "chat", MessageKind::Message, json!({}));
    assert!(
        core.on_send("hub.send.chat", &bytes(&env)).is_none(),
        "legacy hub.send must drop under require-bound"
    );
    assert!(
        core.on_send("hub.pub.alice.chat", &bytes(&env)).is_some(),
        "bound subject still routes under require-bound"
    );

    // register/presence on legacy subjects are dropped; bound ones land
    core.on_register("hub.register", &register_payload("w-legacy", &["code"]))
        .await;
    assert!(!has(&core, "w-legacy").await);
    core.on_register(
        "hub.register.w-bound",
        &register_payload("w-legacy", &["code"]),
    )
    .await;
    // subject identity wins over payload.identity
    assert!(has(&core, "w-bound").await);
    assert!(!has(&core, "w-legacy").await);

    core.on_presence("hub.presence", &presence_payload("p-legacy"))
        .await;
    assert!(!has(&core, "p-legacy").await);
    core.on_presence("hub.presence.p-bound", &presence_payload("p-legacy"))
        .await;
    assert!(has(&core, "p-bound").await);
}

#[tokio::test]
async fn bound_register_overrides_payload_identity() {
    let core = RouterCore::new();
    // payload claims 'mallory' but the subject binds 'alice'
    core.on_register("hub.register.alice", &register_payload("mallory", &["x"]))
        .await;
    assert!(has(&core, "alice").await);
    assert!(!has(&core, "mallory").await);
}

async fn has(core: &RouterCore, identity: &str) -> bool {
    core.registry
        .list()
        .await
        .iter()
        .any(|a| a.identity == identity)
}

// ── Router hygiene (hardening H1) ──────────────────────────────────

#[tokio::test]
async fn invalid_meta_to_is_dropped() {
    let core = RouterCore::new();
    for bad in ["", "a.b", "*", ">", "bob smith", "inbox.bob"] {
        let env = Envelope::new("alice", "chat", MessageKind::Message, json!({})).to(bad);
        assert!(
            core.on_send("hub.pub.alice.chat", &bytes(&env)).is_none(),
            "meta.to {bad:?} must be dropped (bound)"
        );
        assert!(
            core.on_send("hub.send.chat", &bytes(&env)).is_none(),
            "meta.to {bad:?} must be dropped (legacy)"
        );
    }
    let ok = Envelope::new("alice", "chat", MessageKind::Message, json!({})).to("bob_2-x");
    assert!(core.on_send("hub.pub.alice.chat", &bytes(&ok)).is_some());
}

#[tokio::test]
async fn oversize_recipient_is_dropped_not_published() {
    // Regression: `meta.to` had no length cap, so a DM to a 5 KB identity
    // made the router publish `channel.inbox.<5 KB>`. nats-server closes a
    // connection whose protocol line exceeds `max_control_line` (4096), and
    // that connection is hub-server's (router, query API, orchestrator); with
    // `--durable` the unacked ingress message replayed it forever.
    let core = RouterCore::new();
    for len in [crate::protocol::MAX_IDENTITY_LEN + 1, 5000] {
        let env =
            Envelope::new("alice", "chat", MessageKind::Message, json!({})).to("x".repeat(len));
        for subject in ["hub.pub.alice.chat", "hub.send.chat"] {
            assert!(
                core.on_send(subject, &bytes(&env)).is_none(),
                "{len}-byte meta.to routed on {subject}"
            );
        }
    }
    let longest = "x".repeat(crate::protocol::MAX_IDENTITY_LEN);
    let env = Envelope::new("alice", "chat", MessageKind::Message, json!({})).to(&longest);
    let (dest, _, _) = core.on_send("hub.pub.alice.chat", &bytes(&env)).unwrap();
    assert_eq!(dest, format!("channel.inbox.{longest}"));
}

#[tokio::test]
async fn legacy_send_routes_by_subject_not_meta_channel() {
    // Regression: the legacy path kept the self-asserted `meta.channel` and
    // `finish_send` routed by it, so the payload chose the destination.
    let core = RouterCore::new();
    for claimed in ["inbox.victim", "a b", "x\ty", "*", "task.>", ""] {
        let env = Envelope::new("legacy", claimed, MessageKind::Message, json!({}));
        let (dest, routed, publish) = core.on_send("hub.send.chat", &bytes(&env)).unwrap();
        assert_eq!(dest, "channel.chat", "meta.channel {claimed:?}");
        assert_eq!(routed.meta.channel, "chat");
        assert!(routed.meta.to.is_none());
        assert_eq!(
            Envelope::from_json_bytes(&publish).unwrap().meta.channel,
            "chat"
        );
    }
}

#[tokio::test]
async fn destinations_are_always_literal_subjects() {
    // A bound channel token comes from the NATS subject, which may carry
    // wildcards and control bytes (nats-server delivers `hub.pub.alice.*`
    // like any publish); none of it may reach a router publish.
    let metrics = Arc::new(crate::MetricsCollector::default());
    let mut core = RouterCore::new();
    core.metrics = Some(metrics.clone());
    let env = Envelope::new("alice", "chat", MessageKind::Message, json!({}));
    let long = format!(
        "hub.pub.alice.{}",
        "c".repeat(crate::protocol::subjects::MAX_SUBJECT_LEN)
    );
    let bad = [
        "hub.pub.alice.*",
        "hub.pub.alice.>",
        "hub.pub.alice.inbox.*",
        "hub.pub.alice.task.>",
        "hub.pub.alice.a*b",
        "hub.pub.alice.a\u{0}b",
        "hub.pub.alice.a\u{7f}b",
        "hub.pub.alice.caf\u{e9}",
        long.as_str(),
    ];
    for subject in bad {
        assert!(
            core.on_send(subject, &bytes(&env)).is_none(),
            "{subject:?} routed"
        );
    }
    assert_eq!(
        metrics
            .router_invalid_subject_dropped_total
            .load(std::sync::atomic::Ordering::Relaxed),
        bad.len() as u64
    );
    let (dest, _, _) = core
        .on_send("hub.pub.alice.task.abc-1", &bytes(&env))
        .unwrap();
    assert_eq!(dest, "channel.task.abc-1");
}

#[tokio::test]
async fn malformed_send_subjects_are_never_legacy_sends() {
    // Found by routed_envelopes_obey_the_routing_contract: "hub.pub.a." has
    // no channel token, so it wasn't a bound subject and fell through to the
    // legacy path (self-asserted `meta.from`, routed to channel.unknown).
    let core = RouterCore::new();
    let env = Envelope::new("mallory", "chat", MessageKind::Message, json!({}));
    for subject in [
        "hub.pub.a.",
        "hub.pub.a",
        "hub.pub",
        "hub.send",
        "hub.send.",
        "other.x",
    ] {
        assert!(core.on_send(subject, &bytes(&env)).is_none(), "{subject}");
    }
    assert!(core.on_send("hub.send.chat", &bytes(&env)).is_some());
    assert!(core.on_send("hub.pub.alice.chat", &bytes(&env)).is_some());
}

#[tokio::test]
async fn router_clock_dates_every_routed_envelope() {
    // Regression: `meta.timestamp` came from the sender. History is ordered
    // and paged by it, so year-2099 rows sat above everyone's history, and
    // 1000 rows with one timestamp stalled the scoped paging cursor.
    let core = RouterCore::new();
    let forged = chrono::DateTime::parse_from_rfc3339("2099-01-01T00:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    for (subject, to) in [("hub.pub.alice.chat", Some("bob")), ("hub.send.chat", None)] {
        let mut env = Envelope::new("alice", "chat", MessageKind::Message, json!({}));
        env.meta.to = to.map(String::from);
        env.meta.timestamp = forged;
        let before = chrono::Utc::now();
        let (_, routed, publish) = core.on_send(subject, &bytes(&env)).unwrap();
        let after = chrono::Utc::now();
        assert!(routed.meta.timestamp >= before && routed.meta.timestamp <= after);
        let on_wire = Envelope::from_json_bytes(&publish).unwrap();
        assert_eq!(on_wire.meta.timestamp, routed.meta.timestamp);
    }
}

#[tokio::test]
async fn bound_send_overwrites_meta_channel_from_subject() {
    let core = RouterCore::new();
    // body claims another channel; the subject decides
    let env = Envelope::new("alice", "inbox.carol", MessageKind::Message, json!({}));
    let (dest, routed, publish) = core.on_send("hub.pub.alice.chat", &bytes(&env)).unwrap();
    assert_eq!(dest, "channel.chat");
    assert_eq!(routed.meta.channel, "chat");
    assert_eq!(
        Envelope::from_json_bytes(&publish).unwrap().meta.channel,
        "chat"
    );
}

#[tokio::test]
async fn inbox_channel_send_becomes_a_dm() {
    let core = RouterCore::new();
    // `inbox.bob` without meta.to (old bridge style) is a DM to bob: stored
    // with to_identity = bob so read scoping keeps it private.
    let env = Envelope::new("alice", "inbox.bob", MessageKind::Message, json!({}));
    for subject in ["hub.pub.alice.inbox.bob", "hub.send.inbox.bob"] {
        let (dest, routed, publish) = core.on_send(subject, &bytes(&env)).unwrap();
        assert_eq!(dest, "channel.inbox.bob", "{subject}");
        assert_eq!(routed.meta.to.as_deref(), Some("bob"), "{subject}");
        assert_eq!(
            Envelope::from_json_bytes(&publish)
                .unwrap()
                .meta
                .to
                .as_deref(),
            Some("bob")
        );
    }
    // multi-token inbox channels are not an identity: left as broadcast
    let env = Envelope::new("alice", "inbox.a.b", MessageKind::Message, json!({}));
    let (_, routed, _) = core
        .on_send("hub.pub.alice.inbox.a.b", &bytes(&env))
        .unwrap();
    assert!(routed.meta.to.is_none());
}

#[tokio::test]
async fn legacy_register_with_invalid_identity_is_dropped() {
    let core = RouterCore::new();
    core.on_register("hub.register", &register_payload("bad.id", &["x"]))
        .await;
    core.on_presence("hub.presence", &presence_payload("bad*id"))
        .await;
    assert!(core.registry.list().await.is_empty());
}
