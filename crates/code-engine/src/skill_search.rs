//! Ranked discovery over the frozen skill catalog.
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Skill {
    #[serde(default)]
    pub disable_model_invocation: bool,
    #[serde(default)]
    pub shadows_global: bool,
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub scope: String,
}

pub(crate) struct SkillIndex {
    skills: Vec<Skill>,
    pins: BTreeMap<PathBuf, FilePin>,
    postings: BTreeMap<String, Vec<(usize, u8)>>,
    lower_names: Vec<String>,
    lower_name_descs: Vec<String>,
    idf: BTreeMap<String, f64>,
}
fn tokens(text: &str) -> BTreeSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| s.chars().count() >= 2)
        .map(str::to_owned)
        .collect()
}
pub(crate) fn selector_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(b))
}
/// Project opens stay anchored to the directory captured at index creation.
struct ProjectRoot {
    #[cfg(not(unix))]
    path: PathBuf,
    directory: File,
}
impl ProjectRoot {
    fn capture(root: &Path, cwd: &Path) -> std::io::Result<Self> {
        let path = crate::paths::existing(root)?;
        let cwd = crate::paths::existing(cwd)?;
        if !path.starts_with(&cwd) {
            return Err(std::io::Error::other("skill root resolves outside project"));
        }
        #[cfg(unix)]
        let directory = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
                .open(&cwd)?
        };
        #[cfg(windows)]
        let directory = crate::windows_fs::open_directory(&cwd)?;
        let anchor = Self {
            #[cfg(not(unix))]
            path: cwd.clone(),
            directory,
        };
        let directory = anchor.open_components(
            path.strip_prefix(&cwd).map_err(std::io::Error::other)?,
            true,
        )?;
        Ok(Self {
            #[cfg(not(unix))]
            path,
            directory,
        })
    }
    fn open(&self, relative: &Path) -> std::io::Result<File> {
        self.open_components(relative, false)
    }
    fn open_components(&self, relative: &Path, directory_last: bool) -> std::io::Result<File> {
        #[cfg(unix)]
        {
            use std::os::{
                fd::{AsRawFd, FromRawFd},
                unix::ffi::OsStrExt,
            };
            let mut directory = self.directory.try_clone()?;
            let mut components = relative.components().peekable();
            while let Some(component) = components.next() {
                let std::path::Component::Normal(name) = component else {
                    return Err(std::io::Error::other("invalid skill path component"));
                };
                let name = std::ffi::CString::new(name.as_bytes())?;
                let flags = libc::O_RDONLY
                    | libc::O_CLOEXEC
                    | libc::O_NOFOLLOW
                    | if directory_last || components.peek().is_some() {
                        libc::O_DIRECTORY
                    } else {
                        libc::O_NONBLOCK
                    };
                // SAFETY: directory and name remain live through openat; a successful
                // return transfers a new descriptor to File exactly once.
                let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
                if fd < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                directory = unsafe { File::from_raw_fd(fd) };
            }
            Ok(directory)
        }
        #[cfg(windows)]
        {
            if relative.as_os_str().is_empty() {
                return self.directory.try_clone();
            }
            let original_root = crate::windows_fs::identity(&self.directory)?;
            if crate::windows_fs::identity(&crate::windows_fs::open_directory(&self.path)?)?
                != original_root
            {
                return Err(std::io::Error::other("project skill root changed"));
            }
            let mut path = self.path.clone();
            let mut components = relative.components().peekable();
            let mut opened = self.directory.try_clone()?;
            while let Some(part) = components.next() {
                let std::path::Component::Normal(part) = part else {
                    return Err(std::io::Error::other("invalid skill path component"));
                };
                path.push(part);
                opened = if directory_last || components.peek().is_some() {
                    crate::windows_fs::open_directory(&path)?
                } else {
                    crate::file_text::open_nofollow(&path)?
                };
                if crate::paths::opened_path(&opened).as_ref() != Some(&path) {
                    return Err(std::io::Error::other("project skill left its directory"));
                }
            }
            if crate::windows_fs::identity(&crate::windows_fs::open_directory(&self.path)?)?
                != original_root
            {
                return Err(std::io::Error::other("project skill root changed"));
            }
            Ok(opened)
        }
    }
}
struct FilePin {
    path: PathBuf,
    project: Option<Arc<ProjectRoot>>,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(windows)]
    identity: (u64, u128),
}
impl FilePin {
    fn capture(skill: &Skill, project: Option<Arc<ProjectRoot>>) -> std::io::Result<Self> {
        Self::capture_with(skill, project, || {})
    }
    // Hook allows a deterministic component swap between resolution and open.
    fn capture_with(
        skill: &Skill,
        project: Option<Arc<ProjectRoot>>,
        resolved: impl FnOnce(),
    ) -> std::io::Result<Self> {
        let path = if project.is_some() {
            let original_root = skill
                .path
                .parent()
                .and_then(Path::parent)
                .ok_or_else(|| std::io::Error::other("invalid skill path"))?;
            skill
                .path
                .strip_prefix(original_root)
                .map_err(std::io::Error::other)?
                .to_path_buf()
        } else {
            crate::paths::existing(&skill.path)?
        };
        resolved();
        let file = if let Some(root) = &project {
            root.open(&path)?
        } else {
            // Global skills deliberately follow links, including stow directories.
            crate::file_text::open(&skill.path)?
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(std::io::Error::other("skill must be a regular file"));
        }
        if project.is_none() && crate::paths::existing(&skill.path)? != path {
            return Err(std::io::Error::other("skill changed during indexing"));
        }
        Ok(Self {
            path,
            project,
            #[cfg(unix)]
            identity: {
                use std::os::unix::fs::MetadataExt;
                (metadata.dev(), metadata.ino())
            },
            #[cfg(windows)]
            identity: crate::windows_fs::identity(&file)?,
        })
    }
    fn read(&self) -> std::io::Result<String> {
        let file = if let Some(root) = &self.project {
            root.open(&self.path)?
        } else {
            crate::file_text::open(&self.path)?
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let opened = file.metadata()?;
            if (opened.dev(), opened.ino()) != self.identity {
                return Err(std::io::Error::other("skill changed since indexing"));
            }
        }
        #[cfg(windows)]
        if crate::windows_fs::identity(&file)? != self.identity {
            return Err(std::io::Error::other("skill changed since indexing"));
        }
        read_bounded(file)
    }
}
pub(crate) fn read_skill(path: &Path) -> std::io::Result<String> {
    read_bounded(crate::file_text::open(path)?)
}
fn read_bounded(file: File) -> std::io::Result<String> {
    crate::file_text::read_opened(file, 1024 * 1024).map_err(|error| {
        if error.kind() == std::io::ErrorKind::FileTooLarge {
            std::io::Error::other("skill exceeds 1 MiB")
        } else {
            error
        }
    })
}
fn body(raw: &str) -> String {
    let text = skill_body(raw);
    let mut end = text.len().min(16 * 1024);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].into()
}
/// The catalog and body readers accept only whole YAML boundary lines.
pub(crate) fn frontmatter_boundary(line: &str) -> bool {
    matches!(
        line.trim_end_matches('\n').trim_end_matches('\r'),
        "---" | "..."
    )
}
pub(crate) fn skill_body(raw: &str) -> &str {
    if let Some(front) = raw
        .strip_prefix("---\r\n")
        .or_else(|| raw.strip_prefix("---\n"))
    {
        let mut offset = raw.len() - front.len();
        for line in front.split_inclusive('\n') {
            offset += line.len();
            if frontmatter_boundary(line) {
                return raw[offset..].trim_start_matches(['\r', '\n']);
            }
        }
    }
    raw
}

