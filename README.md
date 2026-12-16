# runes — rust harness

A small coding agent in Rust. Two small binaries, no runtime, no `node_modules`:
`runes`, the engine, which draws nothing, and `runes-tui`, the terminal UI it starts.

**Status: 0.4.** Engine and UI are separate programs talking JSON-RPC over a socket (or stdio with
`--rpc`). Extensions over stdio JSON-RPC, full-screen terminal UI with `Esc` to stop a turn,
streaming agent loop, 4 tools, session resume, and compaction when a session nears the model's
context window.

See [GOAL.md](GOAL.md) for what this is supposed to be, what is deliberately out of scope, and what "done" means.

## Install and run

Download the latest release (static Linux x86_64 binaries, `runes` ~3.0 MB and `runes-tui` ~1.0 MB)
into `~/.local/bin`. The repo is private, so this uses the GitHub CLI (`gh auth login` once):

```sh
mkdir -p ~/.local/bin
gh release download --repo The-Terrans/runes --pattern 'runes-x86_64-unknown-linux-musl.tar.gz' -O - \
  | tar -xz -C ~/.local/bin --strip-components=1 \
      runes-x86_64-unknown-linux-musl/runes runes-x86_64-unknown-linux-musl/runes-tui
```

Releases are built by `.github/workflows/release.yml` when a tag such as `0.4.0` is pushed.

runes needs to know its UI. Once, in `~/.runes/config.json`:

```json
{ "ui": ["runes-tui"] }
```

or per run: `runes --ui runes-tui`. Without either, runes prints that hint and exits.

Pick a model as `provider/model`, with that provider's key in the environment or in
`~/.runes/auth.json` (`chmod 600`):

```sh
export ANTHROPIC_API_KEY=sk-ant-...   # or OPENAI_API_KEY, GEMINI_API_KEY
runes -m anthropic/claude-sonnet-5-5
```

Any OpenAI-compatible server (Ollama, OpenRouter, llama.cpp, ...) goes in `~/.runes/config.json`,
as `openai`'s `base_url` or as a provider of its own
(see [docs/0.5-PROVIDER_DESIGN.md](docs/0.5-PROVIDER_DESIGN.md)):

```json
{ "providers": { "ollama": { "kind": "openai", "base_url": "http://localhost:11434/v1" } } }
```

| Flag | Meaning |
|---|---|
| `-m, --model <name>` | `provider/model`, e.g. `gemini/gemini-3-pro`; a bare name means `openai/<name>` |
| `-r, --resume <id>` | resume a session by its id or any unique part of it (e.g. `a7f3c1`) |
| `-c, --continue` | resume the newest session started in this directory |
| `-C, --cwd <path>` | working directory for tools |
| `--ui <command>` | start this UI instead of the configured one |
| `--rpc` | no UI: speak the UI protocol on stdin/stdout, for editors and scripts |
| `-h, --help` | usage |

In runes-tui: `/help`, `/tools`, `/session` (shown by the TUI), `/clear`, `/compact [focus]`,
`/quit` (sent to runes), plus any `/commands` extensions add (`/help` lists them).

### Other UIs

Any program can be the UI: set `"ui"` to it, and it gets the terminal plus a socket path in
`RUNES_SOCKET`. Or start `runes --rpc` from your program and talk on its stdin/stdout. The protocol
is in [docs/0.3-UI_DESIGN.md](docs/0.3-UI_DESIGN.md); Rust types for it are in `runes-protocol`.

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

- `guard.py` tells the model not to use `rm -rf` and blocks bash calls containing it.
- `notify_done.py` runs `notify-send` when a turn ends or a question is waiting.
- Optional: [work_hours.py](examples/extensions/work_hours.py) adds the local time to each prompt
  and blocks turns outside 09:00–17:00. Its config is in the script.

Extensions can also rewrite tool calls, replace tool output, add tools and `/commands`, and ask
you yes/no or pick-one questions (`y`/`n`, `↑`/`↓` + `Enter`, `Esc`). Their stderr goes to
`~/.runes/logs/<name>.log`.

#### Before a turn (0.5)

