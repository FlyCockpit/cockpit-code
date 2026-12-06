//! CLI subcommands under `cockpit-code harnesses` for managing built-in and
//! custom ACP harnesses, probing availability/models, and installing verified
//! agents from the public ACP Registry.

use clap::Subcommand;
use code_config::{ConfigStore, Directories, is_valid_custom_harness_name};
use code_harness::{
    probe::{DEFAULT_PROBE_TIMEOUT, HarnessProbeCache, probe_harness, refresh_probe_cache},
    registry::RegistryClient,
};
use serde_json::json;
use std::{
    io::{self, Write},
    path::Path,
};
use tokio_util::sync::CancellationToken;

#[derive(Subcommand)]
pub enum HarnessesCommand {
    /// List configured built-in and custom ACP harnesses with cached probe status.
    List,
    /// List agents available in the public ACP Registry.
    Registry,
    /// Install a verified ACP agent from the public ACP Registry into config.json.
    Add {
        /// Registry agent ID (e.g. `amp-acp`, `fast-agent`, `github-copilot-cli`).
        id: String,
        /// Optional local config key under `harnesses.<name>` (defaults to registry ID).
        #[arg(long)]
        name: Option<String>,
        /// Skip the interactive confirmation prompt (non-interactive automation only).
        #[arg(long)]
        yes: bool,
    },
    /// Enable all harnesses (`all`) or one harness by name in config.json.
    Enable {
        /// Harness name or `all`.
        target: String,
    },
    /// Disable all harnesses (`all`) or one harness by name in config.json.
    Disable {
        /// Harness name or `all`.
        target: String,
    },
    /// Probe installed/logged-in status and available models, updating the cache.
    Probe {
        /// Optional single harness name to probe (defaults to all enabled harnesses).
        harness: Option<String>,
        /// Ignore fresh cache entries and re-probe now.
        #[arg(long)]
        refresh: bool,
    },
}

