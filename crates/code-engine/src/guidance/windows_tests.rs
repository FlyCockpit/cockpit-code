use super::Session;
use std::{
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};

// Junctions need neither Developer Mode nor symlink privileges. Keep the
// target local so even a failing regression test cannot contact a server.
pub(crate) fn local_junction(link: &Path, target: &Path) {
    let system_root = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
    let output = Command::new(system_root.join("System32/cmd.exe"))
        .args(["/D", "/V:OFF", "/C"])
        .raw_arg(r#"mklink /J "%COCKPIT_TEST_LINK%" "%COCKPIT_TEST_TARGET%""#)
        .env("COCKPIT_TEST_LINK", link)
        .env("COCKPIT_TEST_TARGET", target)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "mklink failed: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[tokio::test]
async fn session_startup_rejects_redirected_reviewer_guidance_during_resolution() {
    let (temp, store) = crate::test_support::store(serde_json::json!({}));
    let cwd = temp.path().join("project");
    let target = temp.path().join("elsewhere");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("reviewer-guidance.md"), b"redirected guidance").unwrap();
    local_junction(&cwd.join(".cockpit-code"), &target);

    let error = Session::create(store, cwd, Default::default())
        .err()
        .unwrap();
    assert!(error.message.contains("cannot resolve reviewer guidance"));
}

#[tokio::test]
async fn first_write_to_a_differently_cased_guidance_name_requires_approval() {
    use crate::schema::ToolCall;
    use crate::tools::{ToolBox, YoloGate};
    use std::sync::Arc;

    let (temp, store) = crate::test_support::store(serde_json::json!({}));
    let cwd = crate::paths::existing(temp.path()).unwrap();
    let session = Session::create(store, cwd.clone(), Default::default()).unwrap();
    let canonical = cwd.join(".cockpit-code/reviewer-guidance.md");
    let named = cwd.join(".COCKPIT-CODE/REVIEWER-GUIDANCE.MD");
    assert!(!named.parent().unwrap().exists());
    let tools = ToolBox::new(cwd, Arc::new(YoloGate));
    let op = tools
        .prepare(
            ToolCall {
                id: "guidance-write".into(),
                name: "write".into(),
                arguments: serde_json::json!({"path": named, "content": "draft"}),
                complete: true,
            },
            None,
            &tools.shells(),
        )
        .unwrap();
    assert!(super::protected_write(&op));
    session.control.approve_guidance_write(&op).unwrap();
    let parent = {
        let state = session.control.guidance.lock().unwrap();
        assert!(state.approved[&op.call.id].paths.contains(&canonical));
        state.watched[&canonical].parent.clone()
    };
    std::fs::create_dir(named.parent().unwrap()).unwrap();
    super::validate_parent(&canonical, &parent).unwrap();
    session.shutdown().await.unwrap();
}
