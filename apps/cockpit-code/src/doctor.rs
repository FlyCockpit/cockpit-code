use code_config::{ConfigStore, Modality, ModelConfig, ModelRole as Role, Provider};
use code_engine::model::Model;

/// Problems that stop a session from starting (`errors`) or that the user
/// should know about (`warnings`).
#[derive(Debug, Default, PartialEq)]
pub struct Findings {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

/// Note when a large catalog has no selector.
pub fn skills_note(
    store: &ConfigStore,
    cwd: &std::path::Path,
) -> Result<Option<String>, code_engine::schema::EngineError> {
    if store.config().skills.suggest {
        return Ok(None);
    }
    let count = code_engine::model_invocable_skill_count(store, cwd)?;
    Ok((count > 20).then(|| format!("skills.suggest is off: with {count} skills installed, agents find skills only by searching (skills.search in script)")))
}

/// Why a model reference can't be used.
#[derive(Debug, PartialEq)]
pub enum Problem {
    /// No session can start with it (or, for an active safety model, review).
    Broken(String),
    /// Worth knowing, but a session can start: a model the provider has not
    /// discovered yet, or a disabled provider for an unused safety model.
    Pending(String),
}
impl Problem {
    pub fn text(&self) -> &str {
        match self {
            Self::Broken(text) | Self::Pending(text) => text,
        }
    }
}

/// Why `id` (`provider/model` or `harness:<name>/<model>`) can't be used in `role`, if it can't.
pub fn unresolved(store: &ConfigStore, id: &str, role: Role) -> Option<Problem> {
    if let Some((harness, _)) = code_config::parse_harness_model_id(id) {
        if !matches!(role, Role::Chat) {
            return Some(Problem::Broken(
                "external harnesses cannot be used as a safety model".into(),
            ));
        }
        return match store.config().resolve_harness_by_name(&harness) {
            None => Some(Problem::Broken(format!(
                "external harness {harness} is not configured"
            ))),
            Some(h) if !h.is_enabled() => Some(Problem::Broken(format!(
                "external harness {harness} is disabled"
            ))),
            Some(_) => None,
        };
    }
    let Some((provider_id, model)) = id.split_once('/') else {
        return Some(Problem::Broken("not in provider/model form".into()));
    };
    let hint = matches!(role, Role::Chat)
        .then(|| store.config().bare_harness_model_hint(id))
        .flatten()
        .map(|h| format!("; {h}"))
        .unwrap_or_default();
    let file = format!("providers/{provider_id}.json");
    let provider = match store.provider(provider_id) {
        None if store.errors().iter().any(|e| e.contains(&file)) => {
            return Some(Problem::Broken(format!(
                "provider {provider_id} was skipped (its {file} did not load)"
            )));
        }
        None => {
            return Some(Problem::Broken(format!(
                "provider {provider_id} is not configured (no {file}){hint}"
            )));
        }
        Some(provider) => provider,
    };
    if !provider.enabled {
        let why = format!("provider {provider_id} is disabled");
        // Startup does not check enablement for the safety model; only its use does.
        return Some(match role {
            Role::Safety { active: false }
                if store
                    .model(id)
                    .is_some_and(|(_, config)| safety_capable(config)) =>
            {
                Problem::Pending(why)
            }
            _ => Problem::Broken(why),
        });
    }
    let Some((_, config)) = store.model(id) else {
        return Some(if provider.discovery().is_some() {
            Problem::Pending(format!(
                "{model} is not in provider {provider_id}'s discovery cache; run `cockpit-code discover {provider_id}`{hint}"
            ))
        } else {
            Problem::Broken(format!("provider {provider_id} has no model {model}{hint}"))
        });
    };
    match role {
        Role::Chat => chat_error(provider_id, model, provider, config).map(Problem::Broken),
        Role::Safety { .. } => (!safety_capable(config))
            .then(|| Problem::Broken("a safety model needs text input and text output".into())),
    }
}

/// How many requests to a model may run at once, in words.
pub fn concurrency(provider: &Provider, model: &ModelConfig) -> String {
    match (
        provider.max_concurrent_contexts,
        model.max_concurrent_contexts,
    ) {
        (None, None) => "unlimited".into(),
        (None, Some(own)) => own.to_string(),
        (Some(shared), own) => {
            let least = own.map_or(shared, |own| own.min(shared));
            format!("{least} (provider limit {shared}, shared by its models)")
        }
    }
}

/// What `permissions::validate_model` requires of the safety model at session startup.
fn safety_capable(config: &ModelConfig) -> bool {
    let caps = &config.capabilities;
    caps.input.contains(&Modality::Text) && caps.output.contains(&Modality::Text)
}

/// The engine's own reason a session could not use this model, if any.
fn chat_error(
    provider_id: &str,
    model: &str,
    provider: &Provider,
    config: &ModelConfig,
) -> Option<String> {
    Model::new(
        provider_id.into(),
        model.into(),
        provider.clone(),
        config.clone(),
        None,
    )
    .err()
    .map(|e| e.to_string())
}

/// Checks that a session could start: some enabled provider has a model the
/// engine accepts for chat (or discovers its models), and the configured
/// default and safety models resolve or can still be discovered. Session
/// startup rejects any other missing, or a text-incapable, safety model in
/// every mode.
pub fn check(store: &ConfigStore) -> Findings {
    let mut findings = Findings::default();
    let has_chat_model = store
        .models()
        .any(|(provider_id, provider, model_id, model)| {
            provider.enabled && chat_error(provider_id, model_id, provider, model).is_none()
        });
    let discovers = store
        .providers()
        .any(|(_, provider)| provider.enabled && provider.discovery().is_some());
    let has_harness_default = store
        .config()
        .default_model
        .as_deref()
        .and_then(code_config::parse_harness_model_id)
        .is_some_and(|(h, _)| {
            store
                .config()
                .resolve_harness_by_name(&h)
                .is_some_and(|cfg| cfg.is_enabled())
        });
    if !has_chat_model && !discovers && !has_harness_default {
        findings.errors.push(if store.errors().is_empty() {
            "no usable model: no enabled provider defines a model a session can use; run `cockpit-code init --provider <template> --default-model <provider>/<model>`".into()
        } else {
            "no usable model: no enabled provider with a model a session can use was loaded; fix the skipped files above".into()
        });
    }
    for (key, id, role) in store.config().model_assignments() {
        let Some(id) = id else {
            if matches!(role, Role::Chat) {
                findings.warnings.push(
                    "config.json has no defaultModel; sessions need --model <provider>/<model>"
                        .into(),
                );
            }
            continue;
        };
        match unresolved(store, id, role) {
            Some(Problem::Broken(why)) => findings.errors.push(format!("{key} {id}: {why}")),
            Some(Problem::Pending(why)) => findings.warnings.push(format!("{key} {id}: {why}")),
            None => {}
        }
    }
    for (kind, id) in store.config().helpers() {
        let kind = kind.as_ref();
        let takes = |config: &ModelConfig| match kind {
            Some(kind) => config.capabilities.input.contains(kind),
            None => config.capabilities.file_input,
        };
        let problem = match unresolved(store, id, Role::Chat) {
            Some(problem) => Some(problem.text().to_owned()),
            None => (!store.model(id).is_some_and(|(_, config)| takes(config)))
                .then(|| "its capabilities.input does not include this type".into()),
        };
        if let Some(why) = problem {
            let key = code_config::HelperModels::key(kind);
            let warning = format!("helperModels.{key} {id}: {why}");
            findings.warnings.push(warning);
        }
    }
    findings
}

#[cfg(test)]
mod tests {
    use super::*;
    use code_config::Directories;
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    /// A fresh empty directory, removed when dropped.
    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("cockpit-code-doctor-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn store(dir: &Path, config: &str, providers: &[(&str, &str)]) -> ConfigStore {
        fs::create_dir_all(dir.join("providers")).unwrap();
        fs::write(dir.join("config.json"), config).unwrap();
        for (name, body) in providers {
            fs::write(dir.join("providers").join(format!("{name}.json")), body).unwrap();
        }
        ConfigStore::load(Directories {
            config: dir.into(),
            data: dir.into(),
            cache: dir.join("cache"),
        })
        .unwrap()
    }

