//! The config skill's `config-json.md` has an entry for every `config.json` key, and
//! none for a key that does not exist.
use code_config::{Config, HarnessOverride, lsp::LspServerOverride};
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// The dotted paths of all settings in `value`.
fn keys(value: &Value, path: &str, out: &mut BTreeSet<String>) {
    match value.as_object().filter(|map| !map.is_empty()) {
        Some(map) => {
            for (key, value) in map {
                let dot = if path.is_empty() { "" } else { "." };
                keys(value, &format!("{path}{dot}{key}"), out);
            }
        }
        None => {
            out.insert(path.to_owned());
        }
    }
}

#[test]
fn every_config_key_has_an_entry_in_the_config_skill() {
    let mut config = Config::default();
    // Maps from names of the user's own: one entry each, to show its fields.
    config.benchmarks.insert(
        "<key>".into(),
        serde_json::from_value(json!({"label": "label"})).unwrap(),
    );
    config
        .lsp
        .insert("<name>".into(), LspServerOverride::default());
    config.harnesses_config_mut().set_globally_enabled(true);
    let mut sample_harness = HarnessOverride {
        enabled: Some(true),
        path: Some("/usr/local/bin/example".into()),
        adapter_path: Some("/usr/local/bin/adapter".into()),
        auto_download_adapter: Some(true),
        npx_fallback: Some(true),
        startup_timeout_secs: Some(60),
        protocol: Some("acp".into()),
        command: Some("/usr/local/bin/custom-acp".into()),
        args: Some(vec!["--acp".into()]),
        write_text_file: Some(false),
        models: vec!["model-1".into()],
        mid_turn_steer: Some(false),
        ask_permission_option: Some("allow_once".into()),
        registry: Some(code_config::HarnessRegistryMeta {
            id: "example".into(),
            version: "1.0.0".into(),
            distribution: "binary".into(),
            sha256: Some("a".repeat(64)),
            package: Some("@example/acp@1.0.0".into()),
            url: Some("https://example.invalid/archive.tar.gz".into()),
        }),
        ..HarnessOverride::default()
    };
    sample_harness.env.insert("<VAR>".into(), "${VAR}".into());
    config.set_harness_override("<name>", sample_harness);
    let mut expected = BTreeSet::new();
    keys(&serde_json::to_value(&config).unwrap(), "", &mut expected);

    let page =
        include_str!("../../code-engine/skills/cockpit-code-config/references/config-json.md");
    // The code spans in the first cell of each table row.
    let documented: BTreeSet<String> = page
        .lines()
        .filter_map(|line| line.strip_prefix("| `"))
        .filter_map(|row| row.split(" | ").next())
        .flat_map(|cell| cell.split('`').step_by(2))
        .map(str::to_owned)
        .filter(|key| !key.is_empty())
        .collect();
    let missing: Vec<_> = expected.difference(&documented).collect();
    let unknown: Vec<_> = documented.difference(&expected).collect();
    assert!(
        missing.is_empty() && unknown.is_empty(),
        "config-json.md lacks {missing:?} and lists unknown {unknown:?}"
    );
}