#[cfg(test)]
thread_local! {
    /// How many query words this thread expanded and how many postings it scored.
    static WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

impl SkillIndex {
    #[cfg(test)]
    pub(crate) fn new(skills: &[Skill], cwd: &Path, home: Option<&Path>) -> Self {
        Self::new_guarded(skills, cwd, home, |_, read| Some(read())).0
    }
    /// Build a search index while guarding each skill file read atomically with
    /// `guard_read`. Any skill for which `guard_read` returns `None` is excluded from
    /// the index, pins, and term statistics, and the returned bool is `true`.
    pub(crate) fn new_guarded<F>(
        skills: &[Skill],
        cwd: &Path,
        home: Option<&Path>,
        mut guard_read: F,
    ) -> (Self, bool)
    where
        F: FnMut(
            &Path,
            &mut dyn FnMut() -> std::io::Result<String>,
        ) -> Option<std::io::Result<String>>,
    {
        let skills: Vec<_> = skills
            .iter()
            .filter(|s| !s.disable_model_invocation)
            .cloned()
            .collect();
        // Capture all roots before resolving skill paths, rather than recanonicalizing
        // a potentially replaced root on each read.
        let global =
            home.and_then(|home| crate::paths::existing(&home.join(".agents/skills")).ok());
        enum Root {
            Global,
            Project(Arc<ProjectRoot>),
            Unreadable,
        }
        let roots: BTreeMap<_, _> = skills
            .iter()
            .filter(|s| s.scope == "project")
            .filter_map(|s| Some(s.path.parent()?.parent()?.to_path_buf()))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|root| {
                let captured = match crate::paths::existing(&root) {
                    Ok(path) if global.as_ref() == Some(&path) => Root::Global,
                    Ok(path) => ProjectRoot::capture(&path, cwd)
                        .map(|root| Root::Project(Arc::new(root)))
                        .unwrap_or(Root::Unreadable),
                    Err(_) => Root::Unreadable,
                };
                (root, captured)
            })
            .collect();
        let mut pins: BTreeMap<_, _> = skills
            .iter()
            .filter_map(|skill| {
                let root_path = skill.path.parent().and_then(Path::parent)?;
                let project = if skill.scope == "project" {
                    match roots.get(root_path)? {
                        Root::Global => None,
                        Root::Project(root) => Some(root.clone()),
                        Root::Unreadable => return None,
                    }
                } else {
                    None
                };
                FilePin::capture(skill, project)
                    .ok()
                    .map(|pin| (skill.path.clone(), pin))
            })
            .collect();
        let mut frequency = BTreeMap::<String, usize>::new();
        let mut indexed_skills = Vec::with_capacity(skills.len());
        let mut postings = BTreeMap::<String, Vec<(usize, u8)>>::new();
        let mut lower_names = Vec::with_capacity(skills.len());
        let mut lower_name_descs = Vec::with_capacity(skills.len());
        let mut skipped_private = false;
        for skill in skills {
            let body_text = if let Some(pin) = pins.get(&skill.path) {
                let Some(res) = guard_read(&skill.path, &mut || pin.read()) else {
                    skipped_private = true;
                    pins.remove(&skill.path);
                    continue;
                };
                res.ok().map(|raw| body(&raw)).unwrap_or_default()
            } else {
                if guard_read(&skill.path, &mut || Ok(String::new())).is_none() {
                    skipped_private = true;
                    continue;
                }
                String::new()
            };
            let doc_id = indexed_skills.len();
            let mut skill_terms = BTreeMap::<String, u8>::new();
            for (text, weight) in [(&skill.name, 6), (&skill.description, 3), (&body_text, 1)] {
                for token in tokens(text) {
                    *skill_terms.entry(token).or_default() += weight;
                }
            }
            for (token, weight) in skill_terms {
                *frequency.entry(token.clone()).or_default() += 1;
                postings.entry(token).or_default().push((doc_id, weight));
            }
            let lower_name = skill.name.to_lowercase();
            let lower_name_desc = format!("{lower_name} {}", skill.description.to_lowercase());
            lower_names.push(lower_name);
            lower_name_descs.push(lower_name_desc);
            indexed_skills.push(skill);
        }
        let idf = frequency
            .into_iter()
            .map(|(term, count)| {
                (
                    term,
                    1.0 + ((indexed_skills.len() as f64 + 1.0) / (count as f64 + 1.0)).ln(),
                )
            })
            .collect();
        (
            Self {
                skills: indexed_skills,
                pins,
                postings,
                lower_names,
                lower_name_descs,
                idf,
            },
            skipped_private,
        )
    }
    pub(crate) fn read(&self, skill: &Skill) -> std::io::Result<String> {
        self.pins
            .get(&skill.path)
            .ok_or_else(|| std::io::Error::other("skill was not readable when indexed"))?
            .read()
    }
    // Expand once against the global vocabulary, never once per skill. Exact
    // lookups remain available even when a prefix has more than 64 completions.
    fn query_terms(&self, query: &BTreeSet<String>) -> Vec<Vec<(&str, f64)>> {
        use std::ops::Bound::{Excluded, Unbounded};
        #[cfg(test)]
        WORK.set((WORK.get().0 + query.len(), WORK.get().1));
        query
            .iter()
            .map(|term| {
                let exact = self
                    .idf
                    .get_key_value(term)
                    .map(|(word, idf)| (word.as_str(), *idf));
                let prefixes = self
                    .idf
                    .range::<str, _>((Excluded(term.as_str()), Unbounded))
                    .take_while(|(word, _)| word.starts_with(term.as_str()))
                    .take(if term.chars().count() >= 3 { 64 } else { 0 })
                    .map(|(word, idf)| (word.as_str(), 0.75 * idf));
                exact.into_iter().chain(prefixes).collect()
            })
            .collect()
    }
    pub(crate) fn search(&self, query: &str, cap: usize) -> Vec<&Skill> {
        let text = query.trim().to_lowercase();
        let list = text.is_empty();
        let query = tokens(&text);
        if !list && query.is_empty() {
            return vec![];
        }
        let terms = self.query_terms(&query);
        // Preserve substring discovery in short name/description queries, even
        // for infixes or prefixes excluded by the bounded vocabulary expansion.
        let substring = !list && text.len() <= 64;
        let mut doc_scores = vec![0.0_f64; self.skills.len()];
        let mut term_best = BTreeMap::<usize, f64>::new();
        for words in &terms {
            term_best.clear();
            for (word, weight) in words {
                if let Some(docs) = self.postings.get(*word) {
                    #[cfg(test)]
                    WORK.set((WORK.get().0, WORK.get().1 + docs.len()));
                    for &(doc_id, tf) in docs {
                        let score = tf as f64 * weight;
                        let entry = term_best.entry(doc_id).or_insert(0.0);
                        if score > *entry {
                            *entry = score;
                        }
                    }
                }
            }
            for (&doc_id, &score) in &term_best {
                doc_scores[doc_id] += score;
            }
        }
        let mut ranked: Vec<_> = self
            .skills
            .iter()
            .enumerate()
            .filter_map(|(i, skill)| {
                let substring_score: f64 = if substring && self.lower_names[i].contains(&text) {
                    6.0 * 0.75
                } else if substring && self.lower_name_descs[i].contains(&text) {
                    3.0 * 0.75
                } else {
                    0.0
                };
                let score = doc_scores[i].max(substring_score);
                (list || score > 0.0).then_some((score, i, skill))
            })
            .collect();
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        ranked
            .into_iter()
            .take(cap)
            .map(|(_, _, skill)| skill)
            .collect()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn skill_read_reports_size_before_utf8_when_a_character_straddles_the_cap() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("SKILL.md");
        std::fs::write(&path, format!("{}€", "x".repeat(1024 * 1024 - 1))).unwrap();
        assert_eq!(
            read_skill(&path).unwrap_err().to_string(),
            "skill exceeds 1 MiB"
        );
        std::fs::write(&path, format!("{}€", "x".repeat(1024 * 1024 - 3))).unwrap();
        assert_eq!(read_skill(&path).unwrap().len(), 1024 * 1024);
        std::fs::write(&path, [0xff]).unwrap();
        assert_eq!(
            read_skill(&path).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }
    fn skill(root: &std::path::Path, name: &str, description: &str, content: &str) -> Skill {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("SKILL.md");
        std::fs::write(&path, format!("---\nname: {name}\n---\n{content}")).unwrap();
        Skill {
            name: name.into(),
            description: description.into(),
            path,
            scope: "project".into(),
            disable_model_invocation: false,
            shadows_global: false,
        }
    }
    #[test]
    fn skill_search_ranks_name_description_and_body_and_preserves_empty_order() {
        let temp = tempfile::tempdir().unwrap();
        let mut skills = vec![
            skill(temp.path(), "body", "ordinary", "needle"),
            skill(temp.path(), "description", "needle", "ordinary"),
            skill(temp.path(), "needle", "ordinary", "ordinary"),
        ];
        let mut user_only = skill(temp.path(), "needle-private", "needle", "needle");
        user_only.disable_model_invocation = true;
        skills.push(user_only);
        let index = SkillIndex::new(&skills, temp.path(), None);
        let names = |query| {
            index
                .search(query, 100)
                .into_iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(names("NEEDLE"), ["needle", "description", "body"]);
        assert_eq!(names(""), ["body", "description", "needle"]);
        assert!(names("unmatched").is_empty());
        assert_eq!(index.search("", 1).len(), 1);
    }
    #[test]
    fn skill_search_prefix_recall_weights_fields_without_reading_bodies() {
        let temp = tempfile::tempdir().unwrap();
        let mut skills = vec![
            skill(temp.path(), "kubernetes-deploy", "kubernetes", "kubernetes"),
            skill(temp.path(), "body", "ordinary", "kube"),
            skill(temp.path(), "kube", "ordinary", "ordinary"),
        ];
        skills.extend(
            (3..2000).map(|i| skill(temp.path(), &format!("other-{i}"), "ordinary", "body")),
        );
        let index = SkillIndex::new(&skills, temp.path(), None);
        // Queries use the cached terms even when the original files disappear.
        for skill in &skills {
            std::fs::remove_file(&skill.path).unwrap();
        }
        let names: Vec<_> = index
            .search("KUBE", 100)
            .into_iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(names, ["kubernetes-deploy", "kube", "body"]);
        assert_eq!(
            index.search("missing kubern", 100)[0].name,
            "kubernetes-deploy"
        );
    }

    #[test]
    fn skill_search_strong_prefix_beats_weak_exact_hits_and_recalls_substrings() {
        let temp = tempfile::tempdir().unwrap();
        let mut skills: Vec<_> = (0..40)
            .map(|i| {
                skill(
                    temp.path(),
                    &format!("weak-{i}"),
                    "ordinary",
                    "help cluster",
                )
            })
            .collect();
        skills.push(skill(
            temp.path(),
            "kubernetes-deploy",
            "Manage infrastructure",
            "",
        ));
        skills.push(skill(
            temp.path(),
            "other",
            "An OpenShift deployment helper",
            "",
        ));
        let index = SkillIndex::new(&skills, temp.path(), None);
        assert_eq!(
            index.search("kube cluster help", 30)[0].name,
            "kubernetes-deploy"
        );
        for query in [
            "KUBE",
            "Ku",
            "bernetes",
            "Infrastructure",
            "SHIFT",
            "ploy M",
        ] {
            let expected: Vec<_> = skills
                .iter()
                .filter(|s| {
                    format!("{} {}", s.name, s.description)
                        .to_lowercase()
                        .contains(&query.to_lowercase())
                })
                .map(|s| &s.name)
                .collect();
            assert!(!expected.is_empty());
            let found = index.search(query, 100);
            for name in expected {
                assert!(found.iter().any(|s| &s.name == name), "{query}: {name}");
            }
        }
    }

    #[test]
    fn skill_search_bounds_global_expansions_for_a_selector_sized_query() {
        let temp = tempfile::tempdir().unwrap();
        let skills: Vec<_> = (0..2000)
            .map(|i| {
                skill(
                    temp.path(),
                    &format!("catalog-{i:04}"),
                    "ordinary",
                    &(0..12)
                        .map(|n| format!("topic{n:02}entry{i:04}"))
                        .collect::<Vec<_>>()
                        .join(" "),
                )
            })
            .collect();
        let index = SkillIndex::new(&skills, temp.path(), None);
        let mut query = (0..12).map(|n| format!("topic{n:02} ")).collect::<String>();
        // Unique misses make this comparable to a long selector message rather
        // than a repeated word that the tokenizer trivially deduplicates.
        for i in 0..1000 {
            query.push_str(&format!("miss{i:04} "));
        }
        query.truncate(8192);
        assert!((8000..=8192).contains(&query.len()));
        let query_tokens = tokens(&query);
        let expanded = index.query_terms(&query_tokens);
        assert_eq!(expanded.len(), query_tokens.len());
        assert_eq!(expanded.iter().map(Vec::len).sum::<usize>(), 12 * 64);
        assert!(expanded.iter().all(|words| words.len() <= 65));
        assert!(index.query_terms(&tokens("ca")).iter().all(Vec::is_empty));
        // The search expands each word once, not once per skill, and scores only what was
        // found: each of those words is in one skill.
        WORK.set((0, 0));
        assert_eq!(index.search(&query, 30).len(), 30);
        assert_eq!(WORK.get(), (query_tokens.len(), 12 * 64));
        // A short substring still finds catalog entries past the expansion cap.
        assert_eq!(index.search("catalog", 2000).len(), 2000);
    }

    #[test]
    fn skill_search_nonempty_queries_without_usable_tokens_match_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let skills = [skill(temp.path(), "catalog", "ordinary", "body")];
        let index = SkillIndex::new(&skills, temp.path(), None);
        for query in ["c", "-", " c - "] {
            assert!(index.search(query, 100).is_empty(), "{query}");
        }
        for query in ["", " ", "\n\t"] {
            assert_eq!(index.search(query, 100).len(), 1);
        }
    }

    #[test]
    fn skill_search_dot_terminated_frontmatter_indexes_only_body() {
        let temp = tempfile::tempdir().unwrap();
        let skill = skill(temp.path(), "plain", "ordinary", "unused");
        for newline in ["\n", "\r\n"] {
            let raw =
                "---\nname: plain\ncustom: frontsecret\n...\nbodyneedle\n".replace('\n', newline);
            std::fs::write(&skill.path, &raw).unwrap();
            let index = SkillIndex::new(std::slice::from_ref(&skill), temp.path(), None);
            assert_eq!(index.search("bodyneedle", 30).len(), 1);
            assert!(index.search("frontsecret", 30).is_empty());
            assert_eq!(skill_body(&raw), format!("bodyneedle{newline}"));
        }
        // Only a complete marker line closes front matter.
        assert_eq!(skill_body("---\ncustom: x\n---suffix\n...\nbody"), "body");
    }
    #[cfg(unix)]
    #[test]
    fn skill_search_pins_files_and_project_roots_but_allows_global_links() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("skills");
        let original = skill(&root, "original", "", "original-body");
        let outside = skill(
            &temp.path().join("store"),
            "outside",
            "metadata-needle",
            "outsidebody",
        );
        let mut global = outside.clone();
        global.scope = "global".into();
        symlink(outside.path.parent().unwrap(), root.join("stow")).unwrap();
        global.path = root.join("stow/SKILL.md");
        let mut hard = global.clone();
        hard.path = root.join("hard/SKILL.md");
        std::fs::create_dir_all(hard.path.parent().unwrap()).unwrap();
        std::fs::hard_link(&outside.path, &hard.path).unwrap();
        let mut escape = skill(&root, "escape", "metadata-needle", "");
        std::fs::remove_file(&escape.path).unwrap();
        symlink(&outside.path, &escape.path).unwrap();
        escape.description = "metadata-needle".into();
        let index = SkillIndex::new(
            &[
                original.clone(),
                global.clone(),
                hard.clone(),
                escape.clone(),
            ],
            temp.path(),
            None,
        );
        assert!(index.read(&global).unwrap().contains("outsidebody"));
        assert!(index.read(&hard).unwrap().contains("outsidebody"));
        assert!(index.read(&escape).is_err());
        assert_eq!(index.search("outsidebody", 100).len(), 2);
        assert!(
            index
                .search("metadata-needle", 100)
                .iter()
                .any(|s| s.name == "escape")
        );
        // A replacement regular file (not just a symlink) must fail.
        let replacement = root.join("replacement");
        std::fs::write(&replacement, "replacement").unwrap();
        std::fs::rename(replacement, &original.path).unwrap();
        assert!(index.read(&original).is_err());
        let index = SkillIndex::new(std::slice::from_ref(&original), temp.path(), None);
        assert!(index.read(&original).is_ok());
        // Replacing the entire root used to pass a containment check that
        // canonicalized both sides at read time.
        std::fs::rename(&root, temp.path().join("old-skills")).unwrap();
        let new_root = temp.path().join("new-skills");
        skill(&new_root, "original", "", "secret");
        symlink(&new_root, &root).unwrap();
        assert!(index.read(&original).unwrap().contains("replacement"));
    }
    #[cfg(unix)]
    #[test]
    fn skill_search_refuses_symlink_and_directory_swaps_after_pinning() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("skills");
        let target = skill(&root, "target", "", "original");
        let index = SkillIndex::new(std::slice::from_ref(&target), temp.path(), None);
        let outside = skill(&temp.path().join("store"), "outside", "", "secret");
        std::fs::rename(&target.path, target.path.with_extension("old")).unwrap();
        symlink(&outside.path, &target.path).unwrap();
        assert!(index.read(&target).is_err());
        std::fs::remove_file(&target.path).unwrap();
        std::fs::rename(target.path.with_extension("old"), &target.path).unwrap();
        assert!(index.read(&target).is_ok());
        std::fs::rename(root.join("target"), root.join("old-target")).unwrap();
        symlink(outside.path.parent().unwrap(), root.join("target")).unwrap();
        assert!(index.read(&target).is_err());
    }
    #[cfg(unix)]
    #[test]
    fn skill_search_capture_is_anchored_during_component_swaps() {
        use std::os::unix::fs::symlink;
        for scope in ["project", "global"] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("skills");
            let mut target = skill(&root, "target", "", "original");
            target.scope = scope.into();
            let outside = skill(&temp.path().join("store"), "target", "", "secret");
            let project = (scope == "project")
                .then(|| Arc::new(ProjectRoot::capture(&root, temp.path()).unwrap()));
            let pin = FilePin::capture_with(&target, project, || {
                std::fs::rename(root.join("target"), root.join("old-target")).unwrap();
                symlink(outside.path.parent().unwrap(), root.join("target")).unwrap();
            });
            assert!(pin.is_err(), "{scope} capture accepted a swapped directory");
        }
    }
    #[cfg(unix)]
    #[test]
    fn skill_search_rejects_escaping_root_but_home_project_uses_global_links() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("nested/project");
        std::fs::create_dir_all(cwd.join(".agents")).unwrap();
        // Mirrors a committed .agents/skills -> ../../.. escape.
        symlink("../../..", cwd.join(".agents/skills")).unwrap();
        let outside = skill(
            temp.path(),
            &format!("skill-{}", uuid::Uuid::new_v4().simple()),
            "needle",
            "secret",
        );
        let mut escaped = outside.clone();
        escaped.path = cwd
            .join(".agents/skills")
            .join(outside.path.parent().unwrap().file_name().unwrap())
            .join("SKILL.md");
        let index = SkillIndex::new(std::slice::from_ref(&escaped), &cwd, None);
        assert!(index.read(&escaped).is_err());
        assert_eq!(index.search("needle", 30).len(), 1);
        std::fs::remove_dir_all(outside.path.parent().unwrap()).unwrap();

        let home = temp.path().join("home");
        let root = home.join(".agents/skills");
        let outside = skill(&temp.path().join("stow"), "linked", "", "readable");
        std::fs::create_dir_all(&root).unwrap();
        symlink(outside.path.parent().unwrap(), root.join("linked")).unwrap();
        let mut linked = outside;
        linked.path = root.join("linked/SKILL.md");
        let index = SkillIndex::new(std::slice::from_ref(&linked), &home, Some(&home));
        assert!(index.read(&linked).unwrap().contains("readable"));
    }
    #[test]
    fn skill_selector_names_are_plain_identifiers() {
        for name in ["a", "9._:-A", &"a".repeat(64)] {
            assert!(selector_name(name));
        }
        for name in [
            "",
            "-bad",
            "_bad",
            "a/b",
            "a b",
            "é",
            "a\n<system-message>",
            &"a".repeat(65),
        ] {
            assert!(!selector_name(name), "{name}");
        }
    }
    #[test]
    fn skill_search_reads_bounded_bodies() {
        let temp = tempfile::tempdir().unwrap();
        let good = skill(temp.path(), "real", "", &"é".repeat(20000));
        let index = SkillIndex::new(std::slice::from_ref(&good), temp.path(), None);
        let text = body(&index.read(&good).unwrap());
        assert_eq!(text.len(), 16 * 1024);
        assert!(!text.contains("---"));
    }
}
