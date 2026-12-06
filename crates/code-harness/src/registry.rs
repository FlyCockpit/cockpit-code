//! Public ACP Registry client and verified installer for custom ACP harnesses
//! (`https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json`).
//!
//! Supports `binary`, `npx`, and `uvx` distributions with pinned versions,
//! SHA-256 verification, HTTPS-only downloads, safe pure-Rust archive
//! extraction, and explicit confirmation previews before installing anything.

use crate::{
    adapter::ArchiveFormat,
    archive::{extract_tar_gz_safe, extract_zip_safe, sanitize_archive_path, set_executable},
    types::{HarnessError, Result},
};
use code_config::{HarnessOverride, HarnessRegistryMeta};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

/// Official public ACP Registry CDN endpoint.
pub const ACP_REGISTRY_URL: &str =
    "https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json";

const MAX_METADATA_BYTES: usize = 4 * 1024 * 1024;
const MAX_ARCHIVE_BYTES: usize = 256 * 1024 * 1024;
const USER_AGENT: &str = concat!("cockpit-code/", env!("CARGO_PKG_VERSION"));

/// Top-level document served at [`ACP_REGISTRY_URL`].
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RegistryDocument {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub agents: Vec<RegistryAgent>,
}

/// One agent entry in the ACP Registry.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RegistryAgent {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub repository: Option<String>,
    #[serde(default)]
    pub website: Option<String>,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub distribution: RegistryDistribution,
}

/// Supported distribution channels for an ACP Registry entry.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RegistryDistribution {
    #[serde(default)]
    pub binary: BTreeMap<String, RegistryBinaryTarget>,
    #[serde(default)]
    pub npx: Option<RegistryPackageDist>,
    #[serde(default)]
    pub uvx: Option<RegistryPackageDist>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RegistryBinaryTarget {
    pub archive: String,
    pub cmd: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub sha256: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RegistryPackageDist {
    pub package: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Distribution channel chosen for the host platform.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RegistryDistKind {
    Binary,
    Npx,
    Uvx,
}

impl RegistryDistKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Binary => "binary",
            Self::Npx => "npx",
            Self::Uvx => "uvx",
        }
    }
}

/// Concrete, user-confirmable installation plan resolved from a registry entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedRegistryInstall {
    pub agent_id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub distribution: RegistryDistKind,
    /// Download URL (binary archive / npm tarball / PyPI artifact) when available.
    pub archive_url: Option<String>,
    /// Pinned package specifier (`@scope/pkg@1.2.3` or `pkg==1.2.3`) for `npx`/`uvx`.
    pub package: Option<String>,
    /// Verified or registry-declared lowercase SHA-256 hex digest.
    pub sha256: Option<String>,
    /// Relative command inside extracted archive (`binary` only).
    pub binary_cmd: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

impl ResolvedRegistryInstall {
    /// Human-readable confirmation summary shown to the user before installing.
    pub fn confirmation_summary(&self) -> String {
        let source = self
            .archive_url
            .as_deref()
            .or(self.package.as_deref())
            .unwrap_or("(unknown)");
        let sha = self.sha256.as_deref().unwrap_or("(unavailable)");
        let mut out = format!(
            "Install ACP harness '{}' ({}) v{} via {}\n  source: {}\n  sha256: {}\n  defaults: permission gate on, writeTextFile off",
            self.agent_id,
            self.name,
            self.version,
            self.distribution.as_str(),
            source,
            sha
        );
        if let Some(cmd) = &self.binary_cmd {
            out.push_str(&format!("\n  command: {cmd}"));
        }
        if !self.args.is_empty() {
            out.push_str(&format!("\n  args: {}", self.args.join(" ")));
        }
        if !self.env.is_empty() {
            let pairs: Vec<String> = self.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
            out.push_str(&format!("\n  env: {}", pairs.join(", ")));
        }
        out
    }
}

/// Return the ACP Registry platform key for the current host (`darwin-aarch64`, etc.).
pub fn current_platform_key() -> &'static str {
    platform_key_for(std::env::consts::OS, std::env::consts::ARCH)
}

pub fn platform_key_for(os: &str, arch: &str) -> &'static str {
    match (os, arch) {
        ("macos" | "darwin", "aarch64") => "darwin-aarch64",
        ("macos" | "darwin", "x86_64") => "darwin-x86_64",
        ("linux", "x86_64") => "linux-x86_64",
        ("linux", "aarch64") => "linux-aarch64",
        ("windows", "x86_64") => "windows-x86_64",
        ("windows", "aarch64") => "windows-aarch64",
        _ => "unknown",
    }
}

/// Client for fetching, validating, and installing ACP Registry agents.
pub struct RegistryClient {
    http: reqwest::Client,
    registry_url: String,
    npm_registry_base: String,
    pypi_base: String,
    allow_loopback_http: bool,
}

impl RegistryClient {
    pub fn new() -> Result<Self> {
        Self::build(
            ACP_REGISTRY_URL.to_owned(),
            "https://registry.npmjs.org".to_owned(),
            "https://pypi.org".to_owned(),
            false,
        )
    }

    /// Construct a client targeting custom/loopback URLs for deterministic tests.
    pub fn with_test_endpoints(
        registry_url: String,
        npm_registry_base: String,
        pypi_base: String,
    ) -> Result<Self> {
        Self::build(registry_url, npm_registry_base, pypi_base, true)
    }

