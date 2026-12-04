use code_config::{AuthKind, ConfigStore, CredentialStoreKind, Directories};
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

struct ConfigDir(PathBuf);
impl ConfigDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "code-config-login-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(path.join("providers")).unwrap();
        Self(path)
    }
    fn dirs(&self) -> Directories {
        Directories {
            config: self.0.clone(),
            data: self.0.join("data"),
            cache: self.0.join("cache"),
        }
    }
    fn write(&self, value: &Value) {
        fs::write(
            self.0.join("providers/custom.json"),
            serde_json::to_vec(value).unwrap(),
        )
        .unwrap();
    }
    fn load(&self, value: &Value) -> ConfigStore {
        self.write(value);
        ConfigStore::load(self.dirs()).unwrap()
    }
}
impl Drop for ConfigDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn provider(base: &str, origin: &str) -> Value {
    json!({"type": "openai-chat", "baseUrl": base, "auth": {"type": "wsmp", "origin": origin, "store": "file"}})
}

#[test]
fn login_resolves_file_id_and_data_directory_on_every_refresh() {
    let dir = ConfigDir::new();
    let mut store = dir.load(&provider("https://wsmp.invalid/v1", "https://wsmp.invalid"));
    for step in 0..4 {
        let login = store.provider("custom").unwrap().login().unwrap();
        assert_eq!(login.provider_id(), "custom");
        assert_eq!(login.data_dir(), dir.dirs().data);
        assert_eq!(login.origin(), "https://wsmp.invalid");
        assert_eq!(login.kind(), AuthKind::Wsmp);
        assert_eq!(login.store(), CredentialStoreKind::File);
        let serialized = serde_json::to_value(store.provider("custom").unwrap()).unwrap();
        assert!(serialized.get("resolvedLogin").is_none());
        match step {
            0 => store
                .refresh_discovery_provider("custom", false, &|| false)
                .unwrap(),
            1 => store.refresh_discovery("custom").unwrap(),
            2 => {
                fs::write(dir.0.join("config.json"), "{}").unwrap();
                assert!(store.reload_if_changed().unwrap());
            }
            _ => {}
        }
    }
}

#[test]
fn login_reference_outlives_provider_snapshot() {
    let dir = ConfigDir::new();
    let login = {
        let store = dir.load(&provider("https://wsmp.invalid/v1", "https://wsmp.invalid"));
        store.provider("custom").unwrap().login().unwrap()
    };
    assert_eq!(login.provider_id(), "custom");
    assert_eq!(login.data_dir(), dir.dirs().data);
    assert_eq!(login.origin(), "https://wsmp.invalid");
}

#[test]
fn login_auth_requires_http_and_owns_authorization_header() {
    let dir = ConfigDir::new();
    for kind in ["command", "openai-chat"] {
        let mut value = provider("https://wsmp.invalid/v1", "https://wsmp.invalid");
        if kind == "command" {
            value["type"] = json!(kind);
        } else {
            value["models"] = json!({"m": {"type": "command"}});
        }
        let store = dir.load(&value);
        assert!(store.provider("custom").is_none());
        assert!(store.errors()[0].contains("auth requires an HTTP provider type"));
    }
    for name in ["Authorization", "authorization", "AUTHORIZATION"] {
        let mut value = provider("https://wsmp.invalid/v1", "https://wsmp.invalid");
        value["headers"] = json!({name: "private-header-value"});
        let store = dir.load(&value);
        assert!(
            store.errors()[0]
                .contains("remove the Authorization header: the wsmp login supplies it")
        );
        assert!(!store.errors()[0].contains("private-header-value"));
    }
}

#[test]
fn login_base_url_stays_on_exact_origin() {
    let dir = ConfigDir::new();
    for (base, origin) in [
        ("https://wsmp.invalid/v1", "https://wsmp.invalid"),
        ("HTTPS://WSMP.INVALID:443/v1", "https://wsmp.invalid"),
        ("https://wsmp.invalid:8443", "https://wsmp.invalid:8443"),
        ("http://[::1]:8000/v1", "http://[::1]:8000"),
    ] {
        let store = dir.load(&provider(base, origin));
        assert!(store.errors().is_empty(), "{:?}", store.errors());
        assert!(store.provider("custom").unwrap().login().is_some());
    }
    for (base, origin) in [
        (
            "https://wsmp.invalid.attacker.invalid/v1",
            "https://wsmp.invalid",
        ),
        ("https://wsmp.invalid:8443/v1", "https://wsmp.invalid"),
        ("http://wsmp.invalid/v1", "https://wsmp.invalid"),
        (
            "https://wsmp.invalid@attacker.invalid/v1",
            "https://wsmp.invalid",
        ),
        (
            "https://wsmp.invalid\\attacker.invalid/v1",
            "https://wsmp.invalid",
        ),
        ("https://wsmp.invalid/v1", "https://wsmp.invalid/path"),
        ("https://wsmp.invalid/v1", "https://wsmp.invalid?query"),
        ("https://wsmp.invalid/v1", "https://wsmp.invalid/"),
        ("https://private-origin.invalid/v1", "invalid-origin"),
    ] {
        let store = dir.load(&provider(base, origin));
        assert!(store.provider("custom").is_none());
        assert!(store.errors()[0].contains("baseUrl must be on exactly auth.origin"));
        assert!(!store.errors()[0].contains("private-origin"));
    }
    let store = dir.load(&json!({"type":"openai-chat", "baseUrl":"https://other.invalid/v1"}));
    assert!(store.provider("custom").unwrap().login().is_none());
}

#[test]
fn login_origin_requires_canonical_https_or_exact_loopback() {
    let dir = ConfigDir::new();
    for origin in [
        "https://WSMP.invalid",
        "HTTPS://wsmp.invalid",
        "https://wsmp.invalid:443",
        "http://wsmp.invalid",
        "http://127.1",
        "http://127.0.0.2",
        "https://[0:0:0:0:0:0:0:1]",
        "https://127.1",
        "https://xn--",
        "https://[::ffff:192.0.2.128]",
    ] {
        let store = dir.load(&provider(&format!("{origin}/v1"), origin));
        assert!(store.provider("custom").is_none(), "{origin}");
    }
    for origin in [
        "https://wsmp.invalid",
        "http://localhost",
        "http://127.0.0.1:8080",
        "http://[::1]",
        "https://[::ffff:c000:280]",
        "https://xn--bcher-kva.example",
    ] {
        let store = dir.load(&provider(&format!("{origin}/v1"), origin));
        assert!(store.errors().is_empty(), "{origin}");
    }
}

#[test]
fn login_rejects_host_header_without_disclosing_value() {
    let dir = ConfigDir::new();
    for name in ["Host", "host", "HOST", "hOsT"] {
        let mut value = provider("https://wsmp.invalid/v1", "https://wsmp.invalid");
        value["headers"] = json!({name: "private-host-value"});
        let store = dir.load(&value);
        assert!(store.provider("custom").is_none());
        assert!(store.errors()[0].contains("remove the Host header"));
        assert!(!store.errors()[0].contains("private-host-value"));
    }
}
