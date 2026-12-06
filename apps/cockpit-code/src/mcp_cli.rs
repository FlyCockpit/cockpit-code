//! `cockpit-code mcp` CLI subcommands for non-ACP harnesses talking to the
//! per-session loopback MCP relay (`COCKPIT_CODE_MCP_URL` + `COCKPIT_CODE_MCP_TOKEN`).

use clap::Subcommand;
use code_harness::cli_client::McpCliClient;
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Read},
    path::PathBuf,
};

#[derive(Subcommand)]
pub enum McpCommand {
    /// List shared MCP tools exposed by cockpit-code for this session.
    List {
        /// Restrict listing to one shared MCP server.
        #[arg(long)]
        server: Option<String>,
    },
    /// Show the description and JSON input schema of one shared MCP tool.
    Describe {
        /// Shared MCP server name (or `server.tool` when `tool` is omitted).
        server: String,
        /// Tool name on the server.
        tool: Option<String>,
    },
    /// Call one shared MCP tool through cockpit-code's permission gate.
    Call {
        /// Shared MCP server name (or `server.tool` when `tool` is omitted).
        server: String,
        /// Tool name on the server.
        tool: Option<String>,
        /// JSON object of tool arguments (or pass `--args-file` / pipe JSON on stdin).
        #[arg(long, value_name = "JSON")]
        args: Option<String>,
        /// Read JSON arguments from a file.
        #[arg(long, value_name = "PATH", conflicts_with = "args")]
        args_file: Option<PathBuf>,
    },
    /// Run a Monty script (`mcp.SERVER.TOOL` + read-only discovery/search helpers).
    Script {
        /// Inline Monty Python source code.
        #[arg(long, value_name = "PYTHON")]
        code: Option<String>,
        /// Read Monty Python source code from a file (or pipe on stdin if omitted).
        #[arg(long, value_name = "PATH", conflicts_with = "code")]
        file: Option<PathBuf>,
    },
    /// Queue a shell command for the user to review and run in cockpit-code.
    Terminal {
        /// Explanation shown to the user.
        #[arg(long)]
        prompt: String,
        /// Shell command for the user to review and run.
        #[arg(long)]
        command: String,
        /// What returns to the agent: `status` (default) or `output`.
        #[arg(long, value_parser = ["status", "output"])]
        share: Option<String>,
        /// `blocking` (default) or `whenever`.
        #[arg(long, value_parser = ["blocking", "whenever"])]
        wait: Option<String>,
    },
    /// Queue a Monty user script with `user.secret`/`text`/`confirm`/`choose`.
    UserScript {
        /// Explanation shown to the user.
        #[arg(long)]
        prompt: String,
        /// Inline Monty Python source code.
        #[arg(long, value_name = "PYTHON")]
        code: Option<String>,
        /// Read Monty Python source code from a file (or pipe on stdin if omitted).
        #[arg(long, value_name = "PATH", conflicts_with = "code")]
        file: Option<PathBuf>,
        /// What returns to the agent: `status` (default) or `output`.
        #[arg(long, value_parser = ["status", "output"])]
        share: Option<String>,
        /// `blocking` (default) or `whenever`.
        #[arg(long, value_parser = ["blocking", "whenever"])]
        wait: Option<String>,
    },
    /// Start or manage subagents in cockpit-code's tree.
    Agents {
        /// JSON object of arguments for the `agents` relay tool.
        #[arg(long, value_name = "JSON")]
        args: Option<String>,
        /// Read JSON arguments from a file (or pipe JSON on stdin if omitted).
        #[arg(long, value_name = "PATH", conflicts_with = "args")]
        args_file: Option<PathBuf>,
    },
    /// Schedule, list, or stop periodic/one-shot heartbeats in cockpit-code.
    Heartbeat {
        /// JSON object of arguments for the `heartbeat` relay tool.
        #[arg(long, value_name = "JSON")]
        args: Option<String>,
        /// Read JSON arguments from a file (or pipe JSON on stdin if omitted).
        #[arg(long, value_name = "PATH", conflicts_with = "args")]
        args_file: Option<PathBuf>,
    },
}

