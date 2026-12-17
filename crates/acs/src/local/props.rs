//! Property and regression tests for credential files (`write_creds`,
//! `create_creds`, `seed`, `rfc3339`).

use super::*;

use crate::prop_support::{config, nasty_string};
use proptest::{prelude::*, test_runner::TestRunner};

const JWT: &str = "[A-Za-z0-9_-]{1,40}\\.[A-Za-z0-9_-]{1,160}\\.[A-Za-z0-9_-]{1,90}";

/// The shape of a user seed; its key doesn't matter to the file format,
/// and deriving keys is slow in debug builds.
const USER_SEED: &str = "SU[A-Z2-7]{56}";

fn user_seed() -> impl Strategy<Value = String> {
    USER_SEED.prop_map(String::from)
}

/// JWT-shaped strings, the same with a second seed block or junk spliced
/// in, the PENDING placeholder, and arbitrary text.
fn jwt_candidate() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => JWT.prop_map(String::from),
        2 => (JWT, user_seed()).prop_map(|(jwt, other)| format!(
            "{jwt}\n------END NATS USER JWT------\n\n-----BEGIN USER NKEY SEED-----\n\
             {other}\n------END USER NKEY SEED------"
        )),
        2 => (JWT, any::<prop::sample::Index>(), nasty_string()).prop_map(|(jwt, at, junk)| {
            let at = at.index(jwt.len() + 1);
            format!("{}{junk}{}", &jwt[..at], &jwt[at..])
        }),
        1 => Just("PENDING".to_owned()),
        1 => nasty_string(),
    ]
}

/// The line after the first line containing `marker`, trimmed, as the
/// NATS client's credential parser reads it.
fn field<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
    text.lines()
        .skip_while(|l| !l.contains(marker))
        .nth(1)
        .map(str::trim)
}

#[test]
fn written_credentials_read_back_exactly() {
    // Regression (property): a JWT holding a newline could add a second
    // seed block, and `seed()` and NATS clients read the first one.
    let dir = tempfile::tempdir().unwrap();
    let candidates = (
        jwt_candidate(),
        prop_oneof![4 => user_seed(), 1 => nasty_string()],
    );
    TestRunner::new(config())
        .run(&candidates, |(jwt, seed)| {
            if write_creds(dir.path(), "bot", &jwt, &seed).is_ok() {
                prop_assert_eq!(super::seed(dir.path(), "bot").unwrap(), seed.as_str());
                let text = fs::read_to_string(creds_path(dir.path(), "bot")).unwrap();
                prop_assert_eq!(field(&text, "BEGIN NATS USER JWT"), Some(jwt.as_str()));
                prop_assert_eq!(field(&text, "BEGIN USER NKEY SEED"), Some(seed.as_str()));
                prop_assert_eq!(text.matches("NKEY SEED").count(), 2);
                prop_assert_eq!(text.lines().count(), 7);
            }
            Ok(())
        })
        .unwrap();
}

/// Days since 1970-01-01 of a proleptic Gregorian date, counted with
/// plain loops over 400-year eras: independent of `rfc3339`'s algorithm.
fn days(year: i128, month: i128, day: i128) -> i128 {
    let leap = |y: i128| y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let eras = (year - 1970).div_euclid(400);
    let mut total = eras * 146_097;
    for y in 1970 + eras * 400..year {
        total += if leap(y) { 366 } else { 365 };
    }
    let lengths = [
        31,
        if leap(year) { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    total + lengths[..month as usize - 1].iter().sum::<i128>() + day - 1
}

proptest! {
    #![proptest_config(config())]

    /// Total over u64: a well-formed timestamp that names exactly `secs`.
    #[test]
    fn rfc3339_is_total_and_exact(
        secs in prop_oneof![any::<u64>(), 0_u64..4_102_444_800, u64::MAX - 100_000..=u64::MAX],
    ) {
        let text = rfc3339(secs);
        let (date, time) = text.strip_suffix('Z').unwrap().split_once('T').unwrap();
        let fields: Vec<&str> = date.split('-').chain(time.split(':')).collect();
        prop_assert_eq!(fields.len(), 6);
        prop_assert!(fields.iter().all(|f| f.bytes().all(|b| b.is_ascii_digit())));
        prop_assert!(fields[0].len() >= 4 && fields[1..].iter().all(|f| f.len() == 2));
        let n: Vec<i128> = fields.iter().map(|f| f.parse().unwrap()).collect();
        prop_assert!((1..=12).contains(&n[1]) && (1..=31).contains(&n[2]));
        prop_assert!(n[3] < 24 && n[4] < 60 && n[5] < 60);
        let total = days(n[0], n[1], n[2]) * 86_400 + n[3] * 3_600 + n[4] * 60 + n[5];
        prop_assert_eq!(total, i128::from(secs));
    }
}

#[test]
fn jwt_shaped_credentials_are_written() {
    let dir = tempfile::tempdir().unwrap();
    TestRunner::new(config())
        .run(&(JWT, user_seed()), |(jwt, seed)| {
            write_creds(dir.path(), "bot", &jwt, &seed).unwrap();
            prop_assert_eq!(super::seed(dir.path(), "bot").unwrap(), seed);
            Ok(())
        })
        .unwrap();
}
