# runes — rust harness

A small coding agent in Rust. One static binary, no runtime, no `node_modules`.

**Status: v1.2.** Extensions over stdio JSON-RPC, full-screen terminal UI with `Esc` to stop a turn,
streaming agent loop, 4 tools, session resume.

See [GOAL.md](GOAL.md) for what this is supposed to be, what is deliberately out of scope, and what "done" means.

## Build and run

```sh
cargo build --release      # ~3.1 MB binary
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

In-session: `/help`, `/tools`, `/session`, `/clear`, `/quit`, plus any `/commands` extensions add
(`/help` lists them).

### Extensions

An extension is any program that speaks newline-delimited JSON-RPC on stdin/stdout. List them in
`~/.runes/config.json`; with no file, nothing starts and nothing changes.

```json
{
  "extensions": [
    { "name": "guard",       "command": ["python3", "/path/to/runes/examples/extensions/guard.py"] },
    { "name": "notify-done", "command": ["python3", "/path/to/runes/examples/extensions/notify_done.py"] }
  ]
}
```

- `guard.py` blocks bash commands containing `rm -rf`, and blocks too if it ever hangs.
- `notify_done.py` runs `notify-send` when a turn ends or a question is waiting.

Extensions can block or rewrite tool calls, replace tool output, add instructions to a turn, add
tools and `/commands`, and ask you yes/no or pick-one questions (`y`/`n`, `↑`/`↓` + `Enter`, `Esc`).
Their stderr goes to `~/.runes/logs/<name>.log`. One that crashes, hangs, or stops reading is
disabled with one warning line, and the turn carries on. Protocol: [EXTENSION_DESIGN.md](EXTENSION_DESIGN.md).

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
- Extension host: 7 hooks, live broadcasts, extension tools and `/commands`, questions to the user,
  per-extension queues so a slow extension never stalls a turn, timeouts, and crash isolation

## Test

```sh
cargo test                                   # 78 tests: agent, extensions (needs python3), tools, SSE, TUI
python3 scripts/mock_provider.py &           # fake OpenAI server on :8799
RUNES_BASE_URL=http://127.0.0.1:8799/v1 RUNES_API_KEY= ./target/debug/runes
```

With the mock running, any prompt triggers a `read Cargo.toml` tool call, a prompt containing
"slow" streams one word every 0.2 s, for trying `Esc`, and `bash: <command>` runs that command,
for trying extensions such as `guard.py` (`bash: rm -rf build` gets blocked).

## Layout

```
src/main.rs        arg parsing, starts the agent task and a front-end
src/agent/         the turn loop: stream → run tools → repeat, with cancellation; events and commands
src/ext/           extension host: config, processes, queues, hooks, requests
src/provider.rs    SSE client, transcript types, delta accumulation
src/tools.rs       read / write / edit / bash
src/session.rs     JSONL append + resume
src/commands.rs    slash commands and help text
src/tui/           full-screen UI: app state, input editor, wrapping, drawing
src/plain.rs       line-by-line UI for pipes
examples/extensions/  guard.py, notify_done.py
```

The agent runs in its own task and never prints. It sends events (text, tool start/end, turn end)
over a channel, and the TUI or plain mode draws them. Extensions get the same events through the
host, each from its own queue.

## Next

1. **Pure engine** — no built-in UI; the TUI moves out into a separate `runes-tui` program,
   see [UI_DESIGN.md](UI_DESIGN.md)
2. **Compaction** — summarize when the transcript passes a token budget
3. **Multiple clients**, then **background mode** — several UIs on one session, and reattaching
4. **Providers and auth** — Anthropic and Gemini built in, API keys per provider,
   see [PROVIDER_DESIGN.md](PROVIDER_DESIGN.md)
