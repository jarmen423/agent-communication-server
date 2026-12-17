use anyhow::{bail, Context, Result};
use clap::Parser;
use std::collections::BTreeSet;

#[derive(Parser)]
#[command(name = "hub-server", about = "Run the nats-hub control plane router")]
pub(super) struct Args {
    /// Seconds allowed for graceful shutdown after SIGTERM or SIGINT.
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..))]
    pub(super) shutdown_timeout: u32,

    /// NATS server URL
    #[arg(long, default_value = "nats://127.0.0.1:4222")]
    pub(super) nats_url: String,

    /// Path to the SurrealDB persistent store. When provided, the server
    /// attaches a Storage backend for the agent registry and message
    /// history. Omit (or pass an empty value) to run in-memory only.
    #[cfg(feature = "storage-surreal")]
    #[arg(long, default_value = "nats_hub.db")]
    pub(super) db_path: String,

    /// Address for the Prometheus-compatible `/metrics` endpoint. It has no
    /// authentication: bind it to loopback or a private interface.
    #[arg(long)]
    pub(super) metrics_addr: Option<String>,

    /// Where the security audit log goes, one JSON object per line:
    /// `stderr` (default), `stdout`, `off`, or a file path (appended to,
    /// created 0600, reopened after logrotate moves it). Falls back to env
    /// NATS_HUB_AUDIT_LOG. See docs/AUDIT_LOG.md.
    #[arg(long, value_name = "DEST")]
    pub(super) audit_log: Option<String>,

    /// Agent liveness TTL (seconds): an agent that neither registers nor
    /// sends a heartbeat for this long is audited as `agent_left`. Falls
    /// back to env NATS_HUB_AGENT_LIVENESS_SECS, then 90.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    pub(super) agent_liveness_secs: Option<u64>,

    /// Address for the WebSocket bridge (visualizer). When set (e.g.
    /// `127.0.0.1:9191`), serves a live event stream at /ws and static
    /// files from --static-dir.
    #[arg(long)]
    pub(super) ws_addr: Option<String>,

    /// Directory to serve static files from (visualizer HTML/JS/CSS).
    #[arg(long)]
    pub(super) static_dir: Option<String>,

    /// Shared secret required on the WS upgrade as `?token=` in the URL.
    /// Falls back to env HUB_WS_TOKEN. Required for non-loopback --ws-addr
    /// unless --ws-insecure is given.
    #[arg(long)]
    pub(super) ws_token: Option<String>,

    /// Additional allowed `Origin` for the WS endpoint (repeatable).
    /// Loopback spellings (localhost/127.0.0.1/[::1]) are allowed by
    /// default; entries are normalized — case, trailing `/` and default
    /// ports don't matter.
    #[arg(long = "ws-allow-origin")]
    pub(super) ws_allow_origin: Vec<String>,

    /// Sender identity stamped on envelopes the bridge publishes to the bus.
    /// Falls back to env HUB_WS_IDENTITY, then `human`.
    #[arg(long)]
    pub(super) ws_identity: Option<String>,

    /// Allow a non-loopback --ws-addr without --ws-token. INSECURE: only
    /// for trusted networks.
    #[arg(long)]
    pub(super) ws_insecure: bool,

    /// Drop messages on the legacy self-asserted subjects (`hub.send.>`,
    /// bare `hub.register`/`hub.presence`, `hub.api.<op>`). Every sender
    /// must use the bound subjects that pin identity into the subject
    /// (contract §4.1). Default off during the migration window.
    #[arg(long)]
    pub(super) require_bound_identity: bool,

    /// Durable delivery over JetStream: sends survive a router restart,
    /// DMs wait for offline agents, task channels are kept for resume, and
    /// several hub-servers share one routing consumer. Needs a nats-server
    /// with JetStream enabled. Off = plain core NATS (see docs/DELIVERY.md).
    #[arg(long)]
    pub(super) durable: bool,

    /// JSON file with stream names/limits for --durable (any subset of the
    /// fields in docs/DELIVERY.md). Falls back to env NATS_HUB_DELIVERY_CONFIG.
    #[arg(long, value_name = "PATH", requires = "durable")]
    pub(super) delivery_config: Option<std::path::PathBuf>,

    /// Identity allowed to call query-API write ops (wave.*/session.*
    /// mutations). Repeatable; env `NATS_HUB_API_ADMINS` (comma-separated)
    /// is merged in.
    #[arg(long = "api-admin")]
    pub(super) api_admin: Vec<String>,

    /// Label stamped on every routed envelope as `origin.tenant`: one or more
    /// of [A-Za-z0-9_-], at most 64 bytes. Falls back to env NATS_HUB_TENANT.
    /// Unset = no `origin.tenant`.
    #[arg(long)]
    pub(super) tenant: Option<String>,

    /// Bound identity allowed to write the identity manifest. Repeatable; env
    /// `NATS_HUB_MANIFEST_WRITERS` (comma-separated) is merged in. Needs
    /// --db-path.
    #[arg(long = "manifest-writer")]
    pub(super) manifest_writer: Vec<String>,

    /// Directory the `backup.export` op (and `hub-server backup`) writes
    /// into. Without it the op is disabled. Callers only pick a file name.
    #[arg(long)]
    pub(super) backup_dir: Option<std::path::PathBuf>,

    /// Worker liveness TTL (seconds) for wave orchestration: a worker
    /// silent longer than this loses its running wave tasks. Falls back
    /// to env NATS_HUB_WAVE_LIVENESS_SECS, then 90.
    #[cfg(feature = "storage-surreal")]
    #[arg(long)]
    pub(super) wave_liveness_secs: Option<u64>,

    /// Lock holder liveness TTL (seconds) for file locks: a holder silent
    /// on hub.presence longer than this loses its locks. Falls back to env
    /// NATS_HUB_LOCK_LIVENESS_SECS, then 90.
    #[cfg(feature = "storage-surreal")]
    #[arg(long)]
    pub(super) lock_liveness_secs: Option<u64>,

    /// Envelope retention: prune history older than N days, in bounded
    /// batches from a background task. Off by default. Envelopes on
    /// channels a live wave/session still uses are never pruned.
    #[cfg(feature = "storage-surreal")]
    #[arg(long)]
    pub(super) retention_days: Option<u64>,

    /// Envelope retention: cap total stored envelopes at N (oldest
    /// unprotected rows go first). Off by default.
    #[cfg(feature = "storage-surreal")]
    #[arg(long)]
    pub(super) retention_max_envelopes: Option<u64>,

    /// How long terminal (closed/failed/cancelled) waves and sessions are
    /// kept, in days — record plus all of their channels' envelopes.
    /// Defaults to max(4 * --retention-days, 30) when --retention-days is
    /// set; terminal state is never pruned otherwise.
    #[cfg(feature = "storage-surreal")]
    #[arg(long)]
    pub(super) retention_terminal_days: Option<u64>,

    /// Max rows deleted per retention statement. Default 1000.
    #[cfg(feature = "storage-surreal")]
    #[arg(long)]
    pub(super) retention_batch_size: Option<usize>,

    /// Seconds between retention passes. Default 3600.
    #[cfg(feature = "storage-surreal")]
    #[arg(long)]
    pub(super) retention_interval_secs: Option<u64>,

    /// Operator subcommands. Bare `hub-server` (no subcommand) runs the
    /// router — all flags above apply to that mode.
    #[command(subcommand)]
    pub(super) command: Option<HubCommand>,
}

