# Command providers: cockpit-code.provider/1 (revision 2)

Revision 2 (2026-12-10) adds `{toolChoice}`, `{ephemeral}` and the discovery
document's `features`, for [compaction forks](#compaction-forks-revision-2). It is
backward compatible: the protocol ID stays `cockpit-code.provider/1`, and a helper
that declares no features is invoked exactly as before.

A command provider starts one executable per model request, including tool-result
continuations. The executable can wrap an HTTP endpoint or a subscription CLI.
It never needs to implement cockpit-code's tools or approval UI.

```json
{
  "type": "command",
  "command": {
    "argv": ["python3", "/absolute/path/openai_compatible.py", "--model", "{model}", "--system", "@{systemPromptFile}", "--messages", "{messagesFile}", "--tools", "{toolsFile}", "--tool-choice", "{toolChoice}", "{ephemeral?--ephemeral}", "{reasoningEffort?--effort={reasoningEffort}}"],
    "stdin": null,
    "cwd": "{cwd}",
    "env": {"OPENROUTER_API_KEY": "${OPENROUTER_API_KEY}"},
    "output": "jsonl",
    "history": "full",
    "timeoutSecs": 900,
    "discover": {
      "argv": ["python3", "/absolute/path/openai_compatible.py", "--discover"],
      "ttlSecs": 86400
    }
  },
  "models": {}
}
```

Use the same model argument in discovery and inference when overriding the
helper's default. Static provider models override discovery **field by field**.
Discovery never blocks startup: the last discovered list
(`CACHE/discover/PROVIDER.json`) is used at once, even past its TTL, and opening a
session refreshes every enabled discovering provider whose list is missing, past
`ttlSecs`, or older than the provider file. A fresh list runs no command. The TUI
shows a provider without any list as "discovering…", updates the model list (and an
open `/model` picker) when the refresh ends, and reports missing models only after
nothing is discovering. In `/model`, ctrl+r refreshes every discovering provider.
A list is never used after `discover.argv`, `command.env` or `command.cwd` changed
(environment references count by value, credentials by name).
Disabled providers are not executed. `cockpit-code discover [PROVIDER] --refresh` and
`cockpit-code provider discover PROVIDER --refresh` force a refresh. Discovery has a
60 second process-group deadline and a 4 MiB output limit; a failure keeps the last
good list (or the static models) and shows one warning per provider.

## Templates and files

`argv` is an array, never a shell command. Each substituted argument stays one
argument. Values are substituted once: quotes, `$()`, braces and newlines in
history are literal data. `${ENV_NAME}` expands when loading configuration;
`{name}` expands for each inference attempt. `stdin`, `cwd`, and `env` values also
accept request variables. Stdin is written concurrently with stdout/stderr reads
and closed afterward. With no stdin template, the executable sees EOF.

