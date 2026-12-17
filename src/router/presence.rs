//! Registrations, heartbeats, and which agents are online.
//!
//! `hub.register(.<identity>)` and `hub.presence(.<identity>)` feed the
//! in-memory registry and the storage mirror, as before. On top of that the
//! router keeps the set of agents it has heard from within the agent
//! liveness TTL, and audits the changes: `agent_joined` when one that was
//! not online registers or sends a heartbeat, `agent_left` when one goes
//! silent for the TTL. There is no "leave" message in the protocol, so
//! silence is the only signal.

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, Result};
use tracing::{debug, info, warn};

use super::mirror::MirrorOp;
use super::routing::bound_identity_subject;
use super::state::{on_subject, RouterCore};
use super::ControlPlane;
use crate::audit::{self, Fields, Reason};
use crate::protocol::{subjects, valid_identity, Envelope};
use crate::storage::AgentRecord;

/// Default agent liveness TTL: the same 90 s as wave workers and lock
/// holders (agents send a heartbeat every 30 s).
pub const DEFAULT_AGENT_LIVENESS: Duration = Duration::from_secs(90);

/// Agents tracked as online. Past this an agent still registers and routes
/// normally; it just gets no join/leave events.
const MAX_ONLINE: usize = 100_000;

/// The agents heard from within the liveness TTL.
pub(super) struct Presence {
    pub(super) ttl: Duration,
    online: std::sync::Mutex<HashSet<String>>,
}

impl Default for Presence {
    fn default() -> Self {
        Self::with_ttl(DEFAULT_AGENT_LIVENESS)
    }
}

impl Presence {
    pub(super) fn with_ttl(ttl: Duration) -> Self {
        Self {
            ttl,
            online: Default::default(),
        }
    }

    /// Mark `identity` online. True when it was not: it just joined.
    pub(super) fn arrive(&self, identity: &str) -> bool {
        let mut online = self.online.lock().unwrap();
        if online.contains(identity) || online.len() >= MAX_ONLINE {
            return false;
        }
        online.insert(identity.to_string())
    }

    /// Forget everyone who is not in `alive`. Returns who left.
    pub(super) fn expire(&self, alive: &HashSet<String>) -> Vec<String> {
        let mut online = self.online.lock().unwrap();
        let left: Vec<String> = online.difference(alive).cloned().collect();
        for identity in &left {
            online.remove(identity);
        }
        left
    }

    fn len(&self) -> usize {
        self.online.lock().unwrap().len()
    }

    /// How often to look for agents that went silent.
    pub(super) fn sweep_period(&self) -> Duration {
        (self.ttl / 3).clamp(Duration::from_secs(1), Duration::from_secs(10))
    }
}

/// How a register/presence subject carries the caller's identity.
enum BoundIdentity {
    /// Bound subject with a valid identity token.
    Bound(String),
    /// Legacy subject, allowed while `--require-bound-identity` is off.
    Legacy,
    /// Drop the message.
    Drop,
}

impl RouterCore {
    /// Identity bound to `subject` when it is a bound register/presence
    /// subject, handling validation + legacy-policy bookkeeping.
    fn bound_or_legacy_identity(&self, subject: &str, prefix: &str) -> BoundIdentity {
        match bound_identity_subject(subject, prefix) {
            Some(ident) if valid_identity(ident) => BoundIdentity::Bound(ident.to_string()),
            Some(bad) => {
                warn!(%subject, identity = %bad, "invalid identity in bound subject, dropping");
                audit::emit(Reason::InvalidIdentity, on_subject(subject));
                BoundIdentity::Drop
            }
            None => {
                if self.legacy_subject(subject) {
                    BoundIdentity::Legacy
                } else {
                    BoundIdentity::Drop
                }
            }
        }
    }

    /// Decode a registration or heartbeat and resolve whose it is.
    fn feed_identity(&self, subject: &str, payload: &[u8], prefix: &str) -> Option<FeedMessage> {
        let env = match Envelope::from_json_bytes(payload) {
            Ok(env) => env,
            Err(e) => {
                warn!(%subject, error = %e, "failed to decode registration or presence envelope");
                audit::emit(Reason::Undecodable, on_subject(subject));
                return None;
            }
        };
        let bound = match self.bound_or_legacy_identity(subject, prefix) {
            BoundIdentity::Bound(id) => Some(id),
            BoundIdentity::Legacy => None,
            BoundIdentity::Drop => return None,
        };
        let identity = match bound {
            Some(id) => id,
            None => claimed_identity(subject, &env)?.to_string(),
        };
        Some(FeedMessage { identity, env })
    }

