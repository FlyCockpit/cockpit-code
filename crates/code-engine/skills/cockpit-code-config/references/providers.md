# providers/<id>.json

One provider per file. The file stem is the provider id. A model is `<id>/<model key>`; model keys may contain `/`.

## Provider fields

`tools.profile` is `full` or `core`, inherited from global config.json; a model's
`tools.profile` wins. It can coexist with per-tool overrides in the same object:
`"tools":{"profile":"core","grep":{"name":"find_text"},"web_search":{"enabled":false}}`.
Full is the default. Profile/catalog freezing and script discovery are described
in [config-json.md](config-json.md).

| Field | Type | Default | Notes |
|---|---|---|---|
| `type` | `anthropic` \| `openai-chat` \| `openai-responses` \| `command` | required | API dialect. Never autodetected; use `cockpit-code doctor --probe <id>` for a suggestion. |
| `strictTools` | bool | `openai-responses` true, others false | Per-model override supported. Frozen for the session; a command provider's `toolsFile` includes a strict hint. |
| `usage` | `{argv,ttlSecs}` | none | All provider types: background cockpit-code.usage/1 account reader; TTL defaults to 300 seconds. |
| `budget` | `{usd,period}` | none | Positive USD, UTC day/week/month; advisory warnings at 80%/100%, never blocks calls. |
| `label` | string | id | Shown in `/model`. |
| `baseUrl` | string | required for HTTP types | `${VAR}` allowed. Prefix before `/v1/messages`, `/chat/completions` or `/responses`. |
| `headers` | object | `{}` | `${VAR}` allowed. Put credentials here: `"Authorization": "Bearer ${KEY}"` or `"x-api-key": "${KEY}"`. |
| `enabled` | bool | `true` | `/model` can also toggle it per session. |
| `allowInSubagents` | bool | `true` | `false` hides all its models from subagents. |
| `promptCaching` | `auto` \| `1h` \| `off` | `auto` | Anthropic cache policy. |
| `timeouts` | `{firstTokenSecs, idleSecs}` | `120`, `300` | Both must be positive. A request that times out, is cut off, or gets a 5xx or rate limit after reaching the provider is retried at most 8 times with backoff, because each retry resends the whole prompt. With a fallback model, a timeout, cut-off stream or 5xx is retried once and then the turn switches to the fallback. Only a connection that never opens (offline, DNS, refused, or a timeout while the provider is unreachable) keeps waiting for the network without a limit. |
| `maxConcurrentContexts` | positive int | unlimited | For servers that hold one model/context at a time (llama.cpp, llama-swap). Opt-in for every `type`, `command` included. Requests queue for a slot; the limit caps all the provider's models together, and a model's own limit also applies. A safety model that shares a limited provider with the agents shares its slots; reviews go first but still wait for model calls in flight, so leave it unlimited or on another provider where the server allows. `cockpit-code doctor` prints each model's effective limit. |
| `reportedCost` | object | none | Read billed cost from responses; see below. A model can override it. |
| `command` | object | none | Only for `type: "command"`; see `command-providers.md`. Replaces `baseUrl`/`headers`. |
| `models` | object | `{}` | Model key → model entry. |

## Model fields