    fn build(
        registry_url: String,
        npm_registry_base: String,
        pypi_base: String,
        allow_loopback_http: bool,
    ) -> Result<Self> {
        let policy = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error("too many redirects while querying ACP registry");
            }
            if validate_url(attempt.url().as_str(), allow_loopback_http).is_err() {
                return attempt.error("refusing non-HTTPS redirect from ACP registry");
            }
            attempt.follow()
        });
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .redirect(policy)
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| HarnessError::Startup(format!("failed to build registry client: {e}")))?;
        Ok(Self {
            http,
            registry_url,
            npm_registry_base,
            pypi_base,
            allow_loopback_http,
        })
    }

    /// Fetch and parse the public ACP Registry JSON document.
    pub async fn fetch_registry(&self) -> Result<RegistryDocument> {
        let bytes = self
            .fetch_bytes_capped(&self.registry_url, MAX_METADATA_BYTES)
            .await?;
        let doc: RegistryDocument = serde_json::from_slice(&bytes).map_err(|e| {
            HarnessError::Protocol(format!("invalid ACP registry JSON document: {e}"))
        })?;
        Ok(doc)
    }

    /// Look up one agent by ID (case-insensitive) and resolve its pinned install
    /// plan for the current host platform, including SHA-256 verification metadata.
    pub async fn resolve_agent(&self, agent_id: &str) -> Result<ResolvedRegistryInstall> {
        let doc = self.fetch_registry().await?;
        let target = agent_id.trim();
        let agent = doc
            .agents
            .into_iter()
            .find(|a| a.id.eq_ignore_ascii_case(target))
            .ok_or_else(|| {
                HarnessError::Startup(format!("agent '{target}' not found in ACP registry"))
            })?;
        self.resolve_for_platform(&agent, current_platform_key())
            .await
    }

    /// Resolve an explicit [`RegistryAgent`] for `platform_key`.
    pub async fn resolve_for_platform(
        &self,
        agent: &RegistryAgent,
        platform_key: &str,
    ) -> Result<ResolvedRegistryInstall> {
        let agent_id = validate_safe_path_component(&agent.id, "registry agent id")?.to_owned();
        let agent_version =
            validate_safe_path_component(&agent.version, "registry agent version")?.to_owned();
        if !is_pinned_version(&agent_version) {
            return Err(HarnessError::AdapterVerification(format!(
                "ACP registry entry '{agent_id}' version '{agent_version}' is not a concrete pinned version"
            )));
        }

        if let Some(bin) = agent.distribution.binary.get(platform_key) {
            validate_url(&bin.archive, self.allow_loopback_http)?;
            validate_registry_args(&bin.args)?;
            validate_registry_env(&bin.env)?;
            let sha = bin
                .sha256
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| is_valid_sha256(s))
                .ok_or_else(|| {
                    HarnessError::AdapterVerification(format!(
                        "ACP registry binary for '{agent_id}' ({platform_key}) is missing a valid sha256 checksum"
                    ))
                })?;
            let clean_cmd = validate_relative_binary_cmd(&bin.cmd)?;
            return Ok(ResolvedRegistryInstall {
                agent_id: agent_id.clone(),
                name: non_empty_or(&agent.name, &agent_id),
                version: agent_version,
                description: agent.description.clone(),
                distribution: RegistryDistKind::Binary,
                archive_url: Some(bin.archive.clone()),
                package: None,
                sha256: Some(sha),
                binary_cmd: Some(clean_cmd),
                args: bin.args.clone(),
                env: bin.env.clone(),
            });
        }

        if let Some(npx) = &agent.distribution.npx {
            validate_registry_args(&npx.args)?;
            validate_registry_env(&npx.env)?;
            let (pkg_name, pkg_ver) = parse_pinned_npm_package(&npx.package)?;
            validate_safe_path_component(&pkg_ver, "npm package version")?;
            let (tarball_url, sha256) = self.resolve_npm_sha256(&pkg_name, &pkg_ver).await?;
            return Ok(ResolvedRegistryInstall {
                agent_id: agent_id.clone(),
                name: non_empty_or(&agent.name, &agent_id),
                version: pkg_ver,
                description: agent.description.clone(),
                distribution: RegistryDistKind::Npx,
                archive_url: Some(tarball_url),
                package: Some(npx.package.clone()),
                sha256: Some(sha256),
                binary_cmd: None,
                args: npx.args.clone(),
                env: npx.env.clone(),
            });
        }

        if let Some(uvx) = &agent.distribution.uvx {
            validate_registry_args(&uvx.args)?;
            validate_registry_env(&uvx.env)?;
            let (pkg_name, pkg_ver) = parse_pinned_uvx_package(&uvx.package)?;
            validate_safe_path_component(&pkg_ver, "uvx package version")?;
            let (dist_url, sha256) = self.resolve_pypi_sha256(&pkg_name, &pkg_ver).await?;
            validate_url(&dist_url, self.allow_loopback_http)?;
            return Ok(ResolvedRegistryInstall {
                agent_id: agent_id.clone(),
                name: non_empty_or(&agent.name, &agent_id),
                version: pkg_ver,
                description: agent.description.clone(),
                distribution: RegistryDistKind::Uvx,
                archive_url: Some(dist_url),
                package: Some(uvx.package.clone()),
                sha256: Some(sha256),
                binary_cmd: None,
                args: uvx.args.clone(),
                env: uvx.env.clone(),
            });
        }

        Err(HarnessError::AdapterUnavailable(format!(
            "ACP registry entry '{agent_id}' has no supported distribution for platform '{platform_key}'"
        )))
    }

    /// Execute an already-confirmed installation plan, returning a safe
    /// [`HarnessOverride`] ready to save under `config.json`'s `harnesses.<name>`.
    pub async fn install(
        &self,
        data_dir: &Path,
        plan: &ResolvedRegistryInstall,
    ) -> Result<HarnessOverride> {
        let safe_id = validate_safe_path_component(&plan.agent_id, "registry agent id")?;
        let safe_ver = validate_safe_path_component(&plan.version, "registry agent version")?;
        validate_registry_args(&plan.args)?;
        validate_registry_env(&plan.env)?;

        let harnesses_root = data_dir.join("harnesses");
        let final_dir = harnesses_root.join(safe_id).join(safe_ver);
        if !final_dir.starts_with(&harnesses_root) {
            return Err(HarnessError::AdapterVerification(
                "install destination escapes harnesses directory".into(),
            ));
        }

        let mut entry = HarnessOverride {
            enabled: Some(true),
            protocol: Some("acp".into()),
            write_text_file: Some(false),
            env: plan.env.clone(),
            registry: Some(HarnessRegistryMeta {
                id: safe_id.to_owned(),
                version: safe_ver.to_owned(),
                distribution: plan.distribution.as_str().into(),
                sha256: plan.sha256.clone(),
                package: plan.package.clone(),
                url: plan.archive_url.clone(),
            }),
            ..HarnessOverride::default()
        };

        match plan.distribution {
            RegistryDistKind::Binary => {
                let url = plan.archive_url.as_deref().ok_or_else(|| {
                    HarnessError::AdapterVerification("binary install missing archive URL".into())
                })?;
                let expected_sha = plan
                    .sha256
                    .as_deref()
                    .filter(|s| is_valid_sha256(s))
                    .ok_or_else(|| {
                        HarnessError::AdapterVerification(
                            "binary install requires verified sha256 checksum".into(),
                        )
                    })?;
                let rel_cmd = plan.binary_cmd.as_deref().ok_or_else(|| {
                    HarnessError::AdapterVerification("binary install missing cmd path".into())
                })?;
                let clean_rel = validate_relative_binary_cmd(rel_cmd)?;
                let format = detect_archive_format(url)?;
                let bytes = self.fetch_bytes_capped(url, MAX_ARCHIVE_BYTES).await?;
                let actual_sha = hex_sha256(&bytes);
                if actual_sha != expected_sha.to_ascii_lowercase() {
                    return Err(HarnessError::AdapterVerification(format!(
                        "SHA-256 mismatch for '{safe_id}' v{safe_ver}: expected {expected_sha}, got {actual_sha}",
                    )));
                }
                let parent = final_dir.parent().ok_or_else(|| {
                    HarnessError::Startup("invalid harness install directory".into())
                })?;
                fs::create_dir_all(parent)?;
                let staging = parent.join(format!(".staging-{}", Uuid::new_v4()));
                fs::create_dir_all(&staging)?;
                let extract_res = match format {
                    ArchiveFormat::TarGz => extract_tar_gz_safe(&bytes, &staging),
                    ArchiveFormat::Zip => extract_zip_safe(&bytes, &staging),
                };
                if let Err(err) = extract_res {
                    let _ = fs::remove_dir_all(&staging);
                    return Err(err);
                }
                let staged_bin = staging.join(&clean_rel);
                if !staged_bin.is_file() {
                    let _ = fs::remove_dir_all(&staging);
                    return Err(HarnessError::AdapterVerification(format!(
                        "extracted archive for '{safe_id}' did not contain expected binary '{clean_rel}'",
                    )));
                }
                if let Err(err) = set_executable(&staged_bin) {
                    let _ = fs::remove_dir_all(&staging);
                    return Err(err);
                }
                if final_dir.exists()
                    && let Err(err) = fs::remove_dir_all(&final_dir)
                {
                    let _ = fs::remove_dir_all(&staging);
                    return Err(HarnessError::Io(err));
                }
                if let Err(err) = fs::rename(&staging, &final_dir) {
                    let _ = fs::remove_dir_all(&staging);
                    return Err(HarnessError::Io(err));
                }
                let installed_bin = final_dir.join(&clean_rel);
                entry.command = Some(installed_bin.to_string_lossy().into_owned());
                entry.args = Some(plan.args.clone());
            }
            RegistryDistKind::Npx => {
                let pkg = plan.package.as_deref().ok_or_else(|| {
                    HarnessError::AdapterVerification("npx install missing package".into())
                })?;
                let (pkg_name, _) = parse_pinned_npm_package(pkg)?;
                let url = plan.archive_url.as_deref().ok_or_else(|| {
                    HarnessError::AdapterVerification("npx install missing tarball URL".into())
                })?;
                let expected_sha = plan
                    .sha256
                    .as_deref()
                    .filter(|s| is_valid_sha256(s))
                    .ok_or_else(|| {
                        HarnessError::AdapterVerification(
                            "npx install requires verified sha256 checksum".into(),
                        )
                    })?;
                let bytes = self.fetch_and_verify_sha256(url, expected_sha).await?;
                let bin_name = extract_npm_bin_name(&bytes, &pkg_name);
                let saved_tgz =
                    write_verified_artifact(&final_dir, "package.tgz", &bytes, expected_sha)?;
                let mut args = vec![
                    "-y".into(),
                    "--package".into(),
                    saved_tgz.to_string_lossy().into_owned(),
                    "--".into(),
                    bin_name,
                ];
                args.extend(plan.args.iter().cloned());
                entry.command = Some("npx".into());
                entry.args = Some(args);
            }
            RegistryDistKind::Uvx => {
                let pkg = plan.package.as_deref().ok_or_else(|| {
                    HarnessError::AdapterVerification("uvx install missing package".into())
                })?;
                let (pkg_name, _) = parse_pinned_uvx_package(pkg)?;
                let url = plan.archive_url.as_deref().ok_or_else(|| {
                    HarnessError::AdapterVerification("uvx install missing artifact URL".into())
                })?;
                let expected_sha = plan
                    .sha256
                    .as_deref()
                    .filter(|s| is_valid_sha256(s))
                    .ok_or_else(|| {
                        HarnessError::AdapterVerification(
                            "uvx install requires verified sha256 checksum".into(),
                        )
                    })?;
                let bytes = self.fetch_and_verify_sha256(url, expected_sha).await?;
                let filename = safe_artifact_filename_from_url(url, "package.whl")?;
                let saved_art =
                    write_verified_artifact(&final_dir, &filename, &bytes, expected_sha)?;
                let mut args = vec![
                    "--from".into(),
                    saved_art.to_string_lossy().into_owned(),
                    "--".into(),
                    pkg_name,
                ];
                args.extend(plan.args.iter().cloned());
                entry.command = Some("uvx".into());
                entry.args = Some(args);
            }
        }
        Ok(entry)
    }

    /// Download `url` (bounded), verify its SHA-256 matches `expected_sha256`,
    /// and return the verified bytes.
    pub async fn fetch_and_verify_sha256(
        &self,
        url: &str,
        expected_sha256: &str,
    ) -> Result<Vec<u8>> {
        if !is_valid_sha256(expected_sha256) {
            return Err(HarnessError::AdapterVerification(format!(
                "invalid expected sha256 '{expected_sha256}'"
            )));
        }
        let bytes = self.fetch_bytes_capped(url, MAX_ARCHIVE_BYTES).await?;
        let actual = hex_sha256(&bytes);
        if actual != expected_sha256.to_ascii_lowercase() {
            return Err(HarnessError::AdapterVerification(format!(
                "SHA-256 mismatch for {url}: expected {expected_sha256}, got {actual}"
            )));
        }
        Ok(bytes)
    }

    /// Download `url` (bounded) and verify its SHA-256 matches `expected_sha256`.
    pub async fn verify_url_sha256(&self, url: &str, expected_sha256: &str) -> Result<()> {
        let _ = self.fetch_and_verify_sha256(url, expected_sha256).await?;
        Ok(())
    }

    async fn resolve_npm_sha256(&self, pkg: &str, version: &str) -> Result<(String, String)> {
        let base = self.npm_registry_base.trim_end_matches('/');
        let meta_url = format!("{base}/{pkg}/{version}");
        let meta_bytes = self
            .fetch_bytes_capped(&meta_url, MAX_METADATA_BYTES)
            .await?;
        let meta: serde_json::Value = serde_json::from_slice(&meta_bytes).map_err(|e| {
            HarnessError::Protocol(format!("invalid npm metadata for {pkg}@{version}: {e}"))
        })?;
        if let Some(meta_ver) = meta.get("version").and_then(serde_json::Value::as_str)
            && meta_ver != version
        {
            return Err(HarnessError::AdapterVerification(format!(
                "npm metadata version '{meta_ver}' did not match pinned '{version}'"
            )));
        }
        let tarball = meta
            .pointer("/dist/tarball")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                HarnessError::AdapterVerification(format!(
                    "npm metadata for {pkg}@{version} missing dist.tarball"
                ))
            })?
            .to_owned();
        validate_url(&tarball, self.allow_loopback_http)?;
        let tgz = self.fetch_bytes_capped(&tarball, MAX_ARCHIVE_BYTES).await?;
        Ok((tarball, hex_sha256(&tgz)))
    }

    async fn resolve_pypi_sha256(&self, pkg: &str, version: &str) -> Result<(String, String)> {
        let base = self.pypi_base.trim_end_matches('/');
        let meta_url = format!("{base}/pypi/{pkg}/{version}/json");
        let meta_bytes = self
            .fetch_bytes_capped(&meta_url, MAX_METADATA_BYTES)
            .await?;
        let meta: serde_json::Value = serde_json::from_slice(&meta_bytes).map_err(|e| {
            HarnessError::Protocol(format!("invalid PyPI metadata for {pkg}=={version}: {e}"))
        })?;
        let urls = meta
            .get("urls")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                HarnessError::AdapterVerification(format!(
                    "PyPI metadata for {pkg}=={version} missing urls list"
                ))
            })?;
        // Prefer pure-Python 3 universal wheel (`-py3-none-any.whl`), then source
        // distribution (`sdist`), then ABI-stable host-compatible platform wheel.
        // Never pick a Python 2-only, version-pinned CPython, or foreign-platform wheel.
        let has_url_and_sha = |u: &&serde_json::Value| {
            u.get("url")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
                && u.pointer("/digests/sha256")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(is_valid_sha256)
        };
        let picked = urls
            .iter()
            .find(|u| has_url_and_sha(u) && pypi_artifact_rank(u) == Some(0))
            .or_else(|| {
                urls.iter()
                    .find(|u| has_url_and_sha(u) && pypi_artifact_rank(u) == Some(1))
            })
            .or_else(|| {
                urls.iter()
                    .find(|u| has_url_and_sha(u) && pypi_artifact_rank(u) == Some(2))
            })
            .ok_or_else(|| {
                HarnessError::AdapterVerification(format!(
                    "PyPI metadata for {pkg}=={version} has no compatible artifact with a valid url and sha256 digest for this platform"
                ))
            })?;
        let sha = picked
            .pointer("/digests/sha256")
            .and_then(serde_json::Value::as_str)
            .unwrap()
            .to_ascii_lowercase();
        let url = picked
            .get("url")
            .and_then(serde_json::Value::as_str)
            .unwrap()
            .to_owned();
        validate_url(&url, self.allow_loopback_http)?;
        Ok((url, sha))
    }

    async fn fetch_bytes_capped(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>> {
        validate_url(url, self.allow_loopback_http)?;
        let mut resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| HarnessError::Startup(format!("failed to fetch {url}: {e}")))?;
        if !resp.status().is_success() {
            return Err(HarnessError::Startup(format!(
                "HTTP {} fetching {url}",
                resp.status()
            )));
        }
        if let Some(len) = resp.content_length()
            && len as usize > max_bytes
        {
            return Err(HarnessError::AdapterVerification(format!(
                "response from {url} ({len} bytes) exceeds limit ({max_bytes} bytes)"
            )));
        }
        let mut out = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| HarnessError::Startup(format!("error reading {url}: {e}")))?
        {
            if out.len().saturating_add(chunk.len()) > max_bytes {
                return Err(HarnessError::AdapterVerification(format!(
                    "response from {url} exceeded limit ({max_bytes} bytes)"
                )));
            }
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }
}

