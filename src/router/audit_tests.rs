//! The router's audit events. Counters are on the process-wide audit log,
//! which every test in this binary shares, so these compare before/after
//! with `>=`; `tests/audit_events.rs` checks exact values on a real server.
use super::presence::Presence;
use super::*;
use crate::audit::{self, Reason};
use crate::protocol::{Envelope, MessageKind};
use serde_json::json;
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::time::Duration;

fn count(reason: Reason) -> u64 {
    audit::global().count(reason)
}

fn register(identity: &str) -> Vec<u8> {
    Envelope::new(
        identity,
        "hub.register",
        MessageKind::Control,
        json!({"identity": identity, "capabilities": ["worker"]}),
    )
    .to_json_bytes()
    .unwrap()
}

#[test]
fn presence_reports_each_arrival_once_and_each_departure_once() {
    let presence = Presence::default();
    assert!(presence.arrive("a"));
    assert!(!presence.arrive("a"), "already online: not a join");
    assert!(presence.arrive("b"));
    let alive: HashSet<String> = ["b".to_string()].into();
    assert_eq!(presence.expire(&alive), vec!["a".to_string()]);
    assert!(presence.expire(&alive).is_empty(), "a already left");
    assert!(presence.arrive("a"), "back after leaving: a join again");
    // The sweep runs a few times within one TTL, at least once a second.
    assert_eq!(presence.sweep_period(), Duration::from_secs(10));
    let short = Presence::with_ttl(Duration::from_secs(1));
    assert_eq!(short.sweep_period(), Duration::from_secs(1));
}

#[tokio::test]
async fn an_agent_joins_once_leaves_after_the_ttl_and_can_come_back() {
    let mut core = RouterCore::new();
    let metrics = Arc::new(MetricsCollector::default());
    core.metrics = Some(metrics.clone());
    core.presence = Presence::with_ttl(Duration::from_secs(30));
    let id = format!("presence-{}", uuid::Uuid::new_v4().simple());
    let subject = format!("hub.register.{id}");
    let (joined, left, back) = (
        count(Reason::Registered),
        count(Reason::PresenceTimeout),
        count(Reason::Heartbeat),
    );

    core.on_register(&subject, &register(&id)).await;
    core.on_register(&subject, &register(&id)).await; // a repeat is not a join
    assert!(count(Reason::Registered) > joined);
    assert_eq!(metrics.agents_online.load(Ordering::Relaxed), 1);

    core.sweep_presence().await; // still within the TTL
    assert_eq!(metrics.agents_online.load(Ordering::Relaxed), 1);

    // Silent for longer than the TTL.
    let long_ago = chrono::Utc::now() - chrono::Duration::seconds(120);
    core.registry.force_last_seen(&id, long_ago).await;
    core.sweep_presence().await;
    assert!(count(Reason::PresenceTimeout) > left);
    assert_eq!(metrics.agents_online.load(Ordering::Relaxed), 0);

    core.on_presence(&format!("hub.presence.{id}"), &register(&id))
        .await;
    assert!(count(Reason::Heartbeat) > back);
    assert_eq!(metrics.agents_online.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn agents_known_at_startup_are_online_without_a_join_event() {
    let mut core = RouterCore::new();
    let metrics = Arc::new(MetricsCollector::default());
    core.metrics = Some(metrics.clone());
    let id = format!("warm-{}", uuid::Uuid::new_v4().simple());
    // What `load_agents_from_storage` does before seeding.
    core.registry.register(id.clone(), vec![]).await;
    core.seed_presence().await;
    assert_eq!(metrics.agents_online.load(Ordering::Relaxed), 1);
    // Its next heartbeat is not news.
    let before = count(Reason::Heartbeat);
    assert!(!core.presence.arrive(&id));
    assert_eq!(count(Reason::Heartbeat), before);
}

#[test]
fn a_legacy_sender_claiming_a_hub_identity_is_dropped_and_audited() {
    let core = RouterCore::new();
    let before = count(Reason::ReservedIdentity);
    let n = crate::protocol::RESERVED_IDENTITIES.len() as u64;
    for id in crate::protocol::RESERVED_IDENTITIES {
        let env = Envelope::new(*id, "chat", MessageKind::Message, json!({}));
        assert!(core
            .prepare_send("hub.send.chat", &env.to_json_bytes().unwrap())
            .is_none());
    }
    assert!(count(Reason::ReservedIdentity) >= before + n);
    // An ordinary legacy sender on a permissive hub is routed, not audited.
    let dropped = count(Reason::LegacySubject);
    let env = Envelope::new("alice", "chat", MessageKind::Message, json!({}));
    assert!(core
        .prepare_send("hub.send.chat", &env.to_json_bytes().unwrap())
        .is_some());
    assert_eq!(count(Reason::LegacySubject), dropped);
}

#[tokio::test]
async fn every_dropped_history_write_is_audited() {
    let storage: Arc<dyn Storage> = {
        let s = crate::SurrealStorage::connect_memory().await.unwrap();
        s.migrate().await.unwrap();
        Arc::new(s)
    };
    let before = count(Reason::MirrorOverflow);
    // Writer not started: the queue holds 2, the other 3 are dropped.
    let mirror = mirror::StorageMirror::new(storage, 2, None);
    for i in 0..5 {
        let env = Envelope::new("a", "c", MessageKind::Message, json!({ "i": i }));
        mirror.enqueue(mirror::MirrorOp::Envelope(Box::new(env)));
    }
    assert_eq!(mirror.dropped(), 3);
    assert!(count(Reason::MirrorOverflow) >= before + 3);
}

#[tokio::test]
async fn a_history_write_the_database_refuses_is_audited() {
    let storage: Arc<dyn Storage> = {
        let s = crate::SurrealStorage::connect_memory().await.unwrap();
        s.migrate().await.unwrap();
        Arc::new(s)
    };
    let before = count(Reason::MirrorWriteFailed);
    let mirror = mirror::StorageMirror::new(storage.clone(), 8, None);
    // One message queued twice: the second write finds its record taken.
    let env = Envelope::new("a", "c", MessageKind::Message, json!({}));
    for _ in 0..2 {
        assert!(mirror.enqueue(mirror::MirrorOp::Envelope(Box::new(env.clone()))));
    }
    mirror.start().await;
    // Both writes have run once the queue is drained. A write that fails
    // while draining also fails the drain, which is not what this checks.
    let _ = mirror.drain().await;
    assert!(storage.get_envelope(&env.meta.id).await.unwrap().is_some());
    assert!(count(Reason::MirrorWriteFailed) > before);
}
