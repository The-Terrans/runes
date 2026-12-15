# Compaction design

**Status: implemented in 0.4.** Where the build chose something this design left open, or differs
from it, see "Implementation notes (0.4)" at the end.

Compaction keeps a long session going. When the conversation gets close to what the model can read
at once (its context window), runes asks the model to summarise the older part, then continues
with that summary plus the most recent messages.

For 0.4 the summary is written by the model. Whether a predictable, rule-based truncation would be
better is still being researched (cli-todo task 228, "research better compaction").

## Goals

- When runes knows the model's context window, a session never fails just because it got long:
  compaction runs on its own, mid-turn if needed.
- The limit follows the model. A 1M-token model compacts near 1M, a 128k one near 128k.
- runes never guesses sizes. It uses the token count the provider reports with each reply, and the
  context window it reports for the model. Both are saved in the session log, so a resumed
  session has them too, even when the provider can't be reached at startup.
- The recent work stays word for word. Only older messages are summarised.
- Nothing is deleted. The session log keeps every message; compaction only adds a line.
- `--resume` and `--continue` come back to the compacted state, not the full history.
- `Esc` during compaction stops it and leaves the conversation as it was.
- A failed summary never breaks a turn: runes continues with the full conversation.
- UIs and extensions need no changes to keep working.

## Non-goals

- Rule-based truncation, or a mix of truncation and summary. Research first (task 228).
- A separate, cheaper model for summaries. Needs providers (0.5).
- A built-in table of context windows per model. It goes stale; providers report it instead.
- A `compact` hook for extensions. A new hook has to earn its place (GOAL.md, principle 4).
- A dedicated `compaction` broadcast. `notice` is enough until a UI needs more.

## What providers report

Checked against each provider's API reference:

| Provider | Tokens used per request | Model's context window |
|---|---|---|
| OpenAI | yes: `usage.prompt_tokens` and `completion_tokens` in the last streamed chunk, when the request sets `stream_options.include_usage` | **no**: the models API returns only `id`, `created`, `owned_by` |
| OpenRouter | yes: `usage` is always included | yes: `context_length` per model in `GET /api/v1/models` |
| Anthropic (0.5) | yes: `usage` in the stream | yes: `max_input_tokens` in the models API |
| Gemini (0.5) | yes: `usageMetadata` | yes: `inputTokenLimit` in the models API |

Ollama and llama.cpp are not checked yet. runes treats a missing `usage` or a missing window as
"unknown" and turns automatic compaction off, so any OpenAI-compatible server still works.

## Example

A long session with a 1M-token model passes 80% of its window mid-turn. The UI shows:

```text
notice  compacting the conversation (812k of 1M tokens)…
notice  compacted: 1,204 older messages summarised, 14 kept
```

and the turn carries on. Or, by hand, at any time no turn is running:

```text
/compact
/compact keep the details of the migration plan
```

## How big is the conversation

runes uses only **the provider's count** from the last reply: `prompt_tokens + completion_tokens`.
That covers everything up to and including that reply. Messages added since, such as tool results,
are not counted until the next reply.

The count is saved with the reply in the session log (see Session log), so after `--resume` the
last count is known without asking the provider.

There is no count right after compacting, or with a provider that sends no `usage`. Then there is
nothing to compare, and runes waits for the next reply that has one.

runes asks for `usage` on every OpenAI-compatible request (`stream_options.include_usage: true`). A
server that rejects that option gets one retry without it, and runes stops sending it for the rest
of the run. With no `usage`, automatic compaction is off, as with an unknown window.

**Trade-off:** new tool results are not counted before the next call. The space above the
threshold covers them: at `0.8`, that is 200k tokens on a 1M model and 25k on a 128k one. Built-in
tools return at most ~12k tokens each (50 KB for `read`, 30 KB for `bash`), so several large tool
results in one step can still pass the limit on a small model. The provider then rejects the
request, and the turn ends with an `error`, as today.

## How big is the window

Looked up once, when runes starts, first found wins:

