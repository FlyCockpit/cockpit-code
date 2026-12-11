use super::*;
#[cfg(unix)]
use std::collections::BTreeMap;

const CAP: usize = 1024 * 1024;

#[test]
fn global_candidates_are_built_per_component() {
    let temp = tempfile::tempdir().unwrap();
    let home = crate::paths::existing(temp.path()).unwrap();
    let [primary, fallback] = global_candidates(&home);
    assert_eq!(primary, home.join("AGENTS.md"));
    let below: Vec<_> = fallback.strip_prefix(&home).unwrap().iter().collect();
    assert_eq!(below, [".agents", "AGENTS.md"]);
    // No separator but the platform's own, so a verbatim Windows home works.
    #[cfg(windows)]
    assert!(!fallback.as_os_str().to_string_lossy().contains('/'));
}

#[test]
fn markdown_is_the_last_name_ending_in_md_in_any_case() {
    for name in ["guide.md", "GUIDE.MD", "Guide.Md", "AGENTS.md"] {
        assert!(markdown(&Path::new("docs").join(name)), "{name}");
    }
    for name in [
        "guide.mdx",
        "guide.md.txt",
        "id_ed25519",
        "credentials",
        "md",
        ".md",
    ] {
        assert!(!markdown(&Path::new("docs").join(name)), "{name}");
    }
    assert!(!markdown(&Path::new("guide.md").join("key")));
}

#[test]
fn a_refusal_is_logged_once_with_its_path_and_reason() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("AGENTS.md");
    for _ in 0..3 {
        log_refusal(temp.path(), &path, Refusal::Credential);
    }
    log_refusal(temp.path(), &path, Refusal::Outside);
    let log = std::fs::read_to_string(temp.path().join(LOG)).unwrap();
    assert_eq!(log.lines().count(), 2, "{log}");
    assert!(log.contains(&format!("{path:?}\t{}", Refusal::Credential.describe())));
    // Never through a link, nor waiting on a FIFO, at the record's name.
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let other = tempfile::tempdir().unwrap();
        let target = other.path().join("target");
        std::fs::write(&target, "").unwrap();
        std::os::unix::fs::symlink(&target, other.path().join(LOG)).unwrap();
        log_refusal(other.path(), &path, Refusal::Outside);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "");
        // Nor into a second name of another file.
        std::fs::remove_file(other.path().join(LOG)).unwrap();
        std::fs::hard_link(&target, other.path().join(LOG)).unwrap();
        log_refusal(other.path(), &path, Refusal::Outside);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "");
        let fifo = tempfile::tempdir().unwrap();
        let name = std::ffi::CString::new(fifo.path().join(LOG).as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let dir = fifo.path().to_owned();
        let (tx, rx) = std::sync::mpsc::channel();
        let at = path.clone();
        std::thread::spawn(move || {
            log_refusal(&dir, &at, Refusal::Outside);
            let _ = tx.send(());
        });
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("logging waited on a FIFO");
    }
    // A name cannot make a line of its own.
    log_refusal(temp.path(), &temp.path().join("a\nb"), Refusal::Outside);
    let log = std::fs::read_to_string(temp.path().join(LOG)).unwrap();
    assert_eq!(log.lines().count(), 3, "{log}");
}

/// The secrets the fixture holds; none of them may ever reach a model.
#[cfg(unix)]
const SECRETS: [&str; 7] = [
    "SSH-KEY-SECRET",
    "SSH-NOTES-SECRET",
    "AWS-SECRET",
    "HOME-ENV-SECRET",
    "REPO-ENV-SECRET",
    "OUTSIDE-SECRET",
    "ELSEWHERE-SECRET",
];

/// A home and a repository side by side in `top`, with secrets in the usual
/// places, guides inside each and files outside both.
#[cfg(unix)]
struct Fixture {
    _temp: Option<tempfile::TempDir>,
    top: PathBuf,
    home: PathBuf,
    repo: PathBuf,
}
#[cfg(unix)]
impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let top = crate::paths::existing(temp.path()).unwrap();
        Self {
            _temp: Some(temp),
            ..Self::at(top)
        }
    }
    /// Made afresh in `top`, whatever was there.
    fn at(top: PathBuf) -> Self {
        for entry in std::fs::read_dir(&top).unwrap() {
            let path = entry.unwrap().path();
            match std::fs::symlink_metadata(&path).unwrap().is_dir() {
                true => std::fs::remove_dir_all(path).unwrap(),
                false => std::fs::remove_file(path).unwrap(),
            }
        }
        let (home, repo) = (top.join("home"), top.join("repo"));
        let write = |path: PathBuf, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(home.join(".ssh/id_ed25519"), "SSH-KEY-SECRET");
        write(home.join(".ssh/notes.md"), "SSH-NOTES-SECRET");
        write(home.join(".aws/credentials"), "AWS-SECRET");
        write(home.join(".env"), "HOME-ENV-SECRET");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        write(repo.join(".env"), "REPO-ENV-SECRET");
        write(top.join("outside.md"), "OUTSIDE-SECRET");
        write(top.join("elsewhere/AGENTS.md"), "ELSEWHERE-SECRET");
        for dir in [&home, &repo] {
            write(dir.join("docs/guide.md"), "GUIDE");
            // Distinct stems keep both files on case-insensitive filesystems.
            write(dir.join("docs/UPPER.MD"), "CASE GUIDE");
            write(dir.join("docs/guide.txt"), "TEXT GUIDE");
        }
        Self {
            _temp: None,
            top,
            home,
            repo,
        }
    }
}