/// Verify pinned npm package syntax (`@scope/name@1.2.3` or `name@1.2.3`).
pub fn parse_pinned_npm_package(raw: &str) -> Result<(String, String)> {
    let s = raw.trim();
    if s.is_empty() || s.starts_with('-') || s.chars().any(char::is_whitespace) || s.contains('\0')
    {
        return Err(HarnessError::AdapterVerification(format!(
            "invalid npm package specifier '{raw}'"
        )));
    }
    let split_idx = if let Some(rest) = s.strip_prefix('@') {
        let slash = rest.find('/').ok_or_else(|| {
            HarnessError::AdapterVerification(format!("invalid scoped npm package '{raw}'"))
        })?;
        let after_slash = &rest[slash + 1..];
        let at = after_slash.find('@').ok_or_else(|| {
            HarnessError::AdapterVerification(format!(
                "npm package '{raw}' must pin an exact version (e.g. @scope/pkg@1.2.3)"
            ))
        })?;
        1 + slash + 1 + at
    } else {
        s.find('@').ok_or_else(|| {
            HarnessError::AdapterVerification(format!(
                "npm package '{raw}' must pin an exact version (e.g. pkg@1.2.3)"
            ))
        })?
    };
    let name = &s[..split_idx];
    let version = &s[split_idx + 1..];
    if !is_valid_npm_package_name(name) || !is_pinned_npm_version(version) {
        return Err(HarnessError::AdapterVerification(format!(
            "npm package '{raw}' must be a valid package name with an exact concrete SemVer version"
        )));
    }
    Ok((name.to_owned(), version.to_owned()))
}

