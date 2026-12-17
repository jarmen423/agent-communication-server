//! Router state and per-message routing/registration logic, independent of
//! the NATS connection so it can be exercised without a server.

use std::sync::{Arc, OnceLock};

use tracing::{debug, info, warn};

use super::mirror::{MirrorOp, StorageMirror};
use super::routing::{
    bound_identity_subject, bound_send_subject, channel_from_send_subject, route_channel,
    RoutingTable,
};
use crate::client::AgentRegistry;
use crate::manifest::stamp::{stamp, Sender};
use crate::manifest::IdentityManifest;
use crate::protocol::{subjects, valid_identity, Envelope};
use crate::storage::AgentRecord;
use crate::MetricsCollector;

/// NATS's default `max_payload`, used until a connection says otherwise.
const DEFAULT_MAX_PAYLOAD: usize = 1 << 20;

/// Bytes of a durable republish's `Nats-Msg-Id` header block other than the
/// sender and message id: the version line, the header name, the value's
/// `hub-router:` prefix and `:` separator, and the line endings.
pub(super) const ROUTER_HEADER_OVERHEAD: usize = 64;

/// Router state and per-message logic, independent of the NATS connection
/// (so it can be exercised without a server).
pub(crate) struct RouterCore {
    pub(super) routing: RoutingTable,
    pub(super) published_notices: std::sync::Mutex<super::accept::PublishedNotices>,
    pub(super) replies: super::accept::SharedReplies,
    pub(super) negative_replies: std::sync::Mutex<super::accept::NegativeReplies>,
    pub(super) registry: AgentRegistry,
    pub(super) metrics: Option<Arc<MetricsCollector>>,
    /// When true, legacy self-asserted subjects (`hub.send.*`, `hub.register`,
    /// `hub.presence`) are dropped instead of routed; only bound subjects
    /// carrying the connection's identity are accepted.
    pub(super) require_bound: bool,
    /// Optional WS bridge broadcast channel. When set, every routed envelope
    /// is serialized to JSON and pushed to all connected visualizer clients.
    pub(super) ws_event_tx: Option<crate::ws_bridge::EventTx>,
    /// Set once by `ControlPlane::run` when storage is attached.
    pub(super) mirror: OnceLock<StorageMirror>,
    /// Who owns each identity, for stamping `meta.origin`.
    pub(super) manifest: Arc<IdentityManifest>,
    /// `--tenant`, stamped as `origin.tenant`.
    pub(super) tenant: Option<String>,
    /// Largest publish NATS accepts.
    pub(super) max_payload: usize,
    /// Durable routing republishes with a `Nats-Msg-Id` header, which counts
    /// against `max_payload`. Over the limit, that publish would fail and the
    /// ingress message would be retried forever, so leave room for it.
    pub(super) reserve_router_header: bool,
}

impl RouterCore {
    pub(crate) fn new() -> Self {
        Self {
            routing: RoutingTable::new(),
            published_notices: Default::default(),
            replies: Default::default(),
            negative_replies: Default::default(),
            registry: AgentRegistry::new(),
            metrics: None,
            require_bound: false,
            ws_event_tx: None,
            mirror: OnceLock::new(),
            manifest: Arc::new(IdentityManifest::default()),
            tenant: None,
            max_payload: DEFAULT_MAX_PAYLOAD,
            reserve_router_header: false,
        }
    }

    /// A message arrived on a legacy, self-asserted subject. Either count it
    /// and let the caller continue (compat mode) or count it and tell the
    /// caller to drop it (`--require-bound-identity`).
    fn legacy_subject(&self, subject: &str) -> bool {
        if let Some(metrics) = &self.metrics {
            metrics.record_unbound();
        }
        if self.require_bound {
            warn!(%subject, "dropping legacy unbound subject (require-bound-identity)");
            return false;
        }
        true
    }

