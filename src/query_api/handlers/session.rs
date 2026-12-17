//! Session query-API handlers (`session.*`).

use serde_json::{json, Value};

use crate::query_api::ApiResponse;
use crate::storage::{SessionFilter, SessionRecord, Storage};

/// `session.set_backend_ctx`: `{session_id, backend_ctx}` — persist the
/// backend-native session reference (claude session id, codex thread id,
/// cursor agent id, …) on the session record so a restarted worker can
/// resume a session it no longer holds in memory. `session.get` returns
/// the stored value. Wave tasks have a session record too (id
/// `<wave_id>--<task_id>`, created by the orchestrator at dispatch), so this
/// works for them as well.
pub(in crate::query_api) async fn session_set_backend_ctx(
    s: &dyn Storage,
    p: &Value,
) -> ApiResponse {
    let session_id = match p.get("session_id").and_then(|v| v.as_str()) {
        Some(id) => id,
        None => return ApiResponse::err("missing session_id"),
    };
    let Some(backend_ctx) = p.get("backend_ctx") else {
        return ApiResponse::err("missing backend_ctx");
    };
    if !backend_ctx.is_object() {
        return ApiResponse::err("backend_ctx must be a JSON object");
    }
    // A single-field update: a concurrent `session.update_status` (or a
    // second backend_ctx write) is never lost to a whole-record rewrite.
    match s
        .set_session_backend_ctx(session_id, backend_ctx.clone())
        .await
    {
        Ok(true) => ApiResponse::ok(json!({"updated": true})),
        Ok(false) => ApiResponse::err(format!("session '{session_id}' not found")),
        Err(e) => ApiResponse::err(e.to_string()),
    }
}

// ── Session handlers ───────────────────────────────────────────

pub(in crate::query_api) async fn session_create(s: &dyn Storage, p: &Value) -> ApiResponse {
    let session: SessionRecord = match serde_json::from_value(p.clone()) {
        Ok(s) => s,
        Err(e) => return ApiResponse::err(format!("bad session record: {e}")),
    };
    // An API-created session id is one NATS token (it names the
    // `session.<id>` channel) and never has the `--` of a wave task's session
    // `<wave>--<task>`: only the orchestrator creates those, and it keeps a
    // record that already exists. Any agent could otherwise create
    // `<wave>--<task>` first, as its own orchestrator: the worker then saved
    // the task's backend_ctx into that record (readable by its creator), who
    // could resume the task's conversation after a worker restart.
    let id = session.session_id.as_str();
    if !crate::protocol::valid_identity(id) || id.contains(crate::wave::SESSION_ID_SEPARATOR) {
        return ApiResponse::err(format!(
            "invalid session_id '{id}': use 1 to {} of [A-Za-z0-9_-] without '{}' \
             (reserved for wave task sessions)",
            crate::protocol::MAX_IDENTITY_LEN,
            crate::wave::SESSION_ID_SEPARATOR
        ));
    }
    match s.create_session(session).await {
        Ok(()) => ApiResponse::ok(json!({"created": true})),
        Err(e) => ApiResponse::err(e.to_string()),
    }
}

pub(in crate::query_api) async fn session_update_status(s: &dyn Storage, p: &Value) -> ApiResponse {
    let session_id = match p.get("session_id").and_then(|v| v.as_str()) {
        Some(id) => id,
        None => return ApiResponse::err("missing session_id"),
    };
    let status = match p.get("status").and_then(|v| v.as_str()) {
        Some(s) => s,
        None => return ApiResponse::err("missing status"),
    };
    match s.update_session_status(session_id, status).await {
        Ok(()) => ApiResponse::ok(json!({"updated": true})),
        Err(e) => ApiResponse::err(e.to_string()),
    }
}

pub(in crate::query_api) async fn session_get(s: &dyn Storage, p: &Value) -> ApiResponse {
    let session_id = match p.get("session_id").and_then(|v| v.as_str()) {
        Some(id) => id,
        None => return ApiResponse::err("missing session_id"),
    };
    match s.get_session(session_id).await {
        Ok(session) => ApiResponse::ok(json!({"session": session})),
        Err(e) => ApiResponse::err(e.to_string()),
    }
}

pub(in crate::query_api) async fn session_list(s: &dyn Storage, p: &Value) -> ApiResponse {
    let filter: SessionFilter = match serde_json::from_value(p.clone()) {
        Ok(f) => f,
        Err(e) => return ApiResponse::err(format!("bad filter: {e}")),
    };
    match s.list_sessions(&filter).await {
        Ok(sessions) => ApiResponse::ok(json!({"sessions": sessions})),
        Err(e) => ApiResponse::err(e.to_string()),
    }
}
