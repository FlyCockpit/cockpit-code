use super::super::{PreparedOperation, ToolCall, grant, json, static_read_only};

#[test]
fn windows_shell_commands_receive_no_static_allowance_or_session_grant() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    for shell in ["bash", "sh", "pwsh"] {
        let command = "cat README.md";
        assert!(!static_read_only(command, &cwd, shell), "{shell}");
        let operation = PreparedOperation::metadata(
            ToolCall {
                id: "permission-test".into(),
                name: "shell".into(),
                arguments: json!({"command": command, "shell": shell}),
                complete: true,
            },
            cwd.clone(),
            None,
        );
        assert!(grant(&operation).is_none(), "{shell}");
    }
}
