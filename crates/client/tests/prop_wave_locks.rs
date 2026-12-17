//! Property suites for wave identifiers and task validation, file-lock path
//! normalization, and caller-supplied time windows. Deterministic (fixed
//! seed, see `prop_support`); soak with `PROPTEST_CASES=10000`.
//!
//! `wave_and_task_ids_join_injectively` is the property that exposed the
//! ambiguous `<wave>--<task>` session ids (`a-`/`b` vs `a`/`-b`) and
//! `<wave>:<task>` storage keys (`V:lint`/`rust` vs `V`/`lint:rust`).

mod prop_support;

use std::collections::{HashMap, HashSet};

use nats_hub_client::analytics::{secs_ago, MAX_LOOKBACK_SECS};
use nats_hub_client::locks::{lock_channel, normalize_path, paths_overlap, scope_hash};
use nats_hub_client::protocol::subjects;
use nats_hub_client::wave::{validate_id, validate_tasks, wave_task_session_id, WaveTaskInput};
use prop_support::{config, hostile_string};
use proptest::prelude::*;

/// Ids from a tiny alphabet heavy in the separator characters, so that
/// ambiguous joins are likely if any exist.
fn edgy_id() -> impl Strategy<Value = String> {
    "[ab:-]{1,5}"
}

/// Ids the validator accepts (whatever it accepts at the time): mostly
/// ordinary dashed ids, plus [`edgy_id`]s, which find ambiguous joins on a
/// validator that lets separators through.
fn accepted_edgy_id() -> impl Strategy<Value = String> {
    prop_oneof![3 => "[ab]([ab-]{0,3}[ab])?", 1 => edgy_id()]
        .prop_filter("accepted id", |id| validate_id("id", id).is_ok())
}

fn task(id: &str, scopes: Vec<String>, deps: Vec<String>) -> WaveTaskInput {
    WaveTaskInput {
        task_id: id.to_string(),
        worker: "w".into(),
        goal: "g".into(),
        write_scope: scopes,
        dependencies: deps,
        handoff_path: None,
        verify_cmd: None,
    }
}

/// The original pairwise definition of overlapping write scopes.
fn pairwise_overlap(tasks: &[WaveTaskInput]) -> bool {
    let overlap = |a: &str, b: &str| {
        a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
    };
    (0..tasks.len()).any(|i| {
        (i + 1..tasks.len()).any(|j| {
            tasks[i]
                .write_scope
                .iter()
                .any(|a| tasks[j].write_scope.iter().any(|b| overlap(a, b)))
        })
    })
}

/// Kahn's algorithm, written independently: is the dependency graph acyclic?
fn acyclic(tasks: &[WaveTaskInput]) -> bool {
    let mut indegree: HashMap<&str, usize> =
        tasks.iter().map(|t| (t.task_id.as_str(), 0)).collect();
    let mut edges: HashMap<&str, HashSet<&str>> = HashMap::new();
    for t in tasks {
        for d in t.dependencies.iter().collect::<HashSet<_>>() {
            edges
                .entry(d.as_str())
                .or_default()
                .insert(t.task_id.as_str());
            *indegree.get_mut(t.task_id.as_str()).unwrap() += 1;
        }
    }
    let mut ready: Vec<&str> = indegree
        .iter()
        .filter(|(_, n)| **n == 0)
        .map(|(k, _)| *k)
        .collect();
    let mut seen = 0;
    while let Some(id) = ready.pop() {
        seen += 1;
        for next in edges.get(id).into_iter().flatten() {
            let n = indegree.get_mut(next).unwrap();
            *n -= 1;
            if *n == 0 {
                ready.push(next);
            }
        }
    }
    seen == tasks.len()
}

/// A canonical relative path and a messy spelling of the same path.
fn path_and_alias() -> impl Strategy<Value = (String, String)> {
    prop::collection::vec("[a-z]{1,3}", 1..5).prop_flat_map(|segments| {
        let canonical = segments.join("/");
        let noise = prop::collection::vec(0u8..6, segments.len());
        (Just(canonical), Just(segments), noise, any::<bool>()).prop_map(
            |(canonical, segments, noise, rooted)| {
                // Separators only between segments: a trailing one would
                // make the alias a directory, a different lock.
                let mut alias = String::from(if rooted { "/./" } else { "" });
                for (i, (segment, n)) in segments.iter().zip(noise).enumerate() {
                    if i > 0 {
                        alias.push_str(match n {
                            1 => "/./",
                            2 => "//",
                            3 => "/zz/../",
                            4 => "\\",
                            5 => "/ /",
                            _ => "/",
                        });
                    } else if n == 3 {
                        alias.push_str("zz/../");
                    }
                    alias.push_str(segment);
                }
                (canonical, format!("  {alias} "))
            },
        )
    })
}