| Field | Type | Default | Notes |
|---|---|---|---|
| `type` | dialect | provider's | Per-model override when one gateway needs different dialects. |
| `label` | string | key | |
| `description` | string | `""` | One line: strengths, speed/cost, when to use. Agents choose subagent models from it. |
| `contextWindow` | int | unknown | Tokens. Drives the context meter and compaction. |
| `maxOutputTokens` | int | 8192 | Must be positive. Reserved from the context window for output. |
| `reasoning.efforts` | string[] | `[]` | The vendor's own effort names, e.g. `["low","medium","high","xhigh"]`. |
| `reasoning.default` | string | none | Must be one of `efforts`. |
| `reasoning.normalized` | object | `{}` | Common scale (`low`, `medium`, `high`, `max`) → vendor name, e.g. `{"max": "xhigh"}`. |
| `reasoning.budgets` | object | `{}` | Anthropic `thinking: manual` only: effort → token budget (≥1024 and < `maxOutputTokens`). |
| `thinking` | `adaptive` \| `manual` \| `none` | none | **Required** for Anthropic models that declare efforts. |
| `priorThinking` | `keep` \| `drop` \| `summarize` | `keep` | How earlier reasoning is sent back. Non-`keep` is rejected for `anthropic`, `openai-responses`, and for DeepSeek or OpenRouter chat (they need complete replay). |
| `thinkingSummaryModel` | `provider/model` | safety model | Who summarizes for `priorThinking: summarize`. |
| `textToolRecovery` | bool | `false` | Accept tool calls wrapped in `<tool_call>` text for weak tool-callers. |
| `capabilities.input` | subset of `text`,`image`,`video`,`audio`,`pdf`,`file` | `[]` | UTF-8 attachments are always inlined as text. Other binaries require their media type, or `file` for non-media files. A type missing here is read by `helperModels` (config.json) if set. |
| `capabilities.output` | subset of `text`,`image`,`video`,`audio` | `[]` | Use `["text"]` for normal chat models. |
| `capabilities.tools` | bool | `false` | Native tool calling. |
| `capabilities.assistantPrefill` | bool | `false` | The model accepts a request that ends with an assistant message and continues it. Without it, every request ends with user input or a tool result. |
| `allowInSubagents` | bool | provider's | |
| `cost` | `{inputPerMTok, outputPerMTok, cacheReadPerMTok?, cacheWritePerMTok?}` | none | USD per million tokens; finite and ≥ 0. |
| `strictTools` | bool | provider/dialect default | Override provider strictness for this model; fixed for the session. |
| `billing` | `usage` \| `subscription` | `usage` | `subscription` without `cost` counts as $0. |
| `reportedCost` | object | provider's | Overrides the provider's locator. |
| `benchmarks` | object | `{}` | Benchmark key → number. Register keys in `config.json` `benchmarks`. |
| `assets.keepTurns` | positive int | config.json `assets.keepTurns` (3) | How many user turns this model keeps images and other files (below). |
| `compactAt` | number 0..1 | 0.8 | Part of the context window at which an agent compacts by itself between two model requests and keeps working: subagents in every mode, root in `auto`, `unattended` and `yolo`. It also does when no room for the output is left. Not without a known window, for external harnesses or `history: latest` helpers. If compacting would free too little, the context stays until it has grown further. |
| `rootCompactSuggestAt` | number (0, 1] | provider's, else 0.75 | Part of the context window at which root is told it may suggest `/compact`, in `manual` mode and for models that do not compact by `compactAt`; reaching it only suggests (an overflow or idle compaction is separate). Also a provider field. |
| `fallback` | string[] | `[]` | Ordered `provider/model` backups for the current turn after a network, unavailable or billing error. One that is not allowed, cannot read the inputs or is too small for the context is skipped; a billing error skips its whole provider. |
| `selfEvaluateWrites` | positive int | `1` (off) | N > 1: for each `write`/`edit` this model proposes, N candidates are generated in hidden forks sharing the author's cache and an evaluator picks one. Costs extra requests; past `permissions.reviewTimeoutSecs` the original is kept. |
| `maxConcurrentContexts` | positive int | unlimited | Caps this model only. It never raises the provider's limit; when both are set, both apply. |
| `imageRequest` | `modalities` \| `tool` | `modalities` | Media models only: how `generate` asks for an image. `modalities` sends `{"modalities": ["image", "text"]}` (models with native image output, e.g. via OpenRouter); `tool` sends `{"tools": [{"type": "image_generation"}]}` (OpenAI's own API). |
| `generateParams` | object | none | Media models only, escape hatch: JSON merged last into the `generate` request body; its keys override the `imageRequest` defaults. |

## Reported cost

Cost precedence: reported cost, then `tokens × cost` rates, else unknown (totals show `$X+`).

```json
"reportedCost": { "from": "body", "pointer": "/usage/cost", "unit": "usd" }
"reportedCost": { "from": "header", "name": "x-litellm-response-cost", "unit": "usd" }
```

`pointer` is a JSON pointer checked against the response (every SSE event for streams; last match wins). `unit` is `usd` or `usd_micros`.

## Who can use a model

- **Chat (root) model:** any enabled model with `text` in `capabilities.output`.
- **Subagent model:** provider enabled, provider and model `allowInSubagents` not false, not toggled off in `/model`, and `capabilities.output` exactly `["text"]`.
- **Media model:** any `image`, `video` or `audio` in `capabilities.output`. Never a subagent model (with `text` too, it can still be the chat model). Reachable through the `generate` tool, which is offered only when at least one enabled model outputs media. Supported wires: `openai-responses` and `openai-chat` (see `imageRequest`), and command providers that write `{outputFile}`.

Media model example (OpenRouter as the documented example):

```json
"google/gemini-3.1-flash-lite-image": {
  "label": "Gemini 3.1 Flash Lite Image",
  "description": "Cheap image generation and editing.",
  "capabilities": { "input": ["text", "image"], "output": ["image", "text"], "tools": false }
}
```

placed in a provider with `"type": "openai-responses"` and `"baseUrl": "https://openrouter.ai/api/v1"`.

## Choosing `type`

| Endpoint the vendor documents | `type` |
|---|---|
| `POST /v1/messages` (Anthropic Messages) | `anthropic` (baseUrl without `/v1`) |
| `POST /v1/chat/completions` | `openai-chat` (baseUrl ends in `/v1`) |
| `POST /v1/responses` | `openai-responses` (baseUrl ends in `/v1`) |

If unsure, write one model, run `cockpit-code doctor --probe <id>`, and use a suggested type. When several dialects are accepted, prefer the vendor's native one (Messages for Anthropic models, Responses for OpenAI reasoning models) and ask the user if it is unclear.

Files in the context: every image, audio, video, PDF or other file that is attached or that a
tool returns is saved in the session's directory (readable by you only, 20 MiB each, 1 GiB in
all, deleted with the session) and shown to the agent with an asset ID. In `script` the
agent calls `release_asset(asset=..., note=...)` (never asks): from the next request on
`[<type> <asset ID> released: <note>]` stands for the file. It can bring a file back with
`open_asset(asset=...)` in a foreground script, or read an image again with
`read_image(attachment=...)`; both follow
the permission mode, like reading any file outside the session directory. A file it does
not release leaves after `assets.keepTurns` user turns, together with those that stayed for
at least half as many, or when the prompt cache has expired (no reply for `cacheTtlSecs`, at
least an hour with `promptCaching: 1h`, also across a resume) if its turn is over. Video URLs
are not saved and stay. A note that stands for a file never changes again.

