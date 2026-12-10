# Command providers (`type: "command"`)

A command provider runs a CLI once per model turn (no shell; argv only). Use it to wrap a subscription CLI or a vendor without an HTTP dialect cockpit-code speaks. A long-lived local server should instead be an HTTP provider pointed at `http://127.0.0.1:...`.

```json
{
  "type": "command",
  "label": "My CLI",
  "command": {
    "argv": ["mycli", "--model", "{model}", "--system", "@{systemPromptFile}", "--messages", "{messagesFile}",
             "--tools", "{toolsFile}", "{reasoningEffort?--effort={reasoningEffort}}"],
    "stdin": null,
    "cwd": "{cwd}",
    "env": { "MYCLI_TOKEN": "${MYCLI_TOKEN}" },
    "output": "jsonl",
    "history": "full",
    "timeoutSecs": 900,
    "discover": { "argv": ["mycli", "cockpit-discover"], "ttlSecs": 86400 }
  },
  "models": {
    "large": { "description": "...", "capabilities": { "input": ["text"], "output": ["text"], "tools": true } }
  }
}
```

## `command` fields

| Field | Values | Notes |
|---|---|---|
| `argv` | string[] | Placeholders are substituted inside one argument each, so model text can't break out. `${VAR}` expands too. |
| `stdin` | `null` \| `"{messages_json}"` \| `"{transcript}"` | What to write to stdin. |
| `cwd` | string | Usually `"{cwd}"`. |
| `env` | object | Extra environment; `${VAR}` and placeholders allowed. Credentials go here as `${VAR}`. |
| `output` | `text` \| `jsonl` | `text`: stdout is the answer and the CLI runs its own tools. `jsonl`: the `cockpit-code.provider/1` event stream, which lets the model call cockpit-code's tools. |
| `history` | `full` \| `latest` | `latest` for CLIs that keep their own conversation (use `{deltaFile}`, `{conversationId}`). |
| `timeoutSecs` | int | |
| `discover` | `{argv, ttlSecs}` | Optional. Prints one JSON document describing the models; values in the provider file override discovered ones field by field. Success TTL defaults to 86400s; failures are cached for 300s. Refresh or a provider-file edit bypasses either cache. See Discovery below. |
| `features` | string[] | Optional. Protocol features the helper implements; overrides the discovery document's top-level `features` (`[]` turns them off). `toolChoice` + `ephemeral` enable compaction forks; see below. |

Any number of processes may run at once unless the provider or a model sets `maxConcurrentContexts` (see `providers.md`).

## Placeholders

`{message}`, `{conversationId}`, `{cacheKey}`, `{deltaFile}`, `{providerConversationId}`, `{toolChoice}`, `{ephemeral}`, `{turnId}`, `{parentConversationId}`, `{depth}`, `{isSubagent}`, `{agent}`, `{model}`, `{provider}`, `{systemPrompt}` / `{systemPromptFile}`, `{messagesFile}` / `{messages_json}`, `{transcriptFile}` / `{transcript}`, `{toolsFile}`, `{attachmentsDir}`, `{maxTokens}`, `{temperature}`, `{reasoningEffort}`, `{cwd}`, `{permissionMode}`, `{outputFile}`.

- `{conversationId}` is the per-agent conversation/replay identity (`session:agent`); `{parentConversationId}` is the parent's identity. `{cacheKey}` routes the prompt cache by frozen role/model/profile and system/tools hash (`session:family`). Compatible siblings share cache routing while their conversations remain separate. Hidden forks keep the author's identities; compaction/title have separate suffixes. Conversation identity is required and nonempty.
- codex-command providers should include `"--conversation-id", "{conversationId}", "--cache-key", "{cacheKey}"` in argv; this requires a codex-command build supporting `--cache-key`. Keep Copilot `X-Interaction-Id` unchanged.
- `{x?text}` drops the whole argument when `x` is empty, e.g. `{reasoningEffort?--effort={reasoningEffort}}`. It is the only templating feature.
- `@{systemPromptFile}`-style prefixes are literal text kept in the argument.
- `{outputFile}`: the CLI may write its final answer there instead of stdout. Media models use it: `generate` asks the CLI to write the image/audio/video to `{outputFile}`.

## Compaction forks (`toolChoice`, `ephemeral`)