    const MODEL: &str = r#"{"maxOutputTokens":8192,"capabilities":{"input":["text"],"output":["text"],"tools":true}}"#;

    fn provider(key: &str, enabled: bool) -> String {
        format!(
            r#"{{"type":"openai-chat","baseUrl":"https://example.invalid/v1","headers":{{"Authorization":"Bearer ${{{key}}}"}},"enabled":{enabled},"models":{{"m":{MODEL}}}}}"#
        )
    }

    #[test]
    fn skills_note_counts_model_invocable_project_skills() {
        let dir = TempDir::new("skills-note");
        let cwd = dir.path().join("project");
        for n in 0..21 {
            let skill = cwd.join(".agents/skills").join(format!("test-skill-{n}"));
            fs::create_dir_all(&skill).unwrap();
            fs::write(
                skill.join("SKILL.md"),
                format!("---\nname: test-skill-{n}\ndescription: test\n---\nBody\n"),
            )
            .unwrap();
        }
        let disabled = store(dir.path(), r#"{"skills":{"suggest":false}}"#, &[]);
        assert!(
            skills_note(&disabled, &cwd)
                .unwrap()
                .unwrap()
                .contains("skills.suggest is off: with")
        );
        let enabled = store(dir.path(), "{}", &[]);
        assert_eq!(skills_note(&enabled, &cwd).unwrap(), None);
    }

    #[test]
    fn every_provider_skipped_is_an_error() {
        let dir = TempDir::new("skipped");
        let p = provider("COCKPIT_CODE_DOCTOR_TEST_UNSET_KEY", true);
        let store = store(dir.path(), r#"{"defaultModel":"p/m"}"#, &[("p", &p)]);
        assert_eq!(store.errors().len(), 1, "{:?}", store.errors());
        let findings = check(&store);
        assert_eq!(findings.errors.len(), 2, "{findings:?}");
        assert!(findings.errors[0].starts_with("no usable model"));
        assert!(findings.errors[1].contains("provider p was skipped"));
    }

    #[test]
    fn a_helper_model_that_cannot_help_is_a_warning() {
        let dir = TempDir::new("helpers");
        let p = r#"{"type":"command","command":{"argv":["true"]},"models":{
            "m":{"capabilities":{"input":["text"],"output":["text"]}},
            "eyes":{"capabilities":{"input":["text","image"],"output":["text"]}}}}"#;
        let config = r#"{"defaultModel":"p/m","helperModels":{"image":"p/eyes","pdf":"p/eyes","audio":"p/gone"}}"#;
        let findings = check(&store(dir.path(), config, &[("p", p)]));
        assert!(findings.errors.is_empty(), "{findings:?}");
        assert_eq!(findings.warnings.len(), 2, "{findings:?}");
        assert!(findings.warnings[0].starts_with("helperModels.audio p/gone: "));
        assert_eq!(
            findings.warnings[1],
            "helperModels.pdf p/eyes: its capabilities.input does not include this type"
        );
    }