    /// `hub.register` / `hub.register.<identity>`: record identity +
    /// capabilities (replacing any previous capabilities) and persist the
    /// registration. On the bound subject the identity comes from the
    /// subject token, not from `payload.identity`.
    pub(crate) async fn on_register(&self, subject: &str, payload: &[u8]) {
        let Some(FeedMessage { identity, env }) =
            self.feed_identity(subject, payload, subjects::REGISTER)
        else {
            return;
        };
        let caps: Vec<String> = env
            .payload
            .get("capabilities")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();

        info!(identity = %identity, ?caps, "agent registered");
        self.registry.register(identity.clone(), caps.clone()).await;
        self.routing.set_capabilities(&identity, &caps).await;
        self.note_online(&identity, Reason::Registered);

        let now = chrono::Utc::now();
        self.enqueue(MirrorOp::Register(AgentRecord {
            identity,
            capabilities: caps,
            last_seen: now,
            registered_at: now,
            metadata: serde_json::json!({}),
        }));
    }

    /// `hub.presence` / `hub.presence.<identity>`: refresh liveness only.
    /// Capabilities are preserved (an unknown agent is added with none
    /// until it registers). On the bound subject the identity comes from
    /// the subject token.
    pub(crate) async fn on_presence(&self, subject: &str, payload: &[u8]) {
        let Some(FeedMessage { identity, .. }) =
            self.feed_identity(subject, payload, subjects::PRESENCE)
        else {
            return;
        };
        debug!(identity = %identity, "heartbeat received");
        self.registry.touch(&identity).await;
        self.note_online(&identity, Reason::Heartbeat);
        self.enqueue(MirrorOp::Touch(identity));
    }

    /// Record that `identity` was just heard from; audit it if that is news.
    fn note_online(&self, identity: &str, how: Reason) {
        if self.presence.arrive(identity) {
            audit::emit(
                how,
                Fields {
                    identity: Some(identity),
                    ..Default::default()
                },
            );
            self.publish_online();
        }
    }

    /// Treat every agent the registry knows as alive as already online,
    /// without events: after a restart the hub has not seen anybody *join*.
    pub(crate) async fn seed_presence(&self) {
        for agent in self.registry.find_alive(self.liveness_secs()).await {
            self.presence.arrive(&agent.identity);
        }
        self.publish_online();
    }

    /// Audit every online agent that has been silent for the liveness TTL.
    pub(crate) async fn sweep_presence(&self) {
        let alive: HashSet<String> = self
            .registry
            .find_alive(self.liveness_secs())
            .await
            .into_iter()
            .map(|agent| agent.identity)
            .collect();
        let left = self.presence.expire(&alive);
        if left.is_empty() {
            return;
        }
        for identity in &left {
            info!(identity = %identity, ttl_secs = self.presence.ttl.as_secs(), "agent went silent");
            audit::emit(
                Reason::PresenceTimeout,
                Fields {
                    identity: Some(identity),
                    ..Default::default()
                },
            );
        }
        self.publish_online();
    }

    fn liveness_secs(&self) -> i64 {
        self.presence.ttl.as_secs().max(1) as i64
    }

    fn publish_online(&self) {
        if let Some(metrics) = &self.metrics {
            metrics
                .agents_online
                .store(self.presence.len() as u64, Ordering::Relaxed);
        }
    }
}

struct FeedMessage {
    identity: String,
    env: Envelope,
}

/// Identity a legacy register/presence message applies to:
/// `payload.identity`, when it is a valid identity.
fn claimed_identity<'a>(subject: &str, env: &'a Envelope) -> Option<&'a str> {
    let claimed = env.payload.get("identity").and_then(|v| v.as_str())?;
    if valid_identity(claimed) {
        Some(claimed)
    } else {
        warn!(identity = %claimed, "invalid identity in legacy register/presence payload, dropping");
        audit::emit(Reason::InvalidIdentity, on_subject(subject));
        None
    }
}

impl ControlPlane {
    /// Registration + presence subscriptions (legacy and bound), merged.
    pub(super) async fn subscribe_feeds(
        &self,
    ) -> Result<futures_util::stream::SelectAll<async_nats::Subscriber>> {
        let mut subs = Vec::new();
        for subject in [
            subjects::REGISTER.to_string(),
            format!("{}.*", subjects::REGISTER),
            subjects::PRESENCE.to_string(),
            format!("{}.*", subjects::PRESENCE),
        ] {
            subs.push(
                self.nats
                    .subscribe(subject.clone())
                    .await
                    .with_context(|| format!("control plane: subscribe to {subject} failed"))?,
            );
        }
        Ok(futures_util::stream::select_all(subs))
    }

    /// One registration or heartbeat message.
    pub(super) async fn on_feed(&self, msg: &async_nats::Message) {
        let subject = msg.subject.as_str();
        if subject == subjects::REGISTER || subject.starts_with("hub.register.") {
            self.core.on_register(subject, &msg.payload).await;
        } else {
            self.core.on_presence(subject, &msg.payload).await;
        }
    }

    /// A ticker for [`RouterCore::sweep_presence`].
    pub(super) fn presence_ticker(&self) -> tokio::time::Interval {
        let mut tick = tokio::time::interval(self.core.presence.sweep_period());
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick
    }
}
