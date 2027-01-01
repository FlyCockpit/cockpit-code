# Changelog

All notable changes to Cockpit Code are documented in this file.
The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## 1.2.0 - 2026-12-31

### Added

- Condensed tool calls: consecutive tool calls form one block that shows what is running now, in the agent's own words, and can be expanded. Errors, refused reviews, questions, edited files and subagents stay visible. It is the default; `/verbose` and `/condensed` switch it, and `/verbose default` or `/condensed default` saves the choice (`toolView`).
- The main agent compacts its context by itself at 80% (`compactAt`) in `auto`, `unattended` and `yolo`, and goes on working. In `manual` it still only suggests `/compact`.
- A verified one-line install script for Linux and macOS.

### Changed

- Compaction keeps the agent's recent steps word for word, also in a long run after one prompt, and says how many it kept. If they do not fit, it keeps fewer instead of failing, and long tool results or a very long message are shortened with a pointer to the history.
- `yolo` and `unattended` never wait for a person. Questions are collected for you to answer later while the agent goes on. In `unattended`, the safety model refuses with a reason, so the agent can write a better call. In `yolo` there are no restrictions.
- Models from a ws-model-proxy server are read with their image support, context size and reasoning levels. The model list is refreshed in the background, and a context limit that a provider states in an error is remembered.
- The tokens used are shown also when a model's limit is unknown.
- Startup is faster: terminal checks no longer block it, and language servers are found in the background.
- Safety reviews of several tool calls in one turn start together; the calls still run in order.
- Agents write short updates between tool calls.
- Upgraded dependencies within the seven-day release-age policy.

### Fixed

- Safe commands that only search for or assign words like `token` no longer ask as if they read credentials.
- Model discovery warns only about harnesses that are installed.
- The first word of an answer is no longer cut off from the rest by the last words of the thinking.

### Security

- No approval rests on a script whose `PATH` entry leads to a kernel path.
- Updated `zbus` for RUSTSEC-2026-0724 and RUSTSEC-2026-0740.

## 1.1.3 - 2026-12-21

`v1.1.2` was tagged before `about.toml` was synced with `deny.toml` for `monty 1.7.0`'s `Python-2.0.1` license and was not published; `1.1.3` includes all changes since `1.1.1`.

### Changed

- Raised the `shell` tool's `timeout_secs` limit from 600 to 86400 seconds (24 hours) and clarified that omitting `timeout_secs` on background or yielded jobs leaves them without a timeout.
- Placed Unix per-session scratch `TMPDIR` directories under a short private OS-temp root (`/tmp/cc-<uid>/<short-id>`, `/private/tmp/cc-<uid>/<short-id>` on macOS) so Unix-domain sockets inside `$TMPDIR` stay well within `UNIX_PATH_MAX`, preserving ownership, anchor, writability, `O_NOFOLLOW`, and `flock` guards with fallback to the cache directory.
- Upgraded workspace dependencies within the seven-day release-age policy (`monty 1.7.0`, `http 1.6.0`, `rustls 0.23.49`, `notify 9.0.0`, `brush-parser 0.5.0`, `serde-saphyr 3.1.0`, `windows-sys 0.101.0`, `htmd 0.7.0`, `getrandom 0.4.4`, `similar 3.3.0`, `tokio 1.54.2`, `tree-sitter 0.27.3`, `agent-client-protocol-schema 1.25.0`), updated configured provider, MCP, and web API key headers to byte-based `http::HeaderValue` construction, updated TLS key-exchange assertions to rustls 0.23.49 defaults (hybrid X25519MLKEM768 with classical P-384 fallback share), synced `about.toml` with `deny.toml`'s `Python-2.0.1` license allowlist with a regression test, and updated the `dtolnay/rust-toolchain` action SHA in CI and release workflows.

### Fixed

- Kept variation selection notes out of raw tool stdout and JSON results by storing them in separate `ToolResultDetails.variation_notes` metadata across direct tool calls, nested `script` host calls, and yielded background jobs, while rendering them in the TUI without mutating tool output.
- Added bounded retries (up to 2 retries inside `permissions.reviewTimeoutSecs`) for transient safety-model provider, network, and invalid-verdict failures across both tool and user-run safety reviews, and included a short credential-redacted diagnostic when all attempts fail.

### Security

- Required explicit approval or safety review for credential-shaped paths across every file, search, LSP, intelligence, context, guidance, subscription, and generation tool, including symlinks and shell redirections.
- Refused session grants for operand-rewriting shell programs and classified shell program names case-insensitively.

## 1.1.1 - 2026-12-17

### Changed