    #[test]
    fn concurrency_is_the_least_limit_that_applies() {
        let dir = TempDir::new("concurrency");
        let free = r#"{"type":"command","command":{"argv":["true"]},"models":{"m":{},"one":{"maxConcurrentContexts":1}}}"#;
        let shared = r#"{"type":"command","command":{"argv":["true"]},"maxConcurrentContexts":2,"models":{"m":{},"one":{"maxConcurrentContexts":1},"many":{"maxConcurrentContexts":9}}}"#;
        let store = store(dir.path(), "{}", &[("free", free), ("shared", shared)]);
        for (id, text) in [
            ("free/m", "unlimited"),
            ("free/one", "1"),
            ("shared/m", "2 (provider limit 2, shared by its models)"),
            ("shared/one", "1 (provider limit 2, shared by its models)"),
            ("shared/many", "2 (provider limit 2, shared by its models)"),
        ] {
            let (provider, model) = store.model(id).unwrap();
            assert_eq!(concurrency(provider, model), text, "{id}");
        }
    }

    #[test]
    fn no_provider_at_all_is_an_error() {
        let dir = TempDir::new("empty");
        let findings = check(&store(dir.path(), "{}", &[]));
        assert_eq!(findings.errors.len(), 1, "{findings:?}");
        assert!(findings.errors[0].contains("cockpit-code init"));
        assert_eq!(findings.warnings.len(), 1);
    }

