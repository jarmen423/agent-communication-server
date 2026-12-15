//! # nats-hub server
//!
//! BUSL-1.1 server implementation. For Apache-2.0 messaging integrations,
//! depend on `nats-hub-client`. Moved client APIs are re-exported here so
//! existing `nats_hub::…` paths remain compatible.
//!
//! A NATS-based communication layer with control plane routing for
//! agent-to-agent and human-to-agent messaging. Built in Rust with
//! `async-nats` and optional SurrealDB persistence.
//!
//! ## Quick Start
//!
//! ```no_run
//! use nats_hub::{HubClient, MessageKind};
//! use serde_json::json;
//!
//! # async fn example() -> anyhow::Result<()> {
//! // Connect with an identity — auto-stamped on every message
//! let client = HubClient::connect("nats://127.0.0.1:4222", "my-agent").await?;
//!
//! // Broadcast to a channel (all subscribers see it)
//! client.send_message("agents.broadcast", json!({"hello": "world"})).await?;
//!
//! // Direct message a specific agent (private DM via inbox routing)
//! client.send_to("worker-1", "tasks", json!({"prompt": "do work"})).await?;
//!
//! // Subscribe to your inbox (private messages addressed to you)
//! let mut inbox = client.subscribe_inbox().await?;
//! while let Some(env) = inbox.recv().await {
//!     println!("got DM from {}: {}", env.meta.from, env.payload);
//! }
//! # Ok(())
//! # }
//! ```
//!
//! ## Architecture
//!
//! ```text
//!  Agent ──hub.pub.<id>.<channel>──▶ Router ──channel.<name>──▶ Subscribers
//!                                    │
//!                     meta.to set?   │
//!                     ├── yes → channel.inbox.<to>   (private DM)
//!                     └── no  → channel.<channel>     (broadcast)
//!
//!  Router ──async mirror──▶ SurrealDB (message history, agent registry)
//! ```
//!
//! ## Communication Patterns
//!
//! - **Broadcast**: `send_message(channel, payload)` — all subscribers see it
//! - **DM**: `send_to(agent, channel, payload)` — only that agent's inbox
//! - **Reply**: `send_reply(&original, payload)` — DM + correlation ID
//! - **Task channel**: `hub-delegate` creates isolated `task.<uuid>` channels
//!
//! ## Feature Flags
//!
//! - `default` (includes `storage-surreal`): SurrealDB persistence backend
//! - `storage-surreal`: SurrealDB with embedded RocksDB
//! - `no-storage`: Pure NATS transport, no persistence (lighter dependency tree)
//!
//! ## Storage Trait
//!
//! The [`Storage`] trait (implemented by `SurrealStorage` when
//! `storage-surreal` is enabled) provides:
//! - `store_envelope()` / `query_history()` — message history
//! - `register_agent()` / `find_agents()` — agent registry
//! - `get_thread()` / `link_reply()` — conversation threading
//! - `list_pending()` — unanswered messages for an agent

pub mod audit;
pub use nats_hub_client::client;
pub use nats_hub_client::connect_opts;
pub mod delivery;
pub use nats_hub_client::events;
pub mod locks;
pub mod manifest;
pub mod orchestrator;
pub use nats_hub_client::protocol;
pub mod query_api;
pub use nats_hub_client::query_api_client;
pub mod router;
pub mod storage;
pub mod wave;
pub mod ws_bridge;

#[cfg(feature = "tui")]
pub use nats_hub_client::tui;

// ── Public API: core types ────────────────────────────────────

pub use client::{AgentInfo, AgentRegistry, HubClient};
pub use connect_opts::HubConnectOptions;
pub use events::{
    event_payload, event_summary, format_event_line, resolve_watch_target, WatchQuery, WatchTarget,
};
pub use manifest::{IdentityManifest, ManifestRecord};
pub use protocol::{subjects, Envelope, MessageKind, Meta, OnBehalfOf, Origin, Reported};
pub use router::{ControlPlane, RoutingTable};

// ── Public API: storage types ─────────────────────────────────
//
// The `Storage` trait and its record/query types have no backend
// dependency, so they are always available (the query API and the router
// work against `dyn Storage`). Only the SurrealDB backend is feature-gated.

pub use storage::{
    AgentFilter, AgentRecord, EnvelopeRecord, HistoryQuery, LockRecord, SessionFilter,
    SessionRecord, Storage, WaveRecord, WaveTaskRecord,
};

#[cfg(feature = "storage-surreal")]
pub use storage::SurrealStorage;

// The analytics module is always compiled (its `metrics` submodule has no
// storage dependency, so `MetricsCollector` is available in `--features
// no-storage` mode). The storage-dependent `Analytics` trait + `SurrealAnalytics`
// re-exports below are gated.
pub mod analytics;
pub use analytics::{ActivityStats, ChannelStats, DataPoint, Interval, LatencyStats, TimeRange};
#[cfg(feature = "storage-surreal")]
pub use analytics::{Analytics, SurrealAnalytics};

// Always available — no storage dependency.
pub use analytics::metrics::MetricsCollector;

pub use wave::{evaluate_merge_gate, validate_tasks, WaveTaskInput};

pub use query_api::{ApiAuthz, ApiRequest, ApiResponse, Caller};
pub use query_api_client::ApiClient;
