//! Audit events of the query API and the lock service, in process. This
//! binary has one test, so nothing else moves the process-wide counters and
//! the numbers can be checked exactly. `tests/audit_events.rs` covers the
//! router and the WebSocket bridge on a real server.

use std::sync::Arc;
use std::time::Duration;

use nats_hub::audit::{self, Destination, Reason};
use nats_hub::query_api::{handle_request_authorized, ApiAuthz, Caller};
use nats_hub::{ApiResponse, Envelope, MessageKind, Storage, SurrealStorage};
use serde_json::{json, Value};

async fn call(
    storage: &Arc<dyn Storage>,
    authz: &ApiAuthz,
    subject: &str,
    op: &str,
    params: Value,
) -> ApiResponse {
    let body = serde_json::to_vec(&json!({"op": op, "params": params})).unwrap();
    handle_request_authorized(storage, subject, &body, authz).await
}

fn refused(resp: &ApiResponse, why: &str) {
    assert!(!resp.ok, "expected a refusal, got {resp:?}");
    assert!(resp.error.as_deref().unwrap().contains(why), "{resp:?}");
}

#[tokio::test]
async fn api_and_lock_denials_are_counted_exactly_and_say_who() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("audit.jsonl");
    let audit = audit::global();
    audit.install(&Destination::File(log.clone())).unwrap();

    let storage: Arc<dyn Storage> = {
        let s = SurrealStorage::connect_memory().await.unwrap();
        s.migrate().await.unwrap();
        Arc::new(s)
    };
    let svc = nats_hub::locks::LockService::with_config(
        storage.clone(),
        nats_hub::locks::LockConfig {
            liveness_ttl: Duration::from_secs(30),
            require_bound_identity: false,
        },
    );
    nats_hub::locks::install(svc.clone());

    // ── the lock service: only the holder may renew or release ─────
    let alice = Caller::Bound("alice".into());
    let bob = Caller::Bound("bob".into());
    let held = svc
        .handle_write(
            &alice,
            false,
            "lock.acquire",
            &json!({"scope": "r", "paths": ["x.rs"]}),
        )
        .await;
    let lock_id = held.data.unwrap()["lock"]["lock_id"]
        .as_str()
        .unwrap()
        .to_string();
    for op in ["lock.renew", "lock.release"] {
        let resp = svc
            .handle_write(&bob, false, op, &json!({"lock_id": lock_id}))
            .await;
        refused(&resp, "held by 'alice'");
    }
    assert_eq!(audit.count(Reason::LockForbidden), 2);

    // ── the query API on a hub with an admin (`--api-admin`) ───────
    let authz = ApiAuthz {
        admins: ["admin-1".to_string()].into(),
        ..Default::default()
    };
    // A bound non-admin may not touch what it doesn't own.
    let resp = call(
        &storage,
        &authz,
        "hub.api.bob.lock.release",
        "lock.release",
        json!({"lock_id": lock_id}),
    )
    .await;
    refused(&resp, "forbidden");
    let resp = call(
        &storage,
        &authz,
        "hub.api.bob.backup.export",
        "backup.export",
        json!({"name": "x.surql"}),
    )
    .await;
    refused(&resp, "forbidden");
    assert_eq!(audit.count(Reason::ApiWriteForbidden), 2);

    // A legacy caller owns nothing, so it may not write at all.
    for (subject, op) in [
        ("hub.api.lock.release", "lock.release"),
        ("hub.api.wave.cancel", "wave.cancel"),
    ] {
        let resp = call(
            &storage,
            &authz,
            subject,
            op,
            json!({"lock_id": lock_id, "wave_id": "w"}),
        )
        .await;
        refused(&resp, "forbidden");
    }
    assert_eq!(audit.count(Reason::ApiAnonymousWrite), 2);

    // A DM is visible to its two ends only; to anyone else it does not exist.
    let dm = Envelope::new(
        "alice",
        "chat",
        MessageKind::Message,
        json!({"secret": "plan"}),
    )
    .to("carol");
    storage.store_envelope(&dm).await.unwrap();
    let get = json!({"id": dm.meta.id});
    let resp = call(
        &storage,
        &authz,
        "hub.api.carol.envelope.get",
        "envelope.get",
        get.clone(),
    )
    .await;
    assert!(resp.ok, "{resp:?}");
    let resp = call(
        &storage,
        &authz,
        "hub.api.mallory.envelope.get",
        "envelope.get",
        get,
    )
    .await;
    refused(&resp, "envelope not found");
    let resp = call(
        &storage,
        &authz,
        "hub.api.mallory.thread.pending",
        "thread.pending",
        json!({"identity": "carol"}),
    )
    .await;
    refused(&resp, "forbidden");
    assert_eq!(audit.count(Reason::ApiNotVisible), 2);

    // Subject-level refusals.
    let bound_only = ApiAuthz {
        require_bound: true,
        ..Default::default()
    };
    refused(
        &call(&storage, &bound_only, "hub.api.ping", "ping", json!({})).await,
        "legacy hub.api.<op> rejected",
    );
    refused(
        &call(
            &storage,
            &bound_only,
            "hub.api.bad!id.ping",
            "ping",
            json!({}),
        )
        .await,
        "invalid identity",
    );
    assert_eq!(audit.count(Reason::LegacyApiSubject), 1);
    assert_eq!(audit.count(Reason::InvalidApiIdentity), 1);

    // An admin, and an owner acting on its own things, are not events.
    let resp = call(
        &storage,
        &authz,
        "hub.api.admin-1.lock.release",
        "lock.release",
        json!({"lock_id": lock_id}),
    )
    .await;
    assert!(resp.ok, "{resp:?}");
    assert_eq!(audit.count(Reason::ApiWriteForbidden), 2);
    assert_eq!(audit.count(Reason::LockForbidden), 2);
    nats_hub::locks::uninstall();

    // ── the lines name the caller, the op and the holder ───────────
    assert!(audit.flush(Duration::from_secs(5)));
    let lines: Vec<Value> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let of =
        |reason: &str| -> Vec<&Value> { lines.iter().filter(|l| l["reason"] == reason).collect() };
    let lock = of("lock_forbidden");
    assert_eq!(lock.len(), 2);
    assert_eq!(
        (&lock[0]["identity"], &lock[0]["target"]),
        (&json!("bob"), &json!("alice"))
    );
    assert_eq!(lock[0]["event"], "acl_denied");
    let write = of("api_write_forbidden");
    assert_eq!(write[0]["identity"], "bob");
    assert_eq!(write[0]["op"], "lock.release");
    let anonymous = of("api_anonymous_write");
    assert!(
        anonymous[0].get("identity").is_none(),
        "a legacy caller has no identity"
    );
    assert_eq!(anonymous[1]["op"], "wave.cancel");
    assert_eq!(of("api_not_visible")[0]["identity"], "mallory");
    assert_eq!(of("legacy_api_subject")[0]["subject"], "hub.api.ping");
    assert_eq!(of("legacy_api_subject")[0]["event"], "auth_failure");
    // Nothing of the DM itself is in the log.
    let raw = std::fs::read_to_string(&log).unwrap();
    assert!(!raw.contains("plan") && !raw.contains("secret"));
    assert_eq!(lines.len(), 10);
}
