//! Pinned, SHA-256-verified ACP adapter download manager (`claude-agent-acp`).
//!
//! Resolution order:
//! 1. Explicit `adapterPath` override in config (must exist and be executable).
//! 2. Already-installed pinned standalone binary in `DATA/adapters/<id>/<version>/`.
//! 3. Auto-download of the pinned standalone archive after user confirmation (or
//!    when `autoDownloadAdapter: true`), over HTTPS (redirects included),
//!    verified against its hardcoded SHA-256 before safe pure-Rust extraction
//!    into a staging dir and atomic rename.
//! 4. Optional `npx -y @agentclientprotocol/claude-agent-acp@0.115.0` fallback
//!    ONLY when explicitly authorized via `confirm_npx_fallback` (declining a
//!    standalone download never silently downloads unverified npm packages).

use crate::{
    archive::{extract_tar_gz_safe, extract_zip_safe, set_executable},
    spec::find_executable,
    types::{HarnessError, Result},
};
use async_trait::async_trait;
use code_config::ResolvedHarnessConfig;
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};
use uuid::Uuid;

pub use crate::archive::sanitize_archive_path;

/// Maximum downloaded adapter archive size (256 MiB).
const MAX_ARCHIVE_BYTES: usize = 256 * 1024 * 1024;

/// Pinned `@agentclientprotocol/claude-agent-acp` release version.
pub const CLAUDE_ADAPTER_VERSION: &str = "0.115.0";
pub const CLAUDE_ADAPTER_ID: &str = "claude-agent-acp";
pub const CLAUDE_ADAPTER_NPX_PACKAGE: &str = "@agentclientprotocol/claude-agent-acp@0.115.0";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveFormat {
    TarGz,
    Zip,
}

/// Pinned release asset descriptor with hardcoded SHA-256 checksum.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterArtifact {
    id: String,
    version: String,
    url: String,
    sha256: String,
    format: ArchiveFormat,
    binary_name: String,
    npx_package: String,
}

impl AdapterArtifact {
    pub fn new(
        id: impl Into<String>,
        version: impl Into<String>,
        url: impl Into<String>,
        sha256: impl Into<String>,
        format: ArchiveFormat,
        binary_name: impl Into<String>,
        npx_package: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            version: version.into(),
            url: url.into(),
            sha256: sha256.into(),
            format,
            binary_name: binary_name.into(),
            npx_package: npx_package.into(),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    pub fn format(&self) -> ArchiveFormat {
        self.format
    }

    pub fn binary_name(&self) -> &str {
        &self.binary_name
    }

    pub fn npx_package(&self) -> &str {
        &self.npx_package
    }
}

/// Resolved command to invoke an ACP adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedAdapter {
    program: PathBuf,
    args: Vec<String>,
    source: AdapterSource,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdapterSource {
    UserOverride,
    ManagedBinary,
    NpxFallback,
}

impl ResolvedAdapter {
    pub fn program(&self) -> &Path {
        &self.program
    }

    pub fn args(&self) -> &[String] {
        &self.args
    }

    pub fn source(&self) -> AdapterSource {
        self.source
    }
}

/// User confirmation hook invoked before downloading a standalone adapter binary
/// or falling back to `npx`.
#[async_trait]
pub trait AdapterConfirm: Send + Sync {
    async fn confirm_download(&self, artifact: &AdapterArtifact) -> Result<bool>;

