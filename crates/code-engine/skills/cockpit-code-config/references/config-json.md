# config.json

Every key is optional. Unknown keys are ignored, except inside `tools`, `helperModels` and `harnesses`, where they are errors. A syntax error in `config.json` stops cockpit-code from starting (provider and MCP files fail individually instead), so validate with `cockpit-code doctor` after editing.

```json
{
  "defaultModel": "anthropic/claude-opus-5-5",
  "tools": { "profile": "full" },
  "permissions": {
    "mode": "manual",
    "autoModel": "anthropic/claude-haiku-5-5",
    "autoVariations": 3,
    "reviewTimeoutSecs": 60,
    "reviewSlotWaitSecs": 600,
    "prompts": { "toolCall": "safety-tool-call.md", "writeEdit": "safety-write-edit.md" }
  },
  "subagents": { "maxDepth": null, "maxConcurrentChildren": 4, "maxTotalAgents": null },
  "script": { "cpuSecs": 10, "maxCalls": 1000 },
  "benchmarks": {
    "aa": { "label": "Artificial Analysis index", "higherIsBetter": true },
    "costPerTask": { "label": "Cost per task", "unit": "USD", "higherIsBetter": false }
  },
  "web": { "provider": "firecrawl", "apiKey": "${FIRECRAWL_API_KEY}" },
  "systemPrompt": "system.md",
  "theme": "auto"
}
```

