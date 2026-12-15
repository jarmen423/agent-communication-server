//! Wave storage methods for SurrealDB.
//!
//! Split from `surreal.rs` to keep files under 400 LOC.
//!
//! Datetimes are stored as native SurrealDB datetimes and wave `metadata`
//! is persisted. Reads tolerate legacy rows (RFC 3339 strings, `""` for
//! unset optionals); a corrupt required datetime is reported, never
//! replaced.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::storage::dbtime::{db_now, db_time, metadata_object, DbTime, StoredTime};
use crate::storage::surreal::Db;
use crate::storage::{WaveRecord, WaveTaskRecord};

#[derive(Debug, Serialize, Deserialize)]
pub struct WaveRow {
    pub wave_id: String,
    pub goal: String,
    pub status: String,
    pub orchestrator: String,
    pub created_at: DbTime,
    pub closed_at: Option<DbTime>,
    pub metadata: serde_json::Value,
}

#[derive(Debug, Deserialize)]
pub struct WaveRowWithId {
    pub id: surrealdb::RecordId,
    pub wave_id: String,
    pub goal: String,
    pub status: String,
    pub orchestrator: String,
    created_at: StoredTime,
    #[serde(default)]
    closed_at: Option<StoredTime>,
    #[serde(default)]
    metadata: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WaveTaskRow {
    pub wave_id: String,
    pub task_id: String,
    pub worker: String,
    pub goal: String,
    pub status: String,
    pub write_scope: Vec<String>,
    pub dependencies: Vec<String>,
    pub handoff_path: Option<String>,
    pub verify_cmd: Option<String>,
    pub created_at: DbTime,
    pub started_at: Option<DbTime>,
    pub completed_at: Option<DbTime>,
    pub result: Option<String>,
    pub verify_result: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct WaveTaskRowWithId {
    pub id: surrealdb::RecordId,
    pub wave_id: String,
    pub task_id: String,
    pub worker: String,
    pub goal: String,
    pub status: String,
    #[serde(default)]
    pub write_scope: Vec<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    handoff_path: Option<String>,
    #[serde(default)]
    verify_cmd: Option<String>,
    created_at: StoredTime,
    #[serde(default)]
    started_at: Option<StoredTime>,
    #[serde(default)]
    completed_at: Option<StoredTime>,
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    verify_result: Option<String>,
}

const WAVE_COLUMNS: &str =
    "id, wave_id, goal, status, orchestrator, created_at, closed_at, metadata";

const WAVE_TASK_COLUMNS: &str = "id, wave_id, task_id, worker, goal, status, write_scope, \
    dependencies, handoff_path, verify_cmd, created_at, started_at, completed_at, result, \
    verify_result";

/// Legacy rows used `""` for "unset".
fn non_empty(s: Option<String>) -> Option<String> {
    s.filter(|v| !v.is_empty())
}

/// Convert rows, skipping (and logging) any with a corrupt required datetime.
fn collect_readable<R, T>(rows: Vec<R>, convert: impl Fn(R) -> Result<T>, what: &str) -> Vec<T> {
    rows.into_iter()
        .filter_map(|r| {
            convert(r)
                .map_err(|e| warn!(error = %e, "skipping unreadable {what} row"))
                .ok()
        })
        .collect()
}

impl WaveRowWithId {
    pub fn to_record(self) -> Result<WaveRecord> {
        let record = self.id.to_string();
        Ok(WaveRecord {
            created_at: self.created_at.required(&record, "created_at")?,
            closed_at: StoredTime::optional(self.closed_at, &record, "closed_at"),
            wave_id: self.wave_id,
            goal: self.goal,
            status: self.status,
            orchestrator: self.orchestrator,
            metadata: metadata_object(self.metadata.unwrap_or_default()),
        })
    }
}

impl WaveTaskRowWithId {
    pub fn to_record(self) -> Result<WaveTaskRecord> {
        let record = self.id.to_string();
        Ok(WaveTaskRecord {
            created_at: self.created_at.required(&record, "created_at")?,
            started_at: StoredTime::optional(self.started_at, &record, "started_at"),
            completed_at: StoredTime::optional(self.completed_at, &record, "completed_at"),
            wave_id: self.wave_id,
            task_id: self.task_id,
            worker: self.worker,
            goal: self.goal,
            status: self.status,
            write_scope: self.write_scope,
            dependencies: self.dependencies,
            handoff_path: non_empty(self.handoff_path),
            verify_cmd: non_empty(self.verify_cmd),
            result: non_empty(self.result),
            verify_result: non_empty(self.verify_result),
        })
    }
}

pub fn wave_to_row(record: &WaveRecord) -> WaveRow {
    WaveRow {
        wave_id: record.wave_id.clone(),
        goal: record.goal.clone(),
        status: record.status.clone(),
        orchestrator: record.orchestrator.clone(),
        created_at: db_time(record.created_at),
        closed_at: record.closed_at.map(db_time),
        metadata: metadata_object(record.metadata.clone()),
    }
}

pub fn wave_task_to_row(record: &WaveTaskRecord) -> WaveTaskRow {
    WaveTaskRow {
        wave_id: record.wave_id.clone(),
        task_id: record.task_id.clone(),
        worker: record.worker.clone(),
        goal: record.goal.clone(),
        status: record.status.clone(),
        write_scope: record.write_scope.clone(),
        dependencies: record.dependencies.clone(),
        handoff_path: record.handoff_path.clone(),
        verify_cmd: record.verify_cmd.clone(),
        created_at: db_time(record.created_at),
        started_at: record.started_at.map(db_time),
        completed_at: record.completed_at.map(db_time),
        result: record.result.clone(),
        verify_result: record.verify_result.clone(),
    }
}

fn wave_task_key(wave_id: &str, task_id: &str) -> String {
    format!("{wave_id}:{task_id}")
}

/// Store (create or replace) a wave record.
///
/// The write refuses to change the orchestrator of an existing wave: it
/// runs as one transaction that checks the stored owner before the upsert,
/// so a create can't take over another orchestrator's wave even when two
/// creates race past the API's ownership check.
pub async fn create_wave(db: &Db, wave: WaveRecord) -> Result<()> {
    debug!(wave_id = %wave.wave_id, "storing wave record");
    let row = wave_to_row(&wave);
    let resp = db
        .query(owner_guarded_upsert("waves", "wave"))
        .bind(("id", wave.wave_id.clone()))
        .bind(("orch", wave.orchestrator.clone()))
        .bind(("row", row))
        .await
        .context("failed to create wave")?;
    check_guarded(resp).with_context(|| format!("failed to create wave '{}'", wave.wave_id))
}

/// Surface the real cause of a failed [`owner_guarded_upsert`]: every
/// statement of a failed transaction reports "failed transaction"; the
/// `THROW` (or the statement that actually failed) says why.
pub(crate) fn check_guarded(mut resp: surrealdb::Response) -> Result<()> {
    let mut errors: Vec<(usize, String)> = resp
        .take_errors()
        .into_iter()
        .map(|(i, e)| (i, e.to_string()))
        .collect();
    if errors.is_empty() {
        return Ok(());
    }
    errors.sort();
    let cause = errors
        .iter()
        .find(|(_, e)| !e.contains("failed transaction"))
        .unwrap_or(&errors[0]);
    anyhow::bail!("{}", cause.1)
}

/// SurrealQL for an upsert of `$row` at `<table>:$id` that fails when the
/// record exists with an orchestrator other than `$orch`.
pub(crate) fn owner_guarded_upsert(table: &str, what: &str) -> String {
    format!(
        "BEGIN TRANSACTION;\n\
         LET $owner = (SELECT VALUE orchestrator FROM ONLY type::thing('{table}', $id));\n\
         IF $owner != NONE AND $owner != $orch {{\n\
           THROW 'forbidden: {what} ' + $id + ' belongs to another orchestrator';\n\
         }};\n\
         UPSERT type::thing('{table}', $id) CONTENT $row;\n\
         COMMIT TRANSACTION;"
    )
}

pub async fn update_wave_status(db: &Db, wave_id: &str, status: &str) -> Result<()> {
    debug!(%wave_id, %status, "updating wave status");

    let closing = status == "completed" || status == "failed" || status == "cancelled";
    let sql = if closing {
        "UPDATE type::thing('waves', $id) SET status = $status, closed_at = $now"
    } else {
        "UPDATE type::thing('waves', $id) SET status = $status"
    };
    let mut q = db
        .query(sql)
        .bind(("id", wave_id.to_string()))
        .bind(("status", status.to_string()));
    if closing {
        q = q.bind(("now", db_now()));
    }
    q.await?
        .check()
        .with_context(|| format!("failed to update wave '{wave_id}'"))?;
    Ok(())
}

/// Set `metadata.<key>` on a wave without rewriting the rest of the record.
/// `false` when the wave doesn't exist.
pub async fn set_wave_metadata_key(
    db: &Db,
    wave_id: &str,
    key: &str,
    value: serde_json::Value,
) -> Result<bool> {
    let ident = key
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !ident {
        anyhow::bail!("invalid wave metadata key '{key}'");
    }
    debug!(%wave_id, %key, "setting wave metadata key");
    // `key` is a validated identifier, so splicing it into the field path is safe.
    let updated: Vec<serde_json::Value> = db
        .query(format!(
            "UPDATE type::thing('waves', $id) SET metadata.{key} = $value RETURN wave_id"
        ))
        .bind(("id", wave_id.to_string()))
        .bind(("value", value))
        .await?
        .check()
        .with_context(|| format!("failed to set metadata.{key} on wave '{wave_id}'"))?
        .take(0)?;
    Ok(!updated.is_empty())
}

pub async fn get_wave(db: &Db, wave_id: &str) -> Result<Option<WaveRecord>> {
    let rows: Vec<WaveRowWithId> = db
        .query(format!(
            "SELECT {WAVE_COLUMNS} FROM type::thing('waves', $id)"
        ))
        .bind(("id", wave_id.to_string()))
        .await?
        .check()?
        .take(0)?;
    rows.into_iter().next().map(|r| r.to_record()).transpose()
}

pub async fn list_waves(db: &Db, status: Option<&str>) -> Result<Vec<WaveRecord>> {
    let mut query = format!("SELECT {WAVE_COLUMNS} FROM waves");
    if status.is_some() {
        query.push_str(" WHERE status = $status");
    }
    query.push_str(" ORDER BY created_at DESC");

    let mut q_builder = db.query(query);
    if let Some(s) = status {
        q_builder = q_builder.bind(("status", s.to_string()));
    }

    let rows: Vec<WaveRowWithId> = q_builder.await?.check()?.take(0)?;
    Ok(collect_readable(rows, WaveRowWithId::to_record, "wave"))
}

pub async fn create_wave_task(db: &Db, task: WaveTaskRecord) -> Result<()> {
    debug!(wave_id = %task.wave_id, task_id = %task.task_id, "storing wave task");
    let key = wave_task_key(&task.wave_id, &task.task_id);
    let row = wave_task_to_row(&task);
    let _: Option<WaveTaskRow> = db
        .upsert(("wave_tasks", &key))
        .content(row)
        .await
        .context("failed to create wave task")?;
    Ok(())
}

pub async fn update_wave_task_status(
    db: &Db,
    wave_id: &str,
    task_id: &str,
    status: &str,
    result: Option<&str>,
) -> Result<()> {
    debug!(%wave_id, %task_id, %status, "updating wave task status");
    let key = wave_task_key(wave_id, task_id);

    let mut sql = String::from("UPDATE type::thing('wave_tasks', $id) SET status = $status");
    let stamp = match status {
        "running" => Some("started_at"),
        "done" | "failed" | "cancelled" => Some("completed_at"),
        _ => None,
    };
    if let Some(field) = stamp {
        sql.push_str(&format!(", {field} = $now"));
    }
    // A result is only recorded on completion (matches the original behavior).
    let result = result.filter(|_| stamp == Some("completed_at"));
    if result.is_some() {
        sql.push_str(", result = $result");
    }

    let mut q = db
        .query(sql)
        .bind(("id", key))
        .bind(("status", status.to_string()));
    if stamp.is_some() {
        q = q.bind(("now", db_now()));
    }
    if let Some(r) = result {
        q = q.bind(("result", r.to_string()));
    }
    q.await?
        .check()
        .with_context(|| format!("failed to update wave task '{wave_id}/{task_id}'"))?;
    Ok(())
}

pub async fn get_wave_task(
    db: &Db,
    wave_id: &str,
    task_id: &str,
) -> Result<Option<WaveTaskRecord>> {
    let key = wave_task_key(wave_id, task_id);
    let rows: Vec<WaveTaskRowWithId> = db
        .query(format!(
            "SELECT {WAVE_TASK_COLUMNS} FROM type::thing('wave_tasks', $id)"
        ))
        .bind(("id", key))
        .await?
        .check()?
        .take(0)?;
    // The key joins the ids with ':'. New ids can't contain ':', but rows
    // stored before that could share a key; return only the row that really
    // is (wave_id, task_id), never another wave's task.
    let task = rows.into_iter().next().map(|r| r.to_record()).transpose()?;
    Ok(task.filter(|t| t.wave_id == wave_id && t.task_id == task_id))
}

pub async fn list_wave_tasks(db: &Db, wave_id: &str) -> Result<Vec<WaveTaskRecord>> {
    let rows: Vec<WaveTaskRowWithId> = db
        .query(format!(
            "SELECT {WAVE_TASK_COLUMNS} FROM wave_tasks WHERE wave_id = $wave_id ORDER BY created_at ASC"
        ))
        .bind(("wave_id", wave_id.to_string()))
        .await?
        .check()?
        .take(0)?;
    Ok(collect_readable(
        rows,
        WaveTaskRowWithId::to_record,
        "wave task",
    ))
}