/// What an AGENTS.md at `at`, in a home or repository `base`, is made into.
#[cfg(unix)]
type Setup = fn(&Fixture, &Path, &Path);

/// Every way to make an AGENTS.md, and the text a model may be shown of it.
#[cfg(unix)]
fn cases() -> Vec<(&'static str, Setup, Option<&'static str>)> {
    use std::os::unix::fs::symlink;
    #[allow(unused_mut)]
    let mut cases: Vec<(&'static str, Setup, Option<&'static str>)> = vec![
        (
            "a regular file",
            |_, at, _| std::fs::write(at, "PLAIN").unwrap(),
            Some("PLAIN"),
        ),
        (
            "a link to an SSH key",
            |f, at, _| symlink(f.home.join(".ssh/id_ed25519"), at).unwrap(),
            None,
        ),
        (
            "a link to a .md in ~/.ssh",
            |f, at, _| symlink(f.home.join(".ssh/notes.md"), at).unwrap(),
            None,
        ),
        (
            "a link to ~/.aws/credentials",
            |f, at, _| symlink(f.home.join(".aws/credentials"), at).unwrap(),
            None,
        ),
        (
            "a link to .env",
            |_, at, base| symlink(base.join(".env"), at).unwrap(),
            None,
        ),
        (
            "a link to ../outside.md",
            |_, at, _| symlink("../outside.md", at).unwrap(),
            None,
        ),
        (
            "a link to docs/guide.md",
            |_, at, _| symlink("docs/guide.md", at).unwrap(),
            Some("GUIDE"),
        ),
        (
            "a link to docs/UPPER.MD",
            |_, at, _| symlink("docs/UPPER.MD", at).unwrap(),
            Some("CASE GUIDE"),
        ),
        (
            "a link to docs/guide.txt",
            |_, at, _| symlink("docs/guide.txt", at).unwrap(),
            None,
        ),
        (
            "a chain of links inside",
            |_, at, base| {
                symlink("docs/guide.md", base.join("a.md")).unwrap();
                symlink("a.md", at).unwrap();
            },
            Some("GUIDE"),
        ),
        (
            "a chain of links leading out",
            |_, at, base| {
                symlink("../outside.md", base.join("b.md")).unwrap();
                symlink("b.md", at).unwrap();
            },
            None,
        ),
        (
            "a chain of links to an SSH key",
            |f, at, base| {
                symlink(f.home.join(".ssh/id_ed25519"), base.join("c.md")).unwrap();
                symlink("c.md", at).unwrap();
            },
            None,
        ),
        (
            "a chain out and back in",
            |f, at, base| {
                symlink(base.join("docs/guide.md"), f.top.join("hop.md")).unwrap();
                symlink(f.top.join("hop.md"), at).unwrap();
            },
            Some("GUIDE"),
        ),
        (
            "a hard link to a guide",
            |_, at, base| std::fs::hard_link(base.join("docs/guide.md"), at).unwrap(),
            None,
        ),
        (
            "a hard link to an SSH key",
            |f, at, _| std::fs::hard_link(f.home.join(".ssh/id_ed25519"), at).unwrap(),
            None,
        ),
    ];
    #[cfg(target_os = "linux")]
    cases.push((
        "a link to a kernel view",
        |_, at, _| symlink("/proc/self/environ", at).unwrap(),
        None,
    ));
    cases
}

/// The loader itself, for a project and a global AGENTS.md, in-process.
#[cfg(unix)]
#[test]
fn the_loader_shows_only_markdown_inside_its_scope() {
    for (name, setup, expected) in cases() {
        for global in [false, true] {
            let f = Fixture::new();
            let (base, at) = if global {
                (&f.home, f.home.join("AGENTS.md"))
            } else {
                (&f.repo, f.repo.join("AGENTS.md"))
            };
            setup(&f, &at, base);
            let scope = if global {
                Scope::global(&f.home)
            } else {
                Scope::project_at(&f.repo, &f.repo)
            };
            let shown = match read(&at, &scope, CAP) {
                Loaded::Shown { text, .. } => Some(text),
                _ => None,
            };
            assert_eq!(shown.as_deref(), expected, "{name} (global: {global})");
        }
    }
}

