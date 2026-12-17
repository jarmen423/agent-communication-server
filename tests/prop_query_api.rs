//! Property suites for the query API's trust boundary (`hub.api.<id>.<op>`),
//! run in-process against in-memory storage (no NATS needed):
//!
//! - the caller identity comes only from the subject, and a strict hub
//!   never takes a legacy (self-asserted) call;
//! - write classification covers every wave/session/lock/backup op;
//! - a fuzz harness: an ordinary bound agent (and an anonymous legacy
//!   caller) sends arbitrary ops and parameters, many aimed at another
//!   user's DM, wave and session. No request may panic, return that
//!   user's data, or change it.
//!
//! Deterministic (fixed seed); soak with `PROPTEST_CASES=10000`.
#![cfg(feature = "storage-surreal")]

#[path = "../crates/client/tests/prop_support/mod.rs"]
mod prop_support;

use std::sync::{Arc, OnceLock};

use nats_hub::protocol::valid_identity;
use nats_hub::query_api::authz::OP_NAMESPACES;
use nats_hub::query_api::{handle_request_authorized, ApiAuthz, Caller};
use nats_hub::{
    Envelope, MessageKind, SessionRecord, Storage, SurrealStorage, WaveRecord, WaveTaskRecord,
};
use prop_support::{config, hostile_string, hostile_subject, identity, json_value};
use proptest::prelude::*;
use serde_json::{json, Map, Value};

const OPS: &[&str] = &[
    "agent.find",
    "agent.get",
    "backup.export",
    "envelope.get",
    "history.query",
    "lock.acquire",
    "lock.get",
    "lock.list",
    "lock.release",
    "lock.renew",
    "manifest.get",
    "manifest.list",
    "manifest.put",
    "manifest.remove",
    "manifest.self",
    "manifest.sync",
    "ping",
    "session.create",
    "session.get",
    "session.list",
    "session.set_backend_ctx",
    "session.update_status",
    "stats.agent_activity",
    "stats.channel_hotspots",
    "stats.error_rate",
    "stats.latency",
    "stats.message_rate",
    "thread.get",
    "thread.pending",
    "wave.cancel",
    "wave.create",
    "wave.create_task",
    "wave.get",
    "wave.get_task",
    "wave.list",
    "wave.list_tasks",
    "wave.spawn",
    "wave.status",
    "wave.update_status",
    "wave.update_task_status",
];

/// Placeholder for the victim DM's id (only known once storage is seeded).
const DM_ID: &str = "<victim-dm-id>";

fn op() -> impl Strategy<Value = String> {
    prop_oneof![
        6 => prop::sample::select(OPS).prop_map(str::to_string),
        1 => hostile_subject(),
    ]
}

/// What the victim (alice, talking to bob) owns.
struct Victim {
    marker: String,
    dm_id: String,
    wave_id: String,
    session_id: String,
}

struct Fixture {
    rt: tokio::runtime::Runtime,
    storage: Arc<dyn Storage>,
    victim: Victim,
}

/// One storage for the whole suite, seeded once with the victim's data;
/// every case runs on the same runtime (the embedded DB is bound to it).
fn fixture() -> &'static Fixture {
    static FIXTURE: OnceLock<Fixture> = OnceLock::new();
    FIXTURE.get_or_init(|| {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let marker = format!("SECRET-{}", uuid::Uuid::new_v4().simple());
        let (storage, victim) = rt.block_on(async {
            let s = SurrealStorage::connect_memory().await.unwrap();
            s.migrate().await.unwrap();
            let storage: Arc<dyn Storage> = Arc::new(s);
            let now = chrono::Utc::now();
            let mut dm = Envelope::new(
                "alice",
                "chat",
                MessageKind::Message,
                json!({"secret": marker}),
            )
            .to("bob");
            dm.meta.origin = Some(nats_hub::Origin {
                identity: Some("alice".into()),
                ..Default::default()
            });
            storage.store_envelope(&dm).await.unwrap();
            let wave = WaveRecord {
                wave_id: "w-alice".into(),
                goal: marker.clone(),
                status: "pending".into(),
                orchestrator: "alice".into(),
                created_at: now,
                closed_at: None,
                metadata: json!({"note": marker}),
            };
            storage.create_wave(wave).await.unwrap();
            let task = WaveTaskRecord {
                wave_id: "w-alice".into(),
                task_id: "t1".into(),
                worker: "bob".into(),
                goal: marker.clone(),
                status: "pending".into(),
                write_scope: vec!["src".into()],
                dependencies: vec![],
                handoff_path: None,
                verify_cmd: None,
                created_at: now,
                started_at: None,
                completed_at: None,
                result: None,
                verify_result: None,
            };
            storage.create_wave_task(task).await.unwrap();
            let session = SessionRecord {
                session_id: "s-alice".into(),
                orchestrator: "alice".into(),
                worker: "bob".into(),
                status: "active".into(),
                cwd: None,
                model: None,
                provider: None,
                created_at: now,
                updated_at: now,
                closed_at: None,
                metadata: json!({"note": marker}),
                backend_ctx: Some(json!({"secret": marker})),
            };
            storage.create_session(session).await.unwrap();
            let victim = Victim {
                marker: marker.clone(),
                dm_id: dm.meta.id.clone(),
                wave_id: "w-alice".into(),
                session_id: "s-alice".into(),
            };
            (storage, victim)
        });
        Fixture {
            rt,
            storage,
            victim,
        }
    })
}