pub async fn run(command: &McpCommand, as_json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let client = McpCliClient::from_env()?;
    match command {
        McpCommand::List { server } => {
            let tools = client.list(server.as_deref()).await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&tools)?);
            } else if tools.is_empty() {
                println!("No shared MCP tools available.");
            } else {
                for tool in tools {
                    println!(
                        "{}.{}\t{}",
                        tool.server(),
                        tool.name(),
                        tool.description().lines().next().unwrap_or("")
                    );
                }
            }
            Ok(())
        }
        McpCommand::Describe { server, tool } => {
            let (srv, tl) = split_server_tool(server, tool.as_deref())?;
            let desc = client.describe(&srv, &tl).await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&desc)?);
            } else {
                println!("{}.{}", desc.server(), desc.name());
                if !desc.description().is_empty() {
                    println!("{}", desc.description());
                }
                println!(
                    "inputSchema:\n{}",
                    serde_json::to_string_pretty(desc.input_schema())?
                );
            }
            Ok(())
        }
        McpCommand::Call {
            server,
            tool,
            args,
            args_file,
        } => {
            let (srv, tl) = split_server_tool(server, tool.as_deref())?;
            let parsed = read_json_args(args.as_deref(), args_file.as_deref())?;
            let (text, is_error) = client.call(&srv, &tl, parsed).await?;
            print_tool_outcome(&text, is_error, as_json)
        }
        McpCommand::Script { code, file } => {
            let source = read_text_source(code.as_deref(), file.as_deref(), "script code")?;
            let (text, is_error) = client
                .call_relay_tool("script", json!({ "code": source }))
                .await?;
            print_tool_outcome(&text, is_error, as_json)
        }
        McpCommand::Terminal {
            prompt,
            command,
            share,
            wait,
        } => {
            let mut body = json!({ "prompt": prompt, "command": command });
            if let Some(s) = share {
                body["share"] = json!(s);
            }
            if let Some(w) = wait {
                body["wait"] = json!(w);
            }
            let (text, is_error) = client.call_relay_tool("terminal", body).await?;
            print_tool_outcome(&text, is_error, as_json)
        }
        McpCommand::UserScript {
            prompt,
            code,
            file,
            share,
            wait,
        } => {
            let source = read_text_source(code.as_deref(), file.as_deref(), "user-script code")?;
            let mut body = json!({ "prompt": prompt, "code": source });
            if let Some(s) = share {
                body["share"] = json!(s);
            }
            if let Some(w) = wait {
                body["wait"] = json!(w);
            }
            let (text, is_error) = client.call_relay_tool("user_script", body).await?;
            print_tool_outcome(&text, is_error, as_json)
        }
        McpCommand::Agents { args, args_file } => {
            let parsed = read_json_args(args.as_deref(), args_file.as_deref())?;
            let (text, is_error) = client.call_relay_tool("agents", parsed).await?;
            print_tool_outcome(&text, is_error, as_json)
        }
        McpCommand::Heartbeat { args, args_file } => {
            let parsed = read_json_args(args.as_deref(), args_file.as_deref())?;
            let (text, is_error) = client.call_relay_tool("heartbeat", parsed).await?;
            print_tool_outcome(&text, is_error, as_json)
        }
    }
}

fn split_server_tool(
    server: &str,
    tool: Option<&str>,
) -> Result<(String, String), Box<dyn std::error::Error>> {
    let (srv, tl) = if let Some(t) = tool {
        (server, t)
    } else {
        let Some((s, t)) = server.split_once('.') else {
            return Err("expected `<SERVER> <TOOL>` or `<SERVER>.<TOOL>`".into());
        };
        (s, t)
    };
    if srv.is_empty() || tl.is_empty() {
        return Err("server and tool names must be non-empty".into());
    }
    Ok((srv.to_owned(), tl.to_owned()))
}

const MAX_CLI_INPUT_BYTES: u64 = 2 * 1024 * 1024;

fn read_bounded_reader(
    reader: impl Read,
    label: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let mut buf = Vec::new();
    reader.take(MAX_CLI_INPUT_BYTES + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_CLI_INPUT_BYTES {
        return Err(format!("{label} exceeds {MAX_CLI_INPUT_BYTES} byte limit").into());
    }
    Ok(String::from_utf8(buf)?)
}

fn read_json_args(
    inline: Option<&str>,
    file: Option<&std::path::Path>,
) -> Result<Value, Box<dyn std::error::Error>> {
    let raw = if let Some(s) = inline {
        if s.len() as u64 > MAX_CLI_INPUT_BYTES {
            return Err(format!("arguments exceed {MAX_CLI_INPUT_BYTES} byte limit").into());
        }
        s.to_owned()
    } else if let Some(path) = file {
        read_bounded_reader(fs::File::open(path)?, "arguments file")?
    } else if !io::IsTerminal::is_terminal(&io::stdin()) {
        read_bounded_reader(io::stdin(), "stdin arguments")?
    } else {
        "{}".to_owned()
    };
    if raw.trim().is_empty() {
        return Ok(json!({}));
    }
    let val: Value = serde_json::from_str(&raw)?;
    if !val.is_object() {
        return Err("tool arguments must be a JSON object".into());
    }
    Ok(val)
}

fn read_text_source(
    inline: Option<&str>,
    file: Option<&std::path::Path>,
    label: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    if let Some(s) = inline {
        if s.len() as u64 > MAX_CLI_INPUT_BYTES {
            return Err(format!("{label} exceeds {MAX_CLI_INPUT_BYTES} byte limit").into());
        }
        return Ok(s.to_owned());
    }
    if let Some(path) = file {
        return read_bounded_reader(fs::File::open(path)?, label);
    }
    if !io::IsTerminal::is_terminal(&io::stdin()) {
        let buf = read_bounded_reader(io::stdin(), label)?;
        if !buf.is_empty() {
            return Ok(buf);
        }
    }
    Err(format!("missing {label}: pass --code, --file, or pipe on stdin").into())
}

fn print_tool_outcome(
    text: &str,
    is_error: bool,
    as_json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({ "isError": is_error, "text": text }))?
        );
    } else if !is_error && !text.is_empty() {
        println!("{text}");
    }
    if is_error {
        return Err(if text.is_empty() {
            "relay tool returned an error".into()
        } else {
            text.to_owned().into()
        });
    }
    Ok(())
}