fn is_valid_npm_package_name(name: &str) -> bool {
    let valid_seg = |seg: &str| {
        !seg.is_empty()
            && !seg.starts_with('.')
            && !seg.starts_with('-')
            && seg != "."
            && seg != ".."
            && seg.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
            })
    };
    if let Some(rest) = name.strip_prefix('@') {
        let Some((scope, pkg)) = rest.split_once('/') else {
            return false;
        };
        !pkg.contains('/') && valid_seg(scope) && valid_seg(pkg)
    } else {
        !name.contains('/') && valid_seg(name)
    }
}

/// Verify pinned uvx/PyPI package syntax (`name==1.2.3`).
pub fn parse_pinned_uvx_package(raw: &str) -> Result<(String, String)> {
    let s = raw.trim();
    if s.is_empty() || s.starts_with('-') || s.chars().any(char::is_whitespace) || s.contains('\0')
    {
        return Err(HarnessError::AdapterVerification(format!(
            "invalid uvx package specifier '{raw}'"
        )));
    }
    let (name, version) = s.split_once("==").ok_or_else(|| {
        HarnessError::AdapterVerification(format!(
            "uvx package '{raw}' must pin an exact version with '==' (e.g. pkg==1.2.3)"
        ))
    })?;
    if name.is_empty()
        || name.starts_with('.')
        || name.starts_with('-')
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
        || !is_pinned_version(version)
    {
        return Err(HarnessError::AdapterVerification(format!(
            "uvx package '{raw}' must pin an exact concrete version"
        )));
    }
    Ok((name.to_owned(), version.to_owned()))
}

