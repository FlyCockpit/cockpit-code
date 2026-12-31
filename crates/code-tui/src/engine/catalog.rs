//! The configured models and providers as the UI sees them: the `/model`
//! catalog, which providers need discovery, and each provider's usage.
use super::views::QueueClass;
use crate::transcript::ViewMode;
use crate::usage::{self, Budget, ProviderUsage};
use code_config::{Billing, ConfigStore, Directories, Modality, ModelToggles, ToolView};
use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Benchmark {
    pub key: String,
    pub label: String,
    pub higher_is_better: bool,
}

#[derive(Debug, Clone)]
pub struct CostRates {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct ModelInfo {
    /// `provider/model`
    pub id: String,
    pub provider: String,
    pub provider_label: String,
    pub label: String,
    pub description: String,
    pub context_window: Option<u64>,
    pub max_output: Option<u64>,
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
    pub input: Vec<String>,
    pub output: Vec<String>,
    pub tools: bool,
    pub benchmarks: Vec<(String, f64)>,
    pub cost: Option<CostRates>,
    pub provider_enabled: bool,
    /// Config allows subagent use (provider and model flags, text-only output).
    pub subagent_capable: bool,
    /// Text output only, or text plus media: usable as the chat model.
    pub chat_capable: bool,
    /// Model backed by an external coding harness (`harness:<harness>/<model>`).
    pub is_harness: bool,
    /// Billed by subscription (`billing: subscription`).
    pub subscription: bool,
    /// A command model with `history: latest`: context is known only when
    /// the provider reports it, never from the configured window.
    pub context_unknown: bool,
}

/// One configured provider, for `/model` headers and `/usage`.
#[derive(Debug, Clone)]
pub struct ProviderView {
    pub id: String,
    pub label: String,
    pub enabled: bool,
    /// Backed by an external coding harness (`harness:<name>`).
    pub is_harness: bool,
    /// A command provider with model discovery (or an external harness).
    pub discovers: bool,
    /// How many models it has, static or discovered.
    pub models: usize,
    /// The last discovery failure (the models known before stay in use).
    pub warning: Option<String>,
    /// Its kind and the time a retry happens by itself: "timeout · retry 14:32".
    pub warning_detail: Option<String>,
    /// The probe found no binary for this harness: the startup notice is
    /// suppressed (the user simply has not installed it), but the warning
    /// stays so /model still shows why it has no models.
    pub not_installed: bool,
}

impl ProviderView {
    /// The discovery failure in one phrase: "discovery timed out (timeout ·
    /// retry 14:32)".
    pub fn failure(&self) -> Option<String> {
        let warning = self.warning.as_ref()?;
        Some(match &self.warning_detail {
            Some(detail) => format!("{warning} ({detail})"),
            None => warning.clone(),
        })
    }
    fn why_no_models(&self) -> String {
        if self.is_harness {
            return if !self.enabled {
                "disabled; enable it in /harnesses or config.json".into()
            } else if let Some(failure) = self.failure() {
                format!("{failure}; run `cockpit-code harnesses probe --refresh` for details")
            } else if self.models > 0 {
                format!("{} models, none usable in this session", self.models)
            } else {
                "no models discovered; run `/harnesses refresh` or `cockpit-code harnesses probe --refresh`"
                    .into()
            };
        }
        let refresh = format!("`cockpit-code provider discover {} --refresh`", self.id);
        if !self.enabled {
            "disabled; set \"enabled\": true in the file to use it".into()
        } else if let Some(failure) = self.failure() {
            format!("{failure}; run {refresh} for the full reason")
        } else if self.models > 0 {
            format!("{} models, none usable in this session", self.models)
        } else if self.discovers {
            format!("its discover command listed no models; check with {refresh}")
        } else {
            "lists no models; add \"models\" to the file".into()
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub models: Vec<ModelInfo>,
    pub providers: Vec<ProviderView>,
    pub benchmarks: Vec<Benchmark>,
    pub theme: String,
    pub mouse: bool,
    /// `attention`: `bell`, `desktop` or `off`.
    pub attention: String,
    pub vim: bool,
    pub paste_collapse_lines: usize,
    /// `queueDefault`.
    pub queue_default: QueueClass,
    /// `toolView`: condensed by default.
    pub tool_view: ViewMode,
    /// Resolved config directory and the variable that chose it, if any.
    pub config_dir: PathBuf,
    pub config_var: Option<&'static str>,
    /// Provider/MCP files skipped because they failed to parse or resolve.
    /// Discovery failures are on `providers` instead.
    pub errors: Vec<String>,
    /// Attachment kinds (`image`, `pdf`, …, `file`) a `helperModels` entry
    /// reads for models that cannot.
    pub helper_kinds: Vec<&'static str>,
}

impl Catalog {
    pub fn get(&self, id: &str) -> Option<&ModelInfo> {
        self.models.iter().find(|m| m.id == id)
    }
    /// Whether a message with an attachment of `kind` can go to a model with
    /// input types `inputs`: it takes the kind, or a helper model reads it.
    pub fn takes(&self, kind: &str, inputs: &[String]) -> bool {
        crate::attach::supported(kind, inputs) || self.helper_kinds.contains(&kind)
    }
    pub fn provider(&self, id: &str) -> Option<&ProviderView> {
        self.providers.iter().find(|p| p.id == id)
    }
    /// Some enabled provider has a model.
    pub fn has_models(&self) -> bool {
        self.models.iter().any(|m| m.provider_enabled)
    }
    /// Explains an empty model list: what was found where, and for each
    /// provider why it has no models. `unread` are other config directories
    /// that hold provider files.
    pub fn no_models(&self, unread: &[PathBuf]) -> String {
        let dir = self.config_dir.join("providers");
        let via = self
            .config_var
            .map(|v| format!(" ({v} is set)"))
            .unwrap_or_default();
        let dir = format!("{}/", dir.display());
        let skipped = self.errors.iter().any(|e| e.contains(&dir));
        let mut lines = vec![match (self.providers.is_empty(), skipped) {
            (true, true) => {
                format!("No models available: every provider file in {dir}{via} was skipped.")
            }
            (true, false) => {
                let unset = if self.config_var.is_some() {
                    ", or unset the variable to use the default location"
                } else {
                    ""
                };
                format!(
                    "No models configured. Looked in {dir}{via}. Add a provider file there{unset}."
                )
            }
            (false, _) => format!("No models available. Provider files found in {dir}{via}:"),
        }];
        lines.extend(self.providers.iter().map(|p| {
            let name = if p.is_harness {
                p.label.clone()
            } else if p.label == p.id {
                format!("{}.json", p.id)
            } else {
                format!("{}.json ({})", p.id, p.label)
            };
            format!("{name}: {}", p.why_no_models())
        }));
        lines.extend(unread.iter().map(|other| {
            format!(
                "Provider files in {}/ are not read; move them to {dir} to use them.",
                other.join("providers").display()
            )
        }));
        lines.join("\n")
    }
    pub fn higher_is_better(&self, key: &str) -> bool {
        self.benchmarks
            .iter()
            .find(|b| b.key == key)
            .is_none_or(|b| b.higher_is_better)
    }
}

fn modality(m: &Modality) -> String {
    match m {
        Modality::Text => "text",
        Modality::Image => "image",
        Modality::Video => "video",
        Modality::Audio => "audio",
        Modality::Pdf => "pdf",
    }
    .into()
}

/// One provider's usage from the engine's shared cache:
/// the `cockpit-code.usage/1` document, budget spend over the period from
/// the harness's cost records, and stale/refresh state. A provider with no
/// usage document falls back to its discovery `account` quota.
pub(super) fn usage_of(
    dirs: &Directories,
    p: &code_config::Provider,
    u: code_engine::usage::ProviderUsage,
) -> ProviderUsage {
    let subscription = p.is_subscription();
    let mut out = ProviderUsage {
        label: u
            .label
            .clone()
            .or_else(|| p.label.clone())
            .unwrap_or_else(|| u.provider.clone()),
        provider: u.provider.clone(),
        subscription,
        declared: p.usage_ttl_secs().is_some(),
        budget: p.budget().map(|b| Budget {
            usd: b.usd,
            period: match b.period {
                code_config::BudgetPeriod::Day => "day",
                code_config::BudgetPeriod::Week => "week",
                code_config::BudgetPeriod::Month => "month",
            }
            .into(),
            spent: Some(u.spent_usd),
            resets: u.budget.as_ref().and_then(|l| l.resets_at.clone()),
        }),
        error: u.error.clone(),
        stale: u.stale,
        refreshing: u.refreshing,
        unknown_cost_calls: u.unknown_cost_calls,
        warnings: u.warnings.clone(),
        ..ProviderUsage::default()
    };
    match u.document.as_ref().map(serde_json::to_value) {
        Some(Ok(doc)) => match usage::parse_doc(&doc) {
            Ok((account, limits, credits, notes)) => {
                out.account = account;
                out.limits = limits;
                out.credits = credits;
                out.notes = notes;
                out.fetched = u
                    .fetched_at
                    .as_deref()
                    .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                    .map(|t| t.with_timezone(&chrono::Local));
            }
            Err(e) => out.error = Some(e),
        },
        _ => {
            let account = std::fs::read_to_string(
                dirs.cache
                    .join("discover")
                    .join(format!("{}.json", u.provider)),
            )
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .map(|v| v["account"].clone())
            .filter(|a| !a.is_null());
            if let Some(account) = account {
                out.limits = usage::account_limits(&account);
                out.account = usage::text(&account);
            }
            if out.declared && out.error.is_none() && !out.refreshing {
                out.error = Some("no usage report yet".into());
            }
        }
    }
    // The account often repeats the provider label the header already shows.
    if let Some(a) = out.account.take() {
        let rest: Vec<&str> = a.split(" · ").filter(|p| *p != out.label).collect();
        out.account = (!rest.is_empty()).then(|| rest.join(" · "));
    }
    out
}

/// The catalog of `snap` merged with probed external harness models.
pub(super) fn build_with_harnesses(
    snap: &ConfigStore,
    exclusive: Option<&str>,
    config_dir: &Path,
    harnesses: &[code_engine::HarnessStatusView],
) -> Catalog {
    let mut models = Vec::new();
    let toggles = ModelToggles::default();
    for (pid, provider, mid, m) in snap.models() {
        if exclusive.is_some_and(|ex| ex != format!("{pid}/{mid}")) {
            continue;
        }
        let text_only =
            m.capabilities.output.is_empty() || m.capabilities.output == [Modality::Text];
        models.push(ModelInfo {
            id: format!("{pid}/{mid}"),
            provider: pid.clone(),
            provider_label: provider.label.clone().unwrap_or_else(|| pid.clone()),
            label: m.label.clone().unwrap_or_else(|| mid.clone()),
            description: m.description.clone(),
            context_window: m.context_window,
            max_output: m.max_output_tokens,
            efforts: m.reasoning.efforts.clone(),
            default_effort: m.reasoning.default.clone(),
            input: m
                .capabilities
                .input
                .iter()
                .map(modality)
                .chain(m.capabilities.file_input.then(|| "file".to_string()))
                .collect(),
            output: m.capabilities.output.iter().map(modality).collect(),
            tools: m.capabilities.tools,
            benchmarks: m.benchmarks.iter().map(|(k, v)| (k.clone(), *v)).collect(),
            cost: m.cost.as_ref().map(|c| CostRates {
                input: c.input_per_m_tok,
                output: c.output_per_m_tok,
                cache_read: c.cache_read_per_m_tok,
                cache_write: c.cache_write_per_m_tok,
            }),
            provider_enabled: provider.enabled,
            subagent_capable: code_config::subagent_eligible(pid, mid, provider, m, &toggles),
            chat_capable: text_only || m.capabilities.output.contains(&Modality::Text),
            is_harness: false,
            subscription: matches!(m.billing, Billing::Subscription),
            context_unknown: provider.latest_history_only(m),
        });
    }
    let mut benchmarks: Vec<Benchmark> = snap
        .config()
        .benchmarks
        .iter()
        .map(|(k, b)| Benchmark {
            key: k.clone(),
            label: b.label.clone(),
            higher_is_better: b.higher_is_better,
        })
        .collect();
    // Benchmarks used on models but missing from the registry default to higher-is-better.
    for m in &models {
        for (k, _) in &m.benchmarks {
            if !benchmarks.iter().any(|b| &b.key == k) {
                benchmarks.push(Benchmark {
                    key: k.clone(),
                    label: k.clone(),
                    higher_is_better: true,
                });
            }
        }
    }
    let config_var = ["COCKPIT_CODE_HOME", "XDG_CONFIG_HOME"]
        .into_iter()
        .find(|v| std::env::var_os(v).is_some_and(|s| !s.is_empty()));
    // Discovery failures are structured per provider; model
    // warnings ("{id}/{model}: Warning: …") are in the model description
    // already. Anything else is a skipped file.
    let mut providers: Vec<ProviderView> = snap
        .providers()
        .map(|(id, p)| {
            let failure = snap.discovery_error(id);
            ProviderView {
                id: id.clone(),
                label: p.label.clone().unwrap_or_else(|| id.clone()),
                enabled: p.enabled,
                is_harness: false,
                discovers: p.discovery().is_some(),
                models: snap.models().filter(|(pid, ..)| *pid == id).count(),
                warning: failure.map(|e| e.message.clone()),
                warning_detail: failure.map(|e| {
                    let kind = serde_json::to_value(e.kind)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_owned))
                        .unwrap_or_default();
                    let mut parts = vec![kind];
                    if let Some(t) = chrono::DateTime::from_timestamp(e.retry_at as i64, 0) {
                        parts.push(format!(
                            "retry {}",
                            t.with_timezone(&chrono::Local).format("%H:%M")
                        ));
                    }
                    parts.join(" · ")
                }),
                not_installed: false,
            }
        })
        .collect();
    for h in harnesses {
        if !h.enabled {
            continue;
        }
        let provider_key = code_config::harness_provider_key(&h.name);
        let provider_label = if h.is_custom {
            format!("{} (custom harness)", h.name)
        } else {
            format!("{} (harness)", h.name)
        };
        let mut added = 0usize;
        for m in &h.models {
            let full_id = code_config::harness_model_id(&h.name, &m.id);
            if exclusive.is_some_and(|ex| ex != full_id) {
                continue;
            }
            models.push(ModelInfo {
                id: full_id,
                provider: provider_key.clone(),
                provider_label: provider_label.clone(),
                label: m.name.clone(),
                description: m.description.clone(),
                context_window: None,
                max_output: None,
                efforts: m.efforts.clone(),
                default_effort: m.default_effort.clone(),
                input: vec!["text".into()],
                output: vec!["text".into()],
                tools: true,
                benchmarks: Vec::new(),
                cost: None,
                provider_enabled: true,
                subagent_capable: true,
                chat_capable: true,
                is_harness: true,
                subscription: true,
                context_unknown: true,
            });
            added += 1;
        }
        let warning = if h.probing {
            None
        } else if h.installed == Some(false) {
            Some("not installed".into())
        } else if h.logged_in == Some(false) {
            Some(h.error.clone().unwrap_or_else(|| "login required".into()))
        } else {
            h.error.clone()
        };
        let not_installed = !h.probing && h.installed == Some(false);
        providers.push(ProviderView {
            id: provider_key,
            label: provider_label,
            enabled: true,
            is_harness: true,
            discovers: true,
            models: added,
            warning,
            warning_detail: None,
            not_installed,
        });
    }
    let mut errors = vec![];
    for e in snap.errors() {
        let (head, rest) = e.split_once(": ").unwrap_or(("", e));
        let model_warning = snap.model(head).is_some() && rest.starts_with("Warning:");
        let discovery = snap.discovery_error(head).is_some();
        if !model_warning && !discovery {
            errors.push(e.clone());
        }
    }
    let helper_kinds = snap
        .config()
        .helpers()
        .into_iter()
        // Under /exclusive only the exclusive model may read for others.
        .filter(|(_, id)| exclusive.is_none_or(|ex| ex == *id))
        .map(|(kind, id)| (code_config::HelperModels::key(kind.as_ref()), id))
        .filter(|(key, id)| match models.iter().find(|m| m.id == *id) {
            Some(m) => m.provider_enabled && m.input.iter().any(|i| i == key),
            // Still discovering, or a typo: the engine waits for it and names any problem.
            None => true,
        })
        .map(|(key, _)| key)
        .collect();
    Catalog {
        models,
        providers,
        benchmarks,
        theme: snap.config().theme.clone(),
        mouse: snap.config().mouse,
        attention: snap.config().attention.clone(),
        vim: snap.config().vim,
        paste_collapse_lines: snap.config().paste_collapse_lines,
        queue_default: QueueClass::from_config(snap.config().queue_default),
        tool_view: match snap.config().tool_view {
            ToolView::Condensed => ViewMode::Condensed,
            ToolView::Verbose => ViewMode::Verbose,
        },
        config_dir: config_dir.to_path_buf(),
        config_var,
        errors,
        helper_kinds,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_helper_model_lets_its_attachments_through_unless_another_model_is_exclusive() {
        let (dir, engine, _) = crate::engine::test_support::engine();
        drop(engine);
        let dirs = Directories {
            config: dir.0.join("config"),
            data: dir.0.join("data"),
            cache: dir.0.join("cache"),
        };
        let config = r#"{"helperModels":{"image":"p/eyes","pdf":"p/blind","audio":"q/later"}}"#;
        std::fs::write(dirs.config.join("config.json"), config).unwrap();
        std::fs::create_dir_all(dirs.config.join("providers")).unwrap();
        let provider = r#"{"type":"command","command":{"argv":["false"]},"models":{
            "eyes":{"capabilities":{"input":["text","image"]}},"blind":{}}}"#;
        std::fs::write(dirs.config.join("providers/p.json"), provider).unwrap();
        let store = ConfigStore::load(dirs.clone()).unwrap();
        let catalog = build_with_harnesses(&store, None, &dirs.config, &[]);
        assert!(catalog.takes("image", &[]));
        assert!(catalog.takes("text", &[]));
        // A known helper that can't read the kind does not count.
        assert!(!catalog.takes("pdf", &[]));
        assert!(catalog.takes("pdf", &["pdf".to_string()]));
        // One not discovered yet does: the engine waits for it.
        assert!(catalog.takes("audio", &[]));
        assert!(!catalog.takes("video", &[]));
        assert!(
            !build_with_harnesses(&store, Some("p/other"), &dirs.config, &[]).takes("image", &[])
        );
        assert!(
            build_with_harnesses(&store, Some("p/eyes"), &dirs.config, &[]).takes("image", &[])
        );
    }