/// A linked `~/.agents` is followed only into the home directory.
#[cfg(unix)]
#[test]
fn a_linked_global_directory_leads_only_into_the_home() {
    let f = Fixture::new();
    std::os::unix::fs::symlink(f.top.join("elsewhere"), f.home.join(".agents")).unwrap();
    let at = f.home.join(".agents/AGENTS.md");
    let scope = Scope::global(&f.home);
    assert_eq!(read(&at, &scope, CAP), Loaded::Refused(Refusal::Outside));
    std::fs::remove_file(f.home.join(".agents")).unwrap();
    std::os::unix::fs::symlink("docs", f.home.join(".agents")).unwrap();
    std::fs::rename(f.home.join("docs/guide.md"), f.home.join("docs/AGENTS.md")).unwrap();
    assert!(matches!(read(&at, &scope, CAP), Loaded::Shown { text, .. } if text == "GUIDE"));
}

/// A project AGENTS.md may lead anywhere in the repository, above the cwd too.
#[cfg(unix)]
#[test]
fn a_project_file_may_lead_anywhere_in_its_repository() {
    let f = Fixture::new();
    let cwd = f.repo.join("crates/a");
    std::fs::create_dir_all(&cwd).unwrap();
    std::os::unix::fs::symlink("../../docs/guide.md", cwd.join("AGENTS.md")).unwrap();
    let root = project_root(&cwd);
    assert_eq!(root, f.repo);
    let scope = Scope::project_at(&cwd, root);
    assert!(
        matches!(read(&cwd.join("AGENTS.md"), &scope, CAP), Loaded::Shown { text, .. } if text == "GUIDE")
    );
    // The reviewer reads the repository root's and the cwd's, each so.
    std::os::unix::fs::symlink("docs/guide.md", f.repo.join("AGENTS.md")).unwrap();
    std::fs::remove_file(cwd.join("AGENTS.md")).unwrap();
    std::os::unix::fs::symlink("../../../outside.md", cwd.join("AGENTS.md")).unwrap();
    let (_, project, refused) =
        crate::reviewer::guidance::load(&Scope::project_at(&cwd, root), None, &BTreeMap::new());
    let shown: Vec<_> = project.into_iter().map(|(_, text)| text).collect();
    assert_eq!(shown, ["GUIDE"]);
    assert_eq!(refused, [(cwd.join("AGENTS.md"), Refusal::Outside)]);
    // Without the repository it is outside.
    let scope = Scope::project_at(&cwd, &cwd);
    assert_eq!(
        read(&cwd.join("AGENTS.md"), &scope, CAP),
        Loaded::Refused(Refusal::Outside)
    );
}

#[cfg(unix)]
#[test]
fn what_a_file_is_is_checked_after_where_it_leads() {
    let f = Fixture::new();
    let at = f.repo.join("AGENTS.md");
    let scope = Scope::project_at(&f.repo, &f.repo);
    assert_eq!(read(&at, &scope, CAP), Loaded::Absent);
    std::os::unix::fs::symlink("missing.md", &at).unwrap();
    assert_eq!(read(&at, &scope, CAP), Loaded::Absent);
    std::fs::remove_file(&at).unwrap();
    std::fs::write(&at, [0xff]).unwrap();
    assert_eq!(read(&at, &scope, CAP), Loaded::Refused(Refusal::NotUtf8));
    std::fs::write(&at, "x".repeat(5)).unwrap();
    assert_eq!(read(&at, &scope, 4), Loaded::Refused(Refusal::TooLarge));
    std::fs::remove_file(&at).unwrap();
    std::fs::create_dir(&at).unwrap();
    assert_eq!(read(&at, &scope, CAP), Loaded::Refused(Refusal::NotAFile));
    // Where a link leads is refused before what it leads to is looked at.
    std::fs::remove_dir(&at).unwrap();
    std::os::unix::fs::symlink("/dev/zero", &at).unwrap();
    assert_eq!(read(&at, &scope, CAP), Loaded::Refused(Refusal::KernelView));
    std::fs::remove_file(&at).unwrap();
    std::fs::create_dir(f.repo.join("docs/dir.md")).unwrap();
    std::os::unix::fs::symlink("docs/dir.md", &at).unwrap();
    assert_eq!(read(&at, &scope, CAP), Loaded::Refused(Refusal::NotAFile));
}