impl Args {
    /// `--audit-log` / `NATS_HUB_AUDIT_LOG`, default stderr.
    pub(super) fn audit_destination(&self) -> Result<nats_hub::audit::Destination> {
        let dest = self
            .audit_log
            .clone()
            .or_else(|| std::env::var("NATS_HUB_AUDIT_LOG").ok())
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| "stderr".to_string());
        dest.parse()
            .map_err(anyhow::Error::msg)
            .context("--audit-log")
    }

    /// `--agent-liveness-secs` / `NATS_HUB_AGENT_LIVENESS_SECS`, default 90.
    pub(super) fn agent_liveness(&self) -> Result<std::time::Duration> {
        let secs = match self.agent_liveness_secs {
            Some(secs) => secs,
            None => match std::env::var("NATS_HUB_AGENT_LIVENESS_SECS") {
                Ok(raw) if !raw.is_empty() => raw
                    .parse::<u64>()
                    .ok()
                    .filter(|secs| *secs >= 1)
                    .with_context(|| {
                        format!("NATS_HUB_AGENT_LIVENESS_SECS {raw:?}: must be a whole number >= 1")
                    })?,
                _ => nats_hub::router::DEFAULT_AGENT_LIVENESS.as_secs(),
            },
        };
        Ok(std::time::Duration::from_secs(secs))
    }

    /// The validated `--tenant` / `NATS_HUB_TENANT` label.
    pub(super) fn tenant_label(&self) -> Result<Option<String>> {
        let label = self
            .tenant
            .clone()
            .or_else(|| std::env::var("NATS_HUB_TENANT").ok())
            .filter(|t| !t.is_empty());
        if let Some(label) = &label {
            if !nats_hub::protocol::valid_identity(label) || label.len() > 64 {
                bail!("--tenant {label:?}: must be 1 to 64 of [A-Za-z0-9_-]");
            }
        }
        Ok(label)
    }

    /// The validated `--manifest-writer` / `NATS_HUB_MANIFEST_WRITERS` set. A
    /// writer without storage is an error: its manifest could never be
    /// written.
    pub(super) fn manifest_writers(&self) -> Result<BTreeSet<String>> {
        let mut writers: BTreeSet<String> = self.manifest_writer.iter().cloned().collect();
        if let Ok(from_env) = std::env::var("NATS_HUB_MANIFEST_WRITERS") {
            writers.extend(
                from_env
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from),
            );
        }
        for writer in &writers {
            nats_hub::manifest::check_identity(writer)
                .map_err(anyhow::Error::msg)
                .with_context(|| format!("--manifest-writer {writer:?}"))?;
        }
        if !writers.is_empty() && self.db_path.is_empty() {
            bail!(
                "--manifest-writer needs --db-path: without storage the manifest can't be written"
            );
        }
        Ok(writers)
    }
}

