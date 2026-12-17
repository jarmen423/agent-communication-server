//! Wire protocol for nats-hub.
//!
//! Every message on the bus is a JSON-serialised [`Envelope`].
//! Agents publish to `hub.send.<channel>` and the control plane
//! routes them to `channel.<name>` for subscribers.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use crate::origin::{OnBehalfOf, Origin, Reported};

/// What kind of payload is inside the envelope.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    /// Agent → agent or agent → channel communication.
    Message,
    /// A control / system message (registration, presence, route updates).
    Control,
    /// A human-authored message injected via `hub-interact`.
    Human,
    /// An agent status update (e.g. "thinking", "idle", "working").
    Status,
    /// A typed progress event during worker execution (see `event_type` in payload).
    Event,
}

/// Metadata attached to every envelope — identifies sender, intended
/// channel, and routing hints for the control plane.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Meta {
    /// Globally-unique message ID (auto-generated if absent).
    pub id: String,
    /// Sender identity (any string — agent name, human name, "system").
    pub from: String,
    /// Intended channel / topic (e.g. "agents.worker1", "humans.observers").
    pub channel: String,
    /// Optional direct recipient (bypasses broadcast on the channel).
    pub to: Option<String>,
    /// Timestamp (UTC, RFC 3339).
    pub timestamp: DateTime<Utc>,
    /// Kind of message.
    pub kind: MessageKind,
    /// Optional correlation ID for request/reply patterns.
    pub reply_to: Option<String>,
    /// Provenance (see [`Origin`]). The router replaces every trusted field;
    /// only `reported` survives from the client. Absent on envelopes from
    /// older hubs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
}

/// The unit of communication on the bus.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope {
    pub meta: Meta,
    /// Free-form JSON payload — agents decide their own schemas per channel.
    #[serde(default)]
    pub payload: serde_json::Value,
}

impl Envelope {
    /// Create a new envelope with auto-generated ID and current timestamp.
    pub fn new(
        from: impl Into<String>,
        channel: impl Into<String>,
        kind: MessageKind,
        payload: serde_json::Value,
    ) -> Self {
        Self {
            meta: Meta {
                id: Uuid::new_v4().to_string(),
                from: from.into(),
                channel: channel.into(),
                to: None,
                timestamp: Utc::now(),
                kind,
                reply_to: None,
                origin: None,
            },
            payload,
        }
    }

    /// Builder: set direct recipient.
    pub fn to(mut self, recipient: impl Into<String>) -> Self {
        self.meta.to = Some(recipient.into());
        self
    }

    /// Builder: set correlation ID.
    pub fn reply_to(mut self, id: impl Into<String>) -> Self {
        self.meta.reply_to = Some(id.into());
        self
    }

    /// Serialise to JSON bytes.
    pub fn to_json_bytes(&self) -> anyhow::Result<Vec<u8>> {
        Ok(serde_json::to_vec(self)?)
    }

    /// Deserialise from JSON bytes.
    pub fn from_json_bytes(data: &[u8]) -> anyhow::Result<Self> {
        Ok(serde_json::from_slice(data)?)
    }
}

/// Longest identity, in bytes.
///
/// Identities end up inside every subject the hub builds for an agent
/// (`hub.pub.<id>.…`, `channel.inbox.<id>`, `_INBOX.<id>.…`, the
/// `inbox-<id>` consumer and its `$JS.ACK.…` subjects), and nats-server
/// closes any connection that sends a protocol line longer than its
/// `max_control_line` (4096 bytes by default). Without a cap, one DM whose
/// `meta.to` is a few kilobytes of `[A-Za-z0-9_-]` made the router publish
/// an over-long `channel.inbox.<to>` and lose hub-server's shared connection.
/// 128 matches wave/task ids (`wave::MAX_ID_LEN`).
pub const MAX_IDENTITY_LEN: usize = 128;

