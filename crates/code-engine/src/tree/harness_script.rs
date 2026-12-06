//! Restricted Monty script execution and client-fs diff preparation for
//! external harness children.

use super::*;
use crate::{
    harness_api::{ExternalHarnessCallbacks, SharedMcpDescriptor},
    read_only::ReadOnly,
    script::{HostFunction, MontyRuntime, ScriptLimits, ScriptProgress, ScriptRuntime},
    tools::{PermissionGate, PreparedOperation},
};
use code_config::ConfigStore;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;

const MAX_EXTERNAL_OUTPUT_BYTES: usize = 256 * 1024;
const MAX_EXTERNAL_SCRIPT_CODE_BYTES: usize = 1024 * 1024;

pub(super) fn clip_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = text[..end].to_owned();
    out.push_str("\n...[truncated]");
    out
}

/// Attach a unified diff and structured [`FileEdit`] hunks to a client-fs
/// `write` [`PreparedOperation`] computed exclusively from the exact pre-write
/// byte snapshot captured through the anchored root descriptor (zero filesystem
/// re-reads, offloaded from async worker threads via `spawn_blocking`).
pub(super) async fn attach_write_diff(
    op: &mut PreparedOperation,
    path: &Path,
    before_bytes: Option<&[u8]>,
    proposed: &str,
) -> std::result::Result<(), String> {
    let before = before_bytes
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default();
    let after = proposed.to_owned();
    let path_owned = path.to_path_buf();
    let header = path.to_string_lossy().into_owned();

    let (diff, hunks) = tokio::task::spawn_blocking(move || {
        let changes = similar::TextDiff::configure()
            .algorithm(similar::Algorithm::RawMyers)
            .diff_lines(&before, &after);
        let diff = changes
            .unified_diff()
            .context_radius(3)
            .header(&header, &header)
            .to_string();
        let old_lines: Vec<_> = changes.iter_old_slices().collect();
        let new_lines: Vec<_> = changes.iter_new_slices().collect();
        let hunks = changes
            .grouped_ops(3)
            .into_iter()
            .map(|ops| {
                let first = ops.first().unwrap();
                let last = ops.last().unwrap();
                let old = first.old_range().start..last.old_range().end;
                let new = first.new_range().start..last.new_range().end;
                EditHunk {
                    start_line: new.start + 1,
                    old_start_line: old.start + 1,
                    old_text: old_lines[old].concat(),
                    new_text: new_lines[new].concat(),
                }
            })
            .collect::<Vec<_>>();
        (diff, hunks)
    })
    .await
    .map_err(|e| format!("diff computation failed: {e}"))?;

    op.edits = vec![FileEdit {
        path: path_owned,
        hunks,
    }];
    op.diff = Some(diff);
    Ok(())
}

fn build_read_op(
    control: &Control,
    agent_id: &str,
    cwd: &Path,
    tool_name: &str,
    arguments: Value,
    target: Option<PathBuf>,
) -> PreparedOperation {
    let call = ToolCall {
        id: format!("ext-{}", Uuid::new_v4()),
        name: tool_name.to_owned(),
        arguments,
        complete: true,
    };
    let mut op = PreparedOperation::metadata(call, cwd.to_path_buf(), target);
    op.agent_id = agent_id.to_owned();
    op.breadcrumb = control.breadcrumb(agent_id);
    let _ = op.locate(&control.spaces);
    op
}