    fn harness(
        name: &str,
        probing: bool,
        installed: Option<bool>,
        logged_in: Option<bool>,
        error: Option<&str>,
    ) -> code_engine::HarnessStatusView {
        code_engine::HarnessStatusView {
            name: name.into(),
            is_custom: false,
            enabled: true,
            per_harness_enabled: true,
            probing,
            installed,
            logged_in,
            models: vec![],
            default_model: None,
            agent_version: None,
            error: error.map(str::to_owned),
            active_children: 0,
            draining_children: 0,
            checked_at_unix: None,
        }
    }

    #[tokio::test]
    async fn only_a_missing_harness_binary_is_marked_not_installed() {
        let (dir, engine, _) = crate::engine::test_support::engine();
        drop(engine);
        let dirs = Directories {
            config: dir.0.join("config"),
            data: dir.0.join("data"),
            cache: dir.0.join("cache"),
        };
        std::fs::write(dirs.config.join("config.json"), "{}").unwrap();
        std::fs::create_dir_all(dirs.config.join("providers")).unwrap();
        std::fs::write(
            dirs.config.join("providers/native.json"),
            r#"{"type":"command","command":{"argv":["false"]},"models":{"m":{}}}"#,
        )
        .unwrap();
        let store = ConfigStore::load(dirs.clone()).unwrap();
        let harnesses = vec![
            harness("agy", false, Some(false), Some(false), Some("spawn failed")),
            harness(
                "claude",
                false,
                Some(true),
                Some(false),
                Some("login expired"),
            ),
            harness("codex", false, Some(true), Some(true), Some("timed out")),
            harness("grok", true, Some(false), None, Some("spawn failed")),
            harness("opencode", false, None, None, None),
        ];
        let catalog = build_with_harnesses(&store, None, &dirs.config, &harnesses);
        let missing = catalog.provider("harness:agy").unwrap();
        assert!(missing.not_installed);
        assert_eq!(missing.warning.as_deref(), Some("not installed"));
        // The detail stays on the view, for /model and the zero-models text.
        assert_eq!(missing.failure().as_deref(), Some("not installed"));
        for (id, warning) in [
            ("harness:claude", Some("login expired")),
            ("harness:codex", Some("timed out")),
        ] {
            let p = catalog.provider(id).unwrap_or_else(|| panic!("no {id}"));
            assert!(!p.not_installed, "{id}");
            assert_eq!(p.warning.as_deref(), warning, "{id}");
        }
        // Still probing, or never probed: not judged yet, so not suppressed.
        for id in ["harness:grok", "harness:opencode"] {
            let p = catalog.provider(id).unwrap();
            assert!(!p.not_installed, "{id}");
            assert_eq!(p.warning, None, "{id}");
        }
        let native = catalog.provider("native").unwrap();
        assert!(!native.not_installed);
        assert_eq!(native.warning, None);
    }
}