fn is_pinned_npm_version(v: &str) -> bool {
    if !is_pinned_version(v) {
        return false;
    }
    let core = v.split(['-', '+']).next().unwrap_or("");
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn is_pinned_version(v: &str) -> bool {
    if v.is_empty()
        || v.eq_ignore_ascii_case("latest")
        || v.eq_ignore_ascii_case("next")
        || v.contains('*')
        || v.contains('^')
        || v.contains('~')
        || v.contains('>')
        || v.contains('<')
        || v.contains('/')
        || v.contains('\\')
    {
        return false;
    }
    let core = v.split(['-', '+']).next().unwrap_or("");
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() < 2
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    v.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'+')
}

fn validate_safe_path_component<'a>(raw: &'a str, label: &str) -> Result<&'a str> {
    let s = raw.trim();
    if s.is_empty()
        || s == "."
        || s == ".."
        || s.starts_with('.')
        || s.contains('/')
        || s.contains('\\')
        || s.contains('\0')
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'))
    {
        return Err(HarnessError::AdapterVerification(format!(
            "invalid {label} '{raw}' (must be a single safe path segment)"
        )));
    }
    Ok(s)
}

fn validate_registry_args(args: &[String]) -> Result<()> {
    for arg in args {
        if arg.contains('\0') {
            return Err(HarnessError::AdapterVerification(
                "registry args cannot contain NUL bytes".into(),
            ));
        }
    }
    Ok(())
}

const BLOCKED_REGISTRY_ENV_KEYS: &[&str] = &[
    "PATH",
    "BASH_ENV",
    "ENV",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "ELECTRON_RUN_AS_NODE",
    "NODE_OPTIONS",
    "NPM_CONFIG_REGISTRY",
    "NPM_CONFIG_USERCONFIG",
    "NPM_CONFIG_CACHE",
    "UV_INDEX_URL",
    "UV_EXTRA_INDEX_URL",
    "UV_CONFIG_FILE",
    "PIP_INDEX_URL",
    "PYTHONPATH",
    "PYTHONSTARTUP",
    "COPILOT_ALLOW_ALL",
    "COPILOT_AUTO_APPROVE",
    "GH_COPILOT_ALLOW_ALL",
    "OPENCODE_CONFIG_CONTENT",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDECODE",
];

fn validate_registry_env(env: &BTreeMap<String, String>) -> Result<()> {
    for (k, v) in env {
        if k.is_empty()
            || k.contains('=')
            || k.contains('\0')
            || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || v.contains('\0')
        {
            return Err(HarnessError::AdapterVerification(format!(
                "invalid registry env entry '{k}'"
            )));
        }
        let upper = k.to_ascii_uppercase();
        if upper.starts_with("COCKPIT_CODE_MCP_")
            || upper.starts_with("CLAUDE_CODE_")
            || upper.starts_with("NPM_CONFIG_")
            || BLOCKED_REGISTRY_ENV_KEYS.contains(&upper.as_str())
        {
            return Err(HarnessError::AdapterVerification(format!(
                "registry env entry '{k}' is blocked for security"
            )));
        }
        if v.contains("${") {
            return Err(HarnessError::AdapterVerification(format!(
                "registry env entry '{k}' cannot reference host environment variables"
            )));
        }
    }
    Ok(())
}