#[derive(clap::Subcommand)]
pub(super) enum HubCommand {
    /// Write a consistent backup of the RUNNING hub-server's database by
    /// calling the admin-only `backup.export` query-API op. The export
    /// lands on the hub host as <--backup-dir of that hub-server>/<--name>
    /// (the file must not already exist).
    Backup {
        /// NATS server URL
        #[arg(long, default_value = "nats://127.0.0.1:4222")]
        nats_url: String,

        /// Caller identity for the bound api subject (defaults to
        /// NATS_HUB_IDENTITY). Must be in the hub's --api-admin list when
        /// API authorization is enforced.
        #[arg(long)]
        identity: Option<String>,

        /// File name inside the running hub-server's --backup-dir
        /// ([A-Za-z0-9._-], no '/'). Default: hub-<UTC timestamp>.surql
        #[arg(long)]
        name: Option<String>,
    },

    /// Restore a `hub-server backup` export into a FRESH --db-path.
    /// Offline: the hub-server owning that path must be stopped first
    /// (RocksDB is single-writer), and the path must be empty.
    #[cfg(feature = "storage-surreal")]
    Restore {
        /// Fresh SurrealDB path to restore into (must not exist or be empty)
        #[arg(long)]
        db_path: String,

        /// The .surql export file produced by `hub-server backup`
        #[arg(long)]
        from: std::path::PathBuf,
    },
}
