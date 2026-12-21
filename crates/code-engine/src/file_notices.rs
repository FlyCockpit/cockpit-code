//! Bounded read-time text, separate from stale-write revision hashes.
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
const TOTAL: usize = 4 * 1024 * 1024;
const FILE: usize = 256 * 1024;
const ENTRIES: usize = 256;
const DIFF: usize = 2000;
/// What the agent saw of files, by the name it used: each text with the real
/// file it is the text of, so a notice only ever compares one file with itself.
///
/// Only [`ReadMemory::remember`] (the agent read or wrote those bytes) and
/// [`ReadMemory::remember_shown`] (the guidance loader showed them) say which
/// file a name stands for. Automatic re-reads use [`ReadMemory::advance`],
/// which never makes a name stand for a file the agent did not see.
#[derive(Clone, Default)]
pub(crate) struct ReadMemory {
    texts: BTreeMap<PathBuf, (u64, PathBuf, String)>,
    clock: u64,
    bytes: usize,
}
impl ReadMemory {
    /// The agent read or wrote `bytes` as `path`: remembered, with the real
    /// file, when a guarded open of it ([`guarded`]) holds exactly them now
    /// and leads into no credential store the name is not already one of.
    pub fn remember(&mut self, path: &Path, bytes: &[u8]) {
        self.forget(path);
        if crate::sensitive_paths::credential_file(path) {
            return;
        }
        if let Some((real, text)) = guarded(path, bytes)
            && !credential(&real)
        {
            self.store(path, real, text);
        }
    }
    /// An automatic re-read of `path` found `bytes`: kept while it is still the
    /// file the agent saw, or a name that now leads straight to a file with no
    /// link on the way and no credential store; otherwise forgotten, so no
    /// later notice compares anything with it until the agent reads it again.
    pub fn advance(&mut self, path: &Path, bytes: &[u8]) {
        let seen = self.texts.get(path).map(|(_, real, _)| real.clone());
        self.forget(path);
        if crate::sensitive_paths::credential_file(path) {
            return;
        }
        if let Some((real, text)) = guarded(path, bytes)
            && !credential(&real)
            && (seen.as_ref() == Some(&real) || real == path)
        {
            self.store(path, real, text);
        }
    }
    /// The guidance loader showed `text` of the AGENTS.md at `path`; its
    /// notices compare with what the loader shows next ([`Self::notice_against`]),
    /// authorized by the loader rather than by which file it is. It stands for
    /// no file, so [`Self::notice`] never diffs it.
    pub fn remember_shown(&mut self, path: &Path, text: &str) {
        self.forget(path);
        if text.len() <= FILE {
            self.store(path, PathBuf::new(), text.to_owned());
        }
    }
    fn store(&mut self, path: &Path, real: PathBuf, text: String) {
        while self.bytes + text.len() > TOTAL || self.texts.len() >= ENTRIES {
            let Some(path) = self
                .texts
                .iter()
                .min_by_key(|(_, (time, _, _))| time)
                .map(|(p, _)| p.clone())
            else {
                break;
            };
            self.bytes -= self.texts.remove(&path).unwrap().2.len();
        }
        self.clock += 1;
        self.bytes += text.len();
        self.texts.insert(path.into(), (self.clock, real, text));
    }
    pub fn forget(&mut self, path: &Path) {
        if let Some((_, _, old)) = self.texts.remove(path) {
            self.bytes -= old.len();
        }
    }
    pub fn text(&self, path: &Path) -> Option<&str> {
        self.texts.get(path).map(|(_, _, text)| text.as_str())
    }
    pub fn paths(&self) -> Vec<PathBuf> {
        self.texts.keys().cloned().collect()
    }
    /// That `path` changed, as a diff against its text now while it is still
    /// the same real file, guarded as when it was remembered.
    pub fn notice(&self, path: &Path) -> String {
        // Never quote a credential-shaped file: reading it again asks.
        if crate::sensitive_paths::credential_file(path) {
            return format!(
                "{} changed; it is credential-shaped, so no diff is shown. Reading it asks for approval.",
                path.display()
            );
        }
        let now = self.texts.get(path).and_then(|(_, real, _)| {
            current(path)
                .filter(|(now, _)| now == real && !real.as_os_str().is_empty())
                .map(|(_, text)| text)
        });
        self.notice_against(path, now.as_deref())
    }
    /// That `path` changed, as a diff from what was remembered to `new`, the
    /// text that may be shown of it now; without one, no diff.
    pub fn notice_against(&self, path: &Path, new: Option<&str>) -> String {
        let fallback = || {
            format!(
                "{} changed; re-read it (diff unavailable or larger than 2,000 characters).",
                path.display()
            )
        };
        let (Some((_, _, old)), Some(new)) = (self.texts.get(path), new) else {
            return fallback();
        };
        if old == new {
            return String::new();
        }
        let diff = similar::TextDiff::configure()
            .algorithm(similar::Algorithm::RawMyers)
            .diff_lines(old.as_str(), new)
            .unified_diff()
            .context_radius(2)
            .to_string();
        if diff.chars().count() > DIFF {
            fallback()
        } else {
            format!("{} changed:\n{diff}", path.display())
        }
    }
}