| Variable | Value |
| --- | --- |
| `{message}` | Newest user or tool-result text; in a turn that engine notices alone started, the notices |
| `{conversationId}` | Stable per-agent conversation/replay identity `session:agent`; hidden forks retain the author's identity; utility lineages add a suffix |
| `{cacheKey}` | Prompt-cache routing key `session:family`; family is frozen role/model/profile plus a short hash of system prompt/tools. Compatible siblings share it; hidden forks retain their author's key. Utility lineages add a suffix. |
| `{deltaFile}` | Canonical messages added since this model/provider/agent's successful invocation |
| `{providerConversationId}` | Most recent successful invocation's `start` ID (latest history) |
| `{turnId}` | New UUID for every attempt, including retries |
| `{parentConversationId}` | Parent session/agent identity (`session:agent`), empty for root |
| `{depth}`, `{isSubagent}` | Actual lineage depth and `true`/`false` |
| `{agent}` | Role: build, plan, explore, or custom |
| `{model}`, `{provider}` | Config keys |
| `{systemPrompt}`, `{systemPromptFile}` | Frozen system prompt, inline/file |
| `{messages_json}`, `{messagesFile}` | Full canonical conversation JSON, inline/file |
| `{transcript}`, `{transcriptFile}` | Flattened user/assistant/tool transcript, inline/file |
| `{toolsFile}` | JSON array of `{name,description,schema}` tool definitions; `[]` in text mode and for requests that offer no tools (compaction, approval-ledger and summary calls). HTTP wires omit `tools` and `tool_choice` entirely for such requests. |
| `{toolChoice}` | Revision 2. `auto`: the model may call the offered tools. `none`: `{toolsFile}` is unchanged, but no call may be made (a run's final turn, a compaction fork), and always when `{toolsFile}` is `[]` |
| `{ephemeral}` | Revision 2. `true` for an ephemeral fork, empty otherwise, so `{ephemeral?--ephemeral}` adds a flag only then |
| `{attachmentsDir}` | Private input directory containing every referenced session asset, using each attachment path as its filename |
| `{maxTokens}`, `{temperature}`, `{reasoningEffort}` | Request values, empty when unset; current engine has no temperature setting |
| `{cwd}`, `{permissionMode}` | Actual agent cwd and permission mode |
| `{outputFile}` | Optional final output file |

All files live in a private per-request temporary directory removed after the
process and its pipes finish, including failure, timeout and cancellation. An
additional `{messageFile}` contains the latest message text. Files are UTF-8.
`{conversationId}` is required and nonempty. Keep provider conversation state keyed by `{conversationId}`, even when caching routes by `{cacheKey}`.
Canonical messages are conversation events from cockpit-code's schema:

```json
[
  {"kind":"user","text":"Hello"},
  {"kind":"assistant","text":"", "reasoning":[], "tool_calls":[{"id":"c1","name":"read","arguments":{"path":"README.md"},"complete":true}],"status":"tool_use","native_reason":"tool_use","replay":null},
  {"kind":"tool_result","id":"c1","name":"read","output":"...","is_error":false}
]
```

Journal metadata is excluded. Engine notices (a finished background job, agent mail, a
changed setting, a compaction summary) are user messages with `"notice":true` and keep their original
`<system-message id="…">` blocks. Translate them like other user messages, at their
chronological position: never drop them or hoist them into the instructions, because they
can be all that is new in a turn. The messages never end with an assistant message unless
the model sets `capabilities.assistantPrefill`; wrappers must keep that true of what they
send upstream. Reasoning events may include opaque `details[]`, retained in canonical reasoning blocks. They return unchanged in `{messagesFile}` and `{deltaFile}` across resume and fork. `priorThinking: drop|summarize` applies only to plaintext reasoning; opaque details are preserved.
The helper translates this schema to the upstream chat API. An attachment-bearing user event is `{"kind":"user","text":"Look at this","attachments":[{"path":"UUID.png","name":"photo.png","mimeType":"image/png"}]}`. Paths are single filenames relative to SESSION/assets/ and to `{attachmentsDir}`; input bytes never appear in the canonical journal. Files are copied into the private request directory before invocation. Full and latest-history requests include the files referenced by their history. Frontends import attachments with `Session::attach_file` / `attach_bytes` and use `send_with_attachments` / `queue_message_with_attachments`. Unsupported `capabilities.input` fails before spawning the command. The helper accepts `--attachments-dir {attachmentsDir}`.

UTF-8 attachments are always allowed, independently of `capabilities.input`, and
the reference helper inlines them as named text parts. Non-UTF-8 media still
requires its image/PDF/audio/video capability. Other binaries require `"file"`
in `capabilities.input`; the helper uses native Chat file parts for those bytes.
The upstream endpoint's accepted file formats still apply. Command providers
receive the original files and are responsible for translating them to their
own wire format.

The only conditional syntax is a whole argv argument:
`{reasoningEffort?--effort={reasoningEffort}}`. It is omitted if the value is empty.
If total argv exceeds 64 KiB, inline message/system/history/transcript placeholders
become `@/absolute/path` references. The executable must understand this convention;
the reference helper does. Remaining oversized argv fails with an instruction to
use stdin or file placeholders. Explicit file placeholders or stdin are preferable.

## JSONL inference

Set `output: jsonl`. Every stdout line is a JSON object with `type`:

| Type | Fields |
| --- | --- |
| `start` | `model` (requested key), optional `providerConversationId` |
| `text` | `delta` |
| `reasoning` | Optional `delta` string, optional opaque `details` array |
| `tool_call` | Unique nonempty `id`, offered `name`, object `arguments` |
| `usage` | `inputTokens`, `outputTokens`, optional `cacheReadTokens`, `cacheWriteTokens`, `reasoningTokens`, `contextUsed`, `contextWindow`, `costUsd` |
| `quota` | Optional `usedPercent`, `remaining`, `resetsAt`, `label` |
| `error` | `message`, `retryable`, optional `retryAfterSecs`, `kind` |
| `done` | `stopReason`: `end_turn`, `tool_use`, `max_tokens`, `cancelled` |

Example:

```jsonl
{"type":"start","model":"example-model","providerConversationId":"remote-123"}
{"type":"reasoning","delta":"I will inspect the file."}
{"type":"tool_call","id":"c1","name":"read","arguments":{"path":"README.md"}}
{"type":"usage","inputTokens":200,"outputTokens":20}
{"type":"done","stopReason":"tool_use"}
```

Emit complete tool calls, never partial arguments. cockpit-code validates offered names
and schemas, runs its permission gate, executes tools, and invokes the command
again with results. A `max_tokens` or `cancelled` response executes no calls.
A `done` event is required and must be terminal. `tool_use` must agree with the
presence of calls. Invalid JSON lines become visible text and generate one protocol
warning per attempt; malformed structured events fail. Each line is limited to
4 MiB. Stdout and stderr drain concurrently. Failure diagnostics retain the last
64 KiB of stderr. Before a diagnostic is shown or saved, cockpit-code redacts
values of 8 bytes or more from explicit command-env values, credential `${NAME}`
expansions, and inherited credential environment variables. A credential name,
uppercased, ends in `TOKEN`, `SECRET`, `PASSWORD` or `PASSWD`, or has an exact
`_`-separated token (or is itself) `KEY`, `APIKEY`, `TOKEN`, `SECRET`, `PASSWORD`,
`PASSWD`, `PASS`, `PWD`, `PAT`, `CREDENTIAL`, `CREDENTIALS` or `AUTH`.
`SSH_AUTH_SOCK`, `PWD` and `OLDPWD` are excluded, and ordinary names such as
`HOME`, `GIT_AUTHOR_NAME` and `XAUTHORITY` do not qualify. Longer values are
replaced first.

`usage` is a complete snapshot; the last usage event wins. Input tokens include
cache reads and writes. Cost precedence is the configured `reportedCost` body
JSON-pointer (model override first), then `costUsd`, then token rates. For example,
`{"from":"body","pointer":"/upstream/cost","unit":"usd"}` reads a nested
value on a usage event. `usd_micros` is also supported. HTTP header locators are
rejected for command models; expose the value in JSON instead. Subscription billing
without rates costs $0; quota is retained in the durable usage record. Unknown
calls retain partial-cost accounting (`$X+` when mixed with known cost).

## Plain text inference

Set `output: text` (the default). UTF-8 stdout streams as assistant text;
`toolsFile` contains an empty array. If stdout is empty, the command may write UTF-8 final text
to `outputFile`. To report usage, emit one stderr line:

```json
{"protocol":"cockpit-code.provider/1","type":"usage","inputTokens":100,"outputTokens":20,"costUsd":0.001}
```

The last such trailer wins. Other stderr is diagnostic only. Without a trailer,
token usage and cost remain unknown (except explicit subscription billing).

## History, scheduling and cancellation

`history: full` (default) replays the complete canonical conversation every call.
Hidden forks and self-evaluation preserve frozen request prefix bytes and append
only the private tail. CLI caching is the wrapper's responsibility.

`history: latest` is for wrappers maintaining their own conversation. Read
`deltaFile` instead of `messagesFile`, resume `providerConversationId`, and echo
that ID in `start`. The delta skips the wrapper's own previous assistant reply;
it contains new user messages, tool results and engine notices. The engine saves
a cursor and remote ID in `DATA/command-conversations/` only after successful
completion, scoped by session, agent, provider and model, so resume works. Full-history author
calls also retain the remote ID; private forks use independent state. A
changed history prefix (restore/compaction) resets the cursor and remote ID.
The wrapper must save its own successful assistant reply before exiting. Use
`turnId` for upstream deduplication if available; a retry has a new ID.
Hidden forks, titles and `selfEvaluateWrites` are disabled with latest history,
and the model description carries a warning; only an ephemeral compaction fork
(revision 2) runs on such a helper. Only the conversation's own turns move the
saved cursor and the context meter. Context uses both reported
`contextUsed` and `contextWindow`; otherwise its source is `unknown`, with no
local context-limit guess; the TUI then shows `ctx ?`.

Command providers run any number of processes at once, like every other provider
type. `maxConcurrentContexts` is an opt-in limit: on the provider it caps all its
models together, on a model it caps that model, and both apply. An agent holds a slot
only for one model call, not while it runs tools, and yields to children and short
calls. Safety reviews go ahead of queued agents and wait only for model calls in
flight, so a limited safety model on the agents' own provider slows reviews but
cannot deadlock them. `cockpit-code doctor` prints each model's effective limit.
Exclusive mode constrains command models exactly as it constrains HTTP models.
Quota events also update the provider usage cache; frontends read `provider_usage()` and use `refresh_usage()` for a forced background refresh. See [usage and soft budgets](usage-protocol.md).

Cancellation and timeout send SIGINT to the entire process group, allow up to
five seconds, then SIGKILL remaining members and reap the process. Dropping an
in-flight future kills the group. Cancelled visible output is preserved in a
cancelled assistant event without executable tool calls. `timeoutSecs` bounds the
whole process/pipe lifecycle. Exit 0 requires valid completion, 75 is retryable,
other codes fail unless a structured error supplied retry behavior. Supported
error kinds are `auth`, `rate_limit`, `context_overflow`, `bad_request`, `unavailable`.
Use `context_overflow` for an upstream HTTP 413 too. The engine then leaves older media
out, or compacts, and sends the request again in the same turn.
Retries use the engine's existing backoff and emit separate usage attempts.

## Discovery and live diagnosis

Successful discovery is cached for `discover.ttlSecs` (default 86400). Failures
are cached separately for 300 seconds, including across process restarts, and keep
the last good list; the TUI retries by itself when that time is over. A provider-file
edit or an explicit refresh bypasses both. `ConfigStore::refresh_discovery_many(providers)`
reloads once and refreshes each selected provider once. `ConfigStore::discovery_error(id)`
is a `DiscoveryError {kind,message,cached,retry_at}` (camelCase in JSON); the general
`errors` config diagnostics remain available. `cockpit-code discover` includes the same
structured error in each provider row's `error` field (null on success). After a run
that just failed, that field's `diagnosis` and stderr also give the whole reason: the
program (`discover.argv[0]`), where it was found on PATH, its exit status and the end
of its stderr. Environment values, configured headers and credentials are replaced
there, and only the failure kind is cached.

Discovery prints one object with `protocol`, a `models` object, optional
`account` metadata and (revision 2) an optional `features` array naming the
protocol features the helper implements. Unknown names are ignored. A provider
file's `command.features` replaces the discovered list (`[]` turns it off). Model entries use normal model config fields, including
`reasoning: {efforts, default, normalized}`. Efforts are vendor names;
`normalized` maps `low|medium|high|max` to those names. Explicit subagent common
names are mapped; configured defaults remain vendor names.

`cockpit-code provider test PROVIDER` refreshes discovery, makes **one minimal
inference call**, and reports observed streaming, reasoning, tool counts, terminal
status, usage and protocol warnings. It does not execute a tool or simulate a
cancellation. Verify those lifecycle cases with a real session.

The dependency-free [Python helper](../examples/command-provider/openai_compatible.py)
wraps an OpenAI-compatible streaming endpoint. It supports full or persisted
latest history, text or JSONL output, usage, tools, effort mapping and
compaction forks (`--tool-choice {toolChoice}`, `{ephemeral?--ephemeral}`; it
declares both features). Set
`OPENAI_BASE_URL` and `OPENAI_API_KEY`, or use its OpenRouter defaults with
`OPENROUTER_API_KEY`. The optional `--pace` flag delays chunks for cancellation
and timeout demonstrations. `COMMAND_PROVIDER_AUDIT` logs only invocation metadata.
Its upstream framing follows the official [streaming](https://openrouter.ai/docs/api/reference/streaming)
and [tool-calling](https://openrouter.ai/docs/guides/features/tool-calling) documentation.

## Compaction forks (revision 2)

Compaction drafts its handoff as a fork of the live conversation, so the
helper's upstream prompt cache serves nearly all of it, instead of sending the
transcript as one new message. cockpit-code forks a command provider only when
both hold:

- the helper declares the features `toolChoice` and `ephemeral` (discovery
  `"features": ["toolChoice", "ephemeral"]`, or `command.features` in the
  provider file);
- the command passes both values: `{toolChoice}` and `{ephemeral}` in an argv
  element, stdin or an env value, or a whole-argument conditional on itself in
  argv (`{ephemeral?--ephemeral}`, `{toolChoice?--tool-choice={toolChoice}}`).
  Conditionals expand in argv only.

Otherwise compaction drafts from the transcript, unchanged; a provider file that
declares the features without passing the values gets a configuration warning.

The fork is the agent's last request again, with every value it had (messages,
system prompt, tools, `{conversationId}`, `{cacheKey}`, model, effort, maxTokens),
grown by what happened since and one handoff instruction as a user message. Only
two values differ: `{toolChoice}` is `none` and `{ephemeral}` is `true`. A helper
that declares the features MUST:

- pass `{toolChoice}` upstream whenever it sends tools (OpenAI `tool_choice`), and
  send no tool choice without tools: OpenAI-compatible servers reject that. An
  upstream that renders the tool choice into its cached prompt (Anthropic Messages)
  may keep its usual choice for an ephemeral request: cockpit-code discards a
  fork reply that calls a tool and drafts from the transcript instead.
- for `{ephemeral}` `true`, resume the conversation's cached state, `{conversationId}`
  and (latest history) `{providerConversationId}` with `{deltaFile}`, but never
  persist this request or its reply into the provider-side conversation: save no
  reply, create no remote conversation, advance no remote ID. If `start` names a
  `providerConversationId`, it is the one it was given. cockpit-code never saves its
  cursor for an ephemeral request either.
- fail an ephemeral request whose conversation state it cannot load (missing,
  unreadable or unknown remote ID): an `error` event and a non-zero exit, before any
  upstream call. Run on the handoff alone, the fork would summarize nothing and
  look like a valid handoff; a failed fork drafts from the transcript instead.

With latest history, a fork runs only when the saved cursor holds the conversation
under a remote ID; its `{deltaFile}` is what the helper does not have yet plus the
handoff. Report `cacheReadTokens` in `usage`: the session records it with the
compaction's usage (kind `compaction`).

## Strict tools and generated files

`strictTools` is optional at provider level and overridable per model. Defaults:
`openai-responses` true, all other dialects (including command) false. Each
`{toolsFile}` row has `name`, `description`, `schema`, and a boolean `strict` hint.
Strict rows use closed, required nullable parameters; lenient rows retain optional
properties. Wrappers must pass the hint to their upstream API if supported.
Effective values are frozen per model in session settings, including resume and
fork. Tool definitions remain frozen for the lineage; hot reload does not change
strictness for an existing model.

For `generate`, a command media model receives the prompt in `{message}` and
`{messagesFile}`, reference inputs in `{attachmentsDir}`, no tools, and a private
`{outputFile}` destination. It must write a nonempty regular binary file and finish
successfully (JSONL still requires terminal `done`; plain text may exit zero with
no stdout). Binary output is never decoded as assistant text. The engine writes
the destination atomically without overwriting an existing file, under the usual
write approval rules. Usage events/trailers use the ordinary protocol. Command
output paths default to PNG, WAV, and MP4 by kind; recognized file signatures set
the returned MIME type and, without an explicit `outPath`, the asset's extension
(unknown data uses octet-stream and .bin). Reference inputs are capability-gated.