/// Returns true when `identity` is a valid identity token: 1 to
/// [`MAX_IDENTITY_LEN`] characters from `[A-Za-z0-9_-]` and nothing else
/// (contract §4.1). NATS subjects use `.` as the token separator, so an
/// identity containing `.` or `*`/`>` would corrupt bound subjects; empty
/// identities are rejected too.
pub fn valid_identity(identity: &str) -> bool {
    !identity.is_empty()
        && identity.len() <= MAX_IDENTITY_LEN
        && identity
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Validates `identity` per [`valid_identity`], returning the offending string
/// in the error for diagnostics.
pub fn require_valid_identity(identity: &str) -> anyhow::Result<()> {
    if valid_identity(identity) {
        Ok(())
    } else {
        anyhow::bail!(
            "invalid identity '{identity}': must be 1 to {MAX_IDENTITY_LEN} of [A-Za-z0-9_-] (no '.', '*', '>')"
        )
    }
}

/// Identities the hub uses for its own components. `hub-admin` refuses to
/// mint agent credentials for them, so no agent can pose as the router
/// (`hub-server`, also the NATS service user), the wave orchestrator
/// (`hub-orchestrator`), the file-lock service (`hub-locks`) or the legacy
/// visualizer bridge (`visualizer`).
pub const RESERVED_IDENTITIES: &[&str] =
    &["hub-server", "hub-orchestrator", "hub-locks", "visualizer"];

/// True when `identity` is reserved for a hub component
/// ([`RESERVED_IDENTITIES`]).
pub fn reserved_identity(identity: &str) -> bool {
    RESERVED_IDENTITIES.contains(&identity)
}

/// Subject conventions used through nats-hub.
///
/// Clients publish on *bound* subjects that embed their identity
/// (`hub.pub.<identity>.<channel>`, `hub.register.<identity>`,
/// `hub.presence.<identity>`, `hub.api.<identity>.<op>`); the router trusts
/// the identity in the subject — which NATS ACLs can pin to the connection's
/// credentials — over any `meta.from` the payload asserts. `hub.send.*` and
/// bare `hub.register`/`hub.presence`/`hub.api.<op>` are the legacy,
/// self-asserted forms kept for compatibility until
/// `--require-bound-identity` removes them.
pub mod subjects {
    /// Agents publish messages here: `hub.send.<channel>` (legacy,
    /// self-asserted identity). The control plane subscribes to `hub.send.>`.
    pub const SEND_PREFIX: &str = "hub.send";

    /// Bound-send prefix: `hub.pub.<identity>.<channel>`. The control plane
    /// subscribes to `hub.pub.*.>` and overwrites `meta.from` with the
    /// `<identity>` token from the subject.
    pub const PUB_PREFIX: &str = "hub.pub";

    /// The control plane publishes routed messages here: `channel.<name>`.
    pub const CHANNEL_PREFIX: &str = "channel";

    /// Registration subject for agents joining the bus.
    pub const REGISTER: &str = "hub.register";

    /// Presence / heartbeat subject.
    pub const PRESENCE: &str = "hub.presence";

    /// Default NATS request-reply inbox prefix.
    pub const INBOX_ROOT: &str = "_INBOX";

    /// Longest subject the hub publishes to, in bytes: far below
    /// nats-server's default `max_control_line` (4096 bytes), which bounds
    /// the whole `HPUB <subject> <reply> <hdr> <total>` line, and above any
    /// subject built from valid identities and wave/task ids.
    pub const MAX_SUBJECT_LEN: usize = 1024;

    /// True when `subject` is safe to publish to verbatim: 1 to
    /// [`MAX_SUBJECT_LEN`] bytes of non-empty `.`-separated tokens made of
    /// printable ASCII, with no `*` or `>` anywhere (a literal subject, never
    /// a wildcard).
    ///
    /// The router checks every destination it computes with this, so nothing
    /// a client sends makes hub-server publish whitespace (NATS refuses it;
    /// under `--durable` the ingress message was retried forever), a
    /// wildcard (delivered to every wildcard subscriber of that subtree),
    /// control bytes, or a line long enough for nats-server to drop
    /// hub-server's connection.
    pub fn is_literal_subject(subject: &str) -> bool {
        !subject.is_empty()
            && subject.len() <= MAX_SUBJECT_LEN
            && subject.split('.').all(|token| {
                !token.is_empty()
                    && token
                        .bytes()
                        .all(|b| b.is_ascii_graphic() && b != b'*' && b != b'>')
            })
    }

    /// Per-identity request-reply inbox prefix `_INBOX.<identity>`
    /// (contract C1). Clients connect with this prefix so their replies land
    /// under `_INBOX.<identity>.>`, the only inbox subtree the generated
    /// NATS permissions let that identity subscribe.
    pub fn reply_inbox_prefix(identity: &str) -> String {
        format!("{INBOX_ROOT}.{identity}")
    }

    /// Build a legacy send subject: `hub.send.<channel>`.
    pub fn send(channel: &str) -> String {
        format!("{SEND_PREFIX}.{channel}")
    }

    /// Build a bound send subject: `hub.pub.<identity>.<channel>`.
    pub fn send_bound(identity: &str, channel: &str) -> String {
        format!("{PUB_PREFIX}.{identity}.{channel}")
    }

    /// Build a bound registration subject: `hub.register.<identity>`.
    pub fn register_bound(identity: &str) -> String {
        format!("{REGISTER}.{identity}")
    }

    /// Build a bound heartbeat subject: `hub.presence.<identity>`.
    pub fn presence_bound(identity: &str) -> String {
        format!("{PRESENCE}.{identity}")
    }

    /// Build a channel subject: `channel.<name>`.
    pub fn channel(name: &str) -> String {
        format!("{CHANNEL_PREFIX}.{name}")
    }

    /// Build an inbox subject for direct messaging: `channel.inbox.<identity>`.
    /// Used when `Envelope.meta.to` is set — the router routes to this subject
    /// instead of the broadcast channel.
    pub fn inbox(identity: &str) -> String {
        format!("{CHANNEL_PREFIX}.inbox.{identity}")
    }

    /// Wave-level broadcast channel: `channel.wave.<wave-id>`.
    pub fn wave(wave_id: &str) -> String {
        format!("{CHANNEL_PREFIX}.wave.{wave_id}")
    }

    /// Per-task channel within a wave: `channel.wave.<wave-id>.task.<task-id>`.
    pub fn wave_task(wave_id: &str, task_id: &str) -> String {
        format!("{CHANNEL_PREFIX}.wave.{wave_id}.task.{task_id}")
    }

    /// Hub send channel name for a wave (no `channel.` prefix).
    pub fn wave_channel_name(wave_id: &str) -> String {
        format!("wave.{wave_id}")
    }

    /// Hub send channel name for a wave task.
    pub fn wave_task_channel_name(wave_id: &str, task_id: &str) -> String {
        format!("wave.{wave_id}.task.{task_id}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_length_is_capped() {
        let longest = "a".repeat(MAX_IDENTITY_LEN);
        assert!(valid_identity(&longest));
        // Regression: no upper bound let a multi-kilobyte `meta.to` through,
        // and the router's `channel.inbox.<to>` then overflowed NATS's
        // 4096-byte control line, so the server dropped hub-server's
        // connection.
        for len in [MAX_IDENTITY_LEN + 1, 4096, 5000] {
            let id = "a".repeat(len);
            assert!(!valid_identity(&id), "{len}-byte identity accepted");
            let err = require_valid_identity(&id).unwrap_err().to_string();
            assert!(err.contains("1 to 128"), "{err}");
        }
    }

    #[test]
    fn literal_subjects_have_no_wildcards_whitespace_or_excess_length() {
        use subjects::{is_literal_subject, MAX_SUBJECT_LEN};
        for ok in [
            "a",
            "channel.inbox.bob",
            "channel.task.4f0c-9",
            "x.$JS.y",
            "a:b@c",
        ] {
            assert!(is_literal_subject(ok), "{ok:?} rejected");
        }
        let long = "a".repeat(MAX_SUBJECT_LEN + 1);
        for bad in [
            "",
            ".",
            "a.",
            ".a",
            "a..b",
            "a b",
            "a\tb",
            "a\r\nPUB x 1",
            "a.*",
            "a.>",
            "a*b",
            "a>b",
            "a\u{0}",
            "a\u{7f}",
            "caf\u{e9}",
            long.as_str(),
        ] {
            assert!(!is_literal_subject(bad), "{bad:?} accepted");
        }
        assert!(is_literal_subject(&"a".repeat(MAX_SUBJECT_LEN)));
    }

    #[test]
    fn identities_are_one_ascii_token() {
        for bad in [
            "",
            "a.b",
            "a*",
            "*",
            ">",
            "a b",
            "a\n",
            "a\0",
            "café",
            "bоb",
            "a\u{200b}b",
        ] {
            assert!(!valid_identity(bad), "{bad:?} accepted");
        }
        for ok in ["a", "A-z_09", "hub-server", "-", "_"] {
            assert!(valid_identity(ok), "{ok:?} rejected");
        }
    }
}