    #[test]
    fn default_model_must_resolve_to_an_enabled_provider_model() {
        let dir = TempDir::new("default");
        let ok = provider("PATH", true);
        let off = provider("PATH", false);
        let cases = [
            (r#"{"defaultModel":"p/m"}"#, None),
            (
                r#"{"defaultModel":"p/x"}"#,
                Some("provider p has no model x"),
            ),
            (
                r#"{"defaultModel":"q/m"}"#,
                Some("provider q is not configured"),
            ),
            (
                r#"{"defaultModel":"off/m"}"#,
                Some("provider off is disabled"),
            ),
        ];
        for (config, expected) in cases {
            let findings = check(&store(dir.path(), config, &[("p", &ok), ("off", &off)]));
            match expected {
                None => assert_eq!(findings, Findings::default(), "{config}"),
                Some(text) => {
                    assert_eq!(findings.errors.len(), 1, "{config}: {findings:?}");
                    assert!(findings.errors[0].contains(text), "{config}: {findings:?}");
                }
            }
        }
    }

    #[test]
    fn an_unresolved_safety_model_is_an_error_in_every_mode() {
        // Session startup validates the configured safety model whatever the mode.
        let dir = TempDir::new("safety");
        let ok = provider("PATH", true);
        for mode in ["manual", "auto", "yolo"] {
            let config = format!(
                r#"{{"defaultModel":"p/m","permissions":{{"mode":"{mode}","autoModel":"p/x"}}}}"#
            );
            let findings = check(&store(dir.path(), &config, &[("p", &ok)]));
            assert_eq!(findings.errors.len(), 1, "{mode}: {findings:?}");
            assert!(findings.errors[0].starts_with("permissions.autoModel p/x"));
        }
    }

    #[test]
    fn roles_need_text_capabilities() {
        let dir = TempDir::new("roles");
        let models = r#"{
            "image":{"maxOutputTokens":8192,"capabilities":{"input":["text"],"output":["image"],"tools":false}},
            "vision":{"maxOutputTokens":8192,"capabilities":{"input":["image"],"output":["text"],"tools":true}}
        }"#;
        let p = format!(
            r#"{{"type":"openai-chat","baseUrl":"https://example.invalid/v1","models":{models}}}"#
        );
        let only_image = format!(
            r#"{{"type":"openai-chat","baseUrl":"https://example.invalid/v1","models":{{"image":{}}}}}"#,
            r#"{"maxOutputTokens":8192,"capabilities":{"input":["text"],"output":["image"],"tools":false}}"#
        );
        let findings = check(&store(
            dir.path(),
            r#"{"defaultModel":"p/image","permissions":{"autoModel":"p/vision"}}"#,
            &[("p", &p)],
        ));
        assert_eq!(findings.errors.len(), 2, "{findings:?}");
        assert!(findings.errors[0].contains("chat requires a text-output model"));
        assert!(findings.errors[1].contains("needs text input and text output"));
        let findings = check(&store(
            dir.path(),
            r#"{"defaultModel":"p/vision"}"#,
            &[("p", &p)],
        ));
        assert_eq!(findings, Findings::default());
        let findings = check(&store(dir.path(), r#"{}"#, &[("p", &only_image)]));
        assert!(
            findings.errors[0].starts_with("no usable model"),
            "{findings:?}"
        );
    }

    #[test]
    fn chat_models_are_checked_like_the_engine_builds_them() {
        let dir = TempDir::new("engine");
        let zero = r#"{"type":"openai-chat","baseUrl":"https://example.invalid/v1","models":{"m":{"maxOutputTokens":0,"capabilities":{"input":["text"],"output":["text"],"tools":true}}}}"#;
        let ftp = r#"{"type":"openai-chat","baseUrl":"ftp://example.invalid/v1","models":{"m":{"capabilities":{"input":["text"],"output":["text"],"tools":true}}}}"#;
        for (body, expected) in [
            (zero, "maxOutputTokens must be positive"),
            (ftp, "baseUrl must be HTTP(S)"),
        ] {
            let findings = check(&store(
                dir.path(),
                r#"{"defaultModel":"p/m"}"#,
                &[("p", body)],
            ));
            assert_eq!(findings.errors.len(), 2, "{expected}: {findings:?}");
            assert!(
                findings.errors[0].starts_with("no usable model"),
                "{findings:?}"
            );
            assert!(findings.errors[1].contains(expected), "{findings:?}");
        }
    }

    #[test]
    fn a_disabled_safety_provider_matters_only_when_the_mode_uses_it() {
        let dir = TempDir::new("disabled-safety");
        let ok = provider("PATH", true);
        let off = provider("PATH", false);
        let manual = check(&store(
            dir.path(),
            r#"{"defaultModel":"p/m","permissions":{"autoModel":"off/m"}}"#,
            &[("p", &ok), ("off", &off)],
        ));
        assert!(manual.errors.is_empty(), "{manual:?}");
        assert!(manual.warnings[0].contains("provider off is disabled"));
        let auto = check(&store(
            dir.path(),
            r#"{"defaultModel":"p/m","permissions":{"mode":"unattended","autoModel":"off/m"}}"#,
            &[("p", &ok), ("off", &off)],
        ));
        assert_eq!(auto.errors.len(), 1, "{auto:?}");
        // Startup still rejects a safety model without text input, disabled or not.
        let image_only = r#"{"type":"openai-chat","baseUrl":"https://example.invalid/v1","enabled":false,"models":{"m":{"capabilities":{"input":["image"],"output":["text"],"tools":false}}}}"#;
        let manual = check(&store(
            dir.path(),
            r#"{"defaultModel":"p/m","permissions":{"autoModel":"off/m"}}"#,
            &[("p", &ok), ("off", image_only)],
        ));
        assert_eq!(manual.errors.len(), 1, "{manual:?}");
        assert!(manual.errors[0].starts_with("permissions.autoModel off/m"));
    }

    #[test]
    fn a_model_still_to_be_discovered_is_a_warning() {
        let dir = TempDir::new("discovery");
        let command = r#"{"type":"command","command":{"argv":["adapter"],"discover":{"argv":["adapter","models"]}}}"#;
        let findings = check(&store(
            dir.path(),
            r#"{"defaultModel":"c/m","permissions":{"autoModel":"c/s"}}"#,
            &[("c", command)],
        ));
        assert!(findings.errors.is_empty(), "{findings:?}");
        assert_eq!(findings.warnings.len(), 2, "{findings:?}");
        assert!(findings.warnings[0].contains("cockpit-code discover c"));
        assert!(findings.warnings[1].starts_with("permissions.autoModel c/s"));
    }

    #[test]
    fn canonical_harness_default_model_coexists_with_same_named_provider_and_bare_hints() {
        let dir = TempDir::new("harness-collision");
        let copilot_provider = provider("PATH", true);
        // Canonical harness:copilot/... succeeds even when providers/copilot.json exists.
        let ok = check(&store(
            dir.path(),
            r#"{"defaultModel":"harness:copilot/claude-sonnet-4.5"}"#,
            &[("copilot", &copilot_provider)],
        ));
        assert!(ok.errors.is_empty(), "{ok:?}");

        // Bare claude/... (no providers/claude.json) fails with a canonical harness hint.
        let bare_missing = check(&store(
            dir.path(),
            r#"{"defaultModel":"claude/claude-opus-4-6"}"#,
            &[("copilot", &copilot_provider)],
        ));
        assert!(
            bare_missing
                .errors
                .iter()
                .any(|e| e.contains("did you mean harness:claude/claude-opus-4-6?")),
            "{bare_missing:?}"
        );

        // Bare copilot/<missing> (when providers/copilot.json exists) hints harness:copilot/<missing>.
        let bare_colliding = check(&store(
            dir.path(),
            r#"{"defaultModel":"copilot/only-on-harness"}"#,
            &[("copilot", &copilot_provider)],
        ));
        assert!(
            bare_colliding
                .errors
                .iter()
                .any(|e| e.contains("did you mean harness:copilot/only-on-harness?")),
            "{bare_colliding:?}"
        );

        // External harnesses cannot be used as the safety model.
        let bad_safety = check(&store(
            dir.path(),
            r#"{"defaultModel":"copilot/m","permissions":{"autoModel":"harness:copilot/m"}}"#,
            &[("copilot", &copilot_provider)],
        ));
        assert!(
            bad_safety
                .errors
                .iter()
                .any(|e| e.contains("external harnesses cannot be used as a safety model")),
            "{bad_safety:?}"
        );
    }
}
