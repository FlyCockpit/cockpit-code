//! `about.toml` (used by `cargo about` during release packaging) must stay in
//! sync with the `[licenses]` allowlist in `deny.toml`.
use std::collections::BTreeSet;

fn string_set(value: &toml::Value, path: &[&str]) -> BTreeSet<String> {
    let mut cursor = value;
    for key in path {
        cursor = cursor
            .get(key)
            .unwrap_or_else(|| panic!("missing key {key:?} in path {path:?}"));
    }
    cursor
        .as_array()
        .unwrap_or_else(|| panic!("expected array at {path:?}"))
        .iter()
        .map(|item| {
            item.as_str()
                .unwrap_or_else(|| panic!("expected string item in {path:?}"))
                .to_owned()
        })
        .collect()
}

#[test]
fn about_toml_accepted_licenses_match_deny_toml_allowlist() {
    let deny: toml::Value = toml::from_str(include_str!("../../../deny.toml")).unwrap();
    let about: toml::Value = toml::from_str(include_str!("../../../about.toml")).unwrap();
    let denied_allow = string_set(&deny, &["licenses", "allow"]);
    let about_accepted = string_set(&about, &["accepted"]);
    let missing: Vec<_> = denied_allow.difference(&about_accepted).collect();
    let extra: Vec<_> = about_accepted.difference(&denied_allow).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "about.toml accepted licenses drifted from deny.toml allowlist: missing={missing:?}, extra={extra:?}"
    );
}