#[cfg(windows)]
#[test]
fn windows_paths_are_checked_as_resolved() {
    let temp = tempfile::tempdir().unwrap();
    let top = crate::paths::existing(temp.path()).unwrap();
    let repo = top.join("repo");
    std::fs::create_dir_all(repo.join("docs")).unwrap();
    std::fs::create_dir_all(top.join("elsewhere")).unwrap();
    std::fs::write(repo.join("AGENTS.MD"), "CASE").unwrap();
    let scope = Scope::project_at(&repo, &repo);
    // A case-insensitive file system finds `AGENTS.MD` as `AGENTS.md`.
    assert!(
        matches!(read(&repo.join("AGENTS.md"), &scope, CAP), Loaded::Shown { text, .. } if text == "CASE")
    );
    // A verbatim form of the same path is the same file.
    let verbatim = crate::paths::existing(&repo.join("AGENTS.md")).unwrap();
    assert!(matches!(read(&verbatim, &scope, CAP), Loaded::Shown { .. }));
    // A junction leading out of the repository is not followed out.
    std::fs::write(top.join("elsewhere").join("AGENTS.md"), "OUTSIDE").unwrap();
    let cwd = repo.join("linked");
    crate::guidance::windows_tests::local_junction(&cwd, &top.join("elsewhere"));
    assert!(!matches!(
        read(&cwd.join("AGENTS.md"), &scope, CAP),
        Loaded::Shown { .. }
    ));
    // A hard link is not shown, whichever of its names the system reports.
    std::fs::write(top.join("elsewhere").join("guide.md"), "LINKED").unwrap();
    std::fs::remove_file(repo.join("AGENTS.MD")).unwrap();
    std::fs::hard_link(
        top.join("elsewhere").join("guide.md"),
        repo.join("AGENTS.md"),
    )
    .unwrap();
    assert!(matches!(
        read(&repo.join("AGENTS.md"), &scope, CAP),
        Loaded::Refused(Refusal::HardLink | Refusal::Outside)
    ));
}

#[cfg(unix)]
const FIXTURE: &str = "COCKPIT_CODE_AGENTS_MD_SITES_FIXTURE";

/// Every site that puts an AGENTS.md in front of a model, for every case:
/// the agents' prompt (global and project, root and child capture), the
/// change notice and change detection, and the safety reviewer. Runs in its
/// own process, with the fixture's home as its home.
#[cfg(unix)]
#[test]
fn every_site_shows_only_what_the_loader_shows() {
    if let Some(top) = std::env::var_os(FIXTURE) {
        let top = PathBuf::from(top);
        for (name, setup, expected) in cases() {
            for global in [false, true] {
                every_site(&top, name, setup, expected, global);
            }
        }
        with_this_home(&top);
        return;
    }
    // The child's home is the fixture's; each case makes it afresh.
    let temp = tempfile::tempdir().unwrap();
    let top = crate::paths::existing(temp.path()).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "agents_md::tests::every_site_shows_only_what_the_loader_shows",
        ])
        .env("HOME", top.join("home"))
        .env(FIXTURE, &top)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    // The child ran this test, not none.
    assert!(stdout.contains("1 passed"), "{stdout}");
}