    /// Identity bound to `subject` when it is a bound register/presence
    /// subject, handling validation + legacy-policy bookkeeping. `None`
    /// means the caller must drop the message.
    fn bound_or_legacy_identity(&self, subject: &str, prefix: &str) -> BoundIdentity {
        match bound_identity_subject(subject, prefix) {
            Some(ident) if valid_identity(ident) => BoundIdentity::Bound(ident.to_string()),
            Some(bad) => {
                warn!(%subject, identity = %bad, "invalid identity in bound subject, dropping");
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

    fn enqueue(&self, op: MirrorOp) {
        if let Some(mirror) = self.mirror.get() {
            mirror.enqueue(op);
        }
    }

    /// Decode an envelope from `hub.send.<channel>` (legacy) or
    /// `hub.pub.<identity>.<channel>` (bound), record metrics, push it
    /// to the WS bridge and decide its destination.
    ///
    /// Returns `(dest_subject, envelope, publish_bytes)`. On a bound subject
    /// `meta.from` and `meta.channel` are overwritten from the subject (the
    /// subject is the proof; the payload is self-asserted). On any subject:
    /// `meta.origin` is stamped, an invalid `meta.to` drops the message, and a
    /// send on channel `inbox.<id>` without `meta.to` gets `meta.to = <id>` so
    /// storage and read scoping treat it as the DM it is. `publish_bytes` is
    /// the re-serialized envelope, and the metrics, the WS feed and the mirror
    /// all see that same stamped envelope. `None` = drop (undecodable, invalid
    /// identity or recipient, a legacy subject while
    /// `--require-bound-identity` is on, or too large to publish once stamped).
    pub(super) fn prepare_send(&self, subject: &str, payload: &[u8]) -> Option<Envelope> {
        let mut env = match Envelope::from_json_bytes(payload) {
            Ok(env) => env,
            Err(e) => {
                warn!(%subject, error = %e, "failed to decode envelope, dropping");
                return None;
            }
        };

        if !nats_hub_client::accept::valid_message_id(&env.meta.id)
            || env
                .meta
                .reply_to
                .as_deref()
                .is_some_and(|id| !nats_hub_client::accept::valid_message_id(id))
        {
            self.count_dropped();
            return None;
        }
        let tenant = self.tenant.as_deref();
        // Only `hub.pub.<identity>.<channel>` and `hub.send.<channel>` are
        // sends. Anything else, a malformed `hub.pub.` subject in particular
        // (`hub.pub.a.`), is dropped instead of being routed as a legacy send
        // with a self-asserted `meta.from`. Found by the routing property;
        // the subscriptions don't deliver such subjects today.
        let legacy_send = subject
            .strip_prefix(subjects::SEND_PREFIX)
            .and_then(|rest| rest.strip_prefix('.'))
            .is_some_and(|channel| !channel.is_empty());
        if !legacy_send && bound_send_subject(subject).is_none() {
            return None;
        }
        let channel: &str = match bound_send_subject(subject) {
            Some((ident, channel)) if valid_identity(ident) => {
                // The subject is the identity proof: overwrite the
                // self-asserted `meta.from` (and `meta.channel`, which
                // storage and consumers read) before routing/mirroring.
                if env.meta.from != ident || env.meta.channel != channel {
                    env.meta.from = ident.to_string();
                    env.meta.channel = channel.to_string();
                }
                stamp(&mut env, Sender::Bound(ident), tenant, &self.manifest);
                channel
            }
            Some((bad, _)) => {
                warn!(%subject, identity = %bad, "invalid identity in bound subject, dropping");
                return None;
            }
            None => {
                if !self.legacy_subject(subject)
                    || crate::protocol::reserved_identity(&env.meta.from)
                {
                    return None;
                }
                stamp(&mut env, Sender::Legacy, tenant, &self.manifest);
                channel_from_send_subject(subject)
            }
        };
        // The subject decides where a send goes, on legacy subjects too (as
        // `route_subject` documents). The legacy path used to keep the
        // self-asserted `meta.channel`, which `finish_send` routes by, so a
        // payload picked its own destination: `inbox.<id>` without `meta.to`
        // (a DM stored as a public broadcast, skipping DM handling), or a
        // channel with whitespace that NATS refuses, which the durable
        // router NAKed and redelivered forever.
        if env.meta.channel != channel {
            env.meta.channel = channel.to_string();
        }
        // The router's clock dates what it routes. History is ordered and
        // paged by `meta.timestamp`, and a sender could write any value: a
        // year-2099 date pinned its rows above everyone's history, and 1000
        // rows sharing one timestamp stopped the scoped-read paging cursor,
        // so a non-admin `history.query` returned nothing past them.
        env.meta.timestamp = chrono::Utc::now();

        match env.meta.to.as_deref() {
            Some(to) if !valid_identity(to) => {
                warn!(%subject, to = %to, id = %env.meta.id, "invalid meta.to recipient, dropping");
                return None;
            }
            Some(_) => {}
            None => {
                if let Some(owner) = inbox_channel_owner(channel) {
                    env.meta.to = Some(owner.to_string());
                }
            }
        }

        Some(env)
    }

    #[cfg(test)]
    pub(crate) fn on_send(
        &self,
        subject: &str,
        payload: &[u8],
    ) -> Option<(String, Envelope, Vec<u8>)> {
        self.finish_send(subject, self.prepare_send(subject, payload)?)
    }

    pub(super) fn finish_send(
        &self,
        subject: &str,
        mut env: Envelope,
    ) -> Option<(String, Envelope, Vec<u8>)> {
        let dest = route_channel(&env.meta.channel, &env);
        // Only ever publish a literal subject of bounded length. A bound
        // channel token can carry `*`, `>` or control bytes (NATS delivers
        // `hub.pub.<id>.*` like any other publish), and an over-long or
        // whitespace subject would cost hub-server its connection or, under
        // `--durable`, retry forever. The durable router terminates a `None`.
        if !subjects::is_literal_subject(&dest) {
            warn!(%subject, id = %env.meta.id, dest_len = dest.len(), "destination is not a literal NATS subject, dropping");
            if let Some(metrics) = &self.metrics {
                metrics.record_invalid_subject_drop();
            }
            return None;
        }
        let publish = self.encode_within_limit(subject, &mut env)?;
        if let Some(metrics) = &self.metrics {
            metrics.record(&env);
        }
        if !self.reserve_router_header {
            self.emit_ws(&env);
        }
        debug!(
            id = %env.meta.id,
            from = %env.meta.from,
            to = ?env.meta.to,
            kind = ?env.meta.kind,
            %dest,
            "routing envelope"
        );
        Some((dest, env, publish))
    }

    pub(super) fn emit_ws(&self, env: &Envelope) {
        if let Some(tx) = &self.ws_event_tx {
            if let Ok(json) = serde_json::to_string(env) {
                let _ = tx.send(json);
            }
        }
    }

    /// Encode a stamped envelope for publishing. Over the limit, drop
    /// `origin.reported` and try once more; if it still doesn't fit, count it
    /// and return `None`. The durable router terminates a `None`, so an
    /// oversize message is never retried in a loop.
    pub(super) fn encode_within_limit(&self, subject: &str, env: &mut Envelope) -> Option<Vec<u8>> {
        let limit = self.publish_limit(env);
        let bytes = encode(subject, env)?;
        if bytes.len() <= limit {
            return Some(bytes);
        }
        if let Some(origin) = env.meta.origin.as_mut().filter(|o| !o.reported.is_empty()) {
            origin.reported = Default::default();
            let bytes = encode(subject, env)?;
            if bytes.len() <= limit {
                return Some(bytes);
            }
        }
        warn!(%subject, id = %env.meta.id, limit, "envelope over the payload limit once stamped, dropping");
        if let Some(metrics) = &self.metrics {
            metrics.record_oversize_drop();
        }
        None
    }

    fn publish_limit(&self, env: &Envelope) -> usize {
        if self.reserve_router_header {
            let header = ROUTER_HEADER_OVERHEAD + env.meta.from.len() + env.meta.id.len();
            self.max_payload.saturating_sub(header)
        } else {
            self.max_payload
        }
    }

    pub(super) fn count_dropped(&self) {
        if let Some(metrics) = &self.metrics {
            metrics
                .invalid_message_id_total
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Queue a routed envelope for the storage mirror (non-blocking).
    pub(crate) fn mirror_envelope(&self, env: Envelope) {
        self.enqueue(MirrorOp::Envelope(Box::new(env)));
    }

    /// `hub.register` / `hub.register.<identity>`: record identity +
    /// capabilities (replacing any previous capabilities) and persist the
    /// registration. On the bound subject the identity comes from the
    /// subject token, not from `payload.identity`.
    pub(crate) async fn on_register(&self, subject: &str, payload: &[u8]) {
        let env = match Envelope::from_json_bytes(payload) {
            Ok(env) => env,
            Err(e) => {
                warn!(error = %e, "failed to decode registration envelope");
                return;
            }
        };
        let bound = match self.bound_or_legacy_identity(subject, subjects::REGISTER) {
            BoundIdentity::Bound(id) => Some(id),
            BoundIdentity::Legacy => None,
            BoundIdentity::Drop => return,
        };
        let Some(ident) = claimed_identity(bound.as_deref(), &env) else {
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

        info!(identity = %ident, ?caps, "agent registered");
        self.registry
            .register(ident.to_string(), caps.clone())
            .await;
        self.routing.set_capabilities(ident, &caps).await;

        let now = chrono::Utc::now();
        self.enqueue(MirrorOp::Register(AgentRecord {
            identity: ident.to_string(),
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
        let env = match Envelope::from_json_bytes(payload) {
            Ok(env) => env,
            Err(e) => {
                warn!(error = %e, "failed to decode presence envelope");
                return;
            }
        };
        let bound = match self.bound_or_legacy_identity(subject, subjects::PRESENCE) {
            BoundIdentity::Bound(id) => Some(id),
            BoundIdentity::Legacy => None,
            BoundIdentity::Drop => return,
        };
        let Some(ident) = claimed_identity(bound.as_deref(), &env) else {
            return;
        };
        debug!(identity = %ident, "heartbeat received");
        self.registry.touch(ident).await;
        self.enqueue(MirrorOp::Touch(ident.to_string()));
    }
}

fn encode(subject: &str, env: &Envelope) -> Option<Vec<u8>> {
    env.to_json_bytes()
        .map_err(|e| warn!(%subject, error = %e, "failed to re-encode envelope, dropping"))
        .ok()
}

/// Identity a register/presence message applies to: the bound subject's
/// token, else (legacy) `payload.identity` when it is a valid identity.
fn claimed_identity<'a>(bound: Option<&'a str>, env: &'a Envelope) -> Option<&'a str> {
    if bound.is_some() {
        return bound;
    }
    let claimed = env.payload.get("identity").and_then(|v| v.as_str())?;
    if valid_identity(claimed) {
        Some(claimed)
    } else {
        warn!(identity = %claimed, "invalid identity in legacy register/presence payload, dropping");
        None
    }
}

/// `<id>` when `channel` is exactly `inbox.<id>` with a valid identity.
fn inbox_channel_owner(channel: &str) -> Option<&str> {
    channel
        .strip_prefix("inbox.")
        .filter(|id| valid_identity(id))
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
