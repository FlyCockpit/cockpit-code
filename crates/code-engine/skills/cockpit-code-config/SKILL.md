---
name: cockpit-code-config
description: Add or change cockpit-code providers, models, benchmarks, MCP servers and config.json settings.
---

# cockpit-code configuration

Use this skill when the user asks to add, change, enable or remove a cockpit-code **provider**, **model**, **benchmark**, **MCP server**, **web provider** or any **config.json** setting.

## Where the files are

Run `cockpit-code doctor` first. It prints `CONFIG=<dir>`. All files live there:

```
CONFIG/config.json          global settings (one file, no project layering)
CONFIG/providers/<id>.json  one provider per file; <id> is the file stem
CONFIG/mcps/<id>.json       one MCP server per file
```

`CONFIG` is `$COCKPIT_CODE_HOME`, else `$XDG_CONFIG_HOME/cockpit-code/` (an absolute path), else `~/.config/cockpit-code/`, or `~/.cockpit-code/` when `~/.config` does not exist. Always use the path printed by `doctor`.

A model is addressed as `<provider id>/<model key>`, for example `openrouter/anthropic/claude-haiku-5.5` (the provider file `openrouter.json` with the model key `anthropic/claude-haiku-5.5`).

## Credentials: always `${ENV}`

- **Never** write an API key into any file. Reference an environment variable instead: `"headers": {"Authorization": "Bearer ${MY_API_KEY}"}`.
- `${VAR}` is expanded only in provider `headers`, `baseUrl`, `command` (argv, stdin, cwd, env, discover argv), provider `usage.argv`, MCP `command`/`url`/`headers`/`env`, and `web.apiKey`.
- Do not read `.env` files, run `env`/`printenv`, or echo a key to check it. Tell the user which variable to export (for example `export MY_API_KEY=...` in their shell profile) and let them do it.
- An unset variable makes that provider or MCP file fail to load; `doctor` lists it under `skipped ...` and names the variable, never its value.

When you need model metadata (context window, max output, pricing, capabilities or modalities) for provider/model entries, look it up from models.dev; see [the endpoint and field-mapping reference](references/models-dev.md). `discover` and the provider's own API take precedence.

`cockpit-code init --provider <template> --key-env VAR --default-model provider/model --default-mode auto --safety-model provider/model` scaffolds configuration without storing secrets. Use `--json`, `--print-skill` and `--skill-target claude|codex|<path>` for agent setup; existing files are kept unless `--force`.

## Workflow for a change

1. `cockpit-code doctor` to find `CONFIG` and see what already loads (and what is `skipped`).
2. Read the existing file before editing it. Keep valid JSON (no comments, no trailing commas).
3. Make the smallest edit. New provider = new file `providers/<id>.json`.
4. If you don't know the API dialect, set your best guess for `type`, then run `cockpit-code doctor --probe <id>`. It makes one tiny request per dialect and prints `probe <Dialect>: accepted; suggested type="..."` for those that work. It never writes files: copy the suggestion into `type` yourself, and only after the user agrees if more than one dialect is accepted.
5. Run `cockpit-code doctor` again and confirm the provider/model appears and nothing is `skipped`. It prints `error: ...` and exits non-zero while no session could start (no enabled provider with a model or discovery, or a `defaultModel` or safety model that does not resolve; one its command provider still has to discover is only a warning). It also prints each model's effective concurrency limit, the helper models and whether web search is on.
6. Config reloads at the next turn boundary when a file changes; no restart is needed. A running agent keeps the tools it started with.

## Adding an HTTP provider (the common case)

`type` is required: `anthropic` (Messages API, `POST {baseUrl}/v1/messages`), `openai-chat` (`POST {baseUrl}/chat/completions`), or `openai-responses` (`POST {baseUrl}/responses`). `baseUrl` is the prefix before those paths.

Documented example (OpenRouter is only an example; any compatible gateway works the same way):

```json
{
  "type": "openai-chat",
  "label": "OpenRouter",
  "baseUrl": "https://openrouter.ai/api/v1",
  "headers": { "Authorization": "Bearer ${OPENROUTER_API_KEY}" },
  "reportedCost": { "from": "body", "pointer": "/usage/cost", "unit": "usd" },
  "models": {
    "deepseek/deepseek-v4.1-flash-1017": {
      "label": "DeepSeek V4.1 Flash",
      "description": "Fast, cheap generalist. Good for small edits and exploration.",
      "contextWindow": 100000,
      "maxOutputTokens": 8192,
      "reasoning": { "efforts": ["low", "medium", "high"], "default": "low", "normalized": { "max": "high" } },
      "capabilities": { "input": ["text"], "output": ["text"], "tools": true },
      "cost": { "inputPerMTok": 0.1, "outputPerMTok": 0.4 },
      "benchmarks": { "aa": 58, "costPerTask": 0.02 }
    }
  }
}
```

