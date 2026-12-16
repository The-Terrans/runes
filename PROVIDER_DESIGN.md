# Provider design

**Status: design only. Planned for 0.5. Today runes has one OpenAI-compatible provider, set with
`RUNES_BASE_URL`, `RUNES_API_KEY`, and `RUNES_MODEL`.**

A provider is the API runes sends the conversation to. 0.5 adds Anthropic and Gemini next to the
existing OpenAI-compatible provider, one API key per provider, and a single way to pick a model:
`provider/model`.

## Goals

- Anthropic and Gemini work out of the box, built into `runes` in Rust, so daily use still needs no
  runtime.
- Any OpenAI-compatible service (Ollama, OpenRouter, llama.cpp) can be added with a few lines of
  config.
- Keys live apart from config, so config can be shared or backed up without leaking them.
- A missing or unreadable key produces one clear line saying exactly what to do.
- The engine and its events don't change. A turn looks the same to UIs and extensions whichever
  provider runs it.

## Non-goals

- Subscription login (logging in with a Claude or ChatGPT subscription through the browser, like
  Pi's `/login`). That needs a browser flow and token refresh, and gets its own milestone later.
- Provider extensions. A daily provider written in Python or TypeScript would bring a runtime back.
  The interface can come later for rarely used APIs.
- Per-project config. Everything lives in `~/.runes/` for now.

## Example setup

**1. Add keys** in `~/.runes/auth.json`, which only you can read:

```json
{
  "anthropic": { "api_key": "sk-ant-..." },
  "gemini":    { "api_key": "AIza..." },
  "openai":    { "api_key": "sk-..." }
}
```

Or use environment variables, which take priority over the file:

```bash
export ANTHROPIC_API_KEY=sk-ant-...
export GEMINI_API_KEY=AIza...
```

**2. Optionally add OpenAI-compatible services** in `~/.runes/config.json`, next to extensions and
the UI:

```json
{
  "model": "anthropic/claude-sonnet-5-5",
  "providers": {
    "ollama":     { "kind": "openai", "base_url": "http://localhost:11434/v1" },
    "openrouter": { "kind": "openai", "base_url": "https://openrouter.ai/api/v1",
                    "api_key_env": "OPENROUTER_API_KEY" }
  },
  "ui": ["runes-tui"]
}
```

**3. Pick a model** as `provider/model`:

```bash
runes                                    # the default from config.json
runes -m gemini/gemini-2.5-pro
runes -m ollama/qwen3
```

Model names here are examples.

## Built-in providers

| Name | API | Key from (first found wins) | Default base URL |
|---|---|---|---|
| `openai` | OpenAI-compatible chat completions | `RUNES_API_KEY`, `OPENAI_API_KEY`, `auth.json` | `RUNES_BASE_URL`, else `https://api.openai.com/v1` |
| `anthropic` | Anthropic Messages API, streaming | `ANTHROPIC_API_KEY`, `auth.json` | Anthropic's API |
| `gemini` | Gemini API, streaming | `GEMINI_API_KEY`, `auth.json` | Gemini's API |

Built-in names need no entry in `config.json`. `RUNES_BASE_URL` and `RUNES_API_KEY` keep working
for `openai`, so today's setup doesn't break.

A built-in can still have an entry under `"providers"`, holding only `compaction` and `models`
(see the table below). It must not set `kind`, `base_url` or `api_key_env`.

## Custom providers

Added under `"providers"` in `~/.runes/config.json`:

| Field | Required | Meaning |
|---|---|---|
| `kind` | yes | Which API format it speaks. Only `"openai"` for now. |
| `base_url` | yes | Where to send requests. |
| `api_key_env` | no | Environment variable holding the key. Without it, runes looks in `auth.json` under the provider's name, and sends no key if there is none (fine for local servers like Ollama). |
| `compaction` | no | Compaction settings for every model on this provider. See [COMPACTION_DESIGN.md](COMPACTION_DESIGN.md#config). |
| `models` | no | Per-model settings, keyed by model name: `{"gpt-4o-mini": {"compaction": {...}}}`. Only `compaction` for now. |

A custom provider can't reuse a built-in name: an entry with `kind` under a built-in name is an
error.

## Choosing a model

- The model is written `provider/model`. runes splits at the **first** `/`, so
  `openrouter/anthropic/claude-sonnet-5-5` means provider `openrouter`, model
  `anthropic/claude-sonnet-5-5`.
- Which model is used, first found wins: `-m` flag, `RUNES_MODEL`, `"model"` in `config.json`.
- A name without a provider (`gpt-4o-mini`) means `openai/gpt-4o-mini`, so today's usage keeps
  working.
- The session log's meta line records `provider/model`. A resumed session keeps the model it was
  started with unless `-m` is given.

## Keys and `auth.json`

- `auth.json` must be readable only by its owner (mode `600`). If it isn't, runes refuses to read
  it, like `ssh` does with private keys, and prints the fix.
- Keys are never written to the session log or to `~/.runes/logs/`, and never sent to extensions or
  UIs. `hello` carries the model name, not the key.
- runes only reads `auth.json`; you edit it yourself. A `runes auth` command can come later.

## Errors

| Situation | What runes prints, then exits |
|---|---|
| No key for the provider | `runes: no API key for "gemini". Set GEMINI_API_KEY or add it to ~/.runes/auth.json` |
| `auth.json` readable by others | `runes: ~/.runes/auth.json is readable by other users. Run: chmod 600 ~/.runes/auth.json` |
| Unknown provider name | `runes: unknown provider "gemni". Known: openai, anthropic, gemini, ollama, openrouter` |
| Custom provider clashes with a built-in | `runes: provider "openai" in config.json clashes with a built-in name` |

These are checked at startup, before any UI starts. A key the provider rejects (HTTP 401) is
reported during the turn as an `error` event, like any other provider error today.

## How it fits the engine

Each provider translates in both directions:

1. runes' conversation and tool list → the provider's request format.
2. The provider's streamed reply → runes' text pieces and tool calls.

Everything after that is shared: the agent loop, tools, cancellation, events, the session log. The
session log keeps today's provider-neutral message format, so a session started with one provider
can be resumed with another.

## Provider-only data in the session log

Some models attach a sealed note to their reply: their reasoning, encrypted so only they can read
it. They expect it back on the next request. Gemini 3 rejects a request (HTTP 400) when a tool call
from earlier in the conversation comes without its note. Anthropic does the same for thinking blocks.

1. Each assistant message records the `provider` and `model` that wrote it.
2. Whatever a provider needs sent back is stored as raw JSON in an `extra` field: on the message
   for notes on text, on each tool call for notes on tool calls.
3. runes core never reads `extra`, it only copies it. Only the provider that wrote it reads it.
4. On each request, `extra` is sent back only if the message's `provider` and `model` both match
   the current ones. Otherwise it is dropped, and the text and tool calls are sent as usual.
5. Messages without `extra` (older logs, Gemini 2.5, OpenAI-compatible servers) are sent as
   today.

Example, after Gemini 3 asks to read a file:

```json
{"role":"assistant","provider":"gemini","model":"gemini-3-pro",
 "tool_calls":[{"id":"call_1","name":"read","arguments":"{\"path\":\"README.md\"}",
                "extra":{"thoughtSignature":"CsYBAY89a1+..."}}]}
```

No model list is needed: runes keeps whatever arrives. Each provider knows which of its fields to
put in `extra`:

| API | Field kept in `extra` |
|---|---|
| Gemini | `thoughtSignature`, on any part (text or tool call) |
| Anthropic | Whole thinking blocks, with their `signature` (see [Thinking](#thinking)) |
| OpenAI-compatible | none |

A future API with a different shape only changes its own provider code, not the log format.

Gemini may omit tool call IDs, so its provider makes them up (`<name>_<n>`), the same way Pi does.

## Thinking

Thinking is always on for models that support it, and off for the rest. There is no setting for it
in 0.5.

Whether a model supports it comes from the models API, in the same startup call that reads the
context window. No model list is needed.

| Provider | Models API says | runes sends |
|---|---|---|
| Anthropic | `capabilities.thinking.types.adaptive.supported` | `"thinking": {"type": "adaptive"}` (the model picks how much) |
| Anthropic | only `types.enabled.supported` | `"thinking": {"type": "enabled", "budget_tokens": 8192}` |
| Anthropic | neither, or `thinking.supported` is false | nothing |
| Gemini | `thinking: true` | nothing: these models think by default, at their own level |
| Gemini | `thinking: false` | nothing |
| OpenAI-compatible | — | nothing |

- No effort or level is sent, so each model uses its own default.
- The Anthropic budget must be below the output limit. If the limit is under 9216, the budget is
  the limit minus 1024. If that leaves less than 1024, thinking is off for that model.
- If the models API can't be reached, runes doesn't know, so it sends nothing and prints a
  `notice`.
- Thinking text isn't shown in UIs in 0.5. Anthropic thinking blocks are still kept, whole, in the
  message's `extra`, because Anthropic needs them sent back while a turn runs tools. They follow
  the `extra` rule above, so another model never gets them.
- A few Gemini models think only when asked (`gemini-2.5-flash-lite`). They stay off, because
  runes sends no level.

## Open questions

1. **Switching model mid-session**, e.g. a `/model` command in the UI. It needs an engine command
   that a UI can send. Not designed yet.
2. **Subscription login**: which milestone, and which providers first.
3. **Provider extensions** for rarely used APIs: when the need appears.
4. **Anthropic prompt caching**: Pi turns it on by default (5 minutes, 1 hour optional) and caches
   the system prompt, the last tool, and the last user message.
5. **Output token limit**: Anthropic requires one on every request. Pi takes it from a built-in
   model list (16384 for unknown models) and lowers it to fit the context window.
6. **Models API or a built-in model list**: both models APIs report the output limit (Anthropic
   `max_tokens`, Gemini `outputTokenLimit`), so 5 can use them. Not decided yet.
