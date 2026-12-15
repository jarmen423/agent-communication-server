//! Property suite for the router's routing pipeline (`RouterCore::on_send`,
//! `on_register`): whatever subject and bytes a sender gets NATS to deliver,
//! the router either drops the message or publishes to a literal, bounded
//! subject in the `channel.` tree, and every hub-asserted field (sender,
//! channel, recipient, timestamp, provenance) comes from the subject or the
//! hub, never from the payload. Deterministic (fixed seed); soak with
//! `PROPTEST_CASES=10000`.

#[path = "../../crates/client/tests/prop_support/mod.rs"]
mod prop_support;

use super::routing::{bound_identity_subject, bound_send_subject, channel_from_send_subject};
use super::RouterCore;
use crate::protocol::{reserved_identity, subjects, valid_identity, Envelope};
use nats_hub_client::accept::valid_message_id;
use prop_support::{
    config, hostile_string, hostile_subject, identity, json_value, nats_match, short_identity,
};
use proptest::prelude::*;
use serde_json::{json, Value};

/// Subjects a client can get delivered to the router: bound sends with
/// valid or hostile identity tokens and hostile channels, legacy sends,
/// inbox channels, the orchestrator's identity, and junk.
fn send_subject() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => (identity(), hostile_subject()).prop_map(|(id, ch)| format!("hub.pub.{id}.{ch}")),
        2 => (hostile_string(), hostile_subject()).prop_map(|(id, ch)| format!("hub.pub.{id}.{ch}")),
        2 => hostile_subject().prop_map(|ch| format!("hub.send.{ch}")),
        1 => (short_identity(), short_identity()).prop_map(|(id, to)| format!("hub.pub.{id}.inbox.{to}")),
        1 => short_identity().prop_map(|ch| format!("hub.pub.hub-orchestrator.task.{ch}")),
        1 => hostile_subject(),
    ]
}

/// Timestamps a sender might claim (and a few that don't parse).
fn timestamp() -> impl Strategy<Value = Value> {
    prop::sample::select(vec![
        json!("2099-01-01T00:00:00Z"),
        json!("1970-01-01T00:00:00Z"),
        json!("2026-12-15T12:00:00.123456789+05:00"),
        json!("+262142-12-31T23:59:59Z"),
        json!("not a date"),
        json!(0),
    ])
}

/// Forged or malformed provenance: every trusted field claimed.
fn origin() -> impl Strategy<Value = Value> {
    prop_oneof![
        json_value(),
        (hostile_string(), json_value()).prop_map(|(who, reported)| json!({
            "tenant": "other-tenant", "identity": who, "user": "root", "user_id": "u-1",
            "owner_kind": "user", "device": "laptop", "agent": "claude-code",
            "on_behalf_of": {"identity": "victim", "user": "victim-user"},
            "reported": reported,
        })),
    ]
}

/// Raw envelope JSON with hostile fields.
fn envelope_json() -> impl Strategy<Value = Value> {
    (
        (
            hostile_string(),
            hostile_subject(),
            proptest::option::of(hostile_string()),
        ),
        (
            hostile_string(),
            proptest::option::of(hostile_string()),
            timestamp(),
        ),
        (
            prop::sample::select(vec!["message", "control", "human", "status", "event"]),
            origin(),
            json_value(),
        ),
    )
        .prop_map(
            |((from, channel, to), (id, reply_to, ts), (kind, origin, payload))| {
                json!({
                    "meta": {"id": id, "from": from, "channel": channel, "to": to,
                             "timestamp": ts, "kind": kind, "reply_to": reply_to,
                             "origin": origin},
                    "payload": payload,
                })
            },
        )
}

