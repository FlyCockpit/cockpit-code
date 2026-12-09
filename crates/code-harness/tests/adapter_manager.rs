//! Tests for the pinned, SHA-256-verified adapter download manager:
//! valid `.tar.gz` download + install, SHA-256 tamper rejection, tar-slip
//! path traversal rejection, user confirmation gate, `npx` fallback, and
//! explicit `adapterPath` override.

use async_trait::async_trait;
use code_config::{HarnessKind, HarnessOverride, HarnessesConfig};
use code_harness::{
    adapter::{AdapterArtifact, AdapterConfirm, AdapterManager, AdapterSource, ArchiveFormat},
    types::{HarnessError, Result},
};
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    net::Ipv4Addr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

struct FixedConfirm {
    allow: bool,
    allow_npx: bool,
    calls: AtomicUsize,
}

#[async_trait]
impl AdapterConfirm for FixedConfirm {
    async fn confirm_download(&self, _artifact: &AdapterArtifact) -> Result<bool> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.allow)
    }

    async fn confirm_npx_fallback(&self, _package: &str) -> Result<bool> {
        Ok(self.allow_npx)
    }
}

fn build_tar_gz(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let mut tar = Vec::new();
    for (name, data, mode) in entries {
        let mut header = [0u8; 512];
        let name_bytes = name.as_bytes();
        header[..name_bytes.len()].copy_from_slice(name_bytes);
        write!(&mut header[100..108], "{mode:07o}\0").unwrap();
        write!(&mut header[108..116], "0000000\0").unwrap();
        write!(&mut header[116..124], "0000000\0").unwrap();
        write!(&mut header[124..136], "{:011o}\0", data.len()).unwrap();
        write!(&mut header[136..148], "00000000000\0").unwrap();
        header[148..156].fill(b' ');
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
        write!(&mut header[148..156], "{sum:06o}\0 ").unwrap();

        tar.extend_from_slice(&header);
        tar.extend_from_slice(data);
        let pad = (512 - (data.len() % 512)) % 512;
        tar.extend(std::iter::repeat_n(0u8, pad));
    }
    tar.extend(std::iter::repeat_n(0u8, 1024));
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&tar).unwrap();
    enc.finish().unwrap()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

async fn serve_bytes_once(payload: Vec<u8>) -> String {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.write_all(&payload).await;
            let _ = sock.flush().await;
        }
    });
    format!("http://127.0.0.1:{port}/adapter.tar.gz")
}