| Key | Default | Notes |
|---|---|---|
| `defaultModel` | none | `provider/model` for new sessions. Ctrl+D in the TUI's `/model` writes it here, leaving the rest of the file as it is. |
| `tools.profile` | `full` | `full` \| `core`: which tools are native (see below). Nothing else goes in this object; per-tool overrides live in `tools.json`. |
| `permissions.mode` | `manual` | `manual` \| `auto` \| `unattended` \| `yolo`. |
| `permissions.autoModel` | none | Safety sidecar for `auto`/`unattended`; must take and produce text. Ctrl+D in the TUI's `/model safety` writes it here. A command provider's model that is not in its model list yet is discovered in the background ("Discovering safety model…"); only gated calls wait for it. If discovery fails or does not list it, `auto` offers Retry, another safety model for this session, or manual approvals, and `unattended` refuses the call with the reason. The session never switches its safety model or mode by itself. |
| `permissions.autoVariations` | `3` | Candidates generated when the sidecar answers "improve". |
| `permissions.reviewTimeoutSecs` | `60` | 1–3600. Deadline of one safety review, including waits for project guidance trust, the reading of your messages for the approval ledger and (only in `unattended`) the discovery of the safety model, and of the "improve" selection after it. Time a review's requests and the reading of your messages spend waiting for a model slot (another call streaming on a provider at its `maxConcurrentContexts`) does not count; see `reviewSlotWaitSecs`. The "improve" selection's own waits for its model do count (on timeout it keeps the reviewed original). A `selfEvaluateWrites` selection has the same deadline of its own. On timeout `auto` asks you and `unattended` refuses the call with "safety review timed out after 60s"; a timed-out selection keeps the original. |
| `permissions.reviewSlotWaitSecs` | `600` | 1–3600. How long one safety review may wait in total for model slots, on top of `reviewTimeoutSecs`; each request that reads your messages for the approval ledger may wait as long. A review only ever waits for calls already streaming and for safety reviews queued before it (reviews go before every other call), so this matters for providers with few slots, such as a command provider with `maxConcurrentContexts: 1`. When it runs out, `auto` asks you and `unattended` refuses the call with "safety review timed out: no model slot came free within 600s". |
| (not configurable) | | In `auto`/`unattended`, `read`, `grep` and `glob` inside the session root and shell lists of simple read-only commands (`cd DIR; head f`, `git log \| head`) there need no review unless a path looks like a credential. Other reads are reviewed; one judged safe covers that tool in that directory for the session, never hidden or credential files. The safety model reads in the session root and git root, and also the exact files a reviewed shell command names to run or feed in (a script of sh, bash or dash, found outside the session and temp dirs, `./x`, `source ./x`, curl/gh file operands, `<` input; env vars such as `$TMPDIR` expanded as the command gets them, symlinks resolved), up to 128 KiB, never credential stores; if one it read changes before the command runs, `auto` reviews again and `unattended` refuses. |
| `permissions.prompts.toolCall`, `permissions.prompts.writeEdit` | built-in | Markdown files replacing the safety prompts; relative to `CONFIG`. |
| `permissions.reviewerGuidance` | none | Text, or a Markdown file relative to `CONFIG`, appended to both safety prompts (see below). |
| `subagents.mode` | `"tree"` | `subagents` is an object; mode is `"tree"` or `"flat"`. |
| `subagents.maxDepth` | `null` (unlimited) | |
| `subagents.maxConcurrentChildren` | `4` | Per parent. Further `task` calls in the same response wait for a slot while a foreground sibling runs. |
| `subagents.maxTotalAgents` | `null` | Live agents across the tree. |
| `script.cpuSecs`, `script.maxCalls` | `10`, `1000` | Limits for the `script` tool. |
| `edit.fuzzyFallback` | `true` | When `old_string` is not in the file exactly, `edit` may match similar text (whitespace, indentation, escapes, close blocks). A non-exact result names its match stage and shows the text it replaced, capped at 3 KiB. `false` requires an exact match for every edit; a single call can ask for that with the tool argument `exact: true`. |
| `helperModels.image`, `helperModels.audio`, `helperModels.video`, `helperModels.pdf`, `helperModels.file` | none | `provider/model` that reads this input type for a model whose `capabilities.input` lacks it. Attachments, `read_image` and `read_video` files then reach the active model as the helper's text report, labelled as such, for the rest of the session. A file opened again (`open_asset`) is read again for the task at that time; earlier reports stay. Counted in usage (kind `helper`); refused in exclusive mode unless it is the exclusive model. Without a helper the request fails and names the key. `file` is any other binary. Helpers also describe the files of their type before they leave the context (providers.md). `cockpit-code doctor` lists and checks them. |
| `assets.keepTurns` | `3` | User turns (a message and all work until its answer) after which an image, audio, video, PDF or other file that the agent did not release leaves its context; a positive number, `assets.keepTurns` of a model wins (providers.md). |
| `generate.maxOutputBytes` | `4294967296` (4 GiB) | Hard ceiling per `generate` output (raw provider response, decoded media, command `outputFile`). Output stays in memory up to 64 MiB (response) / 256 MiB (decoded media), then spills to a private temp file under the session directory; exceeding the ceiling fails the call. |
| `skills.suggest` | `true` | Before the agent's first request for each user message and subagent task, a selector model suggests up to 3 installed skills in a `<skill-suggestion>` block after the message (it suggests only; the agent loads one with `skill`). It runs when the agent has the `skill` tool and at least one model-invocable skill (the bundled config skill counts). It reads only the typed words (or the task text) and the skills, never tool output or files; its reason stays out of the agent's context (`cockpit-code skills <session-id>` shows it). The skill catalog is never in the prompt: with `false`, agents find skills only with `skills.search` / `skills.read` in `script`. |
| `skills.suggestTimeoutSecs` | `15` | 1–120 seconds. The first model request for a message or task waits at most this long, including model-slot waits; on timeout the agent starts without a suggestion. |
| `skills.selector.model` | none | Selector model; defaults to the safety model (`permissions.autoModel`), else the agent's own model. |
| `guidance.enabled`, `guidance.model`, `guidance.maxItems` | `false`, the author's model, `5` | After a successful write or edit, the selector model adds at most `maxItems` (1–5) fitting items from the guidance library (built-in, `CONFIG/guidance/`, trusted `.cockpit-code/guidance/`). |
| `subscribe` | `[]` | Directories (at most 32, relative to the session directory) whose changes the root agent of a new session hears about. |
| `sharedPaths` | `target/`, `node_modules/`, `.git/` and common lock files | Globs inside the session directory that any agent may write without asking the owner of the write scope; permissions still apply. Setting it replaces the list. |
| `benchmarks.<key>.label`, `benchmarks.<key>.unit`, `benchmarks.<key>.higherIsBetter` | none; `higherIsBetter` true | `label` is required. Register every benchmark key used in provider files so `models rank` sorts the right way. |
| `web.provider` | none | `firecrawl` \| `tinyfish`. Without it `web_search` is not offered to agents and `web_fetch` does a plain HTTP GET (no JavaScript; text, HTML, XML or JSON; redirects are returned, not followed). Whether an agent has `web_search` is fixed when it starts, so start a new session after setting this; a changed provider, key or URL applies to the next call. `cockpit-code doctor` shows whether search is on. |
| `web.apiKey` | none | Must be exactly one `${VAR}` reference such as `"${FIRECRAWL_API_KEY}"`; a literal key is a config error. Expanded when a web tool runs. |
| `web.baseUrl` | provider default | Self-hosted Firecrawl, or a proxy. For TinyFish it replaces both hosts (`{baseUrl}/search`, `{baseUrl}/fetch`). |
| `systemPrompt` | `CONFIG/system.md` if present | Markdown file replacing the built-in system prompt. |
| `theme` | `auto` | TUI: `light`, `dark`, or `auto` (the terminal's background). |
| `attention` | `bell` | TUI signal when a prompt waits or a turn ends: `bell` (the terminal bell and a title marker), `desktop` (also an OSC 9 / OSC 777 notification) or `off`. |
| `mouse` | `true` | TUI mouse capture. |
| `vim` | `false` | TUI composer vim mode. |
| `toolView` | `condensed` | TUI tool-call view. `condensed` groups consecutive tool calls into one collapsible block (`/verbose` and `/condensed [default]` switch at runtime); `verbose` shows every call on its own row. |
| `pasteCollapseLines` | `8` | TUI: a paste of at least this many lines (or over 800 characters) becomes a chip. |
| `modelSwitchWarnMinutes` | `60` | 0 turns the warm-cache warning off. |
| `queueDefault` | `next-turn` | `next-turn` \| `steer` \| `interrupt`. A message sent while foreground `task` calls run, or while root is in `jobs wait`, is queued as `steer` instead of `next-turn`. |
| `steerBackgroundSecs`, `steerMinWaitSecs` | `60`, `15` | When a steer backgrounds a running foreground call. Root's `task` calls move at once. |
| `lsp.afterWrite`, `lsp.afterWriteMs` | `errors+warnings`, `1500` | Diagnostics after a write (see below). |
| `lsp.<name>.enabled`, `lsp.<name>.command`, `lsp.<name>.args`, `lsp.<name>.fileGlobs`, `lsp.<name>.rootMarkers` | shipped servers | Override or add a language server (see below). |
| `goal.limits.maxUsd`, `goal.limits.maxMinutes`, `goal.limits.maxTokens` | none | Limits of a `/goal` run. |
| `goal.noProgressTurns`, `goal.repeatedGapRounds` | `3`, `3` | Pause a stuck goal. |
| `goal.reviewPanel`, `goal.maxReviewRounds` | `true`, `3` | Review of a root goal. |
| `goal.usageResume.max`, `goal.usageResume.backoffSecs` | `3`, `30` | Retries after a usage limit; `max` 0 turns them off. |
| `harnesses.enabled` | `true` | Global switch ("Allow external harnesses") enabling or disabling external harnesses (built-ins and custom ACP harnesses). |
| `harnesses.<name>.enabled`, `harnesses.<name>.path`, `harnesses.<name>.adapterPath`, `harnesses.<name>.autoDownloadAdapter`, `harnesses.<name>.npxFallback`, `harnesses.<name>.startupTimeoutSecs` | all built-in harnesses enabled; timeout `60` | Per-harness settings for built-ins (`agy`, `claude`, `codex`, `copilot`, `grok`, `opencode`) and custom ACP harnesses (see `references/harnesses.md`). |
| `harnesses.<name>.protocol`, `harnesses.<name>.command`, `harnesses.<name>.args`, `harnesses.<name>.env.<VAR>`, `harnesses.<name>.writeTextFile`, `harnesses.<name>.models`, `harnesses.<name>.midTurnSteer`, `harnesses.<name>.askPermissionOption` | custom: `writeTextFile: false` | Custom ACP harness definition (`protocol: "acp"`, `command`, `args`, `${VAR}`-expanded `env`, safe default `writeTextFile: false`, optional static `models`, `midTurnSteer` hint, and `askPermissionOption` ask-every-time hint). |
| `harnesses.<name>.registry.id`, `harnesses.<name>.registry.version`, `harnesses.<name>.registry.distribution`, `harnesses.<name>.registry.sha256`, `harnesses.<name>.registry.package`, `harnesses.<name>.registry.url` | none | Provenance metadata recorded when installing a verified agent from the public ACP Registry via `/harnesses add` or `cockpit-code harnesses add`. |
| `mcpSharing.enabled` | `true` | Share cockpit-code's MCP connections with child harnesses via the per-session loopback relay (individual servers in `mcps/<name>.json` also have `"share": true\|false`). |

## Autonomous goal policy

`goal` in config.json defaults to:

```json
{"limits":{"maxUsd":null,"maxMinutes":null,"maxTokens":null},"noProgressTurns":3,"repeatedGapRounds":3,"reviewPanel":true,"maxReviewRounds":3,"usageResume":{"max":3,"backoffSecs":30}}
```

Reaching a limit pauses the run; maxMinutes counts active work, excluding owner approvals, blocking questions and usage backoff. `null` disables a limit. The counters, `backoffSecs`, `maxUsd` and `maxMinutes` must be positive. Usage retries double the backoff up to 300 seconds. The policy and execution/review model configuration are frozen when `/goal` starts; reloads affect future goals. Restart always pauses the goal. `/goal pause|resume|edit|clear` controls its lifecycle. `cockpit-code -p "objective" --goal` drafts and approves automatically; `--json` ends with the contract and exitCode (0 complete, 3 roadblocked, 4 paused, 75 persistent usage limit, 1 error). The review panel defaults on for root goals and is opt-in for children via task review=true.

`permissions.reviewerGuidance` accepts inline text or a CONFIG-relative Markdown
file. It is appended to both reviewer prompts. Project guidance at
`.cockpit-code/reviewer-guidance.md` follows it only after user trust; hashes live
in DATA and changes need renewed trust. Headless ignores untrusted project text.
In `yolo` and `unattended` a turn goes on without untrusted project text and the
trust request stays open for the user. Agent edits of it ask in `manual` and `auto`,
go to the safety model in `unattended` and run without asking in `yolo`. An edit no
user approved is never trusted: it is undone and offered to the user as such a request.

A review sees the action, the agent's open goals and its latest message. A
subagent's review also sees what you recently typed to the root agent (the last 8
messages, 1000 characters each, 4000 in all). Pastes, skill bodies and embedded
files are left out, so their text cannot speak for you.

