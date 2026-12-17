use super::*;

#[test]
fn normalize_refuses_an_oversized_tenant_list() {
    // Regression: each entry was compared with every earlier one, so the
    // control plane could send 40k tenants and cost ~30 s of CPU.
    let list = |n: usize| json!((0..n).map(|i| format!("t{i}")).collect::<Vec<_>>());
    let ok = normalize(&list(1_000), "t0").unwrap();
    assert_eq!(ok.as_array().unwrap().len(), 1_000);
    assert_eq!(ok[0], json!({"tenant": "t0", "personal": true}));
    assert!(normalize(&list(1_001), "t0").is_err());
    assert!(normalize(&list(40_000), "t0").is_err());
}

use crate::prop_support::{config, nasty_string};
use proptest::prelude::*;
use std::path::Component;

/// `^[A-Za-z0-9_-]{1,64}$`, counted in characters.
fn slug_rule(s: &str) -> bool {
    (1..=64).contains(&s.chars().count())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Slugs from a small pool, often the same one in another case.
fn pooled_slug() -> impl Strategy<Value = String> {
    (
        prop::sample::select(&["acme", "Acme", "t-1", "T_1", "x", "personal"][..]),
        any::<u8>(),
    )
        .prop_map(|(slug, flips)| {
            let flip = |(i, c): (usize, char)| match flips >> (i % 8) & 1 {
                1 => c.to_ascii_uppercase(),
                _ => c.to_ascii_lowercase(),
            };
            slug.chars().enumerate().map(flip).collect()
        })
}

/// Any JSON value: scalars, arrays and objects, some with tenant keys.
fn any_json() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        any::<f64>().prop_map(Value::from),
        nasty_string().prop_map(Value::from),
    ];
    leaf.prop_recursive(3, 24, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
            prop::collection::btree_map("tenant|personal|[a-z]{1,3}", inner, 0..4)
                .prop_map(|m| Value::Object(m.into_iter().collect())),
        ]
    })
}

/// A tenant list entry: mostly a valid slug or an object holding one
/// (often a pooled slug in another case), sometimes anything at all.
fn entry() -> impl Strategy<Value = Value> {
    let slug = prop_oneof![1 => pooled_slug(), 3 => "[A-Za-z0-9_-]{1,12}"];
    prop_oneof![
        5 => slug.clone().prop_map(Value::from),
        4 => (slug, any::<bool>()).prop_map(|(s, p)| json!({"tenant": s, "personal": p})),
        1 => prop_oneof![nasty_string().prop_map(Value::from), any_json()],
    ]
}

proptest! {
    #![proptest_config(config())]

    /// A valid slug is exactly the slug alphabet, and names one directory
    /// directly inside `tenants/`.
    #[test]
    fn slugs_are_single_plain_path_components(
        slug in prop_oneof![nasty_string(), "[A-Za-z0-9_-]{1,64}", "[A-Za-z0-9_-]{60,70}"],
    ) {
        prop_assert_eq!(validate(&slug).is_ok(), slug_rule(&slug));
        if validate(&slug).is_ok() {
            let components: Vec<_> = Path::new(&slug).components().collect();
            prop_assert_eq!(components, vec![Component::Normal(slug.as_ref())]);
            let dir = Path::new("/acs/tenants").join(&slug);
            prop_assert_eq!(dir.parent(), Some(Path::new("/acs/tenants")));
        }
    }

    /// Whatever the server sends, the result is valid and unique by case,
    /// and nothing is dropped: an input `normalize` can't keep is refused.
    #[test]
    fn normalized_tenants_are_valid_and_unique_ignoring_case(
        list in prop_oneof![
            4 => prop::collection::vec(entry(), 0..12).prop_map(Value::Array),
            1 => any_json(),
        ],
        personal in prop_oneof![pooled_slug(), nasty_string()],
    ) {
        let Ok(out) = normalize(&list, &personal) else {
            return Ok(());
        };
        let (input, out) = (list.as_array().unwrap(), out.as_array().unwrap());
        prop_assert_eq!(input.len(), out.len());
        let mut seen = std::collections::HashSet::new();
        for (t, kept) in input.iter().zip(out) {
            let slug = kept["tenant"].as_str().unwrap();
            prop_assert!(validate(slug).is_ok());
            prop_assert!(seen.insert(slug.to_ascii_lowercase()), "duplicate {}", slug);
            match t.as_str() {
                Some(s) => prop_assert_eq!(kept, &json!({"tenant": s, "personal": s == personal})),
                None => prop_assert_eq!(kept, t),
            }
        }
    }

    /// A list of valid slugs, unique ignoring case, is always accepted.
    #[test]
    fn unique_valid_tenants_are_accepted(
        slugs in prop::collection::btree_set("[a-z0-9_-]{1,64}", 0..40),
        upper in any::<u64>(),
    ) {
        let list: Vec<Value> = slugs.iter().enumerate().map(|(i, s)| match upper >> (i % 64) & 1 {
            1 => json!({"tenant": s.to_ascii_uppercase()}),
            _ => json!(s),
        }).collect();
        prop_assert!(normalize(&json!(list), "").is_ok());
    }

    /// Two slugs equal ignoring case would share a directory on macOS.
    #[test]
    fn slugs_equal_ignoring_case_are_refused(
        slugs in prop::collection::btree_set("[a-z0-9_-]{1,64}", 1..40),
        (pick, at, flips) in (any::<prop::sample::Index>(), any::<prop::sample::Index>(), any::<u64>()),
    ) {
        let mut list: Vec<String> = slugs.into_iter().collect();
        let twin: String = list[pick.index(list.len())]
            .chars()
            .enumerate()
            .map(|(i, c)| if flips >> (i % 64) & 1 == 1 { c.to_ascii_uppercase() } else { c })
            .collect();
        list.insert(at.index(list.len() + 1), twin);
        prop_assert!(normalize(&json!(list), "").is_err());
    }
}