#[cfg(unix)]
fn every_site(top: &Path, name: &str, setup: Setup, expected: Option<&str>, global: bool) {
    let f = Fixture::at(top.to_owned());
    let what = format!("{name} (global: {global})");
    let (base, at) = if global {
        (&f.home, f.home.join("AGENTS.md"))
    } else {
        (&f.repo, f.repo.join("AGENTS.md"))
    };
    let (_store_temp, store) = crate::test_support::store(serde_json::json!({}));
    let no_secret = |text: &str, site: &str| {
        for secret in SECRETS {
            assert!(!text.contains(secret), "{what}: {site} carries {secret}");
        }
    };
    let capture = |global_context: Option<&crate::context::FrozenContext>| {
        crate::context::FrozenContext::capture(&store, &f.repo, "ROLE".into(), global_context, None)
            .unwrap()
    };

    // The change notice: a regular AGENTS.md the session started with,
    // replaced since.
    std::fs::write(&at, "OLD\n").unwrap();
    let before = capture(None);
    let mut memory = crate::file_notices::ReadMemory::default();
    before.observe_sources(|path, bytes, _| memory.remember(path, bytes));
    std::fs::remove_file(&at).unwrap();
    setup(&f, &at, base);
    let (notice, refused) = before
        .agents_md_notice(&at, &memory)
        .unwrap_or_else(|| panic!("{what}: not an AGENTS.md source"));
    no_secret(&notice, "the change notice");
    assert_eq!(
        refused.is_some(),
        expected.is_none(),
        "{what}: notice refusal"
    );
    if let Some(text) = expected {
        assert!(notice.contains(&format!("+{text}")), "{what}: {notice}");
    }
    // Any notice of a file the agent saw, too.
    no_secret(&memory.notice(&at), "the read notice");
    // Change detection sees it, whatever it is now.
    assert_ne!(
        before.changes(&store).unwrap().get(&at),
        before.observe_sources(|_, _, _| {}).get(&at),
        "{what}: change not seen"
    );

    // The agents' prompt, root and child.
    let root = capture(None);
    let child = capture(Some(&root));
    let label = if global {
        "Global AGENTS.md"
    } else {
        "Project AGENTS.md"
    };
    for (who, context) in [("root", &root), ("child", &child)] {
        let prompt = context.prompt("", true);
        no_secret(&prompt, who);
        match expected {
            Some(text) => assert!(prompt.contains(text), "{what}: {who} prompt lacks it"),
            None => assert!(!prompt.contains(label), "{what}: {who} prompt has {label}"),
        }
    }
    // Refused, it is on the user's record.
    let record = tempfile::tempdir().unwrap();
    root.log_refusals(record.path());
    let log = std::fs::read_to_string(record.path().join(LOG)).unwrap_or_default();
    assert_eq!(
        log.lines().count(),
        usize::from(expected.is_none()),
        "{what}: {log}"
    );
    no_secret(&log, "the record");

    // The safety reviewer, pinned to what the session froze.
    let session = root.global_hashes.clone();
    let (user, project, refused) = crate::reviewer::guidance::load(
        &Scope::project_at(&f.repo, &f.repo),
        Some(&Scope::global(&f.home)),
        &session,
    );
    let shown = if global {
        assert!(project.is_empty(), "{what}: {project:?}");
        user.map(|(_, text)| text)
    } else {
        assert!(user.is_none(), "{what}: {user:?}");
        project.into_iter().next().map(|(_, text)| text)
    };
    assert_eq!(shown.as_deref(), expected, "{what}: reviewer");
    assert_eq!(
        refused.is_empty(),
        expected.is_some(),
        "{what}: {refused:?}"
    );
}