proptest! {
    #![proptest_config(config())]

    /// An accepted wave/task id is one literal NATS token of at most 128
    /// bytes, and carries none of the join separators.
    #[test]
    fn accepted_ids_are_single_safe_tokens(id in prop_oneof![hostile_string(), edgy_id()]) {
        if validate_id("id", &id).is_ok() {
            prop_assert!(id.len() <= 128);
            prop_assert!(subjects::is_literal_subject(&id) && !id.contains('.'));
            prop_assert!(!id.contains("--") && !id.contains(':'));
            prop_assert!(!id.starts_with('-') && !id.ends_with('-'));
        }
    }

    /// A joined id splits back into exactly one accepted (wave, task) pair,
    /// so different pairs never share a session id `<wave>--<task>` or a
    /// storage key `<wave>:<task>`. (On the original validator this finds
    /// `a---b` = (`a-`, `b`) = (`a`, `-b`) and `a:b:c` = (`a`, `b:c`) =
    /// (`a:b`, `c`).)
    #[test]
    fn wave_and_task_ids_join_injectively(w in accepted_edgy_id(), t in accepted_edgy_id()) {
        prop_assert_eq!(wave_task_session_id(&w, &t), format!("{w}--{t}"));
        for sep in ["--", ":"] {
            let joined = format!("{w}{sep}{t}");
            // Every occurrence of the separator, overlapping ones included.
            let splits: Vec<(&str, &str)> = (0..joined.len())
                .filter(|&i| joined[i..].starts_with(sep))
                .map(|i| (&joined[..i], &joined[i + sep.len()..]))
                .filter(|(a, b)| validate_id("id", a).is_ok() && validate_id("id", b).is_ok())
                .collect();
            prop_assert_eq!(splits, vec![(w.as_str(), t.as_str())], "{}", joined);
        }
    }

    /// The linear overlap check accepts exactly what the pairwise
    /// definition accepts.
    #[test]
    fn scope_overlap_matches_the_pairwise_definition(
        scopes in prop::collection::vec(prop::collection::vec("[ab/.-]{0,6}", 0..4), 1..6)
    ) {
        let tasks: Vec<WaveTaskInput> = scopes
            .into_iter()
            .enumerate()
            .map(|(i, s)| task(&format!("t{i}"), s, vec![]))
            .collect();
        prop_assert_eq!(validate_tasks(&tasks).is_err(), pairwise_overlap(&tasks));
    }

    /// Whatever the task list, validation never panics, and an accepted
    /// list has unique valid ids, known non-self dependencies, an acyclic
    /// graph and disjoint scopes.
    #[test]
    fn accepted_task_lists_are_sound(
        specs in prop::collection::vec(
            (prop_oneof![edgy_id(), "t[0-5]"], prop::collection::vec("t[0-6]", 0..3),
             prop::collection::vec("[ab/]{1,4}", 0..3)),
            0..7,
        )
    ) {
        let tasks: Vec<WaveTaskInput> =
            specs.into_iter().map(|(id, deps, scopes)| task(&id, scopes, deps)).collect();
        if validate_tasks(&tasks).is_ok() {
            let ids: HashSet<&str> = tasks.iter().map(|t| t.task_id.as_str()).collect();
            prop_assert!(!tasks.is_empty() && ids.len() == tasks.len());
            for t in &tasks {
                prop_assert!(validate_id("task_id", &t.task_id).is_ok());
                for d in &t.dependencies {
                    prop_assert!(ids.contains(d.as_str()) && d != &t.task_id);
                }
            }
            prop_assert!(acyclic(&tasks));
            prop_assert!(!pairwise_overlap(&tasks));
        }
    }

    /// Normalized lock paths are canonical: idempotent, free of empty,
    /// `.`, `..` and `\` segments, never rooted.
    #[test]
    fn lock_paths_normalize_canonically(raw in prop_oneof![hostile_string(), "[a./\\\\ ]{0,12}"]) {
        if let Some(p) = normalize_path(&raw) {
            let again = normalize_path(&p);
            prop_assert_eq!(again.as_deref(), Some(p.as_str()));
            prop_assert!(!p.starts_with('/') && !p.contains('\\'));
            let body = p.strip_suffix('/').unwrap_or(&p);
            prop_assert!(body.split('/').all(|s| !s.is_empty() && s != "." && s != ".."), "{p:?}");
        }
    }

    /// Every spelling of a path normalizes to the same path, so locks on
    /// any two spellings conflict.
    #[test]
    fn lock_path_aliases_normalize_alike((canonical, alias) in path_and_alias()) {
        prop_assert_eq!(normalize_path(&alias), Some(canonical.clone()));
        prop_assert!(paths_overlap(&normalize_path(&alias).unwrap(), &canonical));
    }

    /// Overlap is symmetric and reflexive, and a directory lock covers every
    /// path below it.
    #[test]
    fn lock_overlap_is_symmetric_and_dirs_cover_children(
        a in "[ab]{1,2}(/[ab]{1,2}){0,2}/?", b in "[ab]{1,2}(/[ab]{1,2}){0,2}/?"
    ) {
        prop_assert_eq!(paths_overlap(&a, &b), paths_overlap(&b, &a));
        prop_assert!(paths_overlap(&a, &a));
        let dir = format!("{}/", a.trim_end_matches('/'));
        let child = format!("{dir}{}", b.trim_start_matches('/'));
        prop_assert!(paths_overlap(&dir, &child), "{dir} / {child}");
    }

    /// Any scope, however hostile, names a literal lock channel subject.
    #[test]
    fn lock_channels_are_literal_for_any_scope(scope in hostile_string()) {
        prop_assert_eq!(scope_hash(&scope).len(), 16);
        let subject = format!("channel.{}", lock_channel(&scope));
        prop_assert!(subjects::is_literal_subject(&subject));
    }

    /// A caller-supplied look-back never panics and lands within
    /// `0..=MAX_LOOKBACK_SECS` before now.
    #[test]
    fn lookback_windows_are_total(secs in any::<i64>()) {
        let before = chrono::Utc::now();
        let since = secs_ago(secs);
        let after = chrono::Utc::now();
        prop_assert!(since <= after);
        prop_assert!(since >= before - chrono::Duration::seconds(MAX_LOOKBACK_SECS));
    }
}