Every review also gets the session's approval ledger: what you allowed or ruled out
in your messages, as whole paragraphs, word for word, with the message's time. After
you send a message the safety model reads what you typed in it, and only that, and
names the paragraphs that allow or rule something out; the engine takes their text
from your message. Agents, files and tool output cannot add entries, and answers to
agents' questions and feedback on a denied call are not read. An entry is evidence for the reviewer, which still
judges each action and never extends it to a broader one. A permission for one time
is not kept as a standing one, and reviews see it marked as for one time only. When the
reader is sure you gave it for one time ("you may push once"), and it is a whole short
paragraph, one action of the agent you said it to may use it: a review that approves an
action because of it names it, the engine records the use at once (journaled, also
across resume), and later reviews see it as used. It ends unused at your next message,
prompt answer, question answer (also choosing to discuss it), proposal, scope or goal answer or goal edit to that agent (a prompt the
engine sends root after you act, such as a goal's draft or, outside a
goal, a resolved roadblock, counts too, so a one-time permission in a `/goal` objective
ends with its draft), and a fork never inherits it. Two calls at once cannot both use it; a use the engine cannot record refuses the
call (`unattended`) or asks you (`auto`). An action allowed in another way (a session
grant, or a review that finds it safe without it) does not use it up; reviews are told
it covers no repeat of an action already done another way. A message you queue for the
agent ends it at once, before it is delivered; so does a decision review, a closed
or shared terminal, a compaction focus, stopping it or its job, a local command or a
private chat about its work. Actions in a side chat or a question's
fork never use it. A permission in a paragraph
over 800 characters or a message over 48 KiB is not kept; the newest 60 permissions and every restriction are.
While there are any, or a permission that was not kept (for one time, or too long),
every read outside the session directory is reviewed anew, and each new message of
yours drops the outside reads kept before it. Reviews also learn who wrote the latest
message the agent got (`user`, its `parent`, another agent, or the `harness`): only
your own messages speak for you. Where an agent copies the words of a permission that
ended, a review sees them as ended, unless you said them again to that agent or to root.
A new message's reading runs beside your turn. Reviews wait for it within their own
deadline (its waits for a model slot count against `reviewSlotWaitSecs`
instead), and a review that a new message or a revocation overtakes runs again. With
`maxConcurrentContexts` on the safety model or its provider, and in `manual` and
`yolo` mode, messages are read when a review first needs them; when no review waits
for a reading any more it stops, and the next review's reading goes on where it
stopped. A message that twice gets no further before the waiting reviews run out of
time is kept as one that could not be read (see below); stopping a turn never counts. A message that cannot
be read (two failed tries) ends the permissions given before it, since it may have
withdrawn them, and is kept whole as something that may rule things out; it allows
nothing, and reviews see it marked so. When what
you ruled out outgrows a review (96 KiB), reviews fail; no front end can end entries
yet, so start a new session then. The
ledger is journaled with the session: resume, fork and compaction keep it, and a fork
never revives a permission you revoked.

