//! Live regression test for review finding R1 (independent review,
//! 2026-12-15): the orchestrator's §4.2 cancel DM must carry a dispatch id
//! it recorded (C2), never fall back to the wave task id.
//!
//! A wave task id is chosen by whoever creates the task, so it can equal
//! another wave's dispatch id (the `session_start` envelope id a worker
//! registered that turn under, readable on `channel.wave.>`). When a task
//! is `running` but its (re-)dispatch failed, nothing is recorded for it,
//! and the fallback DMed that worker `{"action":"cancel","task_id": <task
//! id>}` as hub-orchestrator, which cancels the other wave's turn.
//!
//! Like `wave_hardening.rs`, the test boots a PRIVATE nats-server +
//! hub-server and skips when the binaries are missing.

#![allow(clippy::await_holding_lock)] // STACK_LOCK serializes whole live tests on purpose

mod wave_support;

use nats_hub::wave::wave_task_session_id;
use nats_hub::{
    ApiClient, Envelope, HubClient, MessageKind, Storage, SurrealStorage, WaveRecord,
    WaveTaskRecord,
};
use serde_json::json;
use std::process::Stdio;
use std::time::{Duration, Instant};
use wave_support::*;

const SEED_DB_ENV: &str = "NATS_HUB_TEST_SEED_DB";
const WAVE: &str = "w-fallback";
/// Stands for a victim wave's dispatch id: a `session_start` envelope id
/// that worker `w1` registered a turn from hub-orchestrator under.
const STOLEN_ID: &str = "6f1c2a4e-0b7d-4c1e-9a53-2d8e7f90b1c4";
/// The positive control: dispatched normally to `w2`.
const OK_TASK: &str = "t-ok";
/// Larger than nats-server's default `max_payload` (1 MiB), so the
/// `session_start` carrying this goal can never be published.
const OVERSIZED_GOAL_BYTES: usize = 1_500_000;

/// Every DM on `rx` up to the `session_close` for `task_id`'s session, plus
/// whatever arrives in the second after it (room for a reordered cancel).
async fn dms_until_close(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<Envelope>,
    task_id: &str,
    secs: u64,
) -> Vec<Envelope> {
    let session_id = wave_task_session_id(WAVE, task_id);
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut seen = Vec::new();
    while let Ok(Some(env)) = tokio::time::timeout(
        deadline.saturating_duration_since(Instant::now()),
        rx.recv(),
    )
    .await
    {
        let closed = env.payload["action"] == "session_close"
            && env.payload["session_id"] == session_id.as_str();
        seen.push(env);
        if closed {
            while let Ok(Some(env)) = tokio::time::timeout(Duration::from_secs(1), rx.recv()).await
            {
                seen.push(env);
            }
            return seen;
        }
    }
    panic!("no session_close for {session_id} within {secs}s: {seen:?}");
}

#[tokio::test]
async fn cancel_without_a_recorded_dispatch_id_sends_no_cancel_dm() {
    let _guard = STACK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(stack) = TestStack::new().await else {
        eprintln!("skipping: nats-server/hub-server binary not found");
        return;
    };
    // Seed the wave straight into the DB, as `wave.create_task` stores a
    // caller's task (status as given), from a child process so the RocksDB
    // lock is released when it exits. The goal is too large for any API
    // request, which is why the test seeds instead of calling the API.
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "seed_fallback_wave_db",
            "--ignored",
            "--test-threads",
            "1",
        ])
        .env(SEED_DB_ENV, &stack.db_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "seeding the DB failed");

    let ctl = HubClient::connect(&stack.nats_url, "testctl")
        .await
        .unwrap();
    let mut inbox_w1 = ctl.subscribe_channel("inbox.w1").await.unwrap();
    let mut inbox_w2 = ctl.subscribe_channel("inbox.w2").await.unwrap();
    let mut hub = stack.start_hub();
    stack.wait_hub().await;
    let api = ApiClient::connect(&stack.nats_url).await.unwrap();

    // Spawn re-dispatches the "running" task; its session_start exceeds
    // max_payload, so no dispatch id is recorded for it. The spawn reply
    // (the snapshot, goal included) is too large too, so it is ignored.
    // The 1s timeout then cancels both running tasks.
    let _ = api
        .request("wave.spawn", json!({"wave_id": WAVE, "timeout_secs": 1}))
        .await;

    // Positive control: a recorded dispatch is still cancelled by its id.
    let start = recv_session_start(&mut inbox_w2, WAVE, OK_TASK, 30).await;
    let dms = dms_until_close(&mut inbox_w2, OK_TASK, 30).await;
    assert!(
        dms.iter().any(|env| env.meta.kind == MessageKind::Control
            && env.payload["action"] == "cancel"
            && env.payload["task_id"] == start.meta.id.as_str()),
        "the dispatched task's worker never got its cancel DM: {dms:?}"
    );

    // The task with nothing recorded: session_close, but no cancel at all
    // (in particular none naming STOLEN_ID, which w1 would honour).
    let dms = dms_until_close(&mut inbox_w1, STOLEN_ID, 30).await;
    assert!(
        !dms.iter()
            .any(|env| env.payload["action"] == "session_start"),
        "setup: the oversized session_start must not have been sent: {dms:?}"
    );
    let cancels: Vec<&Envelope> = dms
        .iter()
        .filter(|env| env.payload["action"] == "cancel")
        .collect();
    assert!(
        cancels.is_empty(),
        "cancel DM sent without a recorded dispatch id: {cancels:?}"
    );

    hub.kill().await.unwrap();
}

fn seeded_task(task_id: &str, worker: &str, goal: String, status: &str) -> WaveTaskRecord {
    WaveTaskRecord {
        wave_id: WAVE.into(),
        task_id: task_id.into(),
        worker: worker.into(),
        goal,
        status: status.into(),
        write_scope: vec![format!("src/{worker}")],
        dependencies: vec![],
        handoff_path: None,
        verify_cmd: None,
        created_at: chrono::Utc::now(),
        started_at: None,
        completed_at: None,
        result: None,
        verify_result: None,
    }
}

/// Helper run in a child process by
/// `cancel_without_a_recorded_dispatch_id_sends_no_cancel_dm`.
#[tokio::test]
#[ignore = "helper: run by cancel_without_a_recorded_dispatch_id_sends_no_cancel_dm"]
async fn seed_fallback_wave_db() {
    let Ok(db) = std::env::var(SEED_DB_ENV) else {
        return;
    };
    let storage = SurrealStorage::connect(&db).await.unwrap();
    storage.migrate().await.unwrap();
    storage
        .create_wave(WaveRecord {
            wave_id: WAVE.into(),
            goal: "g".into(),
            status: "pending".into(),
            orchestrator: "mallory".into(),
            created_at: chrono::Utc::now(),
            closed_at: None,
            metadata: json!({}),
        })
        .await
        .unwrap();
    let oversized = "x".repeat(OVERSIZED_GOAL_BYTES);
    for task in [
        seeded_task(STOLEN_ID, "w1", oversized, "running"),
        seeded_task(OK_TASK, "w2", "g".into(), "pending"),
    ] {
        storage.create_wave_task(task).await.unwrap();
    }
}
