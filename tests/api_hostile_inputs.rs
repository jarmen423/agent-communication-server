//! Hostile query-API requests from an ordinary bound agent, run in-process
//! against in-memory storage (no NATS needed). Each test pins a fix: before
//! it, the request panicked the handler, stalled the runtime, or let one
//! agent claim state that belongs to another.
#![cfg(feature = "storage-surreal")]

use std::sync::Arc;

use nats_hub::query_api::{handle_request_authorized, ApiAuthz, ApiResponse};
use nats_hub::{Storage, SurrealStorage};
use serde_json::{json, Value};

async fn storage() -> Arc<dyn Storage> {
    let s = SurrealStorage::connect_memory().await.unwrap();
    s.migrate().await.unwrap();
    Arc::new(s)
}

/// An enforcing hub: bound callers, scoped reads, owner-scoped writes.
fn authz() -> ApiAuthz {
    ApiAuthz {
        require_bound: true,
        ..Default::default()
    }
}

async fn call(s: &Arc<dyn Storage>, caller: &str, op: &str, params: Value) -> ApiResponse {
    let body = serde_json::to_vec(&json!({"op": op, "params": params})).unwrap();
    handle_request_authorized(s, &format!("hub.api.{caller}.{op}"), &body, &authz()).await
}

#[tokio::test]
async fn out_of_range_lookback_windows_do_not_panic() {
    // Regression: `Utc::now() - Duration::seconds(secs)` with the caller's
    // `secs` panicked ("DateTime - TimeDelta overflowed"), and the query-API
    // listener ended on the first panicked handler, so one request took every
    // later `hub.api.>` call down until a restart.
    let s = storage().await;
    for secs in [
        i64::MAX,
        i64::MIN,
        10_000_000_000_000,
        -10_000_000_000_000,
        -1,
    ] {
        for op in [
            "stats.message_rate",
            "stats.latency",
            "stats.agent_activity",
            "stats.channel_hotspots",
            "stats.error_rate",
        ] {
            let r = call(
                &s,
                "mallory",
                op,
                json!({"secs": secs, "identity": "mallory"}),
            )
            .await;
            assert!(r.ok, "{op} secs={secs}: {:?}", r.error);
        }
        let r = call(
            &s,
            "mallory",
            "agent.find",
            json!({"alive_within_secs": secs}),
        )
        .await;
        assert!(r.ok, "agent.find alive_within_secs={secs}: {:?}", r.error);
    }
}

fn session(id: &str, orchestrator: &str) -> Value {
    let now = chrono::Utc::now();
    json!({
        "session_id": id, "orchestrator": orchestrator, "worker": "victim-worker",
        "status": "active", "created_at": now, "updated_at": now,
    })
}

#[tokio::test]
async fn api_sessions_cannot_claim_wave_task_session_ids() {
    // Regression: any agent could create session "<wave>--<task>" as its own
    // orchestrator before the orchestrator dispatched that task. The
    // orchestrator keeps an existing record, the worker then saved the task's
    // backend_ctx into the squatter's record, and the squatter (as the
    // record's owner) could resume the task's conversation after a restart.
    let s = storage().await;
    for id in ["w1--t2", "a--b", "a.b", "a b", "", &"x".repeat(129)] {
        let r = call(&s, "mallory", "session.create", session(id, "mallory")).await;
        assert!(!r.ok, "session id {id:?} accepted");
        // (SurrealDB refuses an empty record id outright.)
        assert!(s.get_session(id).await.ok().flatten().is_none());
    }
    let r = call(&s, "mallory", "session.create", session("s-1_a", "mallory")).await;
    assert!(r.ok, "{:?}", r.error);
}

#[tokio::test]
async fn callers_cannot_plant_orchestrator_dispatch_ids() {
    // Regression: `metadata.dispatch_ids` (task -> the session_start id the
    // orchestrator cancels by) was taken from the caller's wave record. An
    // agent could plant a victim's dispatch id (visible as `reply_to` on the
    // victim's task channel) and get hub-orchestrator to cancel it.
    let s = storage().await;
    let now = chrono::Utc::now();
    let planted = json!({"t1": "victim-dispatch-id"});
    let atomic = json!({
        "wave": {"wave_id": "w-atomic", "goal": "g", "status": "pending",
                 "orchestrator": "mallory", "created_at": now,
                 "metadata": {"dispatch_ids": planted, "note": "kept"}},
        "tasks": [{"task_id": "t1", "worker": "victim-worker", "goal": "g"}],
    });
    let bare = json!({"wave_id": "w-bare", "goal": "g", "status": "pending",
                      "orchestrator": "mallory", "created_at": now,
                      "metadata": {"dispatch_ids": planted}});
    for (wave_id, params) in [("w-atomic", atomic), ("w-bare", bare)] {
        let r = call(&s, "mallory", "wave.create", params).await;
        assert!(r.ok, "{wave_id}: {:?}", r.error);
        let stored = s.get_wave(wave_id).await.unwrap().unwrap();
        assert!(
            stored.metadata.get("dispatch_ids").is_none(),
            "{wave_id} kept caller dispatch ids: {}",
            stored.metadata
        );
    }
    let stored = s.get_wave("w-atomic").await.unwrap().unwrap();
    assert_eq!(stored.metadata["note"], "kept");
}

#[tokio::test]
async fn envelope_get_does_not_reveal_which_dms_exist() {
    // Regression: a missing id came back `ok` with `envelope: null` (null
    // read as a broadcast), while another pair's DM came back "envelope not
    // found" — so any agent could test whether a DM id exists.
    let s = storage().await;
    let dm = nats_hub::Envelope::new("alice", "chat", nats_hub::MessageKind::Message, json!({}))
        .to("bob");
    s.store_envelope(&dm).await.unwrap();
    let hidden = call(&s, "mallory", "envelope.get", json!({"id": dm.meta.id})).await;
    let missing = call(
        &s,
        "mallory",
        "envelope.get",
        json!({"id": "no-such-envelope"}),
    )
    .await;
    assert!(!hidden.ok && !missing.ok, "{hidden:?} / {missing:?}");
    assert_eq!(hidden.error, missing.error);
    let own = call(&s, "bob", "envelope.get", json!({"id": dm.meta.id})).await;
    assert!(own.ok, "{:?}", own.error);
}