Tool definitions live in `CONFIG/tools.json`, keyed by canonical tool:
`{"read":{"name":"inspect_file","description":"Read a file.","parameters":{"path":{"description":"File path"}}},"shell":{"enabled":false}}`.
Provider and model `tools` maps override individual global fields (model wins).
The separate native tier setting is `"tools":{"profile":"full"}` or `"core"`
in config.json. Provider/model `tools` objects may mix `profile` with canonical
tool overrides, for example `"tools":{"profile":"core","grep":{"name":"find_text"},"lsp":{"enabled":false}}`.
Profile precedence is model, provider, global; the default remains `full`.
Core exposes 20 root tools (read, write, edit, shell, grep, glob, code, script, history,
question, heartbeat, answer, escalate, message, task, agents, jobs, scope, criteria, skill;
plus terminal, user_script and user_queue when an interactive frontend opts in).
Tree children add report/compact; flat children drop task/agents/message/answer/
escalate and retain compact (16 tools before user-action tools). Disabled tools reduce those counts.
Code intelligence, models, ledger, web and eligible media remain
callable through Monty: `print(tools.search(query='lsp'))`, then
`print(tools.describe(name='lsp'))` and call the described keyword function.
The system prompt's tool section is generated from the agent's own frozen tools
(role, depth, flat/tree, profile, renames and disabled tools): it lists the native
tools and, when `script` is available, the script-only ones (a script-only user
terminal is announced by a notice instead). Renamed or
disabled tools are renamed or left out there too.
Core changes advertisement only. `enabled:false` removes both surfaces;
flat-forbidden tools never return through discovery. Native definitions and the
callable catalog freeze per session/role/model before its first request; resume,
compaction, continuations and hidden forks preserve them, except that a compacted
or fresh cold context adds or removes the native user terminal by the current
mode. Script discovery exposes the user-action tools (`terminal`, `user_script`, `user_queue`) whenever an interactive frontend opts in (non-blocking `wait: "whenever"` only while unattended or yolo (a blocking request there is treated as whenever); hidden in ACP and headless `-p`) and hides the web tools while exclusive `blockNetwork` is on. Start a new session
to apply changed tiers/overrides. Keep full unless per-model comparison supports
core; it is opt-in.
Only name/description/parameter descriptions/enabled may change; shape is fixed.
Names must be unique Python identifiers and avoid reserved keywords/namespaces (only `shell` may be named bash).
Changes apply to new agent profiles; Monty keeps canonical aliases. `init` writes
managed defaults and upgrades untouched entries, preserving edits and deletions.
The `shell` tool was once named bash: rename an edited entry of that name to `shell`
(`doctor` reports it). A session from before keeps the name it was frozen with.