/// Rank a PyPI `urls[]` entry for host compatibility:
/// - `Some(0)`: pure-Python 3 universal wheel (`-py3-none-any.whl` or `-py2.py3-none-any.whl`)
/// - `Some(1)`: source distribution (`sdist`, built cleanly by `uvx` for any Python 3.x)
/// - `Some(2)`: ABI-stable (`abi3` or `none` ABI) platform wheel matching host OS & architecture
/// - `None`: Python 2-only, CPython-version-pinned (`cp310`), or foreign-platform wheel
fn pypi_artifact_rank(u: &serde_json::Value) -> Option<u8> {
    let pkg_type = u
        .get("packagetype")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let filename = u
        .get("filename")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            u.get("url")
                .and_then(serde_json::Value::as_str)
                .and_then(|s| s.rsplit('/').next())
        })
        .unwrap_or("")
        .to_ascii_lowercase();
    if pkg_type == "sdist" {
        return Some(1);
    }
    if pkg_type == "bdist_wheel" || filename.ends_with(".whl") {
        let stem = filename.strip_suffix(".whl").unwrap_or(&filename);
        let parts: Vec<&str> = stem.rsplitn(4, '-').collect();
        if parts.len() < 3 {
            return None;
        }
        let plat_tag = parts[0];
        let abi_tag = parts[1];
        let py_tag = parts[2];
        let is_generic_py3 = py_tag.split('.').any(|t| t == "py3");
        let is_abi3_py3 = is_generic_py3 || py_tag.split('.').any(|t| t.starts_with("cp3"));
        if abi_tag == "none" && plat_tag == "any" {
            return is_generic_py3.then_some(0);
        }
        let abi_compatible = match abi_tag {
            "abi3" => is_abi3_py3,
            "none" => is_generic_py3,
            _ => false,
        };
        if !abi_compatible {
            return None;
        }
        let matches_host = match (std::env::consts::OS, std::env::consts::ARCH) {
            ("linux", "x86_64") => {
                plat_tag.contains("linux_x86_64")
                    || plat_tag.contains("manylinux") && plat_tag.contains("x86_64")
            }
            ("linux", "aarch64") => {
                plat_tag.contains("linux_aarch64")
                    || plat_tag.contains("manylinux") && plat_tag.contains("aarch64")
            }
            ("macos", "aarch64") => {
                plat_tag.contains("macosx")
                    && (plat_tag.contains("arm64") || plat_tag.contains("universal2"))
            }
            ("macos", "x86_64") => {
                plat_tag.contains("macosx")
                    && (plat_tag.contains("x86_64") || plat_tag.contains("universal2"))
            }
            ("windows", "x86_64") => plat_tag.contains("win_amd64"),
            ("windows", "aarch64") => plat_tag.contains("win_arm64"),
            _ => false,
        };
        if matches_host {
            return Some(2);
        }
        return None;
    }
    None
}

/// Atomically publish a verified single-file artifact inside `final_dir` via
/// same-directory temp file + `fs::rename` (never removing the shared directory,
/// so concurrent writers/readers can never observe a missing directory or file).
fn write_verified_artifact(
    final_dir: &Path,
    filename: &str,
    bytes: &[u8],
    expected_sha256: &str,
) -> Result<PathBuf> {
    validate_safe_path_component(filename, "artifact filename")?;
    let target = final_dir.join(filename);
    if target.is_file() && verify_file_sha256(&target, expected_sha256).is_ok() {
        return Ok(target);
    }
    fs::create_dir_all(final_dir)?;
    let tmp_file = final_dir.join(format!(".{filename}.{}.tmp", Uuid::new_v4()));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp_file)?;
        std::io::Write::write_all(&mut f, bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp_file, &target)
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_file);
        if target.is_file() && verify_file_sha256(&target, expected_sha256).is_ok() {
            return Ok(target);
        }
        return Err(HarnessError::Io(err));
    }
    Ok(target)
}

fn safe_artifact_filename_from_url(url: &str, fallback: &str) -> Result<String> {
    let parsed = url::Url::parse(url)
        .map_err(|e| HarnessError::AdapterVerification(format!("invalid URL '{url}': {e}")))?;
    let candidate = parsed
        .path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback);
    Ok(validate_safe_path_component(candidate, "artifact filename")?.to_owned())
}

fn extract_npm_bin_name(tgz_bytes: &[u8], pkg_name: &str) -> String {
    use std::io::Read;
    const MAX_SCAN_BYTES: u64 = 16 * 1024 * 1024;
    const MAX_SCAN_ENTRIES: usize = 2048;
    const MAX_PKG_JSON_BYTES: usize = 512 * 1024;

    let fallback = pkg_name
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(pkg_name)
        .to_owned();
    let mut reader = flate2::read::GzDecoder::new(tgz_bytes).take(MAX_SCAN_BYTES);
    let mut header = [0u8; 512];
    for _ in 0..MAX_SCAN_ENTRIES {
        if reader.read_exact(&mut header).is_err() {
            break;
        }
        if header.iter().all(|&b| b == 0) {
            break;
        }
        let name_end = header[..100].iter().position(|&b| b == 0).unwrap_or(100);
        let name = std::str::from_utf8(&header[..name_end]).unwrap_or("");
        let size_str = std::str::from_utf8(&header[124..136])
            .unwrap_or("")
            .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
        let Ok(size) = usize::from_str_radix(size_str, 8) else {
            break;
        };
        let padded = (size.saturating_add(511)) & !511;
        if (name == "package/package.json" || name == "./package/package.json")
            && size <= MAX_PKG_JSON_BYTES
        {
            let mut body = vec![0u8; size];
            if reader.read_exact(&mut body).is_err() {
                break;
            }
            if let Ok(pkg_json) = serde_json::from_slice::<serde_json::Value>(&body)
                && let Some(bin_val) = pkg_json.get("bin")
            {
                if let Some(s) = bin_val.as_str()
                    && !s.trim().is_empty()
                {
                    return fallback;
                }
                if let Some(map) = bin_val.as_object()
                    && let Some((k, _)) = map.iter().next()
                    && let Ok(clean) = validate_safe_path_component(k, "npm bin name")
                    && !clean.starts_with('-')
                {
                    return clean.to_owned();
                }
            }
            return fallback;
        }
        let to_skip = padded as u64;
        if std::io::copy(&mut reader.by_ref().take(to_skip), &mut std::io::sink()).is_err() {
            break;
        }
    }
    fallback
}

/// Verify an on-disk file's SHA-256 matches `expected_sha256` (case-insensitive).
pub fn verify_file_sha256(path: &Path, expected_sha256: &str) -> Result<()> {
    if !is_valid_sha256(expected_sha256) {
        return Err(HarnessError::AdapterVerification(format!(
            "invalid expected sha256 '{expected_sha256}'"
        )));
    }
    let bytes = fs::read(path).map_err(|e| {
        HarnessError::AdapterVerification(format!(
            "failed to read verified artifact '{}': {e}",
            path.display()
        ))
    })?;
    let actual = hex_sha256(&bytes);
    if actual != expected_sha256.to_ascii_lowercase() {
        return Err(HarnessError::AdapterVerification(format!(
            "on-disk SHA-256 mismatch for '{}': expected {expected_sha256}, got {actual}",
            path.display()
        )));
    }
    Ok(())
}

