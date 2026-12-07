# External coding harnesses (`harnesses` in `config.json`)

External harnesses let Cockpit Code drive other coding-agent CLIs over ACP v1 (or Codex's native `app-server` protocol) as first-class agents inside the session tree, under Cockpit Code's permission gate, client filesystem containment, and per-session loopback MCP relay.

## Built-in harnesses (6)

| Name | Protocol | Command / adapter | Strictest ask enforcement | Mid-turn steering (root / child) | Notes |
|---|---|---|---|---|---|
| `agy` | ACP v1 | `agy acp` | `session/set_mode("default")` | Queued next-turn / concurrent prompt | `writeTextFile` disabled by default; uses `cockpit-code mcp` CLI env for shared MCP tools. |
| `claude` | ACP v1 | Pinned SHA-256 `claude-agent-acp` binary (or confirmed `npx`) | `session/set_mode("default")` + `allowDangerouslySkipPermissions: false` (read-only/tool-less adds `settingSources: []` + `disallowedTools`) | Live (`_session/steering`) / live | Scrubs enclosing `CLAUDECODE` / `CLAUDE_CODE_*` env vars. |
| `codex` | Native `app-server` | `codex app-server --stdio` | `approvalPolicy: "untrusted"`, `approvalsReviewer: "user"` | Live (`turn/steer`) / live | Models probed via `model/list`. |
| `copilot` | ACP v1 | `copilot --acp` (or pinned `@github/copilot@1.0.121` via confirmed `npx` after tarball SHA-256 verification) | Per-action ACP permission prompts; scrubs `COPILOT_ALLOW_ALL` / `GH_COPILOT_ALLOW_ALL` / `COPILOT_AUTO_APPROVE` | Queued next-turn / turn boundary (unless `_meta.steering.supported`) | Run `copilot` and `/login` once in a terminal to authenticate. |
| `grok` | ACP v1 | `grok agent --no-leader stdio` | `session/set_mode("ask")` | Queued next-turn / turn boundary | Always `--no-leader` for session isolation; X search works natively. |
| `opencode` | ACP v1 | `opencode acp` | `OPENCODE_CONFIG_CONTENT={"permission":"ask"}` | Queued next-turn / turn boundary | Models probed from `session/new` `configOptions`. |

## Configuration (`config.json`)

```json
{
  "harnesses": {
    "enabled": true,
    "claude": {
      "enabled": true,
      "path": "/usr/local/bin/claude",
      "adapterPath": null,
      "autoDownloadAdapter": null,
      "npxFallback": true,
      "startupTimeoutSecs": 60
    },
    "copilot": {
      "enabled": true,
      "path": "/usr/local/bin/copilot"
    },
    "my-acp-agent": {
      "enabled": true,
      "protocol": "acp",
      "command": "/opt/bin/my-acp-agent",
      "args": ["--acp"],
      "env": { "MY_AGENT_TOKEN": "${MY_AGENT_TOKEN}" },
      "writeTextFile": false,
      "models": ["fast-1", "deep-2"],
      "midTurnSteer": false,
      "askPermissionOption": "allow_once",
      "startupTimeoutSecs": 60
    }
  },
  "mcpSharing": { "enabled": true }
}
```

### Fields

| Field | Default | Notes |
|---|---|---|
| `harnesses.enabled` | `true` | Global switch ("Allow external harnesses") disabling built-in and custom harnesses when `false`. |
| `harnesses.<name>.enabled` | `true` | Per-harness enable/disable switch. |
| `harnesses.<name>.path` | PATH lookup | Override executable path for a built-in harness. |
| `harnesses.<name>.adapterPath` | managed binary | Override ACP adapter executable (`claude-agent-acp` / `copilot`). |
| `harnesses.<name>.autoDownloadAdapter` | `null` (ask) | `true` downloads pinned SHA-256 binary without prompting; `false` disables auto-download. |
| `harnesses.<name>.npxFallback` | `true` | Allow `npx` fallback after explicit confirmation when standalone binary is unavailable. |
| `harnesses.<name>.startupTimeoutSecs` | `60` | Handshake timeout (5–300 seconds). |
| `harnesses.<name>.protocol` | required (`"acp"`) for custom | Custom harnesses MUST set `"protocol": "acp"`. |
| `harnesses.<name>.command` | required for custom | Executable name or absolute path (no shell; argv only). |
| `harnesses.<name>.args` | `[]` | Argument list passed to `command`. |
| `harnesses.<name>.env` | `{}` | Extra environment variables (`${VAR}` expanded from host env; `COCKPIT_CODE_MCP_*` is always scrubbed). |
| `harnesses.<name>.writeTextFile` | `false` for custom & `agy`; `true` for other built-ins | Advertise ACP `fs.writeTextFile` (safe default is `false` for custom harnesses). |
| `harnesses.<name>.models` | `[]` | Optional static model IDs merged with startup probe results. |
| `harnesses.<name>.midTurnSteer` | auto-detected | Optional hint overriding mid-turn steering detection. |
| `harnesses.<name>.askPermissionOption` | none | Optional ACP mode ID or permission option ID meaning "ask every time" / "allow once". |
| `harnesses.<name>.registry.*` | none | Provenance metadata recorded by `/harnesses add` / `cockpit-code harnesses add` (`id`, `version`, `distribution`, `sha256`, `package`, `url`). |

## Installing from the public ACP Registry

Cockpit Code can install custom ACP agents from the official ACP Registry (`https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json`):

- **TUI**: `/harnesses add <registry-id> [alias]`
- **CLI**: `cockpit-code harnesses registry` (list available agents), `cockpit-code harnesses add <registry-id> [--name <alias>]`

Before anything is installed or written to `config.json`, Cockpit Code resolves the host distribution (`binary`, `npx`, or `uvx`), verifies pinned versions and SHA-256 checksums, displays the exact version, source URL/package, SHA-256 digest, and safe defaults (`permission gate on, writeTextFile off`), and asks for explicit confirmation.

## Session enable/disable & mid-session draining

Use `/harnesses` in the TUI (or `/harnesses enable|disable [all|<name>]`) to override harness availability for the current session without editing `config.json`. Disabling a harness mid-session:

1. Immediately refuses new starts and continuations for that harness.
2. Lets currently running children finish their active turn, then shuts them down cleanly (marked `draining (disabled)` in `/agents`).
3. Lets you cancel any running/draining child immediately from `/agents`.

## Startup capability check & caching

At session startup, Cockpit Code loads cached probe records from `CACHE/harnesses-capabilities.json` immediately and refreshes stale/missing enabled harnesses in the background without blocking the UI:

- ACP harnesses (`agy`, `claude`, `copilot`, `grok`, `opencode`, and custom ACP harnesses) are probed via `initialize` + `session/new` (no prompt, no client tools).
- `codex` is probed via `codex app-server --stdio` `initialize` + `model/list`.
- Sending the first message waits up to ~5 seconds ONLY if the session needs a harness (main model is a harness or harness subagents are enabled); after ~5 seconds it proceeds with what is known/cached and updates `/model` and tool descriptions as probes finish.
- Run `/harnesses refresh` or `cockpit-code harnesses probe --refresh` to force a fresh check.

## Using an external harness as the main agent

Select any enabled harness model (`harness:<harness>/<model>`, e.g. `harness:agy/gemini-4-neon-high`, `harness:claude/claude-opus-4-6`, `harness:codex/gpt-6.2-sol`, `harness:copilot/claude-sonnet-4.5`) via `/model`, `--model harness:<harness>/<model>`, or `defaultModel` in `config.json`. Native providers keep bare `<provider>/<model>` IDs (even when a provider file has the same name as a harness, such as `providers/copilot.json`):

- The harness becomes the root agent of the session over ACP v1 (or Codex `app-server`).
- Cockpit-native tools (`script`, `agents`, `heartbeat`, shared MCP servers, and in interactive frontends `terminal` and `user_script`) are exposed to it over the loopback MCP relay (`cockpit-code-mcp`, or `cockpit-code mcp` CLI for non-ACP harnesses). `terminal` and `user_script` follow all `code-uscript` availability rules and are never offered in headless `-p` or ACP server mode.
- Permission requests route through Cockpit Code's permission gate under each harness's ask setting; actions pre-approved by the user's own harness settings are recorded and shown as `approved by <harness> settings`.
- Harnesses with a confirmed synchronous steer RPC (`claude` via `_session/steering`, `codex` via `turn/steer`, and custom ACP harnesses opting in via `midTurnSteer: true` or advertising `_meta.steering.supported`) deliver `Steer` messages live mid-turn with a per-steer idempotency key and durable pre-dispatch policy admission (so permission reviews for root and all live children immediately see new user words without deadlocking). If delivery is indeterminate (timeout, transport EOF, or ambiguous server error), Cockpit cancels the active turn and every running child, retires the root harness, never auto-replays the steer, and surfaces it for explicit user resolution via `/steer resend` or `/steer dismiss`.
- Harnesses without confirmed mid-turn steering (`agy`, `grok`, `opencode`, and `copilot` unless advertised) queue mid-turn user messages for the next turn with a UI note (`queued: <harness> cannot take input mid-turn`), while `Interrupt` cancels the active turn and sends the replacement next.
- Transcript events, harness pre-approval records, and usage from the harness are journaled and restored on `--resume`.
- Auxiliary work (safety reviewer, `/compact` summaries, and native `build`/`plan`/`explore` subagents) uses a configured Cockpit Code model when available; if you have only external harnesses configured, `agy`, `claude`, `codex`, and `opencode` fall back to a separate tool-less session of the same harness (no MCP relay, no filesystem capabilities, fail-closed gate) and show a UI note, whereas `copilot`, `grok`, and custom ACP harnesses require a configured native Cockpit model for auxiliary work.
