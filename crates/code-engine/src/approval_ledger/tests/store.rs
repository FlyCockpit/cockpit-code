use super::*;
use crate::approval_ledger::{Kind, Source};

fn entry(level: Level, kind: Kind, summary: &str) -> LedgerEntry {
    let source = Source {
        session: "s".into(),
        message: "m".into(),
        sequence: 1,
        agent: "root".into(),
        time: "t".into(),
        typed: Some(summary.into()),
        withdrawn: false,
    };
    LedgerEntry::new(level, kind, summary, source)
}
struct Dirs {
    _temp: tempfile::TempDir,
    data: PathBuf,
    project: PathBuf,
}
fn dirs() -> Dirs {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let (data, project) = (base.join("data"), base.join("project"));
    std::fs::create_dir_all(project.join(".git")).unwrap();
    std::fs::create_dir_all(project.join("sub")).unwrap();
    Dirs {
        _temp: temp,
        data,
        project,
    }
}
/// What a load gives `install`, if it does.
fn loaded(store: &Store) -> Option<Levels> {
    let mut levels = None;
    store.load(|loaded| levels = Some(loaded));
    levels
}
fn add(store: &Store, level: Level, summary: &str) {
    let added = store.change(level, |entries| {
        entries.push(entry(level, Kind::Restriction, summary));
        Ok(())
    });
    added.unwrap();
}
#[test]
fn rules_are_kept_per_project_and_for_every_project() {
    let d = dirs();
    // From a subdirectory, the project is the git top level.
    let store = Store::new(&d.data, &d.project.join("sub"));
    assert_eq!(store.root, d.project);
    assert_eq!(loaded(&store), Some(Levels::default()));
    // Unchanged: nothing to load.
    assert_eq!(loaded(&store), None);
    add(&store, Level::Project, "never push");
    add(&store, Level::Global, "never deploy");
    let levels = loaded(&store).unwrap();
    assert_eq!(levels.project.entries[0].summary, "never push");
    assert_eq!(levels.global.entries[0].summary, "never deploy");
    // Another session in the project sees both; one elsewhere only the global.
    let same = Store::new(&d.data, &d.project);
    assert_eq!(loaded(&same).unwrap(), levels);
    let other = d.project.parent().unwrap().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let elsewhere = loaded(&Store::new(&d.data, &other)).unwrap();
    assert!(elsewhere.project.entries.is_empty());
    assert_eq!(elsewhere.global, levels.global);
    // A change by another session is seen.
    add(&same, Level::Project, "never tag");
    assert_eq!(loaded(&store).unwrap().project.entries.len(), 2);
    // Nothing was written under the project.
    let mut written = vec![];
    for entry in walk(&d.project) {
        written.push(entry);
    }
    assert!(
        written
            .iter()
            .all(|p| p.starts_with(d.project.join(".git")) || p.is_dir()),
        "{written:?}"
    );
    let file = d.data.join("approval-ledger/global.json");
    let mode = std::fs::metadata(d.data.join("approval-ledger"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
    assert!(file.is_file());
}
#[test]
fn a_project_reached_through_a_link_keeps_its_rules() {
    let d = dirs();
    let links = d.project.parent().unwrap().join("links");
    std::fs::create_dir_all(&links).unwrap();
    std::os::unix::fs::symlink(&d.project, links.join("project")).unwrap();
    std::os::unix::fs::symlink(&d.data, links.join("data")).unwrap();
    let store = Store::new(&d.data, &d.project);
    add(&store, Level::Project, "never push");
    // The same project and data directory, named through links: the same files.
    let linked = Store::new(&links.join("data"), &links.join("project/sub"));
    assert_eq!(linked.root, d.project);
    assert_eq!(linked.paths(), store.paths());
    assert_eq!(
        loaded(&linked).unwrap().project.entries[0].summary,
        "never push"
    );
}
fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut all = vec![];
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            all.extend(walk(&path));
        }
        all.push(path);
    }
    all
}
#[test]
fn a_file_that_cannot_be_read_is_never_used_or_overwritten() {
    let d = dirs();
    let store = Store::new(&d.data, &d.project);
    add(&store, Level::Global, "never deploy");
    add(&store, Level::Project, "never push");
    let global = d.data.join("approval-ledger/global.json");
    for corrupt in [
        "{not json".to_owned(),
        r#"{"version":2,"level":"global","entries":[]}"#.to_owned(),
        r#"{"version":1,"level":"project","entries":[]}"#.to_owned(),
        r#"{"version":1,"level":"global","entries":[],"extra":1}"#.to_owned(),
    ] {
        std::fs::write(&global, &corrupt).unwrap();
        let levels = loaded(&store).unwrap();
        let error = levels.error().unwrap();
        assert!(error.contains("global approval ledger"), "{error}");
        assert!(levels.global.entries.is_empty());
        // The other level still loads.
        assert_eq!(levels.project.entries.len(), 1);
        let changed = store.change(Level::Global, |entries| {
            entries.clear();
            Ok(())
        });
        assert!(changed.is_err());
        assert_eq!(std::fs::read_to_string(&global).unwrap(), corrupt);
    }
    // A project's file that names another project is no file of this one.
    std::fs::remove_file(&global).unwrap();
    let project = std::fs::read_dir(d.data.join("approval-ledger/projects"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let moved = std::fs::read_to_string(&project)
        .unwrap()
        .replace(d.project.to_str().unwrap(), "/elsewhere");
    std::fs::write(&project, moved).unwrap();
    assert!(loaded(&store).unwrap().project.error.is_some());
    // A symbolic link is not followed.
    std::fs::remove_file(&project).unwrap();
    std::os::unix::fs::symlink(d.project.join("planted.json"), &project).unwrap();
    assert!(loaded(&store).unwrap().project.error.is_some());
}
#[test]
fn a_data_directory_inside_the_project_keeps_restrictions_and_writes_nothing() {
    let d = dirs();
    let elsewhere = d.project.parent().unwrap().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let outside = Store::new(&d.project.join("data"), &elsewhere);
    add(&outside, Level::Global, "never deploy");
    outside
        .change(Level::Global, |entries| {
            entries.push(entry(Level::Global, Kind::Permission, "push anywhere"));
            Ok(())
        })
        .unwrap();
    // A session in a project that holds the data directory keeps every
    // restriction, but uses no permission there (one may have been put there)
    // and writes nothing.
    let store = Store::new(&d.project.join("data"), &d.project);
    let global = loaded(&store).unwrap().global.entries;
    let kept: Vec<_> = global.iter().map(|e| e.summary.as_str()).collect();
    assert_eq!(kept, ["never deploy"]);
    let why = store.read_only().unwrap();
    assert!(why.contains("inside the project"), "{why}");
    let before = std::fs::read(d.project.join("data/approval-ledger/global.json")).unwrap();
    assert_eq!(store.change(Level::Global, |_| Ok(())), Err(why.to_owned()));
    let after = std::fs::read(d.project.join("data/approval-ledger/global.json")).unwrap();
    assert_eq!(before, after);
    assert!(outside.read_only().is_none());
    assert_eq!(loaded(&outside).unwrap().global.entries.len(), 2);
}
#[test]
fn changes_by_many_writers_are_all_kept() {
    let d = dirs();
    let threads: Vec<_> = (0..8)
        .map(|i| {
            let (data, project) = (d.data.clone(), d.project.clone());
            std::thread::spawn(move || {
                let store = Store::new(&data, &project);
                for j in 0..5 {
                    add(&store, Level::Global, &format!("never {i}-{j}"));
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    let levels = loaded(&Store::new(&d.data, &d.project)).unwrap();
    assert_eq!(levels.global.entries.len(), 40);
    // Only whole files were ever in place.
    let names: Vec<_> = std::fs::read_dir(d.data.join("approval-ledger"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    let mut names = names;
    names.sort();
    assert_eq!(names, [".lock", "global.json", "pins.json"]);
}
#[test]
fn ended_rules_beyond_what_is_kept_are_pruned() {
    let d = dirs();
    let store = Store::new(&d.data, &d.project);
    store
        .change(Level::Global, |entries| {
            for i in 0..ENDED_KEPT + 10 {
                let mut ended = entry(Level::Global, Kind::Permission, &format!("p{i}"));
                ended.ended = Some("revoked by the user".into());
                entries.push(ended);
            }
            entries.push(entry(Level::Global, Kind::Restriction, "live"));
            Ok(())
        })
        .unwrap();
    let levels = loaded(&store).unwrap();
    assert_eq!(levels.global.entries.len(), ENDED_KEPT + 1);
    assert_eq!(levels.global.entries[0].summary, "p10");
}
#[test]
fn a_reader_never_sees_half_a_file() {
    let d = dirs();
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = {
        let (data, project, done) = (d.data.clone(), d.project.clone(), done.clone());
        std::thread::spawn(move || {
            let store = Store::new(&data, &project);
            for i in 0..60 {
                add(
                    &store,
                    Level::Global,
                    &format!("never {i} {}", "x".repeat(2000)),
                );
            }
            done.store(true, std::sync::atomic::Ordering::SeqCst);
        })
    };
    let reader = Store::new(&d.data, &d.project);
    let mut loads = 0;
    while !done.load(std::sync::atomic::Ordering::SeqCst) {
        if let Some(levels) = loaded(&reader) {
            assert_eq!(levels.error(), None);
            loads += 1;
        }
    }
    writer.join().unwrap();
    assert!(loads > 0);
}
#[test]
fn only_rules_the_engine_writes_are_read() {
    let d = dirs();
    let store = Store::new(&d.data, &d.project);
    add(&store, Level::Global, "never deploy");
    let path = d.data.join("approval-ledger/global.json");
    let good = std::fs::read_to_string(&path).unwrap();
    for planted in [
        r#""lifts":["g"]"#,
        r#""awaiting":"r""#,
        r#""once":true"#,
        r#""kept":"k""#,
        r#""origin":{"type":"quoted"}"#,
    ] {
        let bad = good.replacen("\"summary\"", &format!("{planted}, \"summary\""), 1);
        std::fs::write(&path, bad).unwrap();
        let error = loaded(&store).unwrap().error().map(str::to_owned);
        assert!(error.is_some_and(|e| e.contains("corrupt")), "{planted}");
    }
}
#[test]
fn ending_a_stored_rule_forgets_the_words_of_its_message() {
    let mut entries = vec![
        entry(Level::Project, Kind::Permission, "push"),
        entry(Level::Project, Kind::Restriction, "never to main"),
    ];
    let id = entries[0].id.clone();
    end(&mut entries, &id, "revoked").unwrap();
    assert!(entries.iter().all(|e| e.source.withdrawn));
    assert!(end(&mut entries, &id, "again").is_err());
}
#[test]
fn a_file_that_becomes_unreadable_is_no_longer_used() {
    // As root every file can be read.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let d = dirs();
    let store = Store::new(&d.data, &d.project);
    add(&store, Level::Global, "never deploy");
    assert!(loaded(&store).unwrap().error().is_none());
    let path = d.data.join("approval-ledger/global.json");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    assert!(loaded(&store).unwrap().error().is_some());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(loaded(&store).unwrap().error().is_none());
}
#[test]
fn a_file_changed_or_removed_outside_the_engine_is_not_used() {
    let d = dirs();
    let store = Store::new(&d.data, &d.project);
    add(&store, Level::Global, "never deploy");
    let path = d.data.join("approval-ledger/global.json");
    let good = std::fs::read_to_string(&path).unwrap();
    // Valid, but not what the engine wrote: a permission planted by a command.
    let planted = good.replace("\"restriction\"", "\"permission\"");
    std::fs::write(&path, &planted).unwrap();
    let error = loaded(&store).unwrap().error().map(str::to_owned).unwrap();
    assert!(error.contains("changed outside Cockpit Code"), "{error}");
    assert!(store.change(Level::Global, |_| Ok(())).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), planted);
    // Removed: its restrictions do not go with it.
    std::fs::remove_file(&path).unwrap();
    let error = loaded(&store).unwrap().error().map(str::to_owned).unwrap();
    assert!(error.contains("removed outside Cockpit Code"), "{error}");
    // Put back as the engine wrote it, it counts again.
    std::fs::write(&path, &good).unwrap();
    assert!(loaded(&store).unwrap().error().is_none());
}
#[test]
fn a_linked_ledger_directory_is_not_used() {
    for linked in ["approval-ledger", "approval-ledger/projects"] {
        let d = dirs();
        let store = Store::new(&d.data, &d.project);
        std::fs::create_dir_all(d.data.join("approval-ledger")).unwrap();
        let target = d.project.join("planted");
        std::fs::create_dir_all(&target).unwrap();
        let link = d.data.join(linked);
        let _ = std::fs::remove_dir(&link);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let levels = loaded(&store).unwrap();
        assert!(
            levels
                .error()
                .is_some_and(|e| e.contains("not a plain directory")),
            "{linked}"
        );
        assert!(
            store.change(Level::Project, |_| Ok(())).is_err(),
            "{linked}"
        );
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0, "{linked}");
    }
}
#[test]
fn forgetting_a_message_clears_its_words_at_every_level() {
    let d = dirs();
    let store = Store::new(&d.data, &d.project);
    for level in [Level::Project, Level::Global] {
        store
            .change(level, |entries| {
                entries.push(entry(level, Kind::Restriction, "never push"));
                Ok(())
            })
            .unwrap();
    }
    store.forget(&[("s".into(), "m".into())]).unwrap();
    let levels = loaded(&store).unwrap();
    assert!(levels.error().is_none());
    // Still shown to the user, never to a review.
    assert!(
        levels
            .entries()
            .all(|e| e.source.withdrawn && e.source.typed.is_some())
    );
    assert_eq!(levels.entries().count(), 2);
}
#[test]
fn a_change_of_the_pins_or_of_a_directory_is_noticed_at_once() {
    let d = dirs();
    let store = Store::new(&d.data, &d.project);
    add(&store, Level::Global, "never deploy");
    assert!(loaded(&store).unwrap().error().is_none());
    // Nothing changed: nothing to load.
    assert!(loaded(&store).is_none());
    let pins = d.data.join("approval-ledger/pins.json");
    let good = std::fs::read(&pins).unwrap();
    std::fs::write(&pins, b"{}").unwrap();
    let error = loaded(&store).unwrap().error().map(str::to_owned).unwrap();
    assert!(error.contains("changed outside"), "{error}");
    std::fs::write(&pins, &good).unwrap();
    assert!(loaded(&store).unwrap().error().is_none());
    // A link where the projects' directory would be, created after the last load.
    let planted = d.project.join("planted");
    std::fs::create_dir_all(&planted).unwrap();
    std::os::unix::fs::symlink(&planted, d.data.join("approval-ledger/projects")).unwrap();
    assert!(loaded(&store).unwrap().error().is_some());
}
#[test]
fn a_level_that_cannot_be_read_keeps_the_words_to_forget_for_later() {
    let d = dirs();
    let store = Store::new(&d.data, &d.project);
    add(&store, Level::Global, "never push");
    let path = d.data.join("approval-ledger/global.json");
    let good = std::fs::read(&path).unwrap();
    std::fs::write(&path, b"{broken").unwrap();
    assert!(store.forget(&[("s".into(), "m".into())]).is_err());
    std::fs::write(&path, &good).unwrap();
    store.forget(&[("s".into(), "m".into())]).unwrap();
    assert!(loaded(&store).unwrap().global.entries[0].source.withdrawn);
    // One level that cannot be read does not keep the other from being marked.
    add(&store, Level::Project, "never tag");
    add(&store, Level::Global, "never deploy");
    let project = std::fs::read_dir(d.data.join("approval-ledger/projects"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::write(&project, b"{broken").unwrap();
    assert!(store.forget(&[("s".into(), "m".into())]).is_err());
    let global = loaded(&store).unwrap().global.entries;
    assert!(global.iter().all(|e| e.source.withdrawn));
}
#[test]
fn a_lock_that_is_no_regular_file_fails_closed() {
    let d = dirs();
    let store = Store::new(&d.data, &d.project);
    add(&store, Level::Global, "never push");
    let lock = d.data.join("approval-ledger/.lock");
    std::fs::remove_file(&lock).unwrap();
    std::fs::create_dir(&lock).unwrap();
    let levels = loaded(&store).unwrap();
    assert!(
        levels
            .error()
            .is_some_and(|e| e.contains("not a regular file")),
        "{levels:?}"
    );
    assert!(store.change(Level::Global, |_| Ok(())).is_err());
}
#[test]
fn a_change_replaces_the_file_whole() {
    // A reader that holds no lock, or a write cut short, never meets half a file:
    // each change is written beside it and renamed over it.
    let d = dirs();
    let store = Store::new(&d.data, &d.project);
    add(&store, Level::Global, "never push");
    let path = d.data.join("approval-ledger/global.json");
    let pins = d.data.join("approval-ledger/pins.json");
    let inode = |p: &Path| std::fs::metadata(p).unwrap().ino();
    let before = (inode(&path), inode(&pins));
    add(&store, Level::Global, "never deploy");
    assert_ne!(inode(&path), before.0);
    assert_ne!(inode(&pins), before.1);
}