Rules worth checking every time:

- `description`: one line on strengths and when to use it. Agents read it when choosing subagent models.
- `capabilities.output` must be exactly `["text"]` for the model to be usable as a subagent. Any image/video/audio output makes it a media model, reachable through the `generate` tool (and as the chat model if it also outputs text).
- Anthropic models that declare `reasoning.efforts` must also set `"thinking": "adaptive" | "manual" | "none"`.
- `priorThinking` other than `keep` is rejected for `anthropic`, `openai-responses`, DeepSeek and OpenRouter.
- Benchmarks: add unknown benchmark keys to `config.json` `benchmarks` with the right `higherIsBetter` so ranking sorts correctly (cost-like scores are lower-is-better).

## References

Read only the one you need (paths are relative to this skill's directory):

- `references/providers.md`: every provider and model field (reasoning, cost, `reportedCost`, `priorThinking`, `selfEvaluateWrites`, `maxConcurrentContexts`, `compactAt`, `fallback`, `generateParams`, ...), media models, subagent eligibility.
- `references/command-providers.md`: `type: "command"` providers that wrap a CLI (argv placeholders including per-agent `{conversationId}` and prompt-family `{cacheKey}`, `output`, `history`, `discover`).
- `references/harnesses.md`: external coding harnesses (`agy`, `claude`, `codex`, `copilot`, `grok`, `opencode`, and custom ACP harnesses) as either the main root agent (`/model`, `--model harness:<harness>/<model>`, `defaultModel`, with tool-less auxiliary fallback for harness-only configs) or subagents, global/per-harness enable switches, `/harnesses` session toggles, ACP Registry installer (`/harnesses add`, `cockpit-code harnesses add`), and startup capability probing.
- `references/config-json.md`: every `config.json` key, including `permissions`, `subagents`, `helperModels`, `edit`, `benchmarks`, `web`, `harnesses`, `mcpSharing`, `skills.suggest`, `skills.suggestTimeoutSecs`, `skills.selector.model` and frozen `/goal` policy.
- `references/mcps.md`: MCP server files.

`goal` defaults: USD/time/token limits disabled; noProgressTurns 3; repeatedGapRounds 3; reviewPanel true; maxReviewRounds 3; usageResume max 3 and backoffSecs 30 (doubling to 300). See references/config-json.md. Changing config never changes a goal already created.

The agent contract tool is `criteria` (Monty `criteria.*`); `/goal` and the `goal` configuration section control autonomous runs.

Tool tiers use `tools.profile: "full" | "core"` in config.json, provider entries or model entries (model → provider → global; default full). Core keeps routine tools native and exposes extensions through script discovery. Profiles and callable catalogs are fixed per session/role/model; resume and forks preserve them. `enabled:false` still disables both native and script access. See the tool configuration section in `references/config-json.md` for examples.

LSP defaults auto-detect installed Rust, JS/TS, Python, Go and C/C++ servers only for languages present when the session starts. `lsp.<name>` partially overrides/adds a server; `enabled:false` disables a default. `init`/`doctor` show detections and install hints without downloads. Server resolution and LSP availability freeze per session; see `references/config-json.md` for names and fields.

Use grep for repository text and code for syntax. `tools.search(query=...)` discovers allowed capabilities.

Core includes native code (20 root / 22 tree child / 16 flat child tools before disables, including `heartbeat`, plus `terminal`, `user_script` and `user_queue` when the interactive frontend opts in). Graph, context_pack, change_impact, release_asset and open_asset are script-only in every profile.

Monty discovery is `tools.list()` (name and one-line summary of every callable tool, no limit) / `tools.search(query=..., limit=10)` / `tools.describe(name=...)`; `mcp.search/describe` are metadata aliases. File text uses grep(pattern=...), including any configured rename. Discovery never exposes disabled or role-forbidden schemas; a failed MCP server is listed as `(unavailable)` with its error. A script's final value must be None or JSON-compatible: anything else is an error that keeps what the script printed.

A direct `shell` call waits `yieldMs` (0–600000 ms; default 15000, 1000 with `tty:true`), counted from the command's start, not from a pending approval. A command still running then continues as a background job: the result carries its jobId and output so far. `background:true` does this at once. In script, `shell` without yieldMs/tty/background waits for the end. `timeout_secs` (1–600) is a hard kill limit from the command's start and also applies once it runs in the background; without it there is no limit, except 120 s when a script waits for the end. `tty` (default false) uses a PTY. `tty` and `background` commands, and script calls with an explicit `yieldMs`, take input: native `jobs {action:"input", jobId, chars}` / Monty `jobs.input(...)` sends stdin or polls with empty chars. Per-tool overrides (`tools.<name>`) may rename shell/jobs and describe these parameters without changing their types. Existing frozen sessions keep their historical schemas; start a new session for these additions.

`shell.shell` is optional: `sh`, `bash`, `zsh`, `fish`, `dash` or `ksh`, when installed on the PATH. The default is bash if installed, else sh, never the login shell. The shells are resolved before a session's first message and stay fixed when it is resumed; the tool description names them, and an unknown or missing shell is refused with the available list. Commands run with `-c` in the session's environment without startup files: `bash --noprofile --norc -p` (which also skips `BASH_ENV` and exported functions), `zsh -f` (zsh still reads the system-wide `/etc/zshenv`), `fish --no-config`; sh, dash and ksh read none. Only sh, dash and bash commands can be proven read-only or get a session grant (per shell); zsh, fish and ksh commands are always reviewed or asked about, except in `yolo`. Windows shells will come with Windows support.

Files an agent has read, or in directories it subscribes to, that change while its own shell command runs count as that command's changes: the result lists them (with small diffs) and no "changed" notice follows. A simultaneous edit by you cannot be told apart and appears in that list. Files another agent wrote with `write`/`edit` are never counted; while another agent's shell command also runs, only files the command names are, and the rest stay ordinary change notices. A list too long for the result is saved to a session file that the result names. A change a running background command made is noticed at the next model request; its final report lists what had not been noticed yet.

`shell.cwd` is an optional string resolved against the agent cwd; it changes execution directory without widening permission or scope policy. Tool descriptions identify cross-session/other-agent/external content as untrusted data. These defaults apply to new frozen tool surfaces; Tool description overrides continue to take precedence.

Monty `store(key,value)` / `load(key)` provide agent-local JSON across fresh VMs, capped at 1 MiB serialized total and 1,024 keys (keys 1–256 bytes). Missing load returns None; updates over the cap leave earlier values intact. State clears on agent end/restart and is not secret storage. Names store/load are reserved for new tool renames. There is no config knob for the cap.

The user-action tools are `terminal`, `user_script` and `user_queue` (renamable/disableable via `tools.<name>`). They enter the callable catalog only when an interactive frontend opts in before tool freezing; headless (`-p`) and ACP sessions omit them everywhere, including Monty discovery. No configuration can bypass this frontend requirement. They are offered in every mode: in `manual` and `auto` the agent chooses `wait: "blocking"` or `"whenever"`; `yolo` and `unattended` never wait for a person, so a blocking request is treated as `"whenever"` there. Every queued `terminal` command and `user_script` is reviewed by the safety model with `"runner": "user"` and `builtin/safety-user-run.md` before being shown; warnings appear next to the item (highlighting secret exposure, writing secrets to agent-readable paths, unexpected network destinations, destructive commands or prompt mismatches) and never block or substitute a call ("not reviewed" if the safety model is unavailable). Queued items persist per session in `/queue` across restarts; acting after the asking agent ended resumes that agent with the result (or routes to its parent or the session inbox). Agents manage only their own and descendants' items via `user_queue` (native or Monty `user_queue.list/cancel/modify`): `modify` is allowed only before the user opens the item (re-runs safety review and marks `[changed by the agent]`); `cancel` is always allowed.

`user_script` runs a Monty Python script after the user reviews, optionally edits (inline or `$EDITOR`, triggering a fresh safety review) and runs it; the user's run pre-approves inner calls while path/cwd scope rules still apply, and CPU/call budgets exclude time spent waiting for user input. Only inside `user_script` are `user.secret(prompt=...)`, `user.text(prompt=..., default=None)`, `user.confirm(prompt=...)`, `user.choose(prompt=..., options=[...], multiple=False, allow_custom=False)` and `user.format_secret(template, *args)` available (never in the agent's normal `script` tool). `user.secret` returns an opaque sealed handle that fails conversion, printing, comparison, slicing, hashing and `store`; the host substitutes raw bytes only at tool dispatch and redacts the secret as `[secret]` across journals, transcripts, events, debug logs, ACP views, errors and shared output. Known gap: a tool or MCP server can still store or misuse a secret itself. Output sharing follows the `terminal` rule (`share: "status"` default; `share: "output"` only if kept by the user; secrets never).