LSP auto-detects installed binaries for project languages at session start (gitignore-aware scan, up to 100,000 entries). Shipped names are `rust` (rust-analyzer), `typescript` (typescript-language-server --stdio), `python` (basedpyright-langserver --stdio, then pyright-langserver), `go` (gopls), `cpp` (clangd). No servers are downloaded. `init`/`doctor` show detections and missing-binary install hints for observed languages.

`lsp.<name>` partially overrides defaults: `command`, `args`, `fileGlobs`, `rootMarkers`; omitted fields inherit, explicit empty arrays replace. `enabled:false` disables a default; arbitrary names add servers. For example `{"lsp":{"cpp":{"enabled":false},"python":{"command":"pyright-langserver"}}}`. Both binary availability and matching project files are required. The resolved map, including an empty map, is persisted in the session; config/PATH/new language changes need a new session. No matching server means no native or script LSP tool.

LSP also accepts `lsp.afterWrite`:
`"errors" | "errors+warnings" | "off"` (default errors+warnings) and
`lsp.afterWriteMs` (positive milliseconds, default 1500). Successful write/edit
results show only introduced diagnostics (errors first), with pre-existing counts,
capped to 20 lines. Timeouts/no matching server never fail a write. A model may
set `"lsp":{"afterWrite":"off"}` (or errors/errors+warnings) to override global
behavior; afterWriteMs can also be overridden per model.

