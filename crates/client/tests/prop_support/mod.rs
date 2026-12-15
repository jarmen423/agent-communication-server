//! Shared configuration and strategies for the property-based security
//! suites. Every suite runs deterministically: a fixed seed and 256 cases by
//! default, so CI is fast and a failure reproduces exactly. Override for
//! soak runs: `PROPTEST_CASES=10000` (more cases) and
//! `PROPTEST_RNG_SEED=<u64>` (another sequence). Failing cases are not
//! written to `proptest-regressions/`; pin them as unit tests instead.
//!
//! Included by path from the server crate's unit and integration tests too,
//! so it only depends on `proptest` and `serde_json`.
#![allow(dead_code)]

use proptest::prelude::*;
use proptest::test_runner::{contextualize_config, Config, RngSeed};
use serde_json::Value;

/// Seed for every suite (any fixed value works; this one spells "SEC0DE").
pub const SEED: u64 = 0x5EC0_DE00_0000_0001;

/// 256 cases from [`SEED`]; `PROPTEST_CASES` / `PROPTEST_RNG_SEED` win.
pub fn config() -> Config {
    contextualize_config(Config {
        cases: 256,
        rng_seed: RngSeed::Fixed(SEED),
        failure_persistence: None,
        ..Config::default()
    })
}

/// [`config`] scaled down for properties that do I/O per case (an in-memory
/// database request): a quarter of the cases, at least 16.
pub fn config_io() -> Config {
    let mut c = config();
    c.cases = (c.cases / 4).max(16);
    c
}

/// A valid identity: `[A-Za-z0-9_-]{1,128}`.
pub fn identity() -> impl Strategy<Value = String> {
    "[A-Za-z0-9_-]{1,128}"
}

/// A short valid identity, for readable shrunk counterexamples.
pub fn short_identity() -> impl Strategy<Value = String> {
    "[a-z0-9_-]{1,12}"
}

/// Characters that must never survive inside an identity or a subject
/// token: NATS token separator and wildcards, whitespace and protocol
/// framing, control bytes, path and quoting characters, and Unicode
/// confusables / invisible / bidi characters.
pub fn evil_char() -> impl Strategy<Value = char> {
    prop::sample::select(vec![
        '.',
        '*',
        '>',
        ' ',
        '\t',
        '\n',
        '\r',
        '\0',
        '\u{1}',
        '\u{1b}',
        '\u{7f}',
        '/',
        '\\',
        ':',
        '"',
        '\'',
        '$',
        '%',
        '\u{a0}',
        '\u{85}',
        '\u{200b}',
        '\u{200d}',
        '\u{202e}',
        '\u{2028}',
        '\u{feff}',
        '\u{430}',
        '\u{43e}',
        '\u{ff21}',
        '\u{0131}',
        'é',
        '\u{1f600}',
    ])
}

/// `s` with `c` inserted at a position chosen by `at` (on a char boundary).
pub fn insert_char(s: &str, c: char, at: prop::sample::Index) -> String {
    let boundaries: Vec<usize> = s
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(s.len()))
        .collect();
    let mut out = s.to_string();
    out.insert(boundaries[at.index(boundaries.len())], c);
    out
}

/// Strings that probe identity and token validation: valid identities,
/// identities with one injected bad character, over-long identities,
/// wildcard/whitespace soups and arbitrary Unicode.
pub fn hostile_string() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => identity(),
        3 => (identity(), evil_char(), any::<prop::sample::Index>())
            .prop_map(|(s, c, at)| insert_char(&s, c, at)),
        1 => "[A-Za-z0-9_-]{129,300}",
        2 => "[A-Za-z0-9_.*> \\-]{0,40}",
        2 => any::<String>(),
        1 => Just(String::new()),
    ]
}

/// One subject token: usually ordinary, sometimes a wildcard, empty, or
/// carrying a bad character.
pub fn subject_token() -> impl Strategy<Value = String> {
    prop_oneof![
        6 => "[A-Za-z0-9_-]{1,16}",
        1 => Just("*".to_string()),
        1 => Just(">".to_string()),
        1 => Just(String::new()),
        2 => (short_identity(), evil_char(), any::<prop::sample::Index>())
            .prop_map(|(s, c, at)| insert_char(&s, c, at)),
    ]
}

/// A dotted subject (or channel) made of [`subject_token`]s, occasionally
/// very long.
pub fn hostile_subject() -> impl Strategy<Value = String> {
    prop_oneof![
        8 => prop::collection::vec(subject_token(), 1..8).prop_map(|t| t.join(".")),
        1 => "[a-z]{1,8}".prop_map(|t| vec![t; 200].join(".")),
        1 => any::<String>(),
    ]
}

/// Object keys that hit the fields a decoder looks for, plus noise.
pub fn json_key() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => prop::sample::select(vec![
            "id", "from", "to", "channel", "kind", "reply_to", "timestamp", "origin", "meta",
            "payload", "session", "model", "model_provider", "identity", "user", "user_id",
            "tenant", "owner_kind", "device", "agent", "on_behalf_of", "reported", "action",
            "task_id", "task_channel", "session_id", "secs", "limit", "wave_id", "params",
        ])
        .prop_map(str::to_string),
        2 => "[a-z0-9_]{1,40}",
        1 => hostile_string(),
    ]
}

/// Arbitrary JSON, nested a few levels, with hostile strings and extreme
/// numbers.
pub fn json_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(Value::from),
        any::<u64>().prop_map(Value::from),
        prop::sample::select(vec![i64::MIN, i64::MAX, -1, 0, 1, 1 << 53]).prop_map(Value::from),
        any::<f64>().prop_filter_map("finite", |f| {
            serde_json::Number::from_f64(f).map(Value::Number)
        }),
        hostile_string().prop_map(Value::String),
    ];
    leaf.prop_recursive(4, 48, 6, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..6).prop_map(Value::Array),
            prop::collection::btree_map(json_key(), inner, 0..6)
                .prop_map(|m| Value::Object(m.into_iter().collect())),
        ]
    })
}

/// NATS subject matching: does subscription/permission `pattern` (with `*`
/// for one token and a trailing `>` for one or more) cover `subject`?
/// Written from the NATS docs, independently of the code under test.
pub fn nats_match(pattern: &str, subject: &str) -> bool {
    let pattern: Vec<&str> = pattern.split('.').collect();
    let subject: Vec<&str> = subject.split('.').collect();
    for (i, p) in pattern.iter().enumerate() {
        match *p {
            ">" => return i == pattern.len() - 1 && subject.len() > i,
            "*" if i < subject.len() => {}
            literal if i < subject.len() && subject[i] == literal => {}
            _ => return false,
        }
    }
    pattern.len() == subject.len()
}
