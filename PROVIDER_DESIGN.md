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

## Open questions

1. **Switching model mid-session**, e.g. a `/model` command in the UI. It needs an engine command
   that a UI can send. Not designed yet.
2. **Subscription login**: which milestone, and which providers first.
3. **Provider extensions** for rarely used APIs: when the need appears.