For `terminal`, arguments `prompt`/`command`/`cwd`/`share`/`wait`/`mode` have fixed types (`share` defaults `status`, `wait` `blocking`, or `whenever` in `yolo` and `unattended`, `mode` `interactive`). `mode: "command"` (needs `command`) runs one command: the user may edit the proposed line, Enter runs it and the shell exits with its status. The result has `ended` (`shell_exited`, `closed_by_user` or `cancelled`), `shell`, `shellStatus`, `commands` (at most the last 50 with `status` and `ranProposed`), `proposedSubmitted`, `userVerdict` (`worked` or `did_not_work`), the user's note and any shared output. Private PTY bytes never use output files; the engine disables startup/history files and core dumps and retains a bounded private 256 KiB tail (shared ≤64 KiB).

`heartbeat` (native and Monty `heartbeat.set/list/stop`) is available in every mode, including headless and ACP. `set` requires `intervalSecs` (minimum 300 / 5 minutes, max 86400) and bounded `maxDurationSecs` (`>= intervalSecs`, max 7 days), with optional `count` (`count: 1` for a one-shot check-in) and `label`, capped at 4 active per agent and 16 per session. Each check-in arrives as a new turn with a short status summary (queued items, jobs, changed files). Heartbeats end with the session or when a `/goal` completes or is cleared, and can be listed/cancelled in the TUI via `/heartbeats`.