1. `context_tokens` in `~/.runes/config.json` for this model or its provider, if set (see Config).
2. **The provider's models API**, for the current model: `GET {base_url}/models`, reading
   `context_length` (OpenRouter's field). 0.5 adds Anthropic's `max_input_tokens` and Gemini's
   `inputTokenLimit`. A value found here is saved in the session log (see Session log).
3. **The session log**, when resuming: the last saved window for the same provider and model.
   This covers a lookup that failed or timed out. A saved value for another model is not used, so
   `--resume -m other-model` looks that model up fresh.
4. **Unknown**: automatic compaction is off for this run. runes shows one `notice` at startup:
   `context window of openai/gpt-4o-mini is unknown; automatic compaction is off. Set "context_tokens" for it in ~/.runes/config.json to turn it on`.
   The session keeps going as it does today. If it reaches the model's limit, the provider rejects
   the request and the turn ends with an `error`; `/compact` then shrinks the conversation by hand.

The lookup has a 5-second timeout and never blocks startup on failure: it falls through to the
next step. Direct OpenAI always lands on step 4 unless `context_tokens` is set, since it has no
provider value to save.

A fresh value from the provider wins over the saved one, so a model whose window grows is picked
up on the next start.

## Config

Optional, in `~/.runes/config.json`. Defaults for all models go in a top-level `compaction` block.
Settings for one provider or one model go in a `compaction` block inside that provider's entry
under `providers`, the same entry that will hold its connection settings in 0.5 (see
[PROVIDER_DESIGN.md](PROVIDER_DESIGN.md#custom-providers)). So each provider is configured in one
place.

```json
{
  "compaction": { "threshold": 0.8, "keep_tokens": 20000 },
  "providers": {
    "openai": {
      "compaction": { "context_tokens": 1000000 },
      "models": {
        "gpt-4o-mini": { "compaction": { "context_tokens": 128000 } }
      }
    },
    "openrouter": {
      "kind": "openai",
      "base_url": "https://openrouter.ai/api/v1",
      "models": {
        "anthropic/claude-sonnet-5-5": { "compaction": { "threshold": 0.9, "keep_tokens": 50000 } }
      }
    },
    "ollama": {
      "kind": "openai",
      "base_url": "http://localhost:11434/v1",
      "compaction": { "enabled": false }
    }
  }
}
```

The same four fields work in every `compaction` block:

| Field | Default | Meaning |
|---|---|---|
| `enabled` | `true` | `false` turns off automatic compaction. `/compact` still works. |
| `context_tokens` | from the provider, else unknown | The model's context window. Set it when the provider doesn't report one; while unknown, only `/compact` compacts. Not allowed in the top-level block, since no one size fits every model. |
| `threshold` | `0.8` | Compact when the conversation passes this share of the window. The rest is room for the reply. |
| `keep_tokens` | `20000` | About this much of the newest conversation is kept word for word. |

For each field, the most specific setting wins:

1. the model's block, `providers.<provider>.models.<model>.compaction`;
2. the provider's block, `providers.<provider>.compaction`;
3. the top-level `compaction`;
4. the default.

In the example, `openai/gpt-4o-mini` uses 128k, every other `openai` model 1M, the OpenRouter
Claude model compacts at 90% and keeps 50k, and nothing on `ollama` compacts automatically.

Provider and model are the ones `-m` and `RUNES_MODEL` pick. They are written `provider/model` and
split at the first `/`, so model keys such as `anthropic/claude-sonnet-5-5` under `openrouter` are
matched whole (see [PROVIDER_DESIGN.md](PROVIDER_DESIGN.md#choosing-a-model)). Entries for
providers or models not in use are ignored.

**In 0.4, before providers ship:** every model is on the built-in `openai` provider, wherever
`RUNES_BASE_URL` points. runes reads only `providers.openai.compaction` and
`providers.openai.models.<model>.compaction`; any other key under `providers` is ignored until 0.5.
So a config written for 0.4 keeps working in 0.5 unchanged.

Every field is optional. `threshold` must be between 0.1 and 0.95, and, when the window is known,
`keep_tokens` must be below `threshold × context_tokens`. Otherwise runes prints one line at
startup and exits, like any other invalid config, naming the block, e.g.
`runes: providers.openai.models.gpt-4o-mini.compaction: threshold must be between 0.1 and 0.95`.

## When it runs

1. **Automatically**, before each model call (every step of a turn, not only the first), when the
   provider's last count is over `threshold × context_tokens`. Only when `enabled` is true, the
   window is known, and the provider sends `usage`.
2. **By hand**, with `/compact [focus]`, when no turn is running. `focus` is extra text added to the
   summary instructions, e.g. what to keep in detail.

At most one automatic compaction runs per turn. If the first count after it is still over the
threshold, because the kept part alone is too big, runes shows a `notice` and carries on without
compacting again in that turn.

## What gets summarised

The conversation, without the system prompt, is split in two:

1. **Kept:** the newest messages, about `keep_tokens` of them.
2. **Older:** everything before that, summarised.

The saved counts measure this without guessing. Each reply's `prompt_tokens` is the size of
everything before it, so the size from that reply to the end is the last count minus its
`prompt_tokens`. runes walks back through the replies and splits before the first one where this
reaches `keep_tokens`. If too few replies have counts (an old log, or just after compacting), it
keeps the newest turn, from the last `user` message.

The split only falls **before a `user` or `assistant` message**, never before a `tool` message. So
a tool call and its results always stay on the same side, which providers require. If the split
leaves nothing older to summarise, compaction is skipped.

## How the summary is made

One extra model call, with the session's own model and no tools:

- **System prompt:** fixed instructions. Write a summary another agent can continue from: the
  user's goal and requests, decisions made, files read or changed (with paths), commands run and
  their results, errors still open, and what was about to happen next. If the older part already
  starts with a summary, merge it in. Then the `focus` text, if any.
- **Messages:** the older part, with each tool result cut to its first 2,000 characters plus a
  `[… N characters cut]` line. This keeps the summary request itself well inside the window.

The reply is not streamed to UIs. An empty reply counts as a failure.

## The result

The conversation becomes:

1. the system prompt, as before;
2. one `user` message holding the summary:

   ```text
   [Summary of the earlier conversation, written by runes when it got too long]

   <summary>
   ```

3. the kept messages, unchanged.

## Session log

Each assistant reply's line carries the provider's count next to the message, when there is one.
The message itself keeps today's format:

```json
{"type":"message","message":{"role":"assistant","content":"..."},"usage":{"prompt_tokens":812100,"completion_tokens":300}}
```

When the provider reports a window (step 2 of "How big is the window"), runes appends one line,
unless the log's last saved window for this provider and model is already the same:

```json
{"type":"context_window","provider":"openai","model":"gpt-4o-mini","context_tokens":128000}
```

Values from config are not saved: config already holds them.

Compaction appends one line after the messages it covers:

```json
{"type":"compaction","summary":"...","kept":14,"before_tokens":812400}
```

On resume, runes reads the log in order. At a `compaction` line it replaces the messages read so
far with the summary message plus the last `kept` of them, then goes on reading. Several
compactions in one log replay the same way. The last count is the newest `usage` after the last
`compaction` line, if any. The saved window is the last `context_window` line for the current
provider and model, anywhere in the log.

Older runes versions ignore unknown line types, so they resume with the full history.

## UIs

The UI protocol keeps the same message shapes:

- Automatic compaction happens inside a running turn, so the UI is already busy and `Esc` works as
  usual. Start and result are `notice` events.
- `snapshot.messages` after compaction is the compacted conversation: the summary message first,
  then the kept messages. A UI that's already showing the session keeps its scrollback.
- **New command** `compact`, params `{}` or `{"focus": "..."}`, replies `{}` once done. It is an
  error while a turn or command is running, like `clear`. `cancel` stops it.
- `compact` joins the reserved command names, so an extension can't register `/compact`.
- `hello.commands` lists `compact` with `from: "runes"`, and `command` with `name: "compact"` runs
  it, its `args` becoming the focus (see [UI_DESIGN.md](UI_DESIGN.md#commands-ui--runes)).
- runes-tui: `/compact [focus]` sends it as `command`, shows the busy state until the reply, and
  lists it in `/help` from `hello`.

Extensions get the same `notice` broadcasts as UIs. No hook changes.

## Errors and cancel

| Situation | What happens |
|---|---|
| Window unknown | One `notice` at startup (see "How big is the window"); no automatic compaction. |
| Model's limit reached while compaction is off | The provider's error ends the turn, as today. `/compact` recovers. |
| Provider sends no `usage` | One `notice` at the first reply without it: automatic compaction is off. `/compact` still works. |
| Tool results added since the last count push the request past the model's limit | The provider's error ends the turn, as today. `/compact` recovers. |
| Summary call fails (HTTP error, timeout, empty reply) | `notice`: `compaction failed: <reason>; continuing with the full conversation`. The model call goes ahead as if compaction were off. |
| `Esc` during automatic compaction | The summary is thrown away, nothing is logged, the turn ends `cancelled`. |
| `cancel` during `/compact` | Same: nothing changes. The `compact` command replies with an error, `cancelled`. |
| Still over the threshold afterwards | `notice`: `conversation is still 830k of 1M tokens after compaction; the newest messages alone are too big`. The call goes ahead. |

## How it fits the engine

- The existing `context is ~Nk tokens` warning is removed; compaction replaces it.
- `provider::stream_chat` also returns the `usage` it saw, if any, and sends
  `stream_options.include_usage`. `Session::append` takes that `usage` for assistant replies.
- The 4-characters-per-token estimate goes away with the old warning: the agent's
  `approx_tokens` and `Msg::approx_tokens` in runes-protocol, which nothing else uses.
- A new `provider::context_window` does the models-API lookup at startup.
- A new `compact` module in `runes/src/agent/` holds the size check, the split, the summary
  request, and the rewrite. The agent loop calls it before `provider::stream_chat`.
- The summary request goes through `provider::stream_chat` with an empty tool list, so it works
  with every provider, including those added in 0.5.
- `Session` gets `append_compaction`, and `Session::resume` replays `compaction` lines.
- Two `user` messages in a row (the summary, then a kept `user` message) are valid for the OpenAI
  API. The 0.5 Anthropic provider will need to merge them.
- `scripts/mock_provider.py` sends `usage` and serves `GET /v1/models` with a small
  `context_length`, so compaction can be tried by hand.

## Tests

With the existing fake provider:

1. A conversation over the threshold compacts before the next call, and that call sees the summary
   plus the kept messages.
2. The size check uses only the provider's last `usage`, also after resume, and does nothing
   when `usage` is missing.
3. The split uses saved counts, and keeps the newest turn when there are too few.
4. The window comes from config first, then the models API, then the log's saved value for the
   same provider and model. A new provider value is saved once, not again when unchanged. When
   none has it, one notice is shown and nothing compacts automatically, however long the
   conversation gets.
5. Each field resolves model, then provider, then top level, then default; `context_tokens` at the
   top level is rejected.
6. The split never separates a tool call from its results.
7. A failed summary call leaves the conversation unchanged and the turn still finishes.
8. Cancel during the summary call leaves the conversation and the log unchanged.
9. Resume replays one and two `compaction` lines to the right messages.
10. `/compact` while busy is an error. `/compact` while idle compacts even under the threshold.

## Open questions

1. **Summary vs truncation**: research in cli-todo task 228. The log format above works for both,
   since `summary` could be text written by rules.
2. **Ollama and llama.cpp**: whether they send `usage`, and whether their native APIs (`/api/show`,
   `/props`) should be read for the window.
3. **Showing the summary in UIs**: a UI could render the summary message differently, e.g.
   collapsed, if the protocol marks it. Not needed yet.

## Implementation notes (0.4)

- **The unknown-window notice comes at the first prompt**, not at startup. The models-API lookup
  runs in the background from startup, so starting runes never waits on the network; the first
  model call waits for it, at most 5 s.
- **A provider window too small for `keep_tokens`** turns automatic compaction off with one
  `notice` (`automatic compaction is off: keep_tokens (…) must be below …`) instead of exiting:
  the config is fine, the model is just small. A window from config is still checked at startup.
- **The summary request is plain text.** The older part goes to the model as one `user` message
  (`[user]`, `[assistant]`, `[tool call: name args]`, `[tool result]` sections), not as tool
  messages, so the request needs no tool list and every provider accepts it. Tool arguments are
  cut at 2,000 characters too, since `write` can carry a whole file.
- **Rejecting `stream_options`** is recognised as HTTP 400 or 422 whose body mentions
  `stream_options`. Other 400s are reported as before.
- **A reply cut off by `Esc`** gets no count and doesn't reset the newest one, so the next check
  still has a number. A finished reply without a count turns automatic compaction off until one
  arrives, with one `notice`, only when it could otherwise run.
- **`kept` counts repaired tool results.** On resume, unfinished tool calls are repaired at each
  `compaction` line before taking the last `kept` messages, the same way the running agent saw
  them.
- **`/compact`** reports through the same `notice` as automatic compaction
  (`compacted: N older messages summarised, K kept`), and its reply is `{}`. "Nothing to compact"
  is an error reply. runes-tui shows `/compact` like a turn: busy until the reply, and `Esc`
  cancels it.