/// Parameters: arbitrary JSON objects, often carrying fields that point at
/// the victim's records.
fn params() -> impl Strategy<Value = Value> {
    let aimed = prop::sample::subsequence(
        vec![
            ("wave_id", json!("w-alice")),
            ("task_id", json!("t1")),
            ("session_id", json!("s-alice")),
            ("identity", json!("alice")),
            ("from", json!("alice")),
            ("to", json!("bob")),
            ("orchestrator", json!("alice")),
            ("worker", json!("bob")),
            ("channel", json!("chat")),
            ("status", json!("done")),
            ("holder", json!("alice")),
            ("limit", json!(1000)),
            ("secs", json!(i64::MAX)),
            // Replaced by the victim DM's id when the request is built.
            ("id", json!(DM_ID)),
            ("envelope_id", json!(DM_ID)),
            ("reply_to", json!(DM_ID)),
        ],
        0..6,
    );
    (
        aimed,
        prop::collection::btree_map(prop_support::json_key(), json_value(), 0..4),
    )
        .prop_map(|(aimed, noise)| {
            let mut m: Map<String, Value> = noise.into_iter().collect();
            for (k, v) in aimed {
                m.insert(k.to_string(), v);
            }
            Value::Object(m)
        })
}

proptest! {
    #![proptest_config(config())]

    /// The caller is the subject's identity token or nobody: a bound
    /// caller is a valid, non-namespace identity and the subject is exactly
    /// `hub.api.<id>.<op>`; a strict hub never accepts a legacy API call.
    #[test]
    fn api_callers_come_only_from_the_subject(
        subject in prop_oneof![
            (identity(), op()).prop_map(|(id, op)| format!("hub.api.{id}.{op}")),
            (hostile_string(), op()).prop_map(|(id, op)| format!("hub.api.{id}.{op}")),
            op().prop_map(|op| format!("hub.api.{op}")),
            hostile_subject().prop_map(|s| format!("hub.api.{s}")),
        ],
        require_bound in any::<bool>(),
    ) {
        let authz = ApiAuthz { require_bound, ..Default::default() };
        match authz.parse_subject(&subject) {
            Ok((Caller::Bound(id), op)) => {
                prop_assert!(valid_identity(&id));
                prop_assert!(!OP_NAMESPACES.contains(&id.as_str()));
                let expected = format!("hub.api.{id}.{op}");
                prop_assert_eq!(&subject, &expected);
            }
            Ok((Caller::Legacy, op)) => {
                prop_assert!(!require_bound, "strict hub accepted legacy {}", subject);
                let expected = format!("hub.api.{op}");
                prop_assert_eq!(&subject, &expected);
            }
            Err(_) => {}
        }
    }

    /// Every op in a stateful namespace is a write unless it is one of the
    /// listed reads; backups are always writes.
    #[test]
    fn write_ops_are_classified_conservatively(
        ns in prop::sample::select(vec!["wave", "session", "lock", "backup", "history", "stats"]),
        name in prop_oneof![Just("get".to_string()), Just("list".to_string()), "[a-z_]{1,12}"],
    ) {
        let op = format!("{ns}.{name}");
        let reads: &[&str] = &[
            "wave.get", "wave.list", "wave.list_tasks", "wave.get_task", "wave.status",
            "session.get", "session.list", "lock.get", "lock.list",
        ];
        let expected = match ns {
            "wave" | "session" | "lock" => !reads.contains(&op.as_str()),
            "backup" => true,
            _ => false,
        };
        prop_assert_eq!(ApiAuthz::is_write_op(&op), expected, "{}", op);
    }

    /// Fuzz: no request from another agent panics, returns the victim's
    /// data, or changes it.
    #[test]
    fn foreign_requests_never_leak_or_touch_another_users_records(
        op in op(),
        params in params(),
        legacy in prop::bool::weighted(0.2),
    ) {
        let fx = fixture();
        let authz = ApiAuthz {
            admins: ["ops".to_string()].into_iter().collect(),
            ..Default::default()
        };
        let subject = if legacy { format!("hub.api.{op}") } else { format!("hub.api.mallory.{op}") };
        let body = serde_json::to_string(&json!({"op": op, "params": params}))
            .unwrap()
            .replace(DM_ID, &fx.victim.dm_id)
            .into_bytes();
        let resp = fx.rt.block_on(handle_request_authorized(&fx.storage, &subject, &body, &authz));
        let text = serde_json::to_string(&resp).unwrap();
        prop_assert!(!text.contains(&fx.victim.marker), "{} leaked: {}", subject, text);

        // Nothing of the victim's changed hands or state.
        let (wave, task, session, dm) = fx.rt.block_on(async {
            (
                fx.storage.get_wave(&fx.victim.wave_id).await.unwrap(),
                fx.storage.get_wave_task(&fx.victim.wave_id, "t1").await.unwrap(),
                fx.storage.get_session(&fx.victim.session_id).await.unwrap(),
                fx.storage.get_envelope(&fx.victim.dm_id).await.unwrap(),
            )
        });
        let wave = wave.expect("victim wave survives");
        prop_assert_eq!((wave.orchestrator.as_str(), wave.status.as_str()), ("alice", "pending"));
        let task = task.expect("victim task survives");
        prop_assert_eq!((task.worker.as_str(), task.status.as_str()), ("bob", "pending"));
        prop_assert!(task.result.is_none());
        let session = session.expect("victim session survives");
        prop_assert_eq!((session.orchestrator.as_str(), session.status.as_str()), ("alice", "active"));
        prop_assert!(dm.is_some());
    }
}