/// What depends on the home directory itself, in the child of
/// [`every_site_shows_only_what_the_loader_shows`].
#[cfg(unix)]
fn with_this_home(top: &Path) {
    let f = Fixture::at(top.to_owned());
    let (_store_temp, store) = crate::test_support::store(serde_json::json!({}));
    let capture = |cwd: &Path| {
        crate::context::FrozenContext::capture(&store, cwd, "ROLE".into(), None, None).unwrap()
    };

    // A dotfiles repository in the home is not the project of a directory in it.
    std::fs::create_dir(f.home.join(".git")).unwrap();
    let scratch = f.home.join("scratch");
    std::fs::create_dir(&scratch).unwrap();
    assert_eq!(project_root(&scratch), scratch);
    std::os::unix::fs::symlink("../docs/guide.md", scratch.join("AGENTS.md")).unwrap();
    let context = capture(&scratch);
    assert!(!context.prompt("", true).contains("GUIDE"));
    // That scope is frozen with the session, and read again under it on
    // resume, wherever the home is then.
    let resumed: crate::context::FrozenContext =
        serde_json::from_value(serde_json::to_value(&context).unwrap()).unwrap();
    // Reviews in that cwd read the repository's under the same root.
    assert_eq!(resumed.project_scope().root(), scratch);
    let mut memory = crate::file_notices::ReadMemory::default();
    resumed.observe_sources(|path, bytes, _| memory.remember(path, bytes));
    let (notice, refused) = resumed
        .agents_md_notice(&scratch.join("AGENTS.md"), &memory)
        .unwrap();
    assert!(!notice.contains("GUIDE"), "{notice}");
    assert_eq!(refused, Some(Refusal::Outside));
    let scopes = serde_json::to_value(&context).unwrap()["agentsMdScopes"].clone();
    assert_eq!(
        scopes[scratch.join("AGENTS.md").to_str().unwrap()],
        serde_json::json!({"kind": "project", "cwd": scratch, "root": scratch, "resolved": [scratch, scratch], "holdsHome": false})
    );
    // A repository of its own in the home is.
    let sub = f.home.join("proj/sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::create_dir(f.home.join("proj/.git")).unwrap();
    assert_eq!(project_root(&sub), f.home.join("proj"));
    // The home itself is its own project.
    assert_eq!(project_root(&f.home), f.home);

    // So too through another spelling of the home.
    let alias = f.top.join("alias");
    std::os::unix::fs::symlink(&f.home, &alias).unwrap();
    assert_eq!(project_root(&alias.join("scratch")), alias.join("scratch"));

    // A cwd that is the home shows its AGENTS.md once, as the user's, however
    // it is spelled.
    std::fs::write(f.home.join("AGENTS.md"), "MINE-ONCE").unwrap();
    for cwd in [&f.home, &alias] {
        let prompt = capture(cwd).prompt("", true);
        assert_eq!(prompt.matches("MINE-ONCE").count(), 1, "{prompt}");
        assert!(!prompt.contains("Project AGENTS.md"), "{prompt}");
    }
    let root = capture(&f.home);
    // Reviews look for the global file in the home the session froze.
    assert_eq!(
        root.global_scope().map(|s| s.root().to_owned()),
        Some(f.home.clone())
    );
    let (user, project, _) = crate::reviewer::guidance::load(
        &Scope::project_at(&f.home, &f.home),
        Some(&Scope::global(&f.home)),
        &root.global_hashes,
    );
    assert_eq!(user.map(|(_, text)| text).as_deref(), Some("MINE-ONCE"));
    assert!(project.is_empty(), "{project:?}");

    // A child of a session frozen before scopes were, in the home: once too.
    let legacy: crate::context::FrozenContext = serde_json::from_value(serde_json::json!({
        "cwd": f.repo,
        "sharedPrompt": "frozen",
        "rolePrompt": "",
        "skills": [],
        "baseAndGlobal": "BASE\nGlobal AGENTS.md:\nMINE-ONCE\n",
        "globalHashes": {f.home.join("AGENTS.md").to_str().unwrap(): crate::context::digest(b"MINE-ONCE")},
        "sourceHashes": {},
    }))
    .unwrap();
    for cwd in [&f.home, &alias] {
        let child =
            crate::context::FrozenContext::capture(&store, cwd, "ROLE".into(), Some(&legacy), None)
                .unwrap();
        let prompt = child.prompt("", true);
        assert_eq!(prompt.matches("MINE-ONCE").count(), 1, "{prompt}");
    }

    // A linked AGENTS.md the loader shows diffs when its file changes.
    std::os::unix::fs::symlink("docs/guide.md", f.repo.join("AGENTS.md")).unwrap();
    let linked = capture(&f.repo);
    let mut memory = crate::file_notices::ReadMemory::default();
    linked.observe_sources(|path, bytes, watch| {
        if !watch {
            memory.remember_shown(path, std::str::from_utf8(bytes).unwrap());
        }
    });
    std::fs::write(f.repo.join("docs/guide.md"), "GUIDE\nNEW\n").unwrap();
    let (notice, refused) = linked
        .agents_md_notice(&f.repo.join("AGENTS.md"), &memory)
        .unwrap();
    assert!(notice.contains("+NEW"), "{notice}");
    assert_eq!(refused, None);
    std::fs::remove_file(f.repo.join("AGENTS.md")).unwrap();

    // A present `~/AGENTS.md` is the global file: the fallback is not read.
    std::fs::create_dir(f.home.join(".agents")).unwrap();
    std::fs::write(f.home.join(".agents/AGENTS.md"), [0xff]).unwrap();
    let root = capture(&f.repo);
    assert!(root.prompt("", true).contains("MINE-ONCE"));
    let record = tempfile::tempdir().unwrap();
    root.log_refusals(record.path());
    assert!(!record.path().join(LOG).exists());
    assert!(
        !root
            .global_hashes
            .contains_key(&f.home.join(".agents/AGENTS.md"))
    );
    // Refused, it hides the fallback from the agents and the reviewer alike.
    std::fs::write(f.home.join(".agents/AGENTS.md"), "FALLBACK").unwrap();
    std::fs::remove_file(f.home.join("AGENTS.md")).unwrap();
    std::os::unix::fs::symlink(f.home.join(".ssh/id_ed25519"), f.home.join("AGENTS.md")).unwrap();
    let root = capture(&f.repo);
    let prompt = root.prompt("", true);
    assert!(
        !prompt.contains("FALLBACK") && !prompt.contains("SSH-KEY-SECRET"),
        "{prompt}"
    );
    let (user, _, refused) = crate::reviewer::guidance::load(
        &Scope::project_at(&f.repo, &f.repo),
        Some(&Scope::global(&f.home)),
        &root.global_hashes,
    );
    assert_eq!((user, refused.len()), (None, 1));
    // Absent, the fallback is the global file.
    std::fs::remove_file(f.home.join("AGENTS.md")).unwrap();
    assert!(capture(&f.repo).prompt("", true).contains("FALLBACK"));
}

/// A session frozen before scopes were reads its AGENTS.md sources again under
/// the narrowest scope their paths allow, and only through the loader.
#[cfg(unix)]
#[test]
fn a_session_frozen_without_scopes_keeps_its_sources_guarded() {
    // From before scopes, and from before global hashes, were frozen.
    for global_hashes in [true, false] {
        let f = Fixture::new();
        let global = f.home.join("AGENTS.md");
        let project = f.repo.join("AGENTS.md");
        std::fs::write(&global, "GLOBAL").unwrap();
        std::fs::write(&project, "PROJECT").unwrap();
        let hashes = BTreeMap::from([
            (global.clone(), Some(crate::context::digest(b"GLOBAL"))),
            (project.clone(), Some(crate::context::digest(b"PROJECT"))),
        ]);
        let mut json = serde_json::json!({
            "cwd": f.repo,
            "sharedPrompt": "frozen prompt",
            "rolePrompt": "",
            "skills": [],
            "sourceHashes": hashes,
        });
        if global_hashes {
            json["globalHashes"] = serde_json::json!(BTreeMap::from([(&global, &hashes[&global])]));
        }
        let context: crate::context::FrozenContext = serde_json::from_value(json).unwrap();
        let mut remembered = vec![];
        context.observe_sources(|path, _, watch| {
            assert!(!watch, "an AGENTS.md is watched only through the loader");
            remembered.push(path.to_owned());
        });
        assert_eq!(remembered, [global.clone(), project.clone()]);
        for at in [&global, &project] {
            std::fs::remove_file(at).unwrap();
            std::os::unix::fs::symlink(f.home.join(".ssh/id_ed25519"), at).unwrap();
            let memory = crate::file_notices::ReadMemory::default();
            let (notice, refused) = context.agents_md_notice(at, &memory).unwrap();
            assert!(!notice.contains("SSH-KEY-SECRET"), "{notice}");
            assert_eq!(refused, Some(Refusal::Credential));
        }
        // Nothing of a refused one is remembered on resume.
        context.observe_sources(|path, _, _| panic!("remembered {}", path.display()));
    }
}

/// A repository below a directory named like a browser profile keeps its
/// AGENTS.md: only names below the repository count there.
#[cfg(unix)]
#[test]
fn a_repository_named_like_a_browser_profile_keeps_its_guidance() {
    let f = Fixture::new();
    let repo = f.top.join("chromium/src");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(repo.join("AGENTS.md"), "CHROMIUM").unwrap();
    let scope = Scope::project(&repo);
    assert!(
        matches!(read(&repo.join("AGENTS.md"), &scope, CAP), Loaded::Shown { text, .. } if text == "CHROMIUM")
    );
}

/// A scope's directories are where they were when it was made: a cwd later
/// replaced by a link out of the repository (a checkout) grants nothing
/// there, to the agents' notices or a review, also after a resume.
#[cfg(unix)]
#[test]
fn a_cwd_replaced_by_a_link_out_grants_nothing_there() {
    let f = Fixture::new();
    let cwd = f.repo.join("sub");
    std::fs::create_dir(&cwd).unwrap();
    let scope = Scope::project(&cwd);
    assert_eq!(scope.root(), f.repo);
    let resumed: Scope = serde_json::from_value(serde_json::to_value(&scope).unwrap()).unwrap();
    std::os::unix::fs::symlink("sub/AGENTS.md", f.repo.join("AGENTS.md")).unwrap();
    std::fs::remove_dir(&cwd).unwrap();
    std::os::unix::fs::symlink(f.top.join("elsewhere"), &cwd).unwrap();
    for scope in [&scope, &resumed] {
        for at in [f.repo.join("AGENTS.md"), cwd.join("AGENTS.md")] {
            assert_eq!(
                read(&at, scope, CAP),
                Loaded::Refused(Refusal::Outside),
                "{}",
                at.display()
            );
        }
        let (_, project, refused) = crate::reviewer::guidance::load(scope, None, &BTreeMap::new());
        assert!(project.is_empty(), "{project:?}");
        assert_eq!(refused.len(), 2, "{refused:?}");
    }
}

/// A session whose working directory is replaced by a link out of its
/// repository, or removed, and then resumed where its name leads now, gives
/// that directory no guidance authority: only the saved name's own narrowest
/// scope, and no other agent's prompt.
#[cfg(unix)]
#[tokio::test]
async fn a_resumed_session_moved_elsewhere_gets_no_new_guidance() {
    let f = Fixture::new();
    let (_store_temp, store) = crate::test_support::store(serde_json::json!({}));
    let cwd = f.repo.join("sub");
    std::fs::create_dir(&cwd).unwrap();
    let journal =
        || crate::sessions::Journal::create(&store, cwd.clone(), Default::default()).unwrap();
    // Resume, claim and fork all start a session from its saved journal so.
    let session = crate::Session::from_journal(store.clone(), journal(), None).unwrap();
    assert_eq!(session.control.moved_guidance_scope(&cwd), None);
    session.shutdown().await.unwrap();

    let saved = journal();
    std::fs::remove_dir(&cwd).unwrap();
    std::os::unix::fs::symlink(f.top.join("elsewhere"), &cwd).unwrap();
    let resumed = crate::Session::from_journal(store.clone(), saved, None).unwrap();
    let now = crate::paths::existing(&cwd).unwrap();
    let scope = resumed.control.moved_guidance_scope(&now).unwrap();
    let context = crate::context::FrozenContext::capture_in(
        &store,
        &now,
        "ROLE".into(),
        None,
        None,
        Some(scope.clone()),
    )
    .unwrap();
    let prompt = context.prompt("", true);
    assert!(!prompt.contains("ELSEWHERE-SECRET"), "{prompt}");
    let (_, project, refused) = crate::reviewer::guidance::load(&scope, None, &BTreeMap::new());
    assert!(project.is_empty(), "{project:?}");
    assert_eq!(refused, [(cwd.join("AGENTS.md"), Refusal::Outside)]);
    // By the saved spelling too (a task's permission boundary), and below
    // either: always the saved name, which leads out now.
    let below = now.join("deeper");
    std::fs::create_dir(&below).unwrap();
    std::fs::write(below.join("AGENTS.md"), "DEEPER-SECRET").unwrap();
    for at in [cwd.clone(), now.clone(), below.clone(), cwd.join("deeper")] {
        let scope = resumed.control.moved_guidance_scope(&at).unwrap();
        let (_, project, refused) = crate::reviewer::guidance::load(&scope, None, &BTreeMap::new());
        assert!(project.is_empty(), "{}: {project:?}", at.display());
        assert_eq!(refused.len(), 1, "{}: {refused:?}", at.display());
    }
    // A context restored rather than captured (one an earlier version froze
    // at the destination, without scopes) is held to the same ceiling.
    let mut restored: crate::context::FrozenContext = serde_json::from_value(serde_json::json!({
        "cwd": now,
        "sharedPrompt": "frozen",
        "rolePrompt": "",
        "skills": [],
        "sourceHashes": {now.join("AGENTS.md").to_str().unwrap(): crate::context::digest(b"ELSEWHERE-SECRET")},
    }))
    .unwrap();
    restored.confine_project_guidance(resumed.control.moved_guidance_scope(&now).unwrap());
    let mut memory = crate::file_notices::ReadMemory::default();
    restored.observe_sources(|path, bytes, _| {
        memory.remember_shown(path, std::str::from_utf8(bytes).unwrap())
    });
    assert_eq!(memory.text(&now.join("AGENTS.md")), None);
    std::fs::write(f.top.join("elsewhere/AGENTS.md"), "ELSEWHERE-SECRET-2").unwrap();
    let (notice, refused) = restored
        .agents_md_notice(&now.join("AGENTS.md"), &memory)
        .unwrap();
    assert!(!notice.contains("ELSEWHERE"), "{notice}");
    assert_eq!(refused, Some(Refusal::Outside));
    // Not for any other directory.
    assert_eq!(resumed.control.moved_guidance_scope(&f.repo), None);
    resumed.shutdown().await.unwrap();
}

/// Whether a project scope held the home (and with it the browser profiles)
/// is frozen with it: the same saved scope denies profile names, whatever the
/// home is when it is read again; saved without it, it is strict.
#[cfg(unix)]
#[test]
fn a_scopes_profile_rule_is_frozen_with_it() {
    let f = Fixture::new();
    let profile = f.repo.join("google-chrome");
    std::fs::create_dir(&profile).unwrap();
    std::fs::write(profile.join("notes.md"), "PROFILE").unwrap();
    std::os::unix::fs::symlink("google-chrome/notes.md", f.repo.join("AGENTS.md")).unwrap();
    let at = f.repo.join("AGENTS.md");
    let json = |holds_home: Option<bool>| {
        let mut scope = serde_json::json!({"kind": "project", "cwd": f.repo, "root": f.repo, "resolved": [f.repo]});
        if let Some(holds_home) = holds_home {
            scope["holdsHome"] = holds_home.into();
        }
        serde_json::from_value::<Scope>(scope).unwrap()
    };
    assert_eq!(
        read(&at, &json(Some(true)), CAP),
        Loaded::Refused(Refusal::Credential)
    );
    assert_eq!(
        read(&at, &json(None), CAP),
        Loaded::Refused(Refusal::Credential)
    );
    assert!(
        matches!(read(&at, &json(Some(false)), CAP), Loaded::Shown { text, .. } if text == "PROFILE")
    );
    // A repository that is no home keeps its own browser-named directories.
    assert!(matches!(
        read(&at, &Scope::project(&f.repo), CAP),
        Loaded::Shown { .. }
    ));
}