External harnesses (`agy`, `claude`, `codex`, `copilot`, `grok`, `opencode`, and custom ACP harnesses) run as either the **main root agent** (`/model`, `--model harness:<harness>/<model>`, or `defaultModel`) or **child subagents** in the session tree (`harnesses.enabled` and `harnesses.<name>` in `config.json`, plus `/harnesses` session toggles and `/harnesses add <id>` for verified ACP Registry installs). Permission requests bridge through Cockpit Code's permission mode and actions pre-approved by the harness's own settings display as `approved by <harness> settings` (OS isolation is separate from permission gating). External roots support live mid-turn steering for `claude` (`_session/steering`), `codex` (`turn/steer`), and opt-in custom ACP harnesses (with `/steer` resolution on indeterminate delivery), while `agy`, `grok`, `opencode`, and default `copilot` queue mid-turn input for the next turn (`Interrupt` still cancels); child subagents steer mid-turn for `claude`, `codex`, and `agy` and at turn boundaries for the rest. Cockpit Code shares MCP servers and session tools with harnesses over a per-session loopback relay (`mcpSharing.enabled` globally, `"share": true|false` in `mcps/<id>.json`). See `references/harnesses.md`.

## No models, or a provider without its models

The TUI starts with the last discovered lists and refreshes due ones in the background; it shows "discovering…" until the first list arrives. If no model is available, its notice names each provider file and the reason. `cockpit-code provider discover <id> --refresh` prints the full reason; ctrl+r in `/model` refreshes by hand, ctrl+d makes a model the default. See `references/command-providers.md`, Discovery.

## What agents are told, and session behavior

- Each agent's tool instructions are generated from the tools it really has, with renames and disabled tools applied. They are fixed for the session, apart from the user terminal (above).
- A session setting (mode, model, effort, safety model, MCP servers) is announced only when its effective value changed: once per key, at the agent's next model boundary, and not at all if it changed back.
- `task` calls of one response run in parallel, in tree and flat mode (`subagents.maxConcurrentChildren`). A message the user types while root waits for tasks or `jobs wait` ends the wait; the work goes on as background jobs. Root's `jobs wait` is 30 s by default outside `unattended`.
- A `/compact` sent during a turn runs when the turn ends, before queued messages.
- Root compacts by itself at `compactAt` (80% of the context window) and goes on with its turn in `auto`, `unattended` and `yolo`; in `manual` it only suggests `/compact`. Recent steps stay beside the summary, and the transcript says how many.
- After a successful `write`/`edit`, arguments over 1 KiB are replaced in the history by a placeholder naming the file. Writing such a placeholder back is refused: read the file.
- Each session has a private scratch directory (`CACHE/scratch/<session>`, `TMPDIR` of the agent's shell commands unless another user could replace it), deleted when it closes; file writes there need no review unless it lies inside the session directory. Writes to `/tmp` and the system temporary directory follow the rules for the session directory, except other users' files, credential-like names, Cockpit Code's own directories and links that lead out. Reads and session shell grants are not widened.