The [`turn_start` hook](docs/0.2-EXTENSION_DESIGN.md#turn_start-05) replaces `context` with three
reply fields. Each extension sees the original prompt, even when another adds text.

| Reply | Effect |
|---|---|
| `system` | Set the extension's own instructions, or remove them with `""`. Only allowed when `fresh` is `session_start` (including after `/clear`) or `compacted`. Otherwise runes ignores it with a notice. |
| `message` | Add text before the prompt, tagged with the extension name. Saved with the prompt in config order. |
| `block` | Stop the turn with a reason. No prompt or extension changes are saved. A timeout with `on_timeout: {"turn_start": "block"}` does the same. |

On ordinary turns `fresh` is `null`. Resuming restores system sections in saved order even if
config changed, so the model sees the same conversation prefix.

### Compaction

When the conversation nears the model's context window, runes summarises the older part and keeps
the newest messages word for word. It uses the provider's own token counts, and the window the
provider reports (OpenRouter does; direct OpenAI doesn't). `/compact [focus]` does it by hand. Set
the window, or change when it happens, in `~/.runes/config.json`:

```json
{
  "compaction": { "threshold": 0.8, "keep_tokens": 20000 },
  "providers": {
    "openai": { "models": { "gpt-4o-mini": { "compaction": { "context_tokens": 128000 } } } }
  }
}
```

Without a known window there is no automatic compaction, and runes says so once. Details:
[docs/0.4-COMPACTION_DESIGN.md](docs/0.4-COMPACTION_DESIGN.md).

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

## What works

- Engine and UI as separate programs: `hello`, a snapshot of the conversation, then live events
  with timestamps; a frozen UI is cut off at 10 MB and never stalls the engine
- Full-screen TUI (`runes-tui`): conversation, input box, status bar with elapsed time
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
- JSONL session log per run in `~/.runes/sessions/<project>/<UTC time>-<suffix>.jsonl`
  (e.g. `home-user-app/2026-12-10T14-32-05Z-a7f3c1.jsonl`), replayable with `--resume`;
  older `~/.runes/sessions/<epoch>.jsonl` logs still open with `--resume <epoch>`
- Resuming shows the earlier conversation, and repairs tool calls left unfinished by a crash
- Compaction: automatic past a share of the model's context window, or `/compact`; the provider's
  token counts and window are saved in the session log, and `--resume` comes back compacted
- Extension host: 7 hooks, live broadcasts, extension tools and `/commands`, questions to the user,
  per-extension queues so a slow extension never stalls a turn, timeouts, and crash isolation

## Test

```sh
cargo test                                   # 140 tests: engine, UI server, CLI, protocol, TUI (needs python3)
cargo build
python3 scripts/mock_provider.py &           # fake OpenAI, Anthropic and Gemini on :8799
# with "providers": {"openai": {"base_url": "http://127.0.0.1:8799/v1"}} in ~/.runes/config.json:
./target/debug/runes -m openai/mock --ui ./target/debug/runes-tui
```

With the mock running, any prompt triggers a `read Cargo.toml` tool call, a prompt containing
"slow" streams one word every 0.2 s, for trying `Esc`, and `bash: <command>` runs that command,
for trying extensions such as `guard.py` (`bash: rm -rf build` gets blocked). The mock reports a
40k-token window and token counts; after one plain prompt, a prompt containing "big" makes the
next step compact.

## Layout

A Cargo workspace with three crates:

```
runes/                 the engine binary
  src/main.rs          arg parsing; starts the UI, the session, the agent, the UI server
  src/agent/           the turn loop: stream → run tools → repeat, with cancellation
  src/ext/             extension host: processes, hooks, tools and commands, requests
  src/ui/              UI protocol server: socket / --rpc, hello, snapshot, queue and writer
  src/provider.rs      SSE client, delta accumulation
  src/tools.rs         read / write / edit / bash
  src/session/         JSONL logs: ids, per-project folders, append, --continue / --resume
  src/settings.rs      ~/.runes/config.json
  tests/cli.rs         the binary: finding the UI, --rpc, launching a UI
runes-tui/             the terminal UI binary: socket client, app state, input editor, drawing
runes-protocol/        message types and JSON-RPC framing shared by both (no I/O, no tokio)
examples/extensions/   guard.py, notify_done.py, work_hours.py
```

The agent runs in its own task and never prints. Its events go to the UI server, which sends them
to the one UI over the socket, and to extensions, each from its own queue.

## Next

1. **Providers and auth** — Anthropic and Gemini built in, API keys per provider,
   see [docs/0.5-PROVIDER_DESIGN.md](docs/0.5-PROVIDER_DESIGN.md)
2. **Multiple clients**, then **background mode** — several UIs on one session, and reattaching