proptest! {
    #![proptest_config(config())]

    /// The routing contract, for any subject and payload.
    #[test]
    fn routed_envelopes_obey_the_routing_contract(subject in send_subject(), raw in envelope_json()) {
        let core = RouterCore::new();
        let bytes = serde_json::to_vec(&raw).unwrap();
        let before = chrono::Utc::now();
        let routed = core.on_send(&subject, &bytes);
        let after = chrono::Utc::now();
        // NATS only delivers what the router subscribes to (`hub.send.>`,
        // `hub.pub.*.>`; durable ingress rejects anything else first). For
        // other subjects the only requirement is not panicking.
        let deliverable = nats_match("hub.send.>", &subject) || nats_match("hub.pub.*.>", &subject);
        let Some((dest, env, publish)) = routed.filter(|_| deliverable) else {
            return Ok(());
        };

        // A literal, bounded subject inside `channel.`.
        prop_assert!(subjects::is_literal_subject(&dest), "{}", dest);
        prop_assert!(dest.starts_with("channel."));
        // DMs go to a valid recipient's inbox, everything else to the
        // envelope's (subject-derived) channel.
        match env.meta.to.as_deref() {
            Some(to) => {
                prop_assert!(valid_identity(to));
                prop_assert_eq!(&dest, &subjects::inbox(to));
            }
            None => prop_assert_eq!(&dest, &subjects::channel(&env.meta.channel)),
        }
        // Sender and channel come from the subject, never the payload.
        let origin = env.meta.origin.clone().expect("the router always stamps origin");
        match bound_send_subject(&subject) {
            Some((id, channel)) => {
                prop_assert!(valid_identity(id));
                prop_assert_eq!(&env.meta.from, id);
                prop_assert_eq!(&env.meta.channel, channel);
                prop_assert_eq!(origin.identity.as_deref(), Some(id));
                if id != crate::orchestrator::ORCHESTRATOR_IDENTITY {
                    prop_assert!(origin.on_behalf_of.is_none());
                }
            }
            None => {
                prop_assert!(subject.starts_with("hub.send."), "{}", subject);
                prop_assert_eq!(env.meta.channel.as_str(), channel_from_send_subject(&subject));
                prop_assert!(origin.identity.is_none() && origin.on_behalf_of.is_none());
                prop_assert!(!reserved_identity(&env.meta.from));
            }
        }
        // No forged trusted provenance survives (no manifest, no tenant).
        prop_assert!(origin.tenant.is_none() && origin.user.is_none() && origin.user_id.is_none());
        prop_assert!(origin.owner_kind.is_none() && origin.device.is_none() && origin.agent.is_none());
        // The router's clock dates the envelope; ids are valid.
        prop_assert!(env.meta.timestamp >= before && env.meta.timestamp <= after);
        prop_assert!(valid_message_id(&env.meta.id));
        prop_assert!(env.meta.reply_to.as_deref().is_none_or_valid());
        // What goes on the wire is the routed envelope, in budget. (Floats
        // compare within an ulp: serde_json's default parser is not exactly
        // round-trip for every f64, so a payload float may move by one ulp
        // per hop. Benign here; serde_json's `float_roundtrip` would fix it.)
        let wire = Envelope::from_json_bytes(&publish).unwrap();
        prop_assert!(same_json(&serde_json::to_value(&wire).unwrap(), &serde_json::to_value(&env).unwrap()));
        prop_assert!(publish.len() <= 1 << 20);
    }

    /// With `--require-bound-identity`, nothing on a legacy subject routes,
    /// and every bound send still obeys the identity rule.
    #[test]
    fn require_bound_drops_every_legacy_send(subject in send_subject(), raw in envelope_json()) {
        let mut core = RouterCore::new();
        core.require_bound = true;
        let bytes = serde_json::to_vec(&raw).unwrap();
        if let Some((_, env, _)) = core.on_send(&subject, &bytes) {
            let (id, _) = bound_send_subject(&subject).expect("only bound subjects route");
            prop_assert_eq!(&env.meta.from, id);
        }
    }

    /// Registration and presence only ever record a valid identity, and on
    /// a bound subject only the subject's identity.
    #[test]
    fn registry_only_holds_subject_bound_identities(
        prefix in prop::sample::select(vec!["hub.register", "hub.presence"]),
        token in proptest::option::of(prop_oneof![identity(), hostile_string(), hostile_subject()]),
        claimed in prop_oneof![identity(), hostile_string()],
        caps in prop::collection::vec(hostile_string(), 0..4),
        require_bound in any::<bool>(),
    ) {
        let subject = match &token {
            Some(t) => format!("{prefix}.{t}"),
            None => prefix.to_string(),
        };
        let payload = serde_json::to_vec(&json!({
            "meta": {"id": "reg-1", "from": claimed, "channel": "registry", "to": null,
                     "timestamp": "2026-12-15T00:00:00Z", "kind": "control", "reply_to": null},
            "payload": {"identity": claimed, "capabilities": caps},
        }))
        .unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let known = rt.block_on(async {
            let mut core = RouterCore::new();
            core.require_bound = require_bound;
            if prefix == "hub.register" {
                core.on_register(&subject, &payload).await;
            } else {
                core.on_presence(&subject, &payload).await;
            }
            core.registry.list().await
        });
        prop_assert!(known.len() <= 1);
        for agent in &known {
            prop_assert!(valid_identity(&agent.identity), "{:?}", agent.identity);
            match bound_identity_subject(&subject, prefix) {
                Some(id) => prop_assert_eq!(&agent.identity, id),
                None => {
                    prop_assert!(!require_bound);
                    prop_assert_eq!(&agent.identity, &claimed);
                }
            }
        }
    }
}

/// JSON equality with floats compared to within one ulp (relative).
fn same_json(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) if x != y => match (x.as_f64(), y.as_f64()) {
            (Some(x), Some(y)) => (x - y).abs() <= f64::EPSILON * x.abs().max(y.abs()),
            _ => false,
        },
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same_json(x, y))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|w| same_json(v, w)))
        }
        _ => a == b,
    }
}

/// `Option<&str>` helper: absent, or a valid message id.
trait NoneOrValid {
    fn is_none_or_valid(self) -> bool;
}

impl NoneOrValid for Option<&str> {
    fn is_none_or_valid(self) -> bool {
        self.map_or(true, valid_message_id)
    }
}
