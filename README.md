# runes — rust harness

A small coding agent in Rust. One static binary, no runtime, no `node_modules`.

**Status: v1 core working.** Streaming agent loop, 4 tools, session resume. TUI not yet built.

See [GOAL.md](GOAL.md) for what this is supposed to be, what is deliberately out of scope, and what "done" means.

## Build and run

```sh
cargo build --release      # ~2.6 MB binary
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

## What works

- SSE streaming with plain text deltas printed as they arrive
- Tool-call assembly from fragmented deltas (streamed `arguments` are concatenated per index)
- Agent loop: model → tools → model, up to 40 steps per turn
- Four tools, all `cwd`-scoped:
  - `read` — numbered lines, `offset`/`limit`, 50 KB cap, tells the model the next offset
  - `write` — creates parent dirs
  - `edit` — exact match, **fails on 0 or >1 matches** (forces the model to read first)
  - `bash` — `sh -c`, captures stdout+stderr+exit code, timeout, kill-on-drop
- JSONL session log in `~/.runes/sessions/<epoch>.jsonl`, replayable with `--resume`

## Test

```sh
cargo test                                   # 11 unit tests: SSE frames, accumulation, tools
python3 scripts/mock_provider.py &           # fake OpenAI server on :8799
printf 'read Cargo.toml\n/quit\n' | RUNES_BASE_URL=http://127.0.0.1:8799/v1 RUNES_API_KEY= ./target/debug/runes
```

## Layout

```
src/main.rs      arg parsing, REPL, slash commands
src/agent.rs     the turn loop: stream → execute tools → repeat
src/provider.rs  SSE client, transcript types, delta accumulation
src/tools.rs     read / write / edit / bash
src/session.rs   JSONL append + resume
src/ui.rs        ANSI output (the TUI will replace this file, not the others)
```

`ui.rs` is a view. Every event the agent emits goes through `ui::on_event`, so a `ratatui`
front-end is a drop-in: same events, different renderer.

## Next

1. **TUI** — ratatui, scrollable transcript, cancel on `Esc`
2. **Extensions** — subprocess JSON-RPC over stdio (same transport as MCP), 6 hooks
3. **Compaction** — summarize when the transcript passes a token budget
4. **Anthropic provider** — native `/v1/messages` streaming
