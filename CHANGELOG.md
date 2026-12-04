# Changelog

All notable changes to Cockpit Code are documented in this file.
The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## Unreleased

### Changed

- The skill catalog no longer appears in the agent's system prompt, so the prompt no longer changes when skills are installed. Sessions started before this change keep their prompt.

### Added

- `/login wsmp [instance] [--device]` in the TUI and `cockpit-code login wsmp` connect Cockpit Code to your own wsmp instance: you confirm the instance, approve in a browser (or type a code on another device, for example over SSH), and a `wsmp` provider with the models you allowed is added. Tokens live in the Linux Secret Service, or in a private file (0600) on macOS and wherever no keychain is available, never in config files, and refresh automatically. `/logout wsmp` and `cockpit-code logout wsmp` revoke access and delete the credential; `cockpit-code doctor` shows where it is stored. Quitting waits up to six minutes for an in-flight token save (a second Ctrl-C quits at once). See `docs/wsmp-login.md`.
- A skill selector suggests up to 3 installed skills per user message and subagent task in a `<skill-suggestion>` block. Configure it with `skills.suggest`, `skills.suggestTimeoutSecs` and `skills.selector.model`. Suggestions appear as a dim line in the TUI and an ACP update; `cockpit-code skills <session-id>` shows the picks.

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