Compaction drafts its handoff as a fork of the live conversation, so the helper's upstream prompt cache serves it, only for helpers that declare both features (discovery document `"features": ["toolChoice","ephemeral"]`, or `command.features`) and whose argv, stdin or env pass both values (argv: `"--tool-choice", "{toolChoice}", "{ephemeral?--ephemeral}"`; conditionals work in argv only). The fork repeats the last request (same messages, system prompt, tools, `{conversationId}`, `{cacheKey}`) plus one handoff user message, with `{toolChoice}` `none` and `{ephemeral}` `true`. The helper must:
- pass `{toolChoice}` upstream when it sends tools (never a `tool_choice` without tools: OpenAI-compatible servers reject it). `none` also comes on a run's final turn;
- for `{ephemeral}` `true`, resume the conversation's state (latest history: `{providerConversationId}` + `{deltaFile}`) but save nothing of the request or reply and create or advance no remote conversation; if that state cannot be loaded, fail (error event, non-zero exit) instead of answering from the handoff alone.
A declaration whose values the templates do not pass is ignored (a provider-file declaration warns). Older helpers keep the transcript draft. A fork reply that calls a tool is discarded. Report `cacheReadTokens` in `usage` to see the saving.

## Messages

`{messagesFile}` and `{deltaFile}` hold `user`, `assistant` and `tool_result` events. Engine notices (a finished background job, agent mail, a changed setting, a compaction summary) are `user` events with `"notice": true`: the wrapper must send them as user messages where they stand, or a turn that a notice started ends with an assistant message and providers without prefill reject it.

## jsonl events (one JSON object per stdout line)

`start {model, providerConversationId?}`, `text {delta}`, `reasoning {delta?, details?: array}`, `tool_call {id, name, arguments}`, `usage {inputTokens, outputTokens, cacheReadTokens?, cacheWriteTokens?, reasoningTokens?, contextUsed?, contextWindow?, costUsd?}`, `quota {usedPercent?, remaining?, resetsAt?, label?}`, `error {message, retryable, retryAfterSecs?, kind?}`, and a required final `done {stopReason}` (`end_turn|tool_use|max_tokens|cancelled`).

Exit codes, unless an `error` event said otherwise: 0 success, 75 retryable, anything else fatal. Cancellation sends SIGINT to the process group, then SIGKILL after 5 s.

## Checking a command provider

`cockpit-code doctor` shows whether it parsed. `cockpit-code provider test <id>` runs discovery and one minimal request without tools, and prints what it observed and any protocol warnings.

## Discovery

Startup never waits for `discover`. The last discovered list is used at once, even past its TTL; opening a session refreshes, in the background, only lists that are missing, past `ttlSecs` or older than the provider file. The TUI shows "discovering…" for a provider without a list and fills the model list in (an open `/model` too) when it arrives; ctrl+r in `/model` refreshes by hand. A failed refresh (60 s deadline) keeps the last good list, warns once and is retried by itself after 300 s. Changing `discover.argv`, `env` or `cwd` drops the old list.

When no model is available, the TUI lists every provider file with its reason: disabled, discovery failed, or no models. `cockpit-code provider discover <id> --refresh` prints the full reason on stderr: whether `discover.argv[0]` was found on PATH (and where), the exit status and the end of its stderr, with environment values, configured headers and credentials replaced. Common fixes: an absolute `argv[0]`, logging the wrapped CLI in, `"enabled": true`.

### macOS prerequisites (Copilot and other wrapped CLIs)

- PATH: a terminal-launched cockpit-code inherits the shell's PATH (`/opt/homebrew/bin`, `~/.local/bin`, nvm/volta shims). One started from the Dock, an editor or launchd gets only `/usr/bin:/bin:/usr/sbin:/sbin`, so use an absolute path in `argv[0]` and `discover.argv[0]`, or set `command.env.PATH`. A `#!/usr/bin/env node` wrapper needs `node` on that PATH too.
- Login: the wrapped CLI must already be logged in for this user (run it once in a terminal, e.g. `copilot` then `/login`, or pass a token as `${VAR}` in `command.env`). Discovery has no terminal and cannot answer a login or Keychain prompt; it fails or times out.

## Strictness, attachments and account usage

Provider `strictTools` defaults to false for command providers; models can override
it. Each toolsFile row includes `strict`. The session fixes its effective value.
Attachment-bearing canonical user messages include `attachments: [{path,name,mimeType}]`.
Each path names a private file in `{attachmentsDir}`, copied from session assets.
Opaque reasoning `details[]` is retained and returned with assistant reasoning on
resume and fork; wrappers must replay it unchanged.

Any provider type can set `usage: {argv: ["mycli", "usage"], ttlSecs: 300}` to read
an account document in the background. Stdout is one JSON object with protocol
`cockpit-code.usage/1`, optional account/credits/notes metadata, and limits such as
`[{id:"weekly",label:"Weekly",usedPercent:25,resetsAt:"...RFC3339..."}]`.
Limits may instead provide used/limit/unit. Never emit credentials in this document.
`budget: {usd:20,period:"month"}` is a soft UTC budget with 80%/100% warnings;
it does not reject requests. `models list/rank` include cached headroom.
