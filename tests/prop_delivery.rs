//! Property suites for durable delivery's replay defence and naming, and the
//! WebSocket bridge's static-file resolution. Pure functions, no NATS.
//! Deterministic (fixed seed); soak with `PROPTEST_CASES=10000`.

#[path = "../crates/client/tests/prop_support/mod.rs"]
mod prop_support;

use std::path::PathBuf;

use nats_hub::delivery::config::{INBOX_SUBJECTS, TASKS_SUBJECTS};
use nats_hub::delivery::{
    inbox_consumer_name, ingress_rejection, router_msg_id, DeliveryConfig, MSG_ID_HEADER,
    ROUTER_MSG_ID_PREFIX,
};
use nats_hub::protocol::subjects;
use nats_hub::ws_bridge::{normalize_origin, resolve_static_path};
use nats_hub_client::accept::valid_message_id;
use prop_support::{config, hostile_string, hostile_subject, identity, nats_match};
use proptest::prelude::*;

/// URL paths aimed at escaping the static root: `..` in raw, encoded,
/// double-encoded and mixed forms, backslashes, NUL, symlinks, absolute
/// paths, plus ordinary file names.
fn url_path() -> impl Strategy<Value = String> {
    let segment = prop::sample::select(vec![
        "..",
        ".",
        "",
        "index.html",
        "js",
        "app.js",
        "%2e%2e",
        "%2E%2E",
        ".%2e",
        "%252e%252e",
        "..%2f..",
        "..%5c..",
        "%00",
        "a%00b",
        "..\\..",
        "outside-link",
        "secret.txt",
        "~",
        "%2f",
        "%5c",
        "%c0%ae%c0%ae",
        "....",
        "...",
        "%",
    ]);
    (
        prop::collection::vec(segment, 0..6),
        any::<bool>(),
        "(\\?[a-z=]{0,6})?",
    )
        .prop_map(|(segments, leading, query)| {
            let path = segments.join("/");
            let path = if leading { format!("/{path}") } else { path };
            format!("{path}{query}")
        })
}

/// A static root with a file, a subdirectory and a symlink that points out
/// of the root, next to a secret file outside it.
fn static_root() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(root.join("js")).unwrap();
    std::fs::write(root.join("index.html"), "ok").unwrap();
    std::fs::write(root.join("js/app.js"), "ok").unwrap();
    std::fs::write(dir.path().join("secret.txt"), "secret").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(dir.path(), root.join("outside-link")).unwrap();
    let root = root.canonicalize().unwrap();
    (dir, root)
}

proptest! {
    #![proptest_config(config())]

    /// The durable router only routes ingress subjects, and drops anything
    /// carrying JetStream's own delivery headers or the router's message id
    /// (a replayed stored envelope, possibly re-aimed at another identity).
    #[test]
    fn replays_never_pass_as_fresh_sends(
        subject in prop_oneof![
            hostile_subject(),
            (identity(), hostile_subject()).prop_map(|(id, ch)| format!("hub.pub.{id}.{ch}")),
            hostile_subject().prop_map(|ch| format!("hub.send.{ch}")),
        ],
        header in prop::sample::select(vec![
            None, Some("Nats-Stream"), Some("Nats-Sequence"), Some("Nats-Subject"),
            Some("Nats-Time-Stamp"), Some("Nats-Last-Sequence"), Some("nats-stream"),
            Some("Traceparent"),
        ]),
        stored in any::<bool>(),
    ) {
        let mut headers = async_nats::HeaderMap::new();
        if let Some(name) = header {
            headers.insert(name, "1");
        }
        if stored {
            headers.insert(MSG_ID_HEADER, router_msg_id("bob", "m-1").as_str());
        }
        let ingress = subject.starts_with("hub.pub.") || subject.starts_with("hub.send.");
        let replay_header = header.is_some_and(|h| !h.eq_ignore_ascii_case("traceparent"));
        let verdict = ingress_rejection(&subject, Some(&headers));
        prop_assert_eq!(verdict.is_none(), ingress && !replay_header && !stored, "{}", subject);
        if !ingress {
            prop_assert!(ingress_rejection(&subject, None).is_some());
        }
    }

    /// Router message ids are namespaced by sender: distinct (sender, id)
    /// pairs never share a Nats-Msg-Id, so no identity can suppress
    /// another's message inside the duplicate window.
    #[test]
    fn router_msg_ids_are_injective(
        a in identity(), b in identity(),
        x in hostile_string().prop_filter("message id", |s| valid_message_id(s)),
        y in hostile_string().prop_filter("message id", |s| valid_message_id(s)),
    ) {
        prop_assume!((&a, &x) != (&b, &y));
        let (ida, idb) = (router_msg_id(&a, &x), router_msg_id(&b, &y));
        prop_assert_ne!(&ida, &idb);
        let parsed = ida.strip_prefix(ROUTER_MSG_ID_PREFIX).and_then(|r| r.split_once(':'));
        prop_assert_eq!(parsed, Some((a.as_str(), x.as_str())));
    }

    /// A destination is stored by the stream whose subjects capture it, and
    /// only by that one; an inbox consumer name is one token per identity.
    #[test]
    fn destinations_map_to_the_stream_that_captures_them(
        dest in prop_oneof![
            hostile_subject().prop_map(|s| format!("channel.{s}")),
            identity().prop_map(|id| subjects::inbox(&id)),
            hostile_subject(),
        ],
        id in identity(),
    ) {
        let cfg = DeliveryConfig::default();
        if subjects::is_literal_subject(&dest) {
            let captured = |patterns: &[&str]| patterns.iter().any(|p| nats_match(p, &dest));
            let expected = if captured(INBOX_SUBJECTS) {
                Some(cfg.inbox.name.as_str())
            } else if captured(TASKS_SUBJECTS) {
                Some(cfg.tasks.name.as_str())
            } else {
                None
            };
            prop_assert_eq!(cfg.stream_for(&dest), expected, "{}", dest);
        }
        let consumer = inbox_consumer_name(&id);
        prop_assert!(subjects::is_literal_subject(&consumer) && !consumer.contains('.'));
        prop_assert_eq!(consumer.strip_prefix("inbox-"), Some(id.as_str()));
    }

    /// Static files resolve inside the root or not at all, whatever the
    /// encoding tricks or symlinks.
    #[test]
    fn static_paths_never_escape_the_root(path in url_path()) {
        let (_dir, root) = static_root();
        if let Some(resolved) = resolve_static_path(&root, &path) {
            prop_assert!(resolved.starts_with(&root), "{} -> {}", path, resolved.display());
            // What it would actually open (through any symlink) is inside too.
            if let Ok(real) = resolved.canonicalize() {
                prop_assert!(real.starts_with(&root), "{} -> {}", path, real.display());
            }
        }
    }

    /// Origin normalization is idempotent, so the allowlist compares
    /// canonical forms on both sides.
    #[test]
    fn origin_normalization_is_idempotent(origin in prop_oneof![
        hostile_string(),
        "(https?|HTTP)://[a-zA-Z0-9.:\\[\\]-]{1,20}(:[0-9]{1,5})?/?",
    ]) {
        let once = normalize_origin(&origin);
        prop_assert_eq!(normalize_origin(&once), once);
    }
}
