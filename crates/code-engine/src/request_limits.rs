//! What providers were seen to reject, so that the next request, also of a later session,
//! stays below it. Kept in the cache directory until the provider's file changes.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf, sync::Mutex, time::UNIX_EPOCH};

#[derive(Clone, Serialize, Deserialize)]
struct Limit {
    model: String,
    /// The provider's file when the limit was learned.
    config: String,
    bytes: u64,
}
pub(crate) struct RequestLimits {
    providers: PathBuf,
    cache: PathBuf,
    known: Mutex<BTreeMap<String, Limit>>,
}
impl RequestLimits {
    pub fn new(directories: &code_config::Directories) -> Self {
        Self {
            providers: directories.config.join("providers"),
            cache: directories.cache.join("request-limits"),
            known: Mutex::default(),
        }
    }
    /// Bytes a request to `model` may have; without a limit until one is rejected.
    pub fn get(&self, model: &str) -> u64 {
        let config = self.revision(model);
        let mut known = self.known.lock().unwrap();
        if let Some(limit) = known.get(model).filter(|limit| limit.config == config) {
            return limit.bytes;
        }
        let limit = self.load(model, &config).unwrap_or(Limit {
            model: model.into(),
            config,
            bytes: u64::MAX,
        });
        let bytes = limit.bytes;
        known.insert(model.into(), limit);
        bytes
    }
    /// `model` rejected `sent` bytes at `revision`: later requests stay below that.
    pub fn rejected(&self, model: &str, sent: u64, revision: &str) {
        let config = self.revision(model);
        if config != revision {
            return;
        }
        let mut known = self.known.lock().unwrap();
        // Held until the limit is saved, where other processes can see it.
        let _lock = self.lock();
        let mut bytes = sent / 4 * 3;
        // Another process may have learned a lower one meanwhile.
        for limit in [known.get(model).cloned(), self.load(model, &config)]
            .into_iter()
            .flatten()
            .filter(|limit| limit.config == config)
        {
            bytes = bytes.min(limit.bytes);
        }
        let limit = Limit {
            model: model.into(),
            config,
            bytes,
        };
        // Without a cache it still holds for this process.
        let _ = self.save(&limit);
        known.insert(model.into(), limit);
    }
    fn lock(&self) -> Option<std::fs::File> {
        std::fs::create_dir_all(&self.cache).ok()?;
        let file = std::fs::File::create(self.cache.join(".lock")).ok()?;
        file.lock().ok()?;
        Some(file)
    }
    /// Identifies the state of the provider's file, without reading its contents.
    pub fn revision(&self, model: &str) -> String {
        let provider = model
            .split_once('/')
            .map_or(model, |(provider, _)| provider);
        let path = self.providers.join(format!("{provider}.json"));
        let Ok(metadata) = std::fs::metadata(path) else {
            return String::new();
        };
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .unwrap_or_default();
        format!("{}:{}", modified.as_nanos(), metadata.len())
    }
    fn path(&self, model: &str) -> PathBuf {
        let name = crate::context::digest(model.as_bytes());
        self.cache.join(format!("{name}.json"))
    }
    fn load(&self, model: &str, config: &str) -> Option<Limit> {
        let bytes = std::fs::read(self.path(model)).ok()?;
        let limit: Limit = serde_json::from_slice(&bytes).ok()?;
        (limit.model == model && limit.config == config).then_some(limit)
    }
    fn save(&self, limit: &Limit) -> std::io::Result<()> {
        use std::io::Write;
        let path = self.path(&limit.model);
        let mut file = tempfile::NamedTempFile::new_in(&self.cache)?;
        serde_json::to_writer(&mut file, limit)?;
        file.flush()?;
        file.persist(path).map_err(|error| error.error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_lasts_until_its_provider_changes() {
        let temp = tempfile::tempdir().unwrap();
        let directories = code_config::Directories {
            config: temp.path().join("config"),
            data: temp.path().join("data"),
            cache: temp.path().join("cache"),
        };
        std::fs::create_dir_all(directories.config.join("providers")).unwrap();
        let file = directories.config.join("providers/p.json");
        std::fs::write(&file, "{}").unwrap();
        let limits = RequestLimits::new(&directories);
        let revision = limits.revision("p/org/m");
        assert_eq!(limits.get("p/org/m"), u64::MAX);
        limits.rejected("p/org/m", 4000, &revision);
        limits.rejected("p/org/m", 8000, &revision);
        assert_eq!(limits.get("p/org/m"), 3000);
        assert_eq!(limits.get("p/other"), u64::MAX);
        // Another process: it lowers the limit, and neither raises it again.
        let later = RequestLimits::new(&directories);
        assert_eq!(later.get("p/org/m"), 3000);
        later.rejected("p/org/m", 2000, &revision);
        limits.rejected("p/org/m", 3600, &revision);
        assert_eq!(limits.get("p/org/m"), 1500);
        std::fs::write(&file, "{ }").unwrap();
        // A request from before the change.
        limits.rejected("p/org/m", 400, &revision);
        for limits in [limits, later, RequestLimits::new(&directories)] {
            assert_eq!(limits.get("p/org/m"), u64::MAX);
        }
    }
}
