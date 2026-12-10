use super::*;
use crate::guidance::windows_tests::local_junction;

fn persisted_context(cwd: &Path, source: &Path, bytes: &[u8]) -> FrozenContext {
    serde_json::from_value(serde_json::json!({
        "cwd": cwd,
        "sharedPrompt": "frozen prompt",
        "rolePrompt": "",
        "skills": [],
        "sourceHashes": BTreeMap::from([(source, Some(digest(bytes)))]),
    }))
    .unwrap()
}

#[test]
fn resumed_context_does_not_read_unchanged_bytes_through_a_junction() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("project");
    let target = temp.path().join("elsewhere");
    let source = cwd.join("AGENTS.md");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::write(&source, b"frozen guidance").unwrap();
    let context = persisted_context(&cwd, &source, b"frozen guidance");
    let mut remembered = Vec::new();
    context.observe_sources(|_, bytes, _| remembered.extend_from_slice(bytes));
    assert_eq!(remembered.as_slice(), b"frozen guidance");

    std::fs::rename(&cwd, &target).unwrap();
    local_junction(&cwd, &target);
    assert_eq!(
        context.observe_sources(|_, _, _| panic!("resumed through a junction")),
        context.source_hashes,
    );
}

#[test]
fn resumed_context_does_not_read_an_oversized_source_with_a_matching_hash() {
    let (temp, store) = crate::test_support::store(serde_json::json!({}));
    let source = temp.path().join("AGENTS.md");
    let bytes = vec![b'x'; SOURCE_MAX_BYTES as usize + 1];
    std::fs::write(&source, &bytes).unwrap();
    let context = persisted_context(temp.path(), &source, &bytes);

    assert_eq!(
        context.observe_sources(|_, _, _| panic!("remembered an oversized source")),
        context.source_hashes,
    );
    assert_eq!(
        context.changes(&store).unwrap()[&source].as_deref(),
        Some("refused")
    );
}