#[tokio::test]
async fn verified_download_installs_and_caches_binary() {
    let data = tempfile::tempdir().unwrap();
    let (binary_name, script) = if cfg!(windows) {
        ("claude-agent-acp.cmd", "@echo off\r\necho ok\r\n")
    } else {
        ("claude-agent-acp", "#!/bin/sh\necho ok\n")
    };
    let archive = build_tar_gz(&[(binary_name, script.as_bytes(), 0o755)]);
    let hash = sha256_hex(&archive);
    let url = serve_bytes_once(archive).await;

    let artifact = AdapterArtifact::new(
        "claude-agent-acp",
        "0.115.0",
        url,
        hash,
        ArchiveFormat::TarGz,
        binary_name,
        "@agentclientprotocol/claude-agent-acp@0.115.0",
    );
    let mgr = AdapterManager::new(data.path().to_path_buf())
        .unwrap()
        .with_loopback_http_allowed();
    let cfg = HarnessesConfig::default().resolve(HarnessKind::Claude);
    let confirm = FixedConfirm {
        allow: true,
        allow_npx: false,
        calls: AtomicUsize::new(0),
    };

    let resolved = mgr
        .resolve(&cfg, Some(&artifact), &confirm, None)
        .await
        .unwrap();
    assert_eq!(resolved.source(), AdapterSource::ManagedBinary);
    assert!(resolved.program().is_file());
    assert_eq!(confirm.calls.load(Ordering::SeqCst), 1);

    // Second resolve uses the cached binary without prompting or downloading again.
    let resolved2 = mgr
        .resolve(&cfg, Some(&artifact), &confirm, None)
        .await
        .unwrap();
    assert_eq!(resolved2.program(), resolved.program());
    assert_eq!(confirm.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn tampered_sha256_and_tar_traversal_are_rejected() {
    let data = tempfile::tempdir().unwrap();
    let mgr = AdapterManager::new(data.path().to_path_buf())
        .unwrap()
        .with_loopback_http_allowed();

    // Tampered SHA-256.
    let archive = build_tar_gz(&[("claude-agent-acp", b"tampered", 0o755)]);
    let url = serve_bytes_once(archive).await;
    let bad_hash = AdapterArtifact::new(
        "claude-agent-acp",
        "0.115.0",
        url,
        "0".repeat(64),
        ArchiveFormat::TarGz,
        "claude-agent-acp",
        "@agentclientprotocol/claude-agent-acp@0.115.0",
    );
    let err = mgr.download_and_install(&bad_hash).await.unwrap_err();
    assert!(
        matches!(err, HarnessError::AdapterVerification(_)),
        "{err:?}"
    );

    // Matching SHA-256, but archive contains path traversal `../escape`.
    let evil = build_tar_gz(&[("../escape", b"evil", 0o755)]);
    let evil_hash = sha256_hex(&evil);
    let evil_url = serve_bytes_once(evil).await;
    let evil_art = AdapterArtifact::new(
        "claude-agent-acp",
        "0.115.0",
        evil_url,
        evil_hash,
        ArchiveFormat::TarGz,
        "claude-agent-acp",
        "@agentclientprotocol/claude-agent-acp@0.115.0",
    );
    let err2 = mgr.download_and_install(&evil_art).await.unwrap_err();
    assert!(
        matches!(err2, HarnessError::AdapterVerification(_)),
        "{err2:?}"
    );
}

#[tokio::test]
async fn confirmation_decline_falls_back_to_npx_and_override_wins() {
    let data = tempfile::tempdir().unwrap();
    let mgr = AdapterManager::new(data.path().to_path_buf()).unwrap();
    let artifact = AdapterArtifact::new(
        "claude-agent-acp",
        "0.115.0",
        "https://example.invalid/adapter.tar.gz",
        "a".repeat(64),
        ArchiveFormat::TarGz,
        "claude-agent-acp",
        "@agentclientprotocol/claude-agent-acp@0.115.0",
    );
    let confirm_deny_all = Arc::new(FixedConfirm {
        allow: false,
        allow_npx: false,
        calls: AtomicUsize::new(0),
    });

    let cfg = HarnessesConfig::default().resolve(HarnessKind::Claude);
    let (npx_name, script) = if cfg!(windows) {
        ("fake-npx.cmd", "@echo off\r\n")
    } else {
        ("fake-npx", "#!/bin/sh\n")
    };
    let fake_npx = data.path().join(npx_name);
    std::fs::write(&fake_npx, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_npx, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Declining download WITHOUT explicit npx confirmation must NOT fall back to npx.
    let declined = mgr
        .resolve(
            &cfg,
            Some(&artifact),
            confirm_deny_all.as_ref(),
            Some(fake_npx.clone()),
        )
        .await;
    assert!(matches!(declined, Err(HarnessError::AdapterUnavailable(_))));

    // Explicit npx confirmation allows npx fallback.
    let confirm_npx = Arc::new(FixedConfirm {
        allow: false,
        allow_npx: true,
        calls: AtomicUsize::new(0),
    });
    let res = mgr
        .resolve(
            &cfg,
            Some(&artifact),
            confirm_npx.as_ref(),
            Some(fake_npx.clone()),
        )
        .await
        .unwrap();
    assert_eq!(res.source(), AdapterSource::NpxFallback);
    assert_eq!(
        res.args(),
        &["-y", "@agentclientprotocol/claude-agent-acp@0.115.0"]
    );

    // Explicit adapterPath override takes precedence without prompting.
    let mut harnesses = HarnessesConfig::default();
    harnesses.set_override(
        "claude",
        HarnessOverride {
            adapter_path: Some(fake_npx.clone()),
            ..Default::default()
        },
    );
    let before_calls = confirm_npx.calls.load(Ordering::SeqCst);
    let res_override = mgr
        .resolve(
            &harnesses.resolve(HarnessKind::Claude),
            Some(&artifact),
            confirm_npx.as_ref(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(res_override.source(), AdapterSource::UserOverride);
    assert_eq!(
        res_override.program(),
        std::fs::canonicalize(&fake_npx).unwrap().as_path()
    );
    assert_eq!(confirm_npx.calls.load(Ordering::SeqCst), before_calls);
}

fn build_stored_zip(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for (name, data, unix_mode) in entries {
        let local_offset = out.len() as u32;
        let name_bytes = name.as_bytes();
        // Local file header
        out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // stored
        out.extend_from_slice(&0u16.to_le_bytes()); // time
        out.extend_from_slice(&0u16.to_le_bytes()); // date
        out.extend_from_slice(&0u32.to_le_bytes()); // crc
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory header
        cd.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
        cd.extend_from_slice(&[20, 3]); // version made by: Unix (3)
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&(unix_mode << 16).to_le_bytes());
        cd.extend_from_slice(&local_offset.to_le_bytes());
        cd.extend_from_slice(name_bytes);
    }
    let cd_offset = out.len() as u32;
    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);
    // EOCD
    out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[tokio::test]
async fn pure_rust_zip_installs_regular_and_rejects_symlinks_before_writing() {
    let data = tempfile::tempdir().unwrap();
    let mgr = AdapterManager::new(data.path().to_path_buf())
        .unwrap()
        .with_loopback_http_allowed();

    // Valid stored zip installs cleanly.
    let good_zip = build_stored_zip(&[("claude-agent-acp", b"#!/bin/sh\necho zip-ok\n", 0o100755)]);
    let good_hash = sha256_hex(&good_zip);
    let good_url = serve_bytes_once(good_zip).await;
    let good_art = AdapterArtifact::new(
        "claude-agent-acp",
        "0.115.0",
        good_url,
        good_hash,
        ArchiveFormat::Zip,
        "claude-agent-acp",
        "@agentclientprotocol/claude-agent-acp@0.115.0",
    );
    let bin = mgr.download_and_install(&good_art).await.unwrap();
    assert!(bin.is_file());

    // Malicious zip containing Unix symlink (0o120777) followed by write through symlink is rejected.
    let evil_zip = build_stored_zip(&[("sub", b"/tmp", 0o120777), ("sub/pwn", b"bad", 0o100644)]);
    let evil_hash = sha256_hex(&evil_zip);
    let evil_url = serve_bytes_once(evil_zip).await;
    let evil_art = AdapterArtifact::new(
        "claude-agent-acp",
        "0.115.1",
        evil_url,
        evil_hash,
        ArchiveFormat::Zip,
        "claude-agent-acp",
        "@agentclientprotocol/claude-agent-acp@0.115.0",
    );
    let err = mgr.download_and_install(&evil_art).await.unwrap_err();
    assert!(
        matches!(err, HarnessError::AdapterVerification(_)),
        "{err:?}"
    );
}