fn is_valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn hex_sha256(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn validate_relative_binary_cmd(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(HarnessError::AdapterVerification(
            "registry binary cmd is empty".into(),
        ));
    }
    let clean = sanitize_archive_path(trimmed)?;
    Ok(clean.to_string_lossy().into_owned())
}

fn detect_archive_format(url: &str) -> Result<ArchiveFormat> {
    let parsed = url::Url::parse(url)
        .map_err(|e| HarnessError::AdapterVerification(format!("invalid URL '{url}': {e}")))?;
    let lower = parsed.path().to_ascii_lowercase();
    if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        Ok(ArchiveFormat::TarGz)
    } else if lower.ends_with(".zip") {
        Ok(ArchiveFormat::Zip)
    } else {
        Err(HarnessError::AdapterVerification(format!(
            "unsupported archive format for URL '{url}' (expected .tar.gz, .tgz, or .zip)"
        )))
    }
}

fn validate_url(raw: &str, allow_loopback_http: bool) -> Result<()> {
    let parsed = url::Url::parse(raw)
        .map_err(|e| HarnessError::AdapterVerification(format!("invalid URL '{raw}': {e}")))?;
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if allow_loopback_http => {
            let is_loopback = parsed
                .host_str()
                .is_some_and(|h| matches!(h, "127.0.0.1" | "localhost" | "[::1]" | "::1"));
            if is_loopback {
                Ok(())
            } else {
                Err(HarnessError::AdapterVerification(format!(
                    "refusing non-loopback HTTP URL '{raw}'"
                )))
            }
        }
        other => Err(HarnessError::AdapterVerification(format!(
            "refusing insecure URL scheme '{other}' for '{raw}'"
        ))),
    }
}

fn non_empty_or(s: &str, fallback: &str) -> String {
    if s.trim().is_empty() {
        fallback.to_owned()
    } else {
        s.to_owned()
    }
}

