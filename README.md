<p align="center">
  <img src="https://raw.githubusercontent.com/FlyCockpit/cockpit-code/v1.2.0/.github/assets/logo.png" alt="" width="160" height="160">
</p>

<h1 align="center">Cockpit Code</h1>

<p align="center">A terminal coding agent written in Rust: interactive TUI, headless runs, and an ACP server for your editor. Bring any model provider.</p>

<p align="center">
  <a href="LICENSE"><img src="https://shieldcn.dev/badge/license-MIT-blue.svg" alt="License: MIT"></a>
  <a href="https://github.com/FlyCockpit/cockpit-code/releases"><img src="https://shieldcn.dev/github/FlyCockpit/cockpit-code/release.svg" alt="GitHub release"></a>
  <a href="https://www.rust-lang.org/tools/install"><img src="https://shieldcn.dev/badge/Rust-1.99%2B-orange.svg?logo=rust" alt="Rust 1.99+"></a>
  <a href="https://github.com/FlyCockpit"><img src="https://shieldcn.dev/badge/part%20of-FlyCockpit-0ea5e9.svg" alt="Part of FlyCockpit"></a>
</p>

Cockpit Code (`cockpit-code`) is a coding agent you can use in three ways. You can work with it interactively in a full-screen terminal UI, run it as a one-shot command in scripts and CI, or connect it to an editor over the [Agent Client Protocol](https://agentclientprotocol.com). All three share one engine. It talks to Anthropic, OpenAI-compatible (Chat Completions or Responses) and any other model you can wrap in a small command-line adapter. Configuration is plain JSON files. API keys stay in environment variables, and wsmp credentials use a separate credential store.

## Installation

### One-line installer (Linux, macOS, and Windows via WSL)

```sh
curl -fsSL https://raw.githubusercontent.com/FlyCockpit/cockpit-code/master/install.sh | sh
```

The installer detects your OS and CPU architecture (`x86_64` or `arm64`), downloads the latest release archive and `SHA256SUMS`, verifies the SHA-256 checksum (failing closed on mismatch), and installs `cockpit-code` into `~/.local/bin` without `sudo`. Make sure `~/.local/bin` is on your `PATH`.

To pin a version or install to a different directory:

```sh
curl -fsSL https://raw.githubusercontent.com/FlyCockpit/cockpit-code/master/install.sh | sh -s -- --version 1.2.0 --dir ~/.local/bin
```

### Homebrew (macOS and Linux)

```sh
brew install FlyCockpit/tap/cockpit-code
```

To upgrade later:

```sh
brew upgrade FlyCockpit/tap/cockpit-code
```

### Windows

Prebuilt native Windows binaries are not published yet because Cockpit Code relies on Unix PTYs, `flock`, and Unix permission enforcement (on native Windows, approval prompts and managed `wsmp` login are unavailable). On Windows, install and run Cockpit Code inside **WSL**:

```powershell
wsl --install
```

Then open your WSL terminal and run the Linux one-line installer above. For native Windows source checks and platform limitations, see [Windows portability checks](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/CONTRIBUTING.md#checks).

### Manual binary download & provenance verification

Each [GitHub release](https://github.com/FlyCockpit/cockpit-code/releases) has `cockpit-code-<version>-<target>.tar.gz` archives for Linux (`x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`) and macOS (`aarch64-apple-darwin`, `x86_64-apple-darwin`), a `cockpit-code.rb` Homebrew formula, a `SHA256SUMS` file and the third-party license notices. The Linux binaries are statically linked with musl, so they run on any distribution, glibc or musl based. HTTPS uses the operating system's certificate store, and falls back to bundled Mozilla root certificates when none is available.

```sh
(
set -eu
VERSION=1.2.0
TARGET=x86_64-unknown-linux-musl   # or aarch64-unknown-linux-musl, aarch64-apple-darwin, x86_64-apple-darwin
BASE=https://github.com/FlyCockpit/cockpit-code/releases/download/v$VERSION
curl -fsSLO "$BASE/cockpit-code-$VERSION-$TARGET.tar.gz"
curl -fsSLO "$BASE/SHA256SUMS"
sha256sum --check --ignore-missing SHA256SUMS   # macOS: shasum -a 256 --check --ignore-missing SHA256SUMS
tar -xzf "cockpit-code-$VERSION-$TARGET.tar.gz"
mkdir -p ~/.local/bin
install -m 0755 "cockpit-code-$VERSION-$TARGET/cockpit-code" ~/.local/bin/
)
```

Every release asset, including `SHA256SUMS`, carries a signed GitHub build provenance attestation. With the [GitHub CLI](https://cli.github.com/) you can check that a file was built by this repository's release workflow:

```sh
VERSION=1.2.0
TARGET=x86_64-unknown-linux-musl   # match the target you downloaded
gh attestation verify "cockpit-code-$VERSION-$TARGET.tar.gz" --repo FlyCockpit/cockpit-code
```

The crates are not published to crates.io.

### Build from source

**Requirements:** Rust 1.99 or newer (2024 edition), installed with [rustup](https://rustup.rs), and a C compiler (for the tree-sitter grammars and the aws-lc and ring crypto libraries). Linux and macOS are the release platforms.

```sh
git clone https://github.com/FlyCockpit/cockpit-code.git
cd cockpit-code

# Install the `cockpit-code` binary into ~/.cargo/bin
cargo install --locked --path apps/cockpit-code

# ...or just build it (binary at target/release/cockpit-code)
cargo build --release --locked
```

To build without the terminal UI (headless and ACP only), add `--no-default-features`, for example `cargo install --locked --path apps/cockpit-code --no-default-features`.

## Quick start

```sh
# 1. Install (Linux, macOS, or WSL on Windows)
curl -fsSL https://raw.githubusercontent.com/FlyCockpit/cockpit-code/master/install.sh | sh

# 2. Scaffold config: the anthropic provider, which reads its key from $ANTHROPIC_API_KEY,
#    with one model that also becomes the default
cockpit-code init --provider anthropic --key-env ANTHROPIC_API_KEY \
  --default-model anthropic/claude-opus-5-5

# 3. Set the key, then check that the config loads
export ANTHROPIC_API_KEY=...
cockpit-code doctor

# 4. Run
cockpit-code                          # interactive TUI
cockpit-code -p "fix the failing test" # headless, one task
```

`init` provider templates are `openrouter`, `openrouter-anthropic`, `openai`, `openai-chat`, `anthropic` and `command`. Repeat `--provider` to add several. Each template is written to `providers/<template>.json`, so the template name is also the provider id. `--default-model <provider>/<model>` adds the model to that provider's file and sets it as `defaultModel` in `config.json`; the provider must be one you pass with `--provider` in the same command (`init` refuses anything else). The model part is the provider's own model id and may itself contain a slash: `--default-model openrouter/anthropic/claude-haiku-5.5` adds the model key `anthropic/claude-haiku-5.5` to `providers/openrouter.json`. The model entry `init` writes is a starter (text only, 8192 output tokens); see [Providers and models](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/crates/code-engine/skills/cockpit-code-config/references/providers.md) to fill in real limits and capabilities. Without `--key-env`, each HTTP template reads its usual variable: `ANTHROPIC_API_KEY`, `OPENAI_API_KEY` or `OPENROUTER_API_KEY` (the `command` template has no key). If the variable is not set, `init` warns and `doctor` reports the provider as skipped. Other useful flags are `--default-mode manual|auto|unattended|yolo` and `--safety-model provider/model`. Existing files are kept unless you pass `--force`. `init` never writes a secret. It only writes a `${VAR}` reference.

## Use your own wsmp instance

Run `/login wsmp <host>` in the TUI, or
`cockpit-code login wsmp <host> [--device]` in a terminal. Confirm the instance
origin and approve access in your browser, then pick a model with `/model`.
Use `--device` over SSH to enter a code in a browser on another device.

Linux uses Secret Service when available, otherwise a 0600 file in the data
directory. macOS uses the file store until a signing identity is available.
Managed wsmp login is unavailable on Windows. Override with
`COCKPIT_CODE_CREDENTIAL_STORE=file|keychain`. Provider files hold no secrets.
`/logout wsmp` or `cockpit-code logout wsmp` attempts local credential removal and server
revocation. If revocation is unconfirmed, use the wsmp dashboard.
`cockpit-code doctor` reports the credential store and status. See [wsmp login](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/docs/wsmp-login.md)
for flows, multiple instances, refresh and revocation.

## Features

- **Terminal UI** (the default when you run `cockpit-code`). It has slash commands for models, reasoning effort, permissions, diffs, cost, usage, jobs, MCP servers and more. Type `/help` to list them.
- **Headless mode**: `cockpit-code -p "task"` runs one task and exits. Add `--json` for machine-readable output, or `--goal` to run the prompt as an autonomous goal (`cockpit-code -p "objective" --goal`).
- **ACP server**: `cockpit-code acp` serves the Agent Client Protocol (v1) on stdio for editors such as Zed.
- **Any provider**: native `anthropic`, `openai-chat` and `openai-responses` dialects, plus **command providers** that wrap any executable (a subscription CLI, a gateway or a script) behind a small JSONL protocol. Background model discovery, cost tracking and per-provider usage and budget readers are built in.
- **Subagents**: agents can delegate to child agents in a tree or a flat one-level layout. Children started together run in parallel, each with its own model if you like. You can keep chatting while they work. `/agents` shows the live agent tree.
- **Goals**: `/goal <text>` works autonomously against an agreed contract, with spending, time and token limits and an optional review panel.
- **Permissions**: four modes. `manual` asks you before each gated action. `auto` and `unattended` let a configurable safety model review the action, except reads they can prove harmless: files inside the session directory that do not look like credentials. A review that takes longer than `permissions.reviewTimeoutSecs` (60 by default) asks you in `auto` and refuses the action in `unattended`; time spent waiting for a busy model slot counts separately, up to `permissions.reviewSlotWaitSecs` (600 by default). While the safety model of a command provider is still being discovered, gated actions wait; if it cannot be found, `auto` offers to retry, to pick another model for the session or to switch to manual approvals, and `unattended` refuses the action with the reason. What you allow or rule out in your own messages is kept as short rules in an [approval ledger](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/docs/approval-ledger.md) that every review (subagents' too) sees, for this session, this project or everywhere; nothing else can add to it, rules that would allow more are checked against your words, and keeping a rule beyond the session or lifting a standing restriction asks you first. `/ledger` shows and revokes them. `yolo` skips the gate entirely: it runs everything and never asks, also not for wsmp login files, reviewer guidance or the data directory. `yolo` and `unattended` never wait for you: questions stay open in the background, password and login prompts of `sudo`, `ssh` and `git` in the agent's shell commands fail at once (a `tty` job can still show a `sudo` prompt), and headless `-p` never prompts on the terminal. Each session has a private scratch directory (a short per-user directory under `/tmp/cc-<uid>/` on Linux/macOS, falling back to `scratch/` in the cache directory; `TMPDIR` in the agent's shell commands), deleted when the session closes; file writes there need no approval or review, unless the scratch directory is inside the session directory. File writes to `/tmp` and the system temporary directory (`TMPDIR` as you started Cockpit Code) follow the same rules as writes inside the session directory, except for other users' files, links that lead out and Cockpit Code's own directories, and when such a directory holds the session directory or your home directory. Reads there and shell commands that name these directories are gated as before. Reviews can include eligible repository AGENTS.md files as untrusted context and the session's eligible, unchanged global AGENTS.md as your own guidance. These files cannot grant permission. While it reviews, the safety model may read files in the session directory and its git root; on Linux and macOS it may also read the exact files the command names to run or feed in, wherever they are: an `sh`, `bash` or `dash` script (`bash "$TMPDIR/probe"`, `source ./x`, a program run by path that is a binary or a script for those shells), curl and gh file operands and `<` input, resolved with the environment the command runs in (the scratch `TMPDIR`, `$HOME`, `~`; for an external harness's commands, which may run in zsh, only a single plain command that does not `source` a file, and only `$HOME`, `$TMPDIR` and `PATH` as the harness was started with them) and with symlinks followed. Only regular files (up to 128 KiB outside the session directory), never their directories or neighbours, and never credential stores, which a review does not read in the session directory either (`~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.config/gh`, gcloud and kube config, `~/.docker/config.json`, `~/.netrc`, `.env*`, keys, keychains; browser profiles outside the session directory). The shell must be the one the command's `PATH` finds (and one the user may run) outside the session's directories and git roots, the scratch and temporary directories and any world-writable directory; it is pinned by its content too. A command names files only when it runs one such program and otherwise only programs that run and write nothing (`cat`, `grep`, `tail`, …), none of its words needs another expansion, nothing in it can change a variable or its directory (`cd`, `export`, assignments, arithmetic, loops), nothing runs before it outside its pipeline, no option or prefix assignment makes it load other files first, and nothing in it writes a named file (curl names files only without output options, `-K` config files, `file:` URLs or URL globs); a variable the shell sets itself (`$PWD`) is never expanded. A shell the command starts still reads `BASH_ENV`, `SHELLOPTS`, `BASHOPTS`, `PS4` and exported functions from Cockpit Code's own environment, and the final check comes just before the command starts: a script changed in place while it runs is not checked again. Other names of a named file (links) are neither read nor searched. Cockpit Code rechecks the named files it read before starting its own shell command or returning approval to an external harness. A file change detected while deciding approval can trigger a fresh review in `auto`. A change detected at the final check refuses the action. For an external harness, that final check happens before Cockpit Code returns approval. Approvals can be granted once or for the whole session. A session grant for a shell program covers it only while it runs in the directory you approved it in and every path its arguments name stays inside that directory and away from credential files; anything else asks again. The grant limits arguments only: it cannot limit what the program reads from its own configuration or home directory, or what an inside file it runs or reads tells it to open (a script, a Makefile, a file list). Key-material programs such as `gpg`, `ssh` and `pass` can only be allowed once. On Windows, approval requests in the TUI and headless mode are refused, and scratch and temporary writes follow the ordinary permission rules. When one turn makes several calls, reviews of later ones may start while earlier ones are unfinished; the calls still run in order, and a call is reviewed again if an earlier one failed or changed what its review rested on.
  - **Credential-shaped paths** follow one rule in every tool that reads or writes files (`read`, `write`, `edit`, `grep`, `glob`, `shell`, LSP, code search, media and generated files), however the path is spelled and with symlinks resolved. `manual` asks every time, even inside the project. `auto` sends it to the safety model and asks you unless the model approves it. `unattended` refuses it, since nobody is there to approve it. Only `yolo` lets it through unasked. A call that may reach the wsmp logins without naming their files, which `manual` and `auto` ask about, is judged by the safety model in `unattended`. It is only ever allowed once, never for the session. `grep`, `glob` and code search leave credential-shaped files under a non-credential root out of their results and say how many they skipped. Change notices never quote a credential-shaped file, and safety reviewers and hidden variations cannot read them. It also covers subscriptions, a subagent started in a credential-shaped directory, `generate` reference inputs, change-impact results, and files the engine reads by itself (a prompt source or reviewer guidance redirected by symlink to a credential-shaped file is refused). Shell commands, input sent to a shell job and MCP tool arguments are text another program interprets: the rule checks the paths they name, and in `auto`/`unattended` full-patch `git diff`/`git show` and `rg` over directories containing credentials go to the safety model. Language servers read the project themselves, and hard links are not detected by path name.
- **MCP**: connect Model Context Protocol servers over `stdio`, `http` or `sse`.
- **LSP**: navigation and post-edit diagnostics use the language servers you already have installed for Rust, JS/TS, Python, Go and C/C++. cockpit-code never downloads servers, and you can override or add servers in config.
- **Sessions**: every session is saved to disk. Resume one with `--resume <id>` or `--continue` (the TUI skips untitled sessions), fork it with `--fork <id>[@point]` (the TUI takes only a point of root, `@root:<context>:<line>`), and list them with `cockpit-code sessions`. Compact or prune long histories from the TUI or the CLI (a `/compact` sent during a turn waits for its end), and scroll back past a compaction. Compaction attempts live prompt-cache reuse through a conversation fork. If the fork is ineligible or fails, it drafts from the transcript. Command providers can opt in via the [command provider protocol](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/docs/command-provider-protocol.md#compaction-forks-revision-2).
- **Shell and jobs**: commands run in pipes or a PTY, in bash (else sh) or another installed shell (zsh, fish, dash, ksh) per call. Commands still running after 15 seconds (one second in a PTY; adjustable per call) become background jobs that you and the agent can inspect, send input to or kill.
- **User terminals, user scripts and `/queue`**: in the TUI, any agent can queue a private terminal (`terminal`) or a Monty Python script (`user_script`) for you to review, edit (inline or `$EDITOR`) and run—blocking or non-blocking in `manual` and `auto`; in `yolo` and `unattended` a blocking request is treated as non-blocking, since neither mode waits for a person, and items are never offered in ACP or headless `-p`. Every queued action is checked by the safety reviewer (`runner: user`) before you see it (warn-only; edits trigger a fresh review, and agent changes before open are marked `[changed by the agent]`). Inside a `user_script`, `user.secret` / `user.text` / `user.confirm` / `user.choose` (single, multiple, or `allow_custom`) / `user.format_secret` prompt you interactively; secrets stay sealed in opaque handles, substitute only inside the host at tool dispatch, and are redacted as `[secret]` across journals, transcripts, events, logs, ACP views, errors and shared output (known gap: a tool or MCP server can still store or misuse a secret itself). Queued items persist per session across restarts, and acting later resumes the asking agent (or falls back to its parent or the session inbox). Press `ctrl+]` to type in a terminal, `/terminal` to toggle the sidebar, and `/queue` to manage waiting items and the inbox.
- **Heartbeats (`/heartbeats`)**: agents in every mode can schedule bounded recurring or one-shot check-ins (`heartbeat`, minimum 5-minute interval, required time limit, optional trigger count such as `count: 1`). Each check-in arrives as a new turn with a short status summary (queued items, jobs, changed files), and heartbeats end with the session or when a `/goal` finishes or clears. `/heartbeats` lists active check-ins and lets you cancel them.
- **External harnesses (`/harnesses`)**: drive `agy`, `claude`, `codex`, `copilot` (GitHub Copilot CLI), `grok`, `opencode`, or custom ACP agents (`harnesses.<name>` or verified installs from the public ACP Registry via `/harnesses add <id>` / `cockpit-code harnesses add <id>`) as either the **main root agent** (via `/model`, `--model harness:<harness>/<model>`, or `defaultModel`) or child subagents in the session tree. Cockpit Code requests an ask mode where the harness supports it. Custom ACP harnesses can use their starting mode when no matching ask mode is configured. Cockpit Code enforces write scopes on actions routed through its permission gate. The transcript records observed harness pre-approvals as `approved by <harness> settings`. Harness features include fail-closed client filesystem containment (`writeTextFile` off by default for custom harnesses and `agy`), confirmed live mid-turn steering for supported external roots (`claude` via `_session/steering`, `codex` via `turn/steer`, and opt-in custom ACP harnesses) with durable pre-dispatch policy admission and explicit `/steer` resolution on indeterminate delivery (while `agy`, `grok`, `opencode`, and default `copilot` roots queue mid-turn input for the next turn with `Interrupt` cancellation; child subagents steer mid-turn for `claude`, `codex`, and `agy` and at turn boundaries for the rest), transcript/usage journaling and resume, and a per-session loopback MCP relay (`cockpit-code-mcp` / `cockpit-code mcp`) exposing `script`, `agents`, `heartbeat`, shared MCP servers, and (in interactive frontends only) `terminal`/`user_script`. Auxiliary work (safety review, `/compact` summaries, native subagents) uses a configured Cockpit model or—for `agy`, `claude`, `codex`, and `opencode`—falls back to a separate tool-less session of the same harness with a UI note (`copilot`, `grok`, and custom ACP harnesses require a configured native model for auxiliary work). Startup capability checks probe installed/logged-in status and models in the background (cached in `CACHE/harnesses-capabilities.json`), and `/harnesses` toggles availability mid-session with graceful draining. Resumed transcripts include harness prose, thinking and tool details. Usage views show when a harness has not reported usage. See [External harnesses](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/crates/code-engine/skills/cockpit-code-config/references/harnesses.md).
- **Condensed tool calls**: the transcript collapses consecutive tool calls into one block (on by default) that shows the running call — the agent's own short description of it beside the command — with elapsed time and review state, and one `▸ N tool calls · total` line when finished. Errors, refused reviews, anything waiting on you, edited files (+/- counts with a Diff button), subagent status and pending scope requests stay visible without expanding; click a block head (or space on it) to see every call in full. `/condensed` and `/verbose` switch the whole transcript at once, and `/condensed default` or `/verbose default` saves the choice as `toolView` in config.json.
- **Extras**: web search (with a Firecrawl or TinyFish key) and fetch, a sandboxed Python `script` tool for multi-step tool calls, skills from `~/.agents/skills` (not listed in the prompt; a selector model suggests up to 3 per message and subagent task, agents search with `skills.search`/`skills.read` in `script`, and `cockpit-code skills <session-id>` shows picks), file attachments such as images and PDFs (`--attach` in headless mode), vim keys, and themes. In vim mode, Esc handles vim state. Use Ctrl+C to drop queued compaction, cancel the active turn, or clear the idle composer (Up restores the text).

### Project guidance

Cockpit Code's native agents look for project AGENTS.md in their working directory. External harnesses manage their own guidance discovery. The native loader requires the file to stay within the
original repository, or within the working directory when there is no repository.
Global guidance comes from `~/AGENTS.md`, falling back to `~/.agents/AGENTS.md` when the first file is absent.
On Linux and macOS, starting a session requires an absolute `HOME`.

Guidance must resolve to a regular UTF-8 `.md` file with one hard link within the original project or home scope.
The size limit is 1 MiB for agent prompts and 128 KiB for safety reviews.
Paths through credential stores or kernel filesystems are refused. On Windows a path through a symlink or junction is also refused.
See `guidance-refusals.log` in the session directory for the reasons. During review, the
configured safety model's provider receives eligible global guidance that has stayed unchanged since the session began.

Existing sessions keep their saved prompts, and subsequent guidance reads use the guarded loader.
On resume, claim or fork, a working directory that now resolves outside its original scope supplies
no project guidance and inherits no other agent's prompt.

## How it works

Cockpit Code is a Rust workspace. One in-process agent engine (`code-engine`) handles sessions, tools, models, permissions, MCP, LSP and subagents, and three front ends share it: the terminal UI (`code-tui`), the ACP stdio server (`code-acp`) and the `cockpit-code` binary, which also runs headless tasks. `code-config` loads and validates the configuration. Model requests go directly to HTTP providers or, for command providers, to an executable you supply.

## Configuration

All configuration lives in one directory. `cockpit-code doctor` prints its location (`CONFIG=`). By default it is `~/.config/cockpit-code/` (`$XDG_CONFIG_HOME/cockpit-code/` if that is set), or `~/.cockpit-code/` if `~/.config` does not exist. Set `$COCKPIT_CODE_HOME` to use a different directory.

```
config.json            global settings (default model, permissions, subagents, web, LSP, tools, ...)
providers/<id>.json    one model provider per file
mcps/<id>.json         one MCP server per file
tools.json             per-tool overrides
guidance/<id>.md       your own guidance documents, selected per task alongside the built-in ones
```

`tools.json` overrides individual tools; `tools.profile` in `config.json` picks which ones are native (see [`config.json` keys](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/crates/code-engine/skills/cockpit-code-config/references/config-json.md)). Guidance documents in `guidance/`, and in a project's `.cockpit-code/guidance/` directory, are offered to the guidance selector next to the built-in ones when `guidance.enabled` is true (a project's only after you trust them); `cockpit-code guidance <session-id>` shows which were selected and why.

Changes are picked up at the next turn boundary, so you don't need to restart; tool profiles and overrides apply to new sessions.

The full reference ships with cockpit-code as an agent skill, so cockpit-code (or any other agent) can edit its own config for you:

- [Config skill overview](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/crates/code-engine/skills/cockpit-code-config/SKILL.md)
- [`config.json` keys](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/crates/code-engine/skills/cockpit-code-config/references/config-json.md)
- [Providers and models](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/crates/code-engine/skills/cockpit-code-config/references/providers.md)
- [Command providers](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/crates/code-engine/skills/cockpit-code-config/references/command-providers.md)
- [MCP servers](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/crates/code-engine/skills/cockpit-code-config/references/mcps.md)
- [Model metadata from models.dev](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/crates/code-engine/skills/cockpit-code-config/references/models-dev.md)

### Providers

An HTTP provider is a JSON file with a `type` (`anthropic`, `openai-chat` or `openai-responses`), a `baseUrl`, headers that reference environment variables, and a map of models. Any compatible gateway works.

To use a model that has no compatible HTTP API, or one you reach through a CLI subscription, write a **command provider**. cockpit-code runs your executable once per model request and reads JSONL events back. Your executable never has to implement tools or approvals.

- [Command provider protocol](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/docs/command-provider-protocol.md)
- [Usage and budget protocol](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/docs/usage-protocol.md): report account limits, resets and credits for `/usage`.
- [Example adapter](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/examples/command-provider/openai_compatible.py): a dependency-free Python adapter for OpenAI-compatible endpoints.

## Usage

Beyond the TUI and headless `-p` runs, the binary has these commands:

| Command | What it does |
|---|---|
| `cockpit-code doctor [--probe <provider>]` | Shows the resolved paths, the loaded providers and models with their concurrency limits, helper models and web search, and reports any file that was skipped. Exits non-zero when no enabled provider has a text-output model or discovers its models, or when `defaultModel` or the safety model (`permissions.autoModel`) does not resolve to a model a session can use. A model that its command provider has not discovered yet is only a warning. `--probe` tests which API dialects a provider accepts. |
| `cockpit-code discover [provider] [--refresh]` | Lists models from command providers. |
| `cockpit-code init [--provider <template>]` | Writes starter config files (see Quick start). |
| `cockpit-code provider test <provider>` | Sends a conformance request to a command provider. |
| `cockpit-code provider discover <provider> [--refresh]` | Lists one command provider's models (same as `discover <provider>`). |
| `cockpit-code sessions [--all]` | Lists saved sessions. |
| `cockpit-code compact <id>` / `prune <id>` | Shrinks a saved session's history. |
| `cockpit-code skills <id>` | Shows a session's journaled skill suggestions and reasons, without inference. |
| `cockpit-code guidance <id>` | Shows a session's journaled guidance selections and the reasons for them, without inference. |
| `cockpit-code login wsmp [host] [--device]` / `logout wsmp` | Connect to a wsmp instance or attempt local credential removal and server revocation (see [wsmp login](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/docs/wsmp-login.md)). |
| `cockpit-code harnesses <list\|registry\|add\|enable\|disable\|probe>` | Manage built-in and custom ACP harnesses, install verified agents from the public ACP Registry, and probe harness availability and models. |
| `cockpit-code mcp <list\|describe\|call\|script\|terminal\|user-script\|agents\|heartbeat>` | Access a session's shared loopback MCP relay from non-ACP child harnesses via session relay environment variables. |
| `cockpit-code acp` | Serves ACP on stdio. |

Run `cockpit-code --help` for all flags, such as `--model`, `--effort`, `--mode`, `--cwd`, `--flat`, `--resume`, `--continue`, `--fork` and `--claim-lock`.

### Editor integration (ACP)

`cockpit-code acp` speaks the [Agent Client Protocol](https://agentclientprotocol.com) v1 over stdio, so any ACP client can drive it. It accepts the same `--model`, `--effort`, `--mode` and `--flat` flags as the TUI. For example, in Zed you would register it as a custom agent server:

```json
{
  "agent_servers": {
    "cockpit-code": {
      "command": "cockpit-code",
      "args": ["acp"]
    }
  }
}
```

The exact settings format depends on your editor version, so check its ACP documentation.

The server advertises these ACP session capabilities: `session/load` with history replay, `session/list`, `session/resume`, `session/close` and `systemPrompt` (`append` and `override`). The client can send a `systemPrompt` with `session/new`:

- `append` adds the client's text after cockpit-code's own instructions, at the end of the system prompt.
- `override` replaces the base instructions (the built-in text, or your `system.md`). Harness rules, the agent's role and tool guidance, AGENTS.md files and skills stay.

The prompt reaches every agent's model requests in the session, subagents included. Internal utility calls (title generation, the permission safety check) keep their own fixed prompts. It is stored with the session and fixed for the session's life: `session/load`, `session/resume` and forks keep it. They may omit `systemPrompt` or repeat the same value. A different value is refused with `-32602`, and so are an unknown mode, non-text content, empty text and text over 128 KiB. The text is used literally, with no `${…}`, `{…}` or file expansion.

## Development

```sh
cargo build
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --locked
cargo build -p cockpit-code --no-default-features   # headless and ACP only
cargo deny check                                     # licenses, bans, sources and advisories
```

For every pull request CI tests on Linux and macOS and runs the other checks on Linux (advisories weekly). Pushing a `v*` tag runs the release workflow, which builds the binaries, publishes the GitHub release and updates the Homebrew tap.

### Workspace layout

| Path | Description |
|---|---|
| [`apps/cockpit-code`](https://github.com/FlyCockpit/cockpit-code/tree/v1.2.0/apps/cockpit-code) | The `cockpit-code` binary: the CLI, `init`, `doctor`, `login`, `harnesses`, `mcp` and headless mode. |
| [`crates/code-config`](https://github.com/FlyCockpit/cockpit-code/tree/v1.2.0/crates/code-config) | Loads configuration, resolves paths and validates provider, MCP and harness files. |
| [`crates/code-login`](https://github.com/FlyCockpit/cockpit-code/tree/v1.2.0/crates/code-login) | Discovery, OAuth browser/device flows, credential stores and token refresh for `wsmp` login. |
| [`crates/code-engine`](https://github.com/FlyCockpit/cockpit-code/tree/v1.2.0/crates/code-engine) | The in-process agent engine: sessions, tools, models, permissions, MCP, LSP, heartbeats and subagents. |
| [`crates/code-harness`](https://github.com/FlyCockpit/cockpit-code/tree/v1.2.0/crates/code-harness) | External harness drivers (ACP v1 client, Codex `app-server` client), adapter/registry manager and loopback MCP relay. |
| [`crates/code-tui`](https://github.com/FlyCockpit/cockpit-code/tree/v1.2.0/crates/code-tui) | The terminal user interface. |
| [`crates/code-acp`](https://github.com/FlyCockpit/cockpit-code/tree/v1.2.0/crates/code-acp) | The Agent Client Protocol stdio server. |

## Documentation

- [Approval ledger](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/docs/approval-ledger.md): the rules safety reviews follow, their levels and confirmations, and where they are kept
- [wsmp login](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/docs/wsmp-login.md): OAuth browser/device login, credential stores, token refresh and revocation
- [External harnesses](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/crates/code-engine/skills/cockpit-code-config/references/harnesses.md): built-in and custom ACP harnesses, root/subagent usage, steering capabilities and `/harnesses`
- [Command provider protocol](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/docs/command-provider-protocol.md) (`cockpit-code.provider/1`)
- [Usage and budget protocol](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/docs/usage-protocol.md) (`cockpit-code.usage/1`)
- [Example command provider](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/examples/command-provider/openai_compatible.py)
- [Configuration reference skill](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/crates/code-engine/skills/cockpit-code-config/SKILL.md)

## Contributing

Issues and pull requests are welcome. See [CONTRIBUTING.md](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/CONTRIBUTING.md) for the checks to run and how pull requests are reviewed, and open an issue first for larger changes. Everyone taking part follows the [Code of Conduct](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/CODE_OF_CONDUCT.md).

## Security

Report vulnerabilities privately through [GitHub private vulnerability reporting](https://github.com/FlyCockpit/cockpit-code/security/advisories/new) or by email to [security@flycockpit.app](mailto:security@flycockpit.app), not in public issues. See [SECURITY.md](https://github.com/FlyCockpit/cockpit-code/blob/v1.2.0/SECURITY.md) for scope and supported versions.

Cockpit Code does not sandbox the agent: the permission modes decide when to ask you, but tools run with your user's privileges, so run it inside a container or VM of your own when you need isolation.

## License

Copyright (c) 2026 FlyCockpit LLC. Licensed under the [MIT License](LICENSE).

Portions of Cockpit Code (including parts of the permission policy and the ACP front end) are adapted from FlyCockpit's Cockpit. The stage order of the edit matcher follows [opencode](https://github.com/sst/opencode)'s edit replacers (MIT License).