/// Where `path` really is and its text, read as the name itself is (not a
/// link there): a regular file with one hard link that is no kernel view.
fn current(path: &Path) -> Option<(PathBuf, String)> {
    let file = crate::file_text::open_nofollow(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > FILE as u64 {
        return None;
    }
    #[cfg(unix)]
    let links = std::os::unix::fs::MetadataExt::nlink(&meta);
    #[cfg(windows)]
    let links = u64::from(crate::windows_fs::hard_links(&file).ok()?);
    let real = crate::paths::opened_path(&file)?;
    #[cfg(unix)]
    let kernel = crate::sensitive_paths::kernel(&real);
    #[cfg(windows)]
    let kernel = false;
    if links != 1 || kernel {
        return None;
    }
    let text = crate::file_text::read_opened(file, FILE).ok()?;
    Some((real, text))
}

/// [`current`], when it holds exactly `bytes`: what a caller read is what is
/// remembered, never bytes it read some other way.
fn guarded(path: &Path, bytes: &[u8]) -> Option<(PathBuf, String)> {
    current(path).filter(|(_, text)| text.as_bytes() == bytes)
}

fn credential(path: &Path) -> bool {
    crate::sensitive_paths::credential_path(path)
}

#[cfg(test)]
mod tests {
    use super::ReadMemory;

    #[cfg(unix)]
    #[test]
    fn file_notices_refuse_fifo_and_devices_promptly_and_keep_regular_files() {
        use std::os::unix::{ffi::OsStrExt, fs::symlink};
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo");
        let cpath = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        let device = dir.path().join("device");
        symlink("/dev/zero", &device).unwrap();
        for path in [fifo, device] {
            let mut memory = ReadMemory::default();
            memory.remember(&path, b"old");
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(memory.notice(&path));
            });
            let notice = rx
                .recv_timeout(std::time::Duration::from_secs(1))
                .expect("notice blocked on a special file");
            assert!(notice.contains("diff unavailable"));
        }
        let path = dir.path().join("regular");
        let mut memory = ReadMemory::default();
        std::fs::write(&path, "same\n").unwrap();
        memory.remember(&path, b"same\n");
        assert_eq!(memory.notice(&path), "");
        std::fs::write(&path, "changed\n").unwrap();
        assert!(memory.notice(&path).contains("-same\n+changed\n"));
    }

    #[test]
    fn moved_blocks_keep_the_shortest_diff_and_original_tie_breaking() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let mut memory = ReadMemory::default();
        std::fs::write(&path, "a\nb\nc\nd\n").unwrap();
        memory.remember(&path, b"a\nb\nc\nd\n");
        std::fs::write(&path, "c\nd\na\nb\n").unwrap();
        assert_eq!(
            memory.notice(&path),
            format!(
                "{} changed:\n@@ -1,4 +1,4 @@\n+c\n+d\n a\n b\n-c\n-d\n",
                path.display()
            )
        );
    }

    #[test]
    fn changed_file_notice_keeps_expected_myers_unified_diff() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let mut memory = ReadMemory::default();
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        memory.remember(&path, b"one\ntwo\nthree\n");
        std::fs::write(&path, "one\nchanged\nthree\n").unwrap();
        assert_eq!(
            memory.notice(&path),
            format!(
                "{} changed:\n@@ -1,3 +1,3 @@\n one\n-two\n+changed\n three\n",
                path.display()
            )
        );
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        assert_eq!(memory.notice(&path), "");
    }

    /// A notice shows only text of the one real file it remembered, read
    /// without a link, whatever the agent's tools read through one: a
    /// directory swapped for a link into a credential store, a credential-named
    /// path led elsewhere, or a second hard link never reaches a diff, and
    /// restoring the file afterwards shows nothing of what was there between.
    #[cfg(unix)]
    #[test]
    fn notices_compare_only_the_real_file_remembered() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let top = crate::paths::existing(temp.path()).unwrap();
        let write = |path: std::path::PathBuf, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(top.join("home/.docker/config.json"), "DOCKER-SECRET\n");
        write(top.join("repo/docs/config.json"), "public\n");
        write(top.join("repo/secrets/.env"), "MINE=1\n");
        write(top.join("other/.env"), "OTHER-SECRET\n");
        let path = top.join("repo/docs/config.json");
        let mut memory = ReadMemory::default();
        memory.remember(&path, b"public\n");
        assert_eq!(memory.text(&path), Some("public\n"));

        // `docs` becomes a link into a credential store (a checkout).
        std::fs::rename(top.join("repo/docs"), top.join("repo/docs.real")).unwrap();
        symlink(top.join("home/.docker"), top.join("repo/docs")).unwrap();
        assert!(!memory.notice(&path).contains("DOCKER-SECRET"));
        // What a tool read through it is not remembered either.
        let read = std::fs::read(&path).unwrap();
        memory.remember(&path, &read);
        assert_eq!(memory.text(&path), None);
        // Restored, nothing of the store shows on either side.
        std::fs::remove_file(top.join("repo/docs")).unwrap();
        std::fs::rename(top.join("repo/docs.real"), top.join("repo/docs")).unwrap();
        assert!(!memory.notice(&path).contains("DOCKER-SECRET"));

        // A credential-named path is never remembered or quoted in notices.
        let env = top.join("repo/secrets/.env");
        memory.remember(&env, b"MINE=1\n");
        assert_eq!(memory.text(&env), None);
        std::fs::rename(top.join("repo/secrets"), top.join("repo/secrets.real")).unwrap();
        symlink(top.join("other"), top.join("repo/secrets")).unwrap();
        let env_notice = memory.notice(&env);
        assert!(!env_notice.contains("OTHER-SECRET") && env_notice.contains("credential-shaped"));

        // A second hard link.
        memory.remember(&path, b"public\n");
        std::fs::remove_file(&path).unwrap();
        std::fs::hard_link(top.join("home/.docker/config.json"), &path).unwrap();
        assert!(!memory.notice(&path).contains("DOCKER-SECRET"));
        memory.remember(&path, b"DOCKER-SECRET\n");
        assert_eq!(memory.text(&path), None);
    }

    /// An automatic re-read never makes a name stand for a file the agent did
    /// not see: after a redirect, later changes there show nothing, for a
    /// credential-named name too; a name that leads straight to a plain file
    /// again is taken back.
    #[cfg(unix)]
    #[test]
    fn automatic_rereads_never_take_another_file() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let top = crate::paths::existing(temp.path()).unwrap();
        for (path, text) in [
            ("repo/secrets/.env", "MINE=1\n"),
            ("repo/docs/a.md", "a\n"),
            ("other/.env", "OTHER-SECRET\n"),
            ("outside/a.md", "OUTSIDE\n"),
        ] {
            std::fs::create_dir_all(top.join(path).parent().unwrap()).unwrap();
            std::fs::write(top.join(path), text).unwrap();
        }
        let mut memory = ReadMemory::default();
        let env = top.join("repo/secrets/.env");
        let doc = top.join("repo/docs/a.md");
        memory.remember(&env, b"MINE=1\n");
        memory.remember(&doc, b"a\n");
        for (dir, to) in [("secrets", "other"), ("docs", "outside")] {
            std::fs::rename(
                top.join("repo").join(dir),
                top.join("repo").join(format!("{dir}.real")),
            )
            .unwrap();
            symlink(top.join(to), top.join("repo").join(dir)).unwrap();
        }
        for (path, now, next) in [
            (&env, "OTHER-SECRET\n", "OTHER-SECRET-2\n"),
            (&doc, "OUTSIDE\n", "OUTSIDE-2\n"),
        ] {
            memory.advance(path, now.as_bytes());
            assert_eq!(memory.text(path), None, "{}", path.display());
            std::fs::write(path, next).unwrap();
            let notice = memory.notice(path);
            assert!(
                !notice.contains("OTHER") && !notice.contains("OUTSIDE"),
                "{notice}"
            );
        }
        // A first automatic read (a watched directory's baseline, also one
        // restored on resume) binds no file through a link, and no credential
        // store at all.
        let mut fresh = ReadMemory::default();
        fresh.advance(&env, b"OTHER-SECRET-2\n");
        assert_eq!(fresh.text(&env), None);
        let plain_env = top.join("other/.env");
        fresh.advance(&plain_env, b"OTHER-SECRET-2\n");
        assert_eq!(fresh.text(&plain_env), None);
        let plain = top.join("outside/a.md");
        fresh.advance(&plain, b"OUTSIDE-2\n");
        assert_eq!(fresh.text(&plain), Some("OUTSIDE-2\n"));
        // What the guidance loader showed stands for no file: never diffed
        // by a notice, only against what the loader shows next.
        fresh.remember_shown(&plain, "OUTSIDE-2\n");
        std::fs::write(&plain, "OUTSIDE-3\n").unwrap();
        assert!(!fresh.notice(&plain).contains("OUTSIDE"));
        assert!(
            fresh
                .notice_against(&plain, Some("OUTSIDE-3\n"))
                .contains("+OUTSIDE-3")
        );
        // Restored: straight to a plain file again.
        std::fs::remove_file(top.join("repo/docs")).unwrap();
        std::fs::rename(top.join("repo/docs.real"), top.join("repo/docs")).unwrap();
        memory.advance(&doc, b"a\n");
        std::fs::write(&doc, "a\nb\n").unwrap();
        assert!(memory.notice(&doc).contains("+b"));
    }
}
