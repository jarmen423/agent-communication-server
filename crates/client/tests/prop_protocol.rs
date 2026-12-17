//! Property suites for the wire protocol's trust boundary: identity tokens,
//! the subject builders, literal-subject validation, envelope decoding and
//! provenance sanitising. Each property is checked against a model written
//! independently of the code under test. Deterministic (fixed seed, see
//! `prop_support`); soak with `PROPTEST_CASES=10000`.

mod prop_support;

use nats_hub_client::accept::{task_channel, valid_message_id};
use nats_hub_client::origin::{
    Origin, Reported, REPORTED_KEY_MAX_BYTES, REPORTED_MAX_KEYS, REPORTED_VALUE_MAX_BYTES,
};
use nats_hub_client::protocol::{
    require_valid_identity, subjects, valid_identity, Envelope, MAX_IDENTITY_LEN,
};
use prop_support::{
    config, evil_char, hostile_string, hostile_subject, identity, insert_char, json_value,
    nats_match, short_identity,
};
use proptest::prelude::*;
use serde_json::{json, Value};

/// The identity grammar `[A-Za-z0-9_-]{1,128}`, written out by hand.
fn identity_model(s: &str) -> bool {
    (1..=MAX_IDENTITY_LEN).contains(&s.len())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// A literal NATS subject: non-empty `.`-separated tokens of printable
/// ASCII other than `*` and `>`, at most `MAX_SUBJECT_LEN` bytes.
fn literal_model(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= subjects::MAX_SUBJECT_LEN
        && s.split('.').all(|t| {
            !t.is_empty()
                && t.chars()
                    .all(|c| ('!'..='~').contains(&c) && c != '*' && c != '>')
        })
}

/// Every `reported` cap from the module docs.
fn assert_reported_caps(r: &Reported) -> Result<(), TestCaseError> {
    let known = [&r.session, &r.model_provider, &r.model];
    let total = known.iter().filter(|v| v.is_some()).count() + r.extra.len();
    prop_assert!(total <= REPORTED_MAX_KEYS, "{total} keys kept");
    for v in known
        .iter()
        .filter_map(|v| v.as_deref())
        .chain(r.extra.values().map(String::as_str))
    {
        prop_assert!(
            !v.is_empty() && v.len() <= REPORTED_VALUE_MAX_BYTES,
            "value {v:?}"
        );
        prop_assert!(!v.chars().any(char::is_control), "control char in {v:?}");
    }
    for k in r.extra.keys() {
        prop_assert!(
            k.len() <= REPORTED_KEY_MAX_BYTES && !k.is_empty(),
            "key {k:?}"
        );
        prop_assert!(k
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'));
        prop_assert!(!matches!(
            k.as_str(),
            "session" | "model" | "model_provider"
        ));
    }
    Ok(())
}

proptest! {
    #![proptest_config(config())]

    /// `valid_identity` accepts exactly `[A-Za-z0-9_-]{1,128}`, and
    /// `require_valid_identity` agrees with it.
    #[test]
    fn valid_identity_is_exactly_the_grammar(s in hostile_string()) {
        prop_assert_eq!(valid_identity(&s), identity_model(&s));
        prop_assert_eq!(require_valid_identity(&s).is_ok(), valid_identity(&s));
    }

    /// No wildcard, separator, whitespace, control, quoting or confusable
    /// Unicode character can hide anywhere in an accepted identity.
    #[test]
    fn injected_characters_never_pass_as_identities(
        id in identity(), c in evil_char(), at in any::<prop::sample::Index>()
    ) {
        prop_assert!(!valid_identity(&insert_char(&id, c, at)));
    }

    /// Every subject built from a valid identity is a literal subject with
    /// the identity as exactly one token in its fixed position: an identity
    /// can't inject tokens, wildcards or another identity's namespace.
    #[test]
    fn identity_subjects_stay_in_their_namespace(id in identity(), other in identity()) {
        for (subject, prefix) in [
            (subjects::register_bound(&id), "hub.register"),
            (subjects::presence_bound(&id), "hub.presence"),
            (subjects::inbox(&id), "channel.inbox"),
            (subjects::reply_inbox_prefix(&id), "_INBOX"),
        ] {
            prop_assert!(subjects::is_literal_subject(&subject), "{subject}");
            prop_assert_eq!(subject.rsplit_once('.'), Some((prefix, id.as_str())));
            if other != id {
                prop_assert!(!nats_match(&subject, &subject.replace(id.as_str(), other.as_str())));
            }
        }
        let send = subjects::send_bound(&id, "task.x");
        prop_assert_eq!(send.split('.').take(3).collect::<Vec<_>>(), vec!["hub", "pub", id.as_str()]);
        // The own-namespace permission `hub.pub.<id>.>` never covers
        // another identity's bound subject.
        if other != id {
            let own_pub = format!("hub.pub.{id}.>");
            let own_inbox = format!("_INBOX.{id}.>");
            let their_reply = format!("_INBOX.{other}.reply");
            prop_assert!(!nats_match(&own_pub, &subjects::send_bound(&other, "task.x")));
            prop_assert!(!nats_match(&own_inbox, &their_reply));
        }
    }

    /// `is_literal_subject` is exactly its grammar, and what it accepts is
    /// safe to frame (no whitespace) and has no wildcard semantics.
    #[test]
    fn literal_subjects_are_exactly_the_grammar(s in hostile_subject()) {
        prop_assert_eq!(subjects::is_literal_subject(&s), literal_model(&s));
        if subjects::is_literal_subject(&s) {
            prop_assert!(!s.contains([' ', '\t', '\r', '\n']));
            prop_assert!(s.split('.').all(|t| t != "*" && t != ">"));
            prop_assert!(nats_match(&s, &s));
        }
    }

    /// Decoding never panics on arbitrary bytes, and whatever decodes
    /// re-encodes to an equivalent envelope.
    #[test]
    fn envelope_decoding_is_total(bytes in prop::collection::vec(any::<u8>(), 0..600)) {
        if let Ok(env) = Envelope::from_json_bytes(&bytes) {
            let again = Envelope::from_json_bytes(&env.to_json_bytes().unwrap()).unwrap();
            prop_assert_eq!(serde_json::to_value(&env).unwrap(), serde_json::to_value(&again).unwrap());
        }
    }

    /// A well-shaped envelope decodes whatever its strings, payload and
    /// `origin` hold (a malformed `origin` must never cost the message),
    /// keeps its strings verbatim, and comes out with `reported` in caps.
    #[test]
    fn hostile_envelopes_decode_and_sanitize(
        from in hostile_string(), channel in hostile_subject(),
        to in proptest::option::of(hostile_string()), id in hostile_string(),
        payload in json_value(), origin in json_value(),
    ) {
        let raw = json!({
            "meta": {"id": id, "from": from, "channel": channel, "to": to,
                     "timestamp": "2026-12-15T00:00:00Z", "kind": "message",
                     "reply_to": null, "origin": origin},
            "payload": payload,
        });
        let env = Envelope::from_json_bytes(&serde_json::to_vec(&raw).unwrap());
        prop_assert!(env.is_ok(), "{:?}", env.err());
        let env = env.unwrap();
        prop_assert_eq!(&env.meta.from, &from);
        prop_assert_eq!(&env.meta.channel, &channel);
        prop_assert_eq!(&env.meta.to, &to);
        if let Some(origin) = &env.meta.origin {
            assert_reported_caps(&origin.reported)?;
        }
    }

    /// `Reported::sanitize` never panics, always honours the caps, and is
    /// idempotent (the hub can re-sanitize what it stored).
    #[test]
    fn reported_is_capped_and_idempotent(v in json_value()) {
        let r = Reported::sanitize(&v);
        assert_reported_caps(&r)?;
        let again = Reported::sanitize(&serde_json::to_value(&r).unwrap());
        prop_assert_eq!(again, r);
    }

    /// `Origin::from_value_lossy` keeps a trusted field only when it was a
    /// string in the input, and `on_behalf_of` only with a string identity.
    #[test]
    fn origin_decoding_keeps_only_strings(v in json_value()) {
        let o = Origin::from_value_lossy(&v);
        let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        prop_assert_eq!(&o.tenant, &text("tenant"));
        prop_assert_eq!(&o.identity, &text("identity"));
        prop_assert_eq!(&o.user, &text("user"));
        prop_assert_eq!(&o.owner_kind, &text("owner_kind"));
        prop_assert_eq!(
            o.on_behalf_of.as_ref().map(|b| b.identity.clone()),
            v.get("on_behalf_of").and_then(|b| b.get("identity")).and_then(Value::as_str).map(str::to_string)
        );
        assert_reported_caps(&o.reported)?;
    }

    /// Message ids are 1..=128 bytes of printable ASCII, nothing else.
    #[test]
    fn message_ids_are_bounded_printable_ascii(s in hostile_string()) {
        let model = !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| (0x21..=0x7e).contains(&b));
        prop_assert_eq!(valid_message_id(&s), model);
    }

    /// A channel the router may publish a refusal on (`task_channel`) is a
    /// literal `task.<x>` or `wave.<w>.task.<t>` subject — never an inbox,
    /// a wildcard, or anything outside the task subtrees.
    #[test]
    fn task_channels_never_address_inboxes(
        c in prop_oneof![
            hostile_subject(),
            (short_identity(), short_identity()).prop_map(|(w, t)| format!("wave.{w}.task.{t}")),
            short_identity().prop_map(|t| format!("task.{t}")),
            short_identity().prop_map(|t| format!("inbox.{t}")),
        ]
    ) {
        if task_channel(&c) {
            let subject = format!("channel.{c}");
            prop_assert!(subjects::is_literal_subject(&subject));
            let toks: Vec<&str> = c.split('.').collect();
            prop_assert!(matches!(toks.as_slice(), ["task", _] | ["wave", _, "task", _]), "{c}");
            prop_assert!(toks.iter().all(|t| valid_identity(t)));
        }
    }
}