Media budget: when the media in a request exceed 4 MiB as base64 (or what leaves the whole
request under 5 MiB), the older ones leave too. What stays is the newest three if they fit
half of that, at least the newest one, and whatever the model has not seen yet. Once the
prompt cache has expired, half of the budget is enough, and a quarter is kept. A request
rejected as too large (HTTP 413, or a command provider's `context_overflow`) loses its older
media, then is compacted, and is sent again in the same turn. The model's lower limit is kept
in the cache directory (`request-limits/`) until its provider file changes. Compaction keeps
no media.

Files that leave unreleased are replaced by their name, time and, if there is one, a
description made in the background (usage kind `describe`, on slots no agent needs) with the
user's request and the tool call that the file was added for: for every file by the
`helperModels` entry of its type if the agent may use it, else by the agent's own model once
media fill half of the budget. Released files are not described.

Compaction drafts its handoff as a fork of the agent's last request (usage kind `compaction`):
the same bytes plus what happened since and one handoff instruction, so the prompt cache
serves the conversation. Tools stay offered but cannot be called (`tool_choice` `none`, kept
`auto` on Anthropic, where a change would drop the cached messages; a draft that calls a tool
is rejected). The fork is never kept. Command providers fork only when the helper declares
the `toolChoice` and `ephemeral` features and the command passes `{toolChoice}` and
`{ephemeral}` (see `command-providers.md`); a `history: latest` helper also needs its
conversation to resume. It drafts from the transcript instead for other command
providers, after a request was too large, when the fork would not fit `contextWindow` or the
request size limit, once the cache has expired (`cacheTtlSecs`), or when the fork fails.

Idle compaction (TUI/ACP only, root only): provider defaults and model overrides
`autocompactAtIdle` (optional positive seconds), `autocompactAtIdleMinPercent`
(default 30, 0–100), `cacheTtlSecs` (positive, default 300). Prefer an idle delay
shorter than the cache TTL; doctor warns otherwise. Busy trees/dialogs and typing
reset the timer; at most one compaction runs per idle period until a new turn.

Cold follow-ups: `cacheTtlSecs` (300) and `coldResumeMinTokens` (20000) are provider
defaults with model overrides. task continue context auto starts fresh only when
both idle time exceeds TTL and prior input exceeds the token threshold; resume
always retains context and fresh always creates a seeded context on the same child.

`variationFocuses: ["security", "clarity"]` assigns perspectives to variation
slots for selfEvaluateWrites and auto-mode improve. Safety-model focuses have
precedence for improve, then these model focuses, then a generic alternative.
The original is candidate 0; a judge may select or synthesize validated arguments.

Provider defaults/model overrides `modelPrompt`, `modelReminder`, and
`modelReminderTurns` (positive, default 10) steer agent behavior. The prompt is
frozen for the session after the role and before AGENTS.md; reminders append every
N completed model turns. Safety reviewer, title and thinking-summary roles exclude
this steering. Start a new session to apply changed steering text.

## wsmp login authentication

`/login wsmp <host>` or `cockpit-code login wsmp <host>` writes a provider with
an `auth` block:

```json
"auth": {
  "type": "wsmp",
  "origin": "https://models.example.com",
  "store": "file"
}
```

`type` is `wsmp`; `origin` is the instance origin confirmed during login;
`store` is `file` or `keychain` (Linux Secret Service only). macOS uses the file
store until a signing identity is available. This block holds no secret. Login stores the
credential separately and supplies a bearer token for each model request,
refreshing it when needed. The provider ID (the file stem) locates the credential.

`auth` requires an HTTP provider type. Its resolved `baseUrl` must be on exactly
`auth.origin` (scheme, host and port), and it cannot also configure an
`Authorization` or `Host` header, regardless of header casing. Use login and logout to
manage credentials; `cockpit-code doctor` reports their store and status.
