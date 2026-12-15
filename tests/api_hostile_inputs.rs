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
