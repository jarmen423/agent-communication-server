//! Property suite for `hub-admin`'s NATS permissions: whatever identity,
//! role and extra channels it renders permissions for, they never reach
//! another identity's subjects. Fixed seed (see `prop_support`); soak with
//! `PROPTEST_CASES=10000`.

use crate::acl::{
    check_channel, check_identity, check_secret, permissions, user_entry, JsNames, ROLES,
};
use crate::prop_support::{config, hostile_string, identity, nats_match, short_identity};
use nats_hub::protocol::valid_identity;
use proptest::prelude::*;

/// Subjects that belong to `other` alone: its sends, registration,
/// heartbeats, API calls, inbox, reply inbox and durable consumer.
fn owned_by(other: &str) -> Vec<String> {
    vec![
        format!("hub.pub.{other}.chat"),
        format!("hub.pub.{other}.task.t1"),
        format!("hub.register.{other}"),
        format!("hub.presence.{other}"),
        format!("hub.api.{other}.history.query"),
        format!("hub.delivery.{other}.inbox"),
        format!("channel.inbox.{other}"),
        format!("_INBOX.{other}.r1"),
        format!("$JS.API.CONSUMER.INFO.HUB_INBOX.inbox-{other}"),
        format!("$JS.API.CONSUMER.MSG.NEXT.HUB_INBOX.inbox-{other}"),
        format!("$JS.ACK.HUB_INBOX.inbox-{other}.1.2.3.4.5"),
    ]
}

/// A permission pattern NATS accepts: non-empty tokens, wildcards only
/// as whole tokens, `>` only last.
fn well_formed(pattern: &str) -> bool {
    let tokens: Vec<&str> = pattern.split('.').collect();
    tokens.iter().enumerate().all(|(i, t)| {
        !t.is_empty()
            && (*t == "*" || *t == ">" || !t.contains(['*', '>', ' ']))
            && (*t != ">" || i == tokens.len() - 1)
    })
}

fn extra_channels() -> impl Strategy<Value = Vec<String>> {
    prop::collection::vec(
        prop_oneof![
            "[a-z]{1,8}(\\.[a-z0-9_-]{1,8}){0,2}",
            hostile_string(),
            short_identity().prop_map(|c| format!("channel.{c}")),
            short_identity().prop_map(|c| format!("inbox.{c}")),
        ],
        0..4,
    )
    .prop_map(|raw| raw.iter().filter_map(|c| check_channel(c).ok()).collect())
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn permissions_never_cover_another_identity(
        me in identity(), other in identity(),
        role in prop::sample::select(ROLES), channels in extra_channels(),
    ) {
        prop_assume!(me != other && check_identity(&me).is_ok());
        let policy = permissions(&me, role, &channels, &JsNames::default());
        let list = |dir: &str| -> Vec<String> {
            policy[dir]["allow"].as_array().unwrap().iter()
                .map(|v| v.as_str().unwrap().to_string()).collect()
        };
        let (publish, subscribe) = (list("pub"), list("sub"));
        for pattern in publish.iter().chain(&subscribe) {
            prop_assert!(well_formed(pattern), "{}", pattern);
        }
        for subject in owned_by(&other) {
            // A service watches everyone's registrations and heartbeats
            // (the supervisor); nothing else of another identity.
            let shared = role == "service"
                && (subject.starts_with("hub.register.") || subject.starts_with("hub.presence."));
            for pattern in &publish {
                prop_assert!(!nats_match(pattern, &subject), "{} pub {} covers {}", role, pattern, subject);
            }
            for pattern in subscribe.iter().filter(|_| !shared) {
                prop_assert!(!nats_match(pattern, &subject), "{} sub {} covers {}", role, pattern, subject);
            }
        }
        // Agents never publish to delivery subjects directly: everything
        // they send goes through the router.
        for pattern in &publish {
            prop_assert!(!nats_match(pattern, "channel.chat"), "{}", pattern);
            prop_assert!(!nats_match(pattern, "channel.task.t1"), "{}", pattern);
        }
    }

    #[test]
    fn accepted_channels_are_literal_and_never_inboxes(raw in prop_oneof![
        hostile_string(),
        "(channel\\.)?(inbox|task|chat)(\\.[a-z*>]{0,3}){0,2}",
    ]) {
        if let Ok(ch) = check_channel(&raw) {
            let subject = format!("channel.{ch}");
            prop_assert!(nats_hub::protocol::subjects::is_literal_subject(&subject));
            prop_assert!(ch.split('.').all(valid_identity));
            prop_assert_ne!(ch.split('.').next(), Some("inbox"));
        }
    }

    /// A secret `check_secret` accepts is rendered as exactly one quoted
    /// string, so it can't close the quote and add permissions.
    #[test]
    fn rendered_secrets_stay_inside_their_quotes(
        me in identity(), secret in prop_oneof![hostile_string(), "[ -~]{1,40}"],
    ) {
        prop_assume!(check_identity(&me).is_ok());
        if check_secret(&secret).is_err() {
            prop_assert!(secret.is_empty() || secret.contains(['"', '\\', '\n', '\r']));
            return Ok(());
        }
        let entry = user_entry(&me, "worker", &format!("pw:{secret}"), &[], false, &JsNames::default());
        let needle = format!("password: \"{secret}\"");
        prop_assert!(entry.contains(&needle));
        let quotes = entry.matches('"').count();
        let expected = entry.split(&needle).collect::<String>().matches('"').count() + 2;
        prop_assert_eq!(quotes, expected);
    }
}