    /// Explicit opt-in before running `npx -y <package>` (defaults to false so
    /// declining standalone installation never silently triggers npm downloads).
    async fn confirm_npx_fallback(&self, _package: &str) -> Result<bool> {
        Ok(false)
    }
}

/// Pinned release metadata for `claude-agent-acp` on the current host platform.
pub fn claude_adapter_for_host() -> Option<AdapterArtifact> {
    claude_adapter_for_target(
        std::env::consts::OS,
        std::env::consts::ARCH,
        cfg!(target_env = "musl"),
    )
}

/// Pinned release metadata for `claude-agent-acp` for an explicit target tuple.
/// Accepts both Rust's `std::env::consts::OS` (`"macos"`) and `"darwin"`.
pub fn claude_adapter_for_target(os: &str, arch: &str, musl: bool) -> Option<AdapterArtifact> {
    let (file, sha256, format) = match (os, arch, musl) {
        ("macos" | "darwin", "aarch64", _) => (
            "claude-agent-acp-darwin-arm64.zip",
            "5aa6e9aa68b68a4e6a450442e886fb066fe5b50f4c964b5879a47027e1d407ce",
            ArchiveFormat::Zip,
        ),
        ("macos" | "darwin", "x86_64", _) => (
            "claude-agent-acp-darwin-x64.zip",
            "600ba844bff70f9736c156fe1a4e7dccf144050d4e2d853a0f29e289dd0ee88a",
            ArchiveFormat::Zip,
        ),
        ("linux", "x86_64", true) => (
            "claude-agent-acp-linux-x64-musl.tar.gz",
            "92405cef603e45cf97f204a1db98c7aa31cf0c536fa15d142621fac26a819266",
            ArchiveFormat::TarGz,
        ),
        ("linux", "x86_64", false) => (
            "claude-agent-acp-linux-x64.tar.gz",
            "1548a88e466df76b3db429c3da0cb68fd39148ad55a5e8d857a20ab809076a81",
            ArchiveFormat::TarGz,
        ),
        ("linux", "aarch64", true) => (
            "claude-agent-acp-linux-arm64-musl.tar.gz",
            "31d28fd9803e76c930b81cd6ee5d952e16041489d45a2c1c583b9deab6a00784",
            ArchiveFormat::TarGz,
        ),
        ("linux", "aarch64", false) => (
            "claude-agent-acp-linux-arm64.tar.gz",
            "551a8407b52ccc475aee66c3e6bda66fe386aa0f6f364781830d6d5203c33a9f",
            ArchiveFormat::TarGz,
        ),
        ("windows", "x86_64", _) => (
            "claude-agent-acp-windows-x64.zip",
            "dd494340aea9b7dce3d8c7a2b507fae12ed0351f80f5924094c2430968aca196",
            ArchiveFormat::Zip,
        ),
        ("windows", "aarch64", _) => (
            "claude-agent-acp-windows-arm64.zip",
            "25d0df65e54aa3e5cab6cc11271d97b26a9aeb9c1995567a7450af521a8b0f0c",
            ArchiveFormat::Zip,
        ),
        _ => return None,
    };
    Some(AdapterArtifact::new(
        CLAUDE_ADAPTER_ID,
        CLAUDE_ADAPTER_VERSION,
        format!(
            "https://github.com/agentclientprotocol/claude-agent-acp/releases/download/v{CLAUDE_ADAPTER_VERSION}/{file}"
        ),
        sha256,
        format,
        if os == "windows" {
            "claude-agent-acp.exe"
        } else {
            CLAUDE_ADAPTER_ID
        },
        CLAUDE_ADAPTER_NPX_PACKAGE,
    ))
}

/// Manages pinned adapter binaries under `DATA/adapters/`.
pub struct AdapterManager {
    data_dir: PathBuf,
    http: reqwest::Client,
    allow_insecure_http_for_tests: bool,
}

impl AdapterManager {
    pub fn new(data_dir: PathBuf) -> Result<Self> {
        Self::build(data_dir, false)
    }

    /// Enable loopback `http://` downloads for deterministic unit/integration tests.
    pub fn with_loopback_http_allowed(self) -> Self {
        let dir = self.data_dir.clone();
        Self::build(dir, true).unwrap_or(self)
    }