Use grep for repository text and code for syntax. Tool overrides must name a current tool; unknown names are configuration errors.

`code` is native in core. `graph`, `context_pack`, `change_impact`, `release_asset` and `open_asset` are Monty-only in both full and core. The bounded heuristic results of the first three cannot prove absence or correctness.

Code outline uses name/symbol_kind filters and 1-based offset/next_offset pages (default 40, max 100 items, 5000 item bytes). Large limit values do not bypass the byte bound. Impact limit defaults 20/max 200, bounds nested lists and total response bytes; inspect counts/truncated. History query/get keeps literal agent records and adds sourceAgent metadata. These are tool behaviors, not configuration switches.

Discovery accepts `tools.list()` (name and one-line summary of every callable tool, including `mcp.<server>.<tool>`, no limit; `dir()` is blocked), `tools.search(query='semantic references', limit=3)` (ranked results, default 10/max 100) and `tools.describe(name='lsp')`. `mcp.search`/`mcp.describe` alias the same allowed catalog. They do not execute a file search: use the configured grep name with pattern/path/glob. Renames remain callable through their canonical aliases; disabled/flat-forbidden schemas stay unavailable.

### Interactive engine tools

`shell` adds tty (boolean), yieldMs (0–600000 integer, default 15000, tty default 1000), timeout_secs (1–600 integer, a hard kill limit that also applies to background jobs; default none, 120 in a script that waits), shell (an installed sh, bash, zsh, fish, dash or ksh; default bash, else sh) and cwd (string relative to agent cwd). In `yolo` and `unattended`, password and login prompts of `sudo`, `ssh` and `git` fail at once instead of waiting (a `tty` job can still show a `sudo` prompt). `jobs` adds action `input` with `jobId`/`chars`; input is permission-gated as a mutation, including empty polls. These are tool arguments, not global config keys. `terminal`, `user_script` and `user_queue` are configurable via `tools.<name>` (rename, description, enabled), eligible only with an explicitly capable interactive frontend, never in headless/ACP, and non-blocking (`wait: "whenever"`) only while unattended or yolo (a blocking request there is treated as whenever). Every queued `terminal` and `user_script` action is reviewed by the safety model (`runner: "user"`, warn-only); `user_script` supports `user.secret/text/confirm/choose/format_secret` with opaque sealed secret handles substituted only in the host and redacted everywhere (known gap: a tool or MCP server can still store or misuse a secret itself). `heartbeat` is available in every mode (minimum 300s interval, bounded `maxDurationSecs`, optional `count`, max 4 active per agent / 16 per session, ends with the session or goal completion/clear). There is no config override for frontend capability, private sharing limits, secret sealing, heartbeat floors/caps, or the script store cap. Monty `store`/`load` are reserved names for new tool renames; state is per agent, memory-only, ≤1 MiB/1024 keys and cleared at agent end/restart. Frozen native/catalog schemas and descriptions stay unchanged in existing sessions.