struct CappedWriter {
    buf: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl std::io::Write for CappedWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let remaining = self.limit.saturating_sub(self.buf.len());
        if remaining == 0 {
            self.truncated = true;
            return Ok(data.len());
        }
        let take = remaining.min(data.len());
        self.buf.extend_from_slice(&data[..take]);
        if take < data.len() {
            self.truncated = true;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Execute a restricted Monty Python script requested over the MCP relay:
/// exposes only `mcp.list`, `mcp.describe`, `mcp.search`, `mcp.<server>.<tool>`,
/// and read-only `read`/`grep`/`glob` (scoped to `cwd`), offloads CPU-bound
/// Monty VM steps via `spawn_blocking`, caps stdout/output, and gates every
/// underlying tool call through `gate`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_restricted_monty<C: ExternalHarnessCallbacks + ?Sized>(
    callbacks: &C,
    control: &Arc<Control>,
    config: &Arc<Mutex<ConfigStore>>,
    gate: &Arc<dyn PermissionGate>,
    shared_servers: &BTreeSet<String>,
    agent_id: &str,
    cwd: &Path,
    code: &str,
    cancel: &CancellationToken,
) -> std::result::Result<String, String> {
    if code.len() > MAX_EXTERNAL_SCRIPT_CODE_BYTES {
        return Err(format!(
            "script exceeds maximum length ({MAX_EXTERNAL_SCRIPT_CODE_BYTES} bytes)"
        ));
    }
    let script_op = build_read_op(
        control,
        agent_id,
        cwd,
        "script",
        json!({ "code": clip_utf8(code, 4096) }),
        None,
    );
    gate.authorize(&script_op, cancel)
        .await
        .map_err(|e| e.to_string())?;

    let mut functions = vec![
        HostFunction {
            name: "mcp.list".into(),
            description: "List shared MCP tools (optional server=...)".into(),
        },
        HostFunction {
            name: "mcp.describe".into(),
            description: "Describe a shared MCP tool (server=..., tool=...)".into(),
        },
        HostFunction {
            name: "mcp.search".into(),
            description: "Search shared MCP tools (query=...)".into(),
        },
        HostFunction {
            name: "read".into(),
            description: "Read a file in workspace (path=..., offset=..., limit=...)".into(),
        },
        HostFunction {
            name: "grep".into(),
            description: "Search files in workspace (pattern=..., path=...)".into(),
        },
        HostFunction {
            name: "glob".into(),
            description: "Find files by glob pattern (pattern=..., path=...)".into(),
        },
    ];

    for srv in shared_servers {
        if let Ok(tools) = control.mcp.catalog(srv, cancel).await {
            for t in tools {
                functions.push(HostFunction {
                    name: format!("mcp.{srv}.{}", t.name),
                    description: t.description,
                });
            }
        }
    }

    let script_cfg = config.lock().unwrap().config().script.clone();
    let limits = ScriptLimits {
        cpu_secs: script_cfg.cpu_secs.max(1),
        max_calls: script_cfg.max_calls.max(1),
    };
    let mut vm = MontyRuntime::new(cancel.clone());
    vm.load_host_functions(functions)
        .map_err(|e| format!("failed to initialize Monty script runtime: {e}"))?;

    let reader = ReadOnly::new_scoped(cwd.to_path_buf()).with_outputs(control.outputs_dir());
    let code_owned = code.to_owned();
    let mut stdout = CappedWriter {
        buf: Vec::new(),
        limit: MAX_EXTERNAL_OUTPUT_BYTES,
        truncated: false,
    };
    let (mut vm, mut stdout, initial_res) = tokio::task::spawn_blocking(move || {
        let res = vm.run(&code_owned, limits, &mut stdout);
        (vm, stdout, res)
    })
    .await
    .map_err(|e| format!("script worker failed: {e}"))?;
    let mut progress = initial_res.map_err(|e| format!("script error: {e}"))?;

    loop {
        if cancel.is_cancelled() {
            return Err("script cancelled".into());
        }
        match progress {
            ScriptProgress::Complete(final_val) => {
                let out_text = String::from_utf8_lossy(&stdout.buf);
                let mut combined = String::new();
                if !out_text.is_empty() {
                    combined.push_str(&out_text);
                    if stdout.truncated {
                        combined.push_str("… [truncated]");
                    }
                }
                match final_val {
                    Ok(Value::Null) => {}
                    Ok(val) => {
                        if !combined.is_empty() && !combined.ends_with('\n') {
                            combined.push('\n');
                        }
                        if combined.len() < MAX_EXTERNAL_OUTPUT_BYTES {
                            let serialized = val.to_string();
                            combined.push_str(&clip_utf8(
                                &serialized,
                                MAX_EXTERNAL_OUTPUT_BYTES.saturating_sub(combined.len()),
                            ));
                        }
                    }
                    Err(e) => {
                        return Err(format!("script return error: {e}"));
                    }
                }
                return Ok(clip_utf8(&combined, MAX_EXTERNAL_OUTPUT_BYTES));
            }
            ScriptProgress::Call { tool, args } => {
                let call_result: std::result::Result<Value, String> = match tool.as_str() {
                    "mcp.list" => {
                        let filter = args.get("server").and_then(Value::as_str);
                        callbacks
                            .list_shared_mcp_tools(filter, cancel)
                            .await
                            .map(format_mcp_list)
                    }
                    "mcp.describe" => {
                        let server = args.get("server").and_then(Value::as_str).unwrap_or("");
                        let name = args
                            .get("tool")
                            .or_else(|| args.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if server.is_empty() || name.is_empty() {
                            Err("mcp.describe requires server and tool".into())
                        } else {
                            callbacks
                                .describe_shared_mcp_tool(server, name, cancel)
                                .await
                                .map(|d| {
                                    json!({
                                        "server": d.server,
                                        "tool": d.tool,
                                        "description": d.description,
                                        "inputSchema": d.input_schema,
                                    })
                                })
                        }
                    }
                    "mcp.search" => {
                        let q = args
                            .get("query")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        callbacks
                            .list_shared_mcp_tools(None, cancel)
                            .await
                            .map(|items| {
                                format_mcp_list(
                                    items
                                        .into_iter()
                                        .filter(|d| {
                                            q.is_empty()
                                                || d.server.to_ascii_lowercase().contains(&q)
                                                || d.tool.to_ascii_lowercase().contains(&q)
                                                || d.description.to_ascii_lowercase().contains(&q)
                                        })
                                        .collect(),
                                )
                            })
                    }
                    "read" | "grep" | "glob" => {
                        if tool == "read" && args.get("path").and_then(Value::as_str).is_none() {
                            Err("read requires string argument 'path'".into())
                        } else {
                            let raw_path = args.get("path").and_then(Value::as_str).unwrap_or(".");
                            let resolver = crate::paths::Resolver::new(cwd.to_path_buf());
                            match resolver.resolve(raw_path) {
                                Err(e) => Err(format!("invalid path: {e}")),
                                Ok(resolved) => {
                                    let mut gate_args = args.clone();
                                    if let Some(obj) = gate_args.as_object_mut() {
                                        obj.insert("path".into(), json!(raw_path));
                                    }
                                    let op = build_read_op(
                                        control,
                                        agent_id,
                                        cwd,
                                        &tool,
                                        gate_args,
                                        Some(resolved.clone()),
                                    );
                                    match gate.authorize(&op, cancel).await {
                                        Ok(()) => {
                                            let mut exec_args = args;
                                            if let Some(obj) = exec_args.as_object_mut() {
                                                obj.insert(
                                                    "path".into(),
                                                    json!(resolved.to_string_lossy()),
                                                );
                                            }
                                            let tc = ToolCall {
                                                id: format!("ext-ro-{}", Uuid::new_v4()),
                                                name: tool.clone(),
                                                arguments: exec_args,
                                                complete: true,
                                            };
                                            reader
                                                .call(&tc, cancel)
                                                .await
                                                .map(|s| {
                                                    Value::String(clip_utf8(
                                                        &s,
                                                        MAX_EXTERNAL_OUTPUT_BYTES,
                                                    ))
                                                })
                                                .map_err(|e| e.to_string())
                                        }
                                        Err(e) => Err(e.to_string()),
                                    }
                                }
                            }
                        }
                    }
                    other => {
                        if let Some(rest) = other.strip_prefix("mcp.")
                            && let Some((srv, tname)) = rest.split_once('.')
                        {
                            callbacks
                                .call_shared_mcp_tool(agent_id, cwd, srv, tname, args, cancel)
                                .await
                                .map(|text| {
                                    serde_json::from_str::<Value>(&text)
                                        .unwrap_or(Value::String(text))
                                })
                        } else {
                            Err(format!(
                                "tool '{other}' is not available inside shared relay script"
                            ))
                        }
                    }
                };
                let (vm_next, stdout_next, resume_res) = tokio::task::spawn_blocking(move || {
                    let res = vm.resume(call_result, &mut stdout);
                    (vm, stdout, res)
                })
                .await
                .map_err(|e| format!("script worker failed: {e}"))?;
                vm = vm_next;
                stdout = stdout_next;
                progress = resume_res.map_err(|e| format!("script error: {e}"))?;
            }
        }
    }
}

fn format_mcp_list(items: Vec<SharedMcpDescriptor>) -> Value {
    json!(
        items
            .into_iter()
            .map(|d| json!({
                "server": d.server,
                "tool": d.tool,
                "description": d.description,
            }))
            .collect::<Vec<_>>()
    )
}