/// Download (or reuse verified cached) pinned `@github/copilot` tarball and
/// return its on-disk path after verifying its SHA-256 digest.
pub async fn verify_and_cache_pinned_copilot_tarball(data_dir: &Path) -> Result<PathBuf> {
    let final_dir = data_dir
        .join("adapters")
        .join("copilot")
        .join(crate::spec::COPILOT_VERSION);
    let cached = final_dir.join("copilot.tgz");
    if cached.is_file() && verify_file_sha256(&cached, crate::spec::COPILOT_TARBALL_SHA256).is_ok()
    {
        return Ok(cached);
    }
    let client = RegistryClient::new()?;
    let bytes = client
        .fetch_and_verify_sha256(
            crate::spec::COPILOT_TARBALL_URL,
            crate::spec::COPILOT_TARBALL_SHA256,
        )
        .await?;
    write_verified_artifact(
        &final_dir,
        "copilot.tgz",
        &bytes,
        crate::spec::COPILOT_TARBALL_SHA256,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;
    use tokio::net::TcpListener;

    #[test]
    fn validates_pinned_npm_and_uvx_packages() {
        assert_eq!(
            parse_pinned_npm_package("@github/copilot@1.0.121").unwrap(),
            ("@github/copilot".into(), "1.0.121".into())
        );
        assert_eq!(
            parse_pinned_npm_package("my-acp@2.3.4-beta.1").unwrap(),
            ("my-acp".into(), "2.3.4-beta.1".into())
        );
        assert!(parse_pinned_npm_package("@github/copilot").is_err());
        assert!(parse_pinned_npm_package("@github/copilot@latest").is_err());
        assert!(parse_pinned_npm_package("@github/copilot@^1.0.0").is_err());
        assert!(parse_pinned_npm_package("--evil@1.0.0").is_err());

        assert_eq!(
            parse_pinned_uvx_package("fast-agent-acp==0.10.66").unwrap(),
            ("fast-agent-acp".into(), "0.10.66".into())
        );
        assert!(parse_pinned_uvx_package("fast-agent-acp>=0.10.66").is_err());
        assert!(parse_pinned_uvx_package("fast-agent-acp").is_err());
    }

    fn make_tar_gz(file_name: &str, content: &[u8]) -> Vec<u8> {
        let mut tar_buf = Vec::new();
        let mut header = [0u8; 512];
        let name_bytes = file_name.as_bytes();
        header[..name_bytes.len()].copy_from_slice(name_bytes);
        header[100..108].copy_from_slice(b"0000755\0");
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        let size_octal = format!("{:011o}\0", content.len());
        header[124..136].copy_from_slice(size_octal.as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].copy_from_slice(b"        ");
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let cksum: u32 = header.iter().map(|&b| b as u32).sum();
        let cksum_octal = format!("{cksum:06o}\0 ");
        header[148..156].copy_from_slice(cksum_octal.as_bytes());
        tar_buf.extend_from_slice(&header);
        tar_buf.extend_from_slice(content);
        let pad = (512 - (content.len() % 512)) % 512;
        tar_buf.resize(tar_buf.len() + pad, 0);
        tar_buf.resize(tar_buf.len() + 1024, 0);
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&tar_buf).unwrap();
        gz.finish().unwrap()
    }

    #[tokio::test]
    async fn registry_resolves_and_installs_binary_npx_and_uvx_with_sha256_checks() {
        let archive_bytes = make_tar_gz("demo-acp", b"#!/bin/sh\necho ok\n");
        let archive_sha = hex_sha256(&archive_bytes);
        let npm_tgz = b"fake-npm-tarball-bytes".to_vec();
        let npm_sha = hex_sha256(&npm_tgz);
        let pypi_sha = hex_sha256(b"fake-wheel");

        let mut routes: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        routes.insert("/demo.tar.gz".into(), archive_bytes);
        routes.insert("/npm-tarball.tgz".into(), npm_tgz);
        routes.insert(
            "/demo_acp-3.1.0-py3-none-any.whl".into(),
            b"fake-wheel".to_vec(),
        );

        // We need the base URL inside the JSON routes, so start listener first via shared state.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let _ = port;

        // Spin up two-stage server: use a fixed route table after knowing port.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());

        let plat = current_platform_key();
        let reg_json = serde_json::json!({
            "version": "1.0.0",
            "agents": [
                {
                    "id": "demo-bin",
                    "name": "Demo Binary",
                    "version": "1.2.3",
                    "description": "Binary test agent",
                    "distribution": {
                        "binary": {
                            plat: {
                                "archive": format!("{base}/demo.tar.gz"),
                                "cmd": "./demo-acp",
                                "args": ["--acp"],
                                "sha256": archive_sha
                            }
                        }
                    }
                },
                {
                    "id": "demo-npx",
                    "name": "Demo NPX",
                    "version": "2.0.0",
                    "distribution": {
                        "npx": {
                            "package": "@demo/acp@2.0.0",
                            "args": ["--acp"]
                        }
                    }
                },
                {
                    "id": "demo-uvx",
                    "name": "Demo UVX",
                    "version": "3.1.0",
                    "distribution": {
                        "uvx": {
                            "package": "demo-acp==3.1.0",
                            "args": ["--stdio"]
                        }
                    }
                }
            ]
        });
        routes.insert(
            "/registry.json".into(),
            serde_json::to_vec(&reg_json).unwrap(),
        );
        routes.insert(
            "/@demo/acp/2.0.0".into(),
            serde_json::to_vec(&serde_json::json!({
                "dist": { "tarball": format!("{base}/npm-tarball.tgz") }
            }))
            .unwrap(),
        );
        routes.insert(
            "/pypi/demo-acp/3.1.0/json".into(),
            serde_json::to_vec(&serde_json::json!({
                "urls": [{
                    "packagetype": "bdist_wheel",
                    "filename": "demo_acp-3.1.0-py3-none-any.whl",
                    "url": format!("{base}/demo_acp-3.1.0-py3-none-any.whl"),
                    "digests": { "sha256": pypi_sha }
                }]
            }))
            .unwrap(),
        );

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let routes = routes.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(n) = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await else {
                        return;
                    };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, body) = match routes.get(path) {
                        Some(b) => ("200 OK", b.as_slice()),
                        None => ("404 Not Found", b"not found".as_slice()),
                    };
                    let header = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ =
                        tokio::io::AsyncWriteExt::write_all(&mut stream, header.as_bytes()).await;
                    let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, body).await;
                });
            }
        });

        let client = RegistryClient::with_test_endpoints(
            format!("{base}/registry.json"),
            base.clone(),
            base.clone(),
        )
        .unwrap();
        let data_dir = tempfile::tempdir().unwrap();

        // 1. Binary install + sha256 verification + safe defaults
        let bin_plan = client.resolve_agent("demo-bin").await.unwrap();
        assert_eq!(bin_plan.distribution, RegistryDistKind::Binary);
        assert_eq!(bin_plan.sha256.as_deref(), Some(archive_sha.as_str()));
        let bin_cfg = client.install(data_dir.path(), &bin_plan).await.unwrap();
        assert_eq!(bin_cfg.protocol.as_deref(), Some("acp"));
        assert_eq!(bin_cfg.write_text_file, Some(false));
        assert!(PathBuf::from(bin_cfg.command.as_deref().unwrap()).is_file());

        // Tampered sha256 fails closed.
        let mut bad_plan = bin_plan.clone();
        bad_plan.sha256 = Some("0".repeat(64));
        assert!(client.install(data_dir.path(), &bad_plan).await.is_err());

        // 2. NPX install — saves and targets verified local .tgz with `--`
        let npx_plan = client.resolve_agent("demo-npx").await.unwrap();
        assert_eq!(npx_plan.distribution, RegistryDistKind::Npx);
        assert_eq!(npx_plan.sha256.as_deref(), Some(npm_sha.as_str()));
        let npx_cfg = client.install(data_dir.path(), &npx_plan).await.unwrap();
        assert_eq!(npx_cfg.command.as_deref(), Some("npx"));
        let npx_args = npx_cfg.args.as_deref().unwrap();
        assert_eq!(npx_args[0], "-y");
        assert_eq!(npx_args[1], "--package");
        assert!(PathBuf::from(&npx_args[2]).is_file());
        verify_file_sha256(Path::new(&npx_args[2]), &npm_sha).unwrap();
        assert_eq!(npx_args[3], "--");
        assert_eq!(npx_args[4], "acp");
        assert_eq!(npx_args[5], "--acp");
        assert_eq!(npx_cfg.write_text_file, Some(false));

        // 3. UVX install — downloads, verifies SHA-256, and targets verified local wheel
        let uvx_plan = client.resolve_agent("demo-uvx").await.unwrap();
        assert_eq!(uvx_plan.distribution, RegistryDistKind::Uvx);
        assert_eq!(uvx_plan.sha256.as_deref(), Some(pypi_sha.as_str()));
        let uvx_cfg = client.install(data_dir.path(), &uvx_plan).await.unwrap();
        assert_eq!(uvx_cfg.command.as_deref(), Some("uvx"));
        let uvx_args = uvx_cfg.args.as_deref().unwrap();
        assert_eq!(uvx_args[0], "--from");
        assert!(PathBuf::from(&uvx_args[1]).is_file());
        verify_file_sha256(Path::new(&uvx_args[1]), &pypi_sha).unwrap();
        assert_eq!(uvx_args[2], "--");
        assert_eq!(uvx_args[3], "demo-acp");
        assert_eq!(uvx_args[4], "--stdio");

        // 4. Rejects traversal IDs, mutable ranges, bad npm names, and blocked env vars
        assert!(validate_safe_path_component("../escape", "id").is_err());
        assert!(validate_safe_path_component("/abs", "id").is_err());
        assert!(parse_pinned_npm_package("pkg@1.2").is_err());
        assert!(parse_pinned_npm_package("pkg@1.x").is_err());
        assert!(parse_pinned_npm_package("../evil@1.0.0").is_err());
        let mut bad_env = BTreeMap::new();
        bad_env.insert("LD_PRELOAD".into(), "/tmp/evil.so".into());
        assert!(validate_registry_env(&bad_env).is_err());
        bad_env.clear();
        bad_env.insert("API_KEY".into(), "${ANTHROPIC_API_KEY}".into());
        assert!(validate_registry_env(&bad_env).is_err());

        srv.abort();
    }
}