    fn build(data_dir: PathBuf, allow_loopback_http: bool) -> Result<Self> {
        let policy = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error("too many redirects while downloading adapter");
            }
            if validate_download_url(attempt.url().as_str(), allow_loopback_http).is_err() {
                return attempt.error("refusing non-HTTPS redirect while downloading adapter");
            }
            attempt.follow()
        });
        let http = reqwest::Client::builder()
            .redirect(policy)
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .map_err(|e| HarnessError::Startup(format!("failed to build HTTP client: {e}")))?;
        Ok(Self {
            data_dir,
            http,
            allow_insecure_http_for_tests: allow_loopback_http,
        })
    }

    pub fn install_dir(&self, artifact: &AdapterArtifact) -> PathBuf {
        self.data_dir
            .join("adapters")
            .join(artifact.id())
            .join(format!("v{}", artifact.version()))
    }

    pub fn binary_path(&self, artifact: &AdapterArtifact) -> PathBuf {
        self.install_dir(artifact).join(artifact.binary_name())
    }

    /// Resolve the adapter command according to config, confirmation, cache, and fallback rules.
    pub async fn resolve(
        &self,
        config: &ResolvedHarnessConfig,
        artifact: Option<&AdapterArtifact>,
        confirm: &dyn AdapterConfirm,
        npx_override: Option<PathBuf>,
    ) -> Result<ResolvedAdapter> {
        // 1. User path override takes absolute precedence.
        if let Some(override_path) = config.adapter_path() {
            let resolved = find_executable(Some(override_path), "").ok_or_else(|| {
                HarnessError::BinaryNotFound(format!(
                    "configured adapterPath '{}' does not exist or is not executable",
                    override_path.display()
                ))
            })?;
            return Ok(ResolvedAdapter {
                program: resolved,
                args: Vec::new(),
                source: AdapterSource::UserOverride,
            });
        }

        // 2. Check existing verified install on disk.
        if let Some(artifact) = artifact {
            let bin = self.binary_path(artifact);
            if find_executable(Some(&bin), "").is_some() {
                return Ok(ResolvedAdapter {
                    program: bin,
                    args: Vec::new(),
                    source: AdapterSource::ManagedBinary,
                });
            }

            // 3. Download after confirmation (or pre-approval).
            let should_download = match config.auto_download_adapter() {
                Some(true) => true,
                Some(false) => false,
                None => confirm.confirm_download(artifact).await?,
            };
            if should_download {
                let installed = self.download_and_install(artifact).await?;
                return Ok(ResolvedAdapter {
                    program: installed,
                    args: Vec::new(),
                    source: AdapterSource::ManagedBinary,
                });
            }
        }

        // 4. Optional `npx` fallback requires explicit confirmation so declining a
        //    pinned download never silently downloads unverified npm packages.
        let npx_package = artifact
            .map(AdapterArtifact::npx_package)
            .unwrap_or(CLAUDE_ADAPTER_NPX_PACKAGE);
        if config.npx_fallback()
            && let Some(npx) = npx_override.or_else(|| find_executable(None, "npx"))
            && confirm.confirm_npx_fallback(npx_package).await?
        {
            return Ok(ResolvedAdapter {
                program: npx,
                args: vec!["-y".into(), npx_package.to_owned()],
                source: AdapterSource::NpxFallback,
            });
        }

        Err(HarnessError::AdapterUnavailable(format!(
            "ACP adapter for '{}' is not installed; confirm standalone download, set harnesses.{}.adapterPath, or confirm npx fallback",
            config.name(),
            config.name()
        )))
    }

    /// Download an archive, verify its SHA-256 digest, extract safely off Tokio
    /// workers, and atomically install.
    pub async fn download_and_install(&self, artifact: &AdapterArtifact) -> Result<PathBuf> {
        validate_download_url(artifact.url(), self.allow_insecure_http_for_tests)?;
        let expected_hex = artifact.sha256().to_ascii_lowercase();
        if expected_hex.len() != 64 || !expected_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(HarnessError::AdapterVerification(
                "pinned adapter SHA-256 digest is malformed".into(),
            ));
        }

        let mut resp = self
            .http
            .get(artifact.url())
            .send()
            .await
            .map_err(|e| HarnessError::AdapterUnavailable(format!("download failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(HarnessError::AdapterUnavailable(format!(
                "download failed with HTTP {}",
                resp.status()
            )));
        }

        let mut bytes = Vec::new();
        let mut hasher = Sha256::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| HarnessError::AdapterUnavailable(format!("download read failed: {e}")))?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_ARCHIVE_BYTES {
                return Err(HarnessError::AdapterVerification(format!(
                    "adapter archive exceeds {MAX_ARCHIVE_BYTES} byte cap"
                )));
            }
            hasher.update(&chunk);
            bytes.extend_from_slice(&chunk);
        }

        let actual_hex = to_hex(&hasher.finalize());
        if actual_hex != expected_hex {
            return Err(HarnessError::AdapterVerification(format!(
                "SHA-256 mismatch for {} v{}: expected {}, got {}",
                artifact.id(),
                artifact.version(),
                expected_hex,
                actual_hex
            )));
        }

        let data_dir = self.data_dir.clone();
        let art = Arc::new(artifact.clone());
        let final_dir = self.install_dir(artifact);
        let final_bin = self.binary_path(artifact);
        tokio::task::spawn_blocking(move || {
            extract_and_commit(&data_dir, &final_dir, &final_bin, &art, &bytes)
        })
        .await
        .map_err(|_| HarnessError::Cancelled)?
    }
}

