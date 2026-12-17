//! Shared property-test configuration and input strategies.
use proptest::prelude::*;
use proptest::test_runner::{contextualize_config, RngSeed};

/// 256 cases from a fixed seed, with no failure-persistence files: the suite
/// runs the same way everywhere. `PROPTEST_CASES` and `PROPTEST_RNG_SEED`
/// still override it for soak runs.
pub fn config() -> ProptestConfig {
    contextualize_config(ProptestConfig {
        cases: 256,
        rng_seed: RngSeed::Fixed(0x5EC0_A11D),
        failure_persistence: None,
        ..ProptestConfig::default()
    })
}

/// Characters that break quoting, paths and line-based formats: controls,
/// line and path separators, shell and unit metacharacters, and non-ASCII
/// letters that fold to ASCII (Kelvin sign, long s) or change length.
const SPECIAL: &[char] = &[
    '\0', '\n', '\r', '\t', '\x0b', '\x0c', '\x1b', '\x7f', '\u{85}', '\u{2028}', '\u{feff}', ' ',
    '"', '\'', '`', '\\', '/', '.', '-', '_', '$', '%', ';', '#', '=', '&', '<', '>', '*', '?',
    '{', '}', ':', '@', '!', '~', 'é', 'ß', 'İ', '\u{212a}', '\u{17f}', '\u{ff21}',
];

/// Fragments that make paths, slugs and identities interesting.
const PIECES: &[&str] = &[
    "", ".", "..", "/", "\\", "../", "..\\", "a", "Z", "0", "-", "_", "bot", "Bot", "BOT", "creds",
    "%2e", "%%", "$HOME", "${X}", "'", "\"", "\n", "\r\n", "\0", "é",
];

pub fn nasty_char() -> impl Strategy<Value = char> {
    prop_oneof![
        3 => any::<char>(),
        3 => prop::sample::select(SPECIAL),
        2 => prop::char::range('a', 'z'),
        1 => prop::char::range('A', 'Z'),
        1 => prop::char::range('0', '9'),
    ]
}

/// Mostly short strings of [`nasty_char`]s, some built from path-like
/// fragments, and some long runs of one character (length limits).
pub fn nasty_string() -> impl Strategy<Value = String> {
    prop_oneof![
        5 => prop::collection::vec(nasty_char(), 0..40).prop_map(String::from_iter),
        2 => prop::collection::vec(prop::sample::select(PIECES), 0..10).prop_map(|p| p.concat()),
        1 => (nasty_char(), 0_usize..300).prop_map(|(c, n)| c.to_string().repeat(n)),
    ]
}