pub async fn run(
    cmd: &HarnessesCommand,
    store: &ConfigStore,
    cwd: &Path,
    as_json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let dirs = store.directories();
    match cmd {
        HarnessesCommand::List => {
            let cache = HarnessProbeCache::load(&dirs.cache);
            let cfg = store.config();
            let mut rows = Vec::new();
            for name in cfg.all_harness_names() {
                let Some(resolved) = cfg.resolve_harness_by_name(&name) else {
                    continue;
                };
                let probe = cache.get(&name);
                rows.push(json!({
                    "name": name,
                    "custom": resolved.is_custom(),
                    "enabled": resolved.is_enabled(),
                    "perHarnessEnabled": resolved.per_harness_enabled(),
                    "writeTextFile": resolved.write_text_file(),
                    "installed": probe.map(|p| p.installed),
                    "loggedIn": probe.map(|p| p.logged_in),
                    "models": probe.map(|p| p.models.len()).unwrap_or(resolved.models().len()),
                    "defaultModel": probe.and_then(|p| p.default_model.clone()),
                    "error": probe.and_then(|p| p.error.clone()),
                    "checkedAtUnix": probe.map(|p| p.checked_at_unix),
                }));
            }
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "globallyEnabled": cfg.are_harnesses_globally_enabled(),
                        "harnesses": rows,
                    }))?
                );
            } else {
                println!(
                    "External harnesses (global: {}):",
                    if cfg.are_harnesses_globally_enabled() {
                        "enabled"
                    } else {
                        "disabled"
                    }
                );
                for r in rows {
                    let name = r["name"].as_str().unwrap_or("");
                    let tag = if r["custom"] == true {
                        "custom"
                    } else {
                        "built-in"
                    };
                    let en = if r["enabled"] == true { "on" } else { "off" };
                    let state = match (r["installed"].as_bool(), r["loggedIn"].as_bool()) {
                        (Some(true), Some(true)) => {
                            format!("ready ({} models)", r["models"].as_u64().unwrap_or(0))
                        }
                        (Some(true), Some(false)) => "login required".into(),
                        (Some(false), _) => "not installed".into(),
                        _ => "unprobed".into(),
                    };
                    let err_note = r["error"]
                        .as_str()
                        .map(|e| format!(" · {}", e.lines().next().unwrap_or_default()))
                        .unwrap_or_default();
                    println!("  {name:<18} [{tag:<8}] {en:<3}  {state}{err_note}");
                }
            }
        }
        HarnessesCommand::Registry => {
            let client = RegistryClient::new()?;
            let doc = client.fetch_registry().await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&doc)?);
            } else {
                println!(
                    "ACP Registry v{} ({} agents):",
                    doc.version,
                    doc.agents.len()
                );
                for a in doc.agents {
                    let mut dists = Vec::new();
                    if !a.distribution.binary.is_empty() {
                        dists.push("binary");
                    }
                    if a.distribution.npx.is_some() {
                        dists.push("npx");
                    }
                    if a.distribution.uvx.is_some() {
                        dists.push("uvx");
                    }
                    println!(
                        "  {:<24} v{:<10} [{}]  {}",
                        a.id,
                        a.version,
                        dists.join(","),
                        a.description
                    );
                }
            }
        }
        HarnessesCommand::Add { id, name, yes } => {
            let client = RegistryClient::new()?;
            let plan = client.resolve_agent(id).await?;
            let target_name = name
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| plan.agent_id.trim().to_ascii_lowercase());
            if !is_valid_custom_harness_name(&target_name) {
                return Err(format!(
                    "invalid custom harness name '{target_name}' (built-in harness names cannot be overwritten by registry installs)"
                )
                .into());
            }
            let summary = plan.confirmation_summary();
            if !as_json {
                println!("{summary}");
            } else if !yes {
                eprintln!("{summary}");
            }
            if !yes {
                if as_json {
                    eprint!(
                        "Proceed with installation into config.json as 'harnesses.{target_name}'? [y/N] "
                    );
                    io::stderr().flush()?;
                } else {
                    print!(
                        "Proceed with installation into config.json as 'harnesses.{target_name}'? [y/N] "
                    );
                    io::stdout().flush()?;
                }
                let mut answer = String::new();
                io::stdin().read_line(&mut answer)?;
                let ok = matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes");
                if !ok {
                    if as_json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({ "cancelled": true }))?
                        );
                    } else {
                        println!("Cancelled.");
                    }
                    return Ok(());
                }
            }
            let entry = client.install(&dirs.data, &plan).await?;
            dirs.set_harness_override(&target_name, &entry)?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "installed": target_name,
                        "version": plan.version,
                        "distribution": plan.distribution.as_str(),
                        "sha256": plan.sha256,
                        "summary": summary,
                    }))?
                );
            } else {
                println!(
                    "Installed '{}' v{} under harnesses.{target_name} (permission gate on, writeTextFile off).",
                    plan.name, plan.version
                );
            }
        }
        HarnessesCommand::Enable { target } => {
            set_config_enabled(&dirs, store, target, true)?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "target": target, "enabled": true }))?
                );
            } else {
                println!("Enabled harness '{target}' in config.json.");
            }
        }
        HarnessesCommand::Disable { target } => {
            set_config_enabled(&dirs, store, target, false)?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "target": target, "enabled": false }))?
                );
            } else {
                println!("Disabled harness '{target}' in config.json.");
            }
        }
        HarnessesCommand::Probe { harness, refresh } => {
            let cancel = CancellationToken::new();
            let cache = if let Some(name) = harness {
                let normalized = name.trim().to_ascii_lowercase();
                let resolved = store
                    .config()
                    .resolve_harness_by_name(&normalized)
                    .ok_or_else(|| format!("unknown harness '{normalized}'"))?;
                let rec =
                    probe_harness(&resolved, &dirs.data, cwd, DEFAULT_PROBE_TIMEOUT, &cancel).await;
                HarnessProbeCache::update_locked(&dirs.cache, |c| {
                    c.upsert(rec);
                })
                .unwrap_or_else(|_| HarnessProbeCache::load(&dirs.cache))
            } else {
                refresh_probe_cache(
                    &store.config().resolved_harnesses(),
                    &dirs.data,
                    &dirs.cache,
                    cwd,
                    *refresh,
                    DEFAULT_PROBE_TIMEOUT,
                    &cancel,
                )
                .await
            };
            if as_json {
                println!("{}", serde_json::to_string_pretty(&cache)?);
            } else {
                for (name, rec) in cache.iter() {
                    if let Some(filter) = harness
                        && !name.eq_ignore_ascii_case(filter)
                    {
                        continue;
                    }
                    let status = if rec.logged_in {
                        format!("ready ({} models)", rec.models.len())
                    } else if rec.installed {
                        "installed, login required".into()
                    } else {
                        "not installed".into()
                    };
                    let err_note = rec
                        .error
                        .as_deref()
                        .map(|e| format!(" · {}", e.lines().next().unwrap_or_default()))
                        .unwrap_or_default();
                    println!("  {name:<18} {status}{err_note}");
                }
            }
        }
    }
    Ok(())
}

fn set_config_enabled(
    dirs: &Directories,
    store: &ConfigStore,
    target: &str,
    enabled: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let norm = target.trim().to_ascii_lowercase();
    if norm == "all" {
        dirs.set_harnesses_enabled(enabled)?;
    } else {
        if store.config().resolve_harness_by_name(&norm).is_none() {
            return Err(format!("unknown harness '{norm}'").into());
        }
        dirs.set_harness_enabled(&norm, enabled)?;
    }
    Ok(())
}