fn extract_and_commit(
    data_dir: &Path,
    final_dir: &Path,
    final_bin: &Path,
    artifact: &AdapterArtifact,
    archive_bytes: &[u8],
) -> Result<PathBuf> {
    let base_dir = data_dir.join("adapters").join(artifact.id());
    fs::create_dir_all(&base_dir)?;
    let staging = base_dir.join(format!(".staging-{}", Uuid::new_v4()));
    fs::create_dir_all(&staging)?;

    let extract_result = match artifact.format() {
        ArchiveFormat::TarGz => extract_tar_gz_safe(archive_bytes, &staging),
        ArchiveFormat::Zip => extract_zip_safe(archive_bytes, &staging),
    };
    if let Err(err) = extract_result {
        let _ = fs::remove_dir_all(&staging);
        return Err(err);
    }

    let staged_bin = staging.join(artifact.binary_name());
    if !staged_bin.is_file() {
        let _ = fs::remove_dir_all(&staging);
        return Err(HarnessError::AdapterVerification(format!(
            "archive did not contain expected binary '{}'",
            artifact.binary_name()
        )));
    }
    set_executable(&staged_bin)?;

    // Only reuse an existing install dir if its binary is valid and executable;
    // replace incomplete/corrupt directories cleanly.
    if final_dir.exists() {
        if find_executable(Some(final_bin), "").is_some() {
            let _ = fs::remove_dir_all(&staging);
            return Ok(final_bin.to_path_buf());
        }
        let _ = fs::remove_dir_all(final_dir);
    }
    if let Err(err) = fs::rename(&staging, final_dir) {
        let _ = fs::remove_dir_all(&staging);
        if find_executable(Some(final_bin), "").is_none() {
            return Err(HarnessError::Io(err));
        }
    }
    Ok(final_bin.to_path_buf())
}

fn validate_download_url(raw: &str, allow_loopback_http: bool) -> Result<()> {
    let parsed = url::Url::parse(raw)
        .map_err(|e| HarnessError::AdapterVerification(format!("invalid download URL: {e}")))?;
    match parsed.scheme() {
        "https" => Ok(()),
        "http"
            if allow_loopback_http
                && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost")) =>
        {
            Ok(())
        }
        scheme => Err(HarnessError::AdapterVerification(format!(
            "refusing non-HTTPS adapter download scheme '{scheme}'"
        ))),
    }
}

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_adapter_assets_use_the_executable_filename() {
        for (arch, asset_arch) in [("x86_64", "x64"), ("aarch64", "arm64")] {
            let artifact = claude_adapter_for_target("windows", arch, false).unwrap();
            assert_eq!(artifact.binary_name(), "claude-agent-acp.exe");
            assert!(
                artifact
                    .url()
                    .ends_with(&format!("windows-{asset_arch}.zip"))
            );
            assert_eq!(artifact.format(), ArchiveFormat::Zip);
        }
    }

    #[test]
    fn host_metadata_supports_rust_macos_and_linux_targets() {
        for (os, arch, musl) in [
            ("macos", "aarch64", false),
            ("macos", "x86_64", false),
            ("darwin", "aarch64", false),
            ("linux", "x86_64", false),
            ("linux", "x86_64", true),
            ("linux", "aarch64", false),
            ("linux", "aarch64", true),
        ] {
            let art = claude_adapter_for_target(os, arch, musl).expect("target supported");
            assert_eq!(art.sha256().len(), 64);
            assert!(
                art.url()
                    .starts_with("https://github.com/agentclientprotocol/")
            );
        }
        assert!(claude_adapter_for_target("freebsd", "x86_64", false).is_none());
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(claude_adapter_for_host().is_some());
    }

    #[test]
    fn sanitize_archive_path_rejects_traversal_and_absolute_paths() {
        assert!(sanitize_archive_path("../evil").is_err());
        assert!(sanitize_archive_path("a/../../evil").is_err());
        assert!(sanitize_archive_path("/etc/passwd").is_err());
        assert!(sanitize_archive_path("ok\0bad").is_err());
        assert_eq!(
            sanitize_archive_path("./claude-agent-acp").unwrap(),
            PathBuf::from("claude-agent-acp")
        );
    }
}
