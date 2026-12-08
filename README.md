# runes — rust harness

A small coding agent in Rust. One static binary, no runtime, no `node_modules`.

**Status: v1.1.** Full-screen terminal UI with `Esc` to stop a turn, streaming agent loop, 4 tools, session resume.

See [GOAL.md](GOAL.md) for what this is supposed to be, what is deliberately out of scope, and what "done" means.

## Build and run

```sh
cargo build --release      # ~2.8 MB binary
./target/release/runes
```

Point it at any OpenAI-compatible endpoint:

```sh
export RUNES_BASE_URL=https://api.openai.com/v1   # or ollama, openrouter, llama.cpp, ...
export RUNES_API_KEY=sk-...
export RUNES_MODEL=gpt-4o-mini
./target/release/runes
```

| Flag | Meaning |
|---|---|
| `-m, --model <name>` | model id |
| `-r, --resume <id>` | resume a session |
| `-c, --continue` | resume the most recent session |
| `-C, --cwd <path>` | working directory for tools |
| `-h, --help` | usage |

In-session: `/help`, `/tools`, `/session`, `/clear`, `/quit`.

### Keys

| Key | Does |
|---|---|
| `Enter` | send |
| `Alt+Enter` or `Ctrl+J` | new line |
| `Esc` | stop the running turn |
| `↑` / `↓` | move between lines, then earlier prompts |
| `PgUp` / `PgDn` | scroll the conversation |
| `Ctrl+C` | stop the turn, else clear the input, else quit |
| `Ctrl+D` | quit (empty input) |

When stdin or stdout is not a terminal (pipes, scripts), runes falls back to a plain
line-by-line mode with the same commands.

## What works

- Full-screen TUI: conversation, input box, status bar with elapsed time
- `Esc` stops a turn mid-reply or mid-tool. The partial reply is kept, tool calls that never ran
  get a "cancelled" result, and the next prompt works normally
- SSE streaming with text shown as it arrives
- Tool-call assembly from fragmented deltas (streamed `arguments` are concatenated per index)
- Agent loop: model → tools → model, up to 40 steps per turn
- Four tools, all `cwd`-scoped:
  - `read` — numbered lines, `offset`/`limit`, 50 KB cap, tells the model the next offset
  - `write` — creates parent dirs
  - `edit` — exact match, **fails on 0 or >1 matches** (forces the model to read first)
  - `bash` — `sh -c`, captures stdout+stderr+exit code, timeout; stopping kills every process it started
- JSONL session log in `~/.runes/sessions/<epoch>.jsonl`, replayable with `--resume`
- Resuming shows the earlier conversation, and repairs tool calls left unfinished by a crash

## Test

```sh
cargo test                                   # 45 tests: agent + cancellation, tools, SSE, TUI logic
python3 scripts/mock_provider.py &           # fake OpenAI server on :8799
RUNES_BASE_URL=http://127.0.0.1:8799/v1 RUNES_API_KEY= ./target/debug/runes
```

With the mock running, any prompt triggers a `read Cargo.toml` tool call, and a prompt containing
"slow" streams one word every 0.2 s, for trying `Esc`.

## Layout

```
src/main.rs        arg parsing, starts the agent task and a front-end
src/agent/         the turn loop: stream → run tools → repeat, with cancellation
src/provider.rs    SSE client, transcript types, delta accumulation
src/tools.rs       read / write / edit / bash
src/session.rs     JSONL append + resume
src/commands.rs    slash commands and help text
src/tui/           full-screen UI: app state, input editor, wrapping, drawing
src/plain.rs       line-by-line UI for pipes
```

The agent runs in its own task and never prints. It sends events (text, tool start/end, turn end)
over a channel, and the TUI or plain mode draws them.

## Next

1. **Extensions** — subprocess JSON-RPC over stdio, see [EXTENSION_DESIGN.md](EXTENSION_DESIGN.md)
2. **Pure engine** — no built-in UI; the TUI moves out into a separate `runes-tui` program,
   see [UI_DESIGN.md](UI_DESIGN.md)
3. **Compaction** — summarize when the transcript passes a token budget
4. **Anthropic provider** — native `/v1/messages` streaming