- Simplified external harness authorization and shared engine types across `code-harness` and `code-engine`.
- Removed prerelease compatibility paths and simplified engine internals.
- Updated 24 Rust lockfile dependencies within the seven-day release-age policy, bumped `cargo-deny-action` to v2.1.5, and pinned `unmaintained = "all"` in `deny.toml`.

### Security

- Redacted diagnostics from explicit in-band media generation failures.

## 1.1.0 - 2026-12-11

### Added

- Connect to your own wsmp instance with `/login wsmp [instance] [--device]` or `cockpit-code login wsmp`. Login adds the models you authorized, stores credentials in the Linux Secret Service or a private file, and refreshes them automatically. Logout attempts local credential removal and server revocation. If revocation is unconfirmed, use the wsmp dashboard. Quitting waits up to six minutes for in-flight credential work. A second Ctrl+C exits immediately. See [wsmp login](https://github.com/FlyCockpit/cockpit-code/blob/v1.1.0/docs/wsmp-login.md).
- A skill selector suggests up to three installed skills per message or subagent task. Suggestions appear in the TUI and ACP and are available through `cockpit-code skills <session-id>`. Configure them with `skills.suggest`, `skills.suggestTimeoutSecs` and `skills.selector.model`.
- In the TUI, agents can request interactive terminal actions or Monty scripts through a persistent `/queue`. User-run scripts can prompt for text, choices, confirmation and secrets. Secrets stay sealed until tool dispatch and are redacted from session output. User-run actions get an advisory safety review. Unattended mode offers non-blocking requests only.
- Agents can schedule bounded check-ins with `heartbeat`. The TUI shows active schedules in `/heartbeats` and lets you cancel them.
- Run `agy`, `claude`, `codex`, `copilot`, `grok`, `opencode` or a custom ACP harness as the root or a subagent. Manage availability with `/harnesses`, install verified ACP Registry entries, and share tools through the per-session MCP relay. Supported harnesses accept live steering. See [External harnesses](https://github.com/FlyCockpit/cockpit-code/blob/v1.1.0/crates/code-engine/skills/cockpit-code-config/references/harnesses.md).

### Changed

- External harness models use `harness:<name>/<model>` IDs. Update any bare harness IDs in settings and scripts. Native providers keep `<provider>/<model>`. `/harnesses` keeps its cursor and scroll position during toggles and refreshes. Its global switch is labeled “Allow external harnesses”.
- Cockpit Code enforces agent write scopes for harness actions that reach its permission gate. When a denial ends a harness turn early, Cockpit Code can send up to two follow-up prompts to continue within the allowed scope. Read-only child launches (`scope: []`) require Claude, Codex, Copilot or OpenCode. Permission history distinguishes approvals made by the harness from approvals made in Cockpit Code.
- New sessions keep the skill catalog out of the system prompt. Agents can look up installed skills as needed.
- `/compact` attempts prompt-cache reuse with a conversation fork on Chat Completions, Responses and Anthropic providers. It falls back to a transcript draft when the fork is ineligible or fails. To opt in, command helpers must declare and receive both `toolChoice` and `ephemeral` from the [revision 2 protocol](https://github.com/FlyCockpit/cockpit-code/blob/v1.1.0/docs/command-provider-protocol.md#compaction-forks-revision-2) and preserve the live conversation. Command templates can pass `{toolChoice}`, which is `none` on a final turn even when `{toolsFile}` still contains tool definitions.
- In vim mode, Esc handles vim state and can return from an empty child composer to root. Ctrl+C drops queued compaction, cancels a turn, or clears an idle composer (Up restores it). Press Ctrl+C twice within two seconds to quit when idle with an empty composer. The mode label stays in a fixed-width status slot.
- On Linux and macOS, safety reviews can inspect eligible files a shell command names directly, including scripts outside the session directory. Cockpit Code rechecks the files it read before launching its own shell command or returning approval to an external harness.
- Cockpit Code's native engine and safety reviewer load AGENTS.md guidance only from eligible Markdown files within the original project or home scope. See [Project guidance](https://github.com/FlyCockpit/cockpit-code/blob/v1.1.0/README.md#project-guidance) for file requirements and refusal logs. Safety reviews send the session's eligible, unchanged global AGENTS.md to the safety model's provider as user guidance. The file cannot grant permission.

### Fixed

- External harness turns display streamed prose and thinking reliably, preserve tool details and native task rows for harness-started subagents, and restore transcripts on resume. Usage views distinguish unreported tokens and costs from zero.
- Fixed vim composer crashes when a paste or another edit left a stale selection or cursor, and when a bracket text object was used in an empty composer.
- Fixed tool-free requests on OpenAI-compatible servers, Gemini Chat Completions tool unions, command-helper error events, and cancellation during command-provider compaction.
- Hidden forks retain their own session and command conversation context, including after a model change. Hidden forks that support tool calls regain them when started from a final turn. Compaction forks keep tool definitions for cache reuse and discard drafts that try to call tools.
- Restored workspace source portability for Windows GNU. Published binaries are available for Linux and macOS.
- Service errors can now include a short, credential-redacted reason. Safety reviews exclude more credential stores, and file-change notices omit diffs when paths resolve to replacement files through links or credential locations.

### Security

- Closed paths that could expose credential material to a model provider through guidance or file-change notices supplied by Cockpit Code's native engine. Existing sessions retain their saved prompts. Guidance rereads use the guarded loader.
- Updated `serde_json` to 1.0.157 for RUSTSEC-2026-0649.

## 1.0.0 - 2026-12-04

### Added

- First public release of Cockpit Code, licensed under MIT.
- One in-process agent engine with three front ends: a full-screen terminal UI, headless runs (`cockpit-code -p`, with `--json` and `--goal`) and an Agent Client Protocol (v1) stdio server for editors (`cockpit-code acp`).
- Native `anthropic`, `openai-chat` and `openai-responses` providers, plus command providers that wrap any executable over a JSONL protocol (`cockpit-code.provider/1`), unlimited in concurrency unless `maxConcurrentContexts` says otherwise (the earlier default for command providers was 1), with background model discovery, cost tracking and usage readers (`cockpit-code.usage/1`).
- Subagents in tree or flat layouts that run in parallel while you keep chatting (a message to a subagent that has finished starts its next turn), and autonomous `/goal` runs with spending, time and token limits and an optional review panel.
- Permission modes `manual`, `auto`, `unattended` and `yolo`, with a configurable safety model for the automatic modes: reviews run concurrently with a deadline (`permissions.reviewTimeoutSecs`; waiting for a busy model slot counts separately, up to `permissions.reviewSlotWaitSecs`), and provably harmless reads need none. The mode can change at any time, `unattended` included. Safety reviews see an approval ledger of short rules about what you allowed or ruled out in your own messages, at three levels: this session, this project and everywhere (project and global rules live in the data directory, never in the project). A second safety-model call checks every rule that would allow more, and that the ledger keeps every limit you set (otherwise your message is kept word for word); keeping a rule beyond the session, or lifting a project or global restriction for a session, asks you first and is declined in headless and unattended runs. `/ledger` in the TUI and ACP lists and revokes rules. A permission you give for one time can be used by one action, once, until your next message.
- A private scratch directory per session, deleted when it closes, where the agent may write without approval (reviewed as usual if it lies inside the session directory); writes to `/tmp` and the system temporary directory follow the rules for the session directory.
- Requests keep their image bytes small: older images are replaced by a short description made in the background, and a request the provider rejects as too large (HTTP 413 included) is trimmed or compacted and sent again in the same turn.
- Attached and viewed files are saved with the session. The agent releases one with a note once it has what it needs (`release_asset`) and can bring it back (`open_asset`); what it keeps longer leaves after `assets.keepTurns` user turns (default 3, also per model).
- `helperModels` in `config.json`: a model per input type (image, audio, video, PDF, other files) that reads it for models that cannot.
- MCP servers over stdio, HTTP and SSE; LSP navigation and diagnostics through locally installed language servers; persistent sessions with resume, fork, compact, prune and paged history; a `shell` tool with PTY and automatic background jobs in bash, sh or another installed shell (zsh, fish, dash, ksh) per call; user terminals in the TUI, where the agent can also propose one command for you to run and read its exit status and whether you say it worked.
- ACP clients can send a session system prompt (`systemPrompt`, `append` or `override` mode) on `session/new`. It is stored with the session, so load, resume and forks keep it.
- A sandboxed Python `script` tool, web search and fetch, skills from `~/.agents/skills`, and file attachments.
- Cockpit Code's own HTTPS connections (built-in model providers, MCP over HTTP and SSE, web search and fetch, image generation, media downloads) prefer hybrid post-quantum key exchange (X25519MLKEM768) and fall back to classical X25519 for servers without it. Command providers make their own connections.
- Release binaries for Linux (static musl builds for x86_64 and aarch64) and macOS (Apple silicon, Intel) on GitHub Releases, with `cockpit-code.rb`, `SHA256SUMS`, third-party license notices and signed GitHub build provenance attestations for every asset (`gh attestation verify <file> --repo FlyCockpit/cockpit-code`).
- Homebrew installation on macOS and Linux via `brew install FlyCockpit/tap/cockpit-code`, published automatically to `FlyCockpit/homebrew-tap` on release.
