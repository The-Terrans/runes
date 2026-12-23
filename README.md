# runes — rust harness

A small coding agent in Rust. This repo holds the `runes` engine and shared `runes-protocol` crate.
The terminal UI (`runes-tui`) and standalone provider extensions (`runes-chatgpt`, `runes-openrouter`)
live in [The-Terrans/runes-extensions](https://github.com/The-Terrans/runes-extensions).
No language runtime or `node_modules` required.

**Workspace version: 0.6.0.** Use OpenAI, Anthropic, Gemini, an OpenAI-compatible server or a
provider extension such as [OpenRouter](#openrouter-browser-login) or [ChatGPT](#chatgpt-plan).

See [GOAL.md](GOAL.md) for what this is supposed to be, what is deliberately out of scope, and what "done" means.

## Install and run

Build the engine from this repository root:

```sh
cargo install --locked --path runes
```

Install `runes-tui` (and optional provider extensions) from
[The-Terrans/runes-extensions](https://github.com/The-Terrans/runes-extensions).

Alternatively, download the [latest published release](https://github.com/The-Terrans/runes-releases/releases/latest)
(static Linux x86_64 binary) into `~/.local/bin`. Releases can lag behind `main`:

```sh
mkdir -p ~/.local/bin
curl -fsSL https://github.com/The-Terrans/runes-releases/releases/latest/download/runes-x86_64-unknown-linux-musl.tar.gz \
  | tar -xz -C ~/.local/bin --strip-components=1 runes-x86_64-unknown-linux-musl/runes
```

`.github/workflows/release.yml` publishes the engine archive to
[The-Terrans/runes-releases](https://github.com/The-Terrans/runes-releases/releases/latest) when a
version tag is pushed. Prebuilt `runes-tui`, `runes-openrouter`, and `runes-chatgpt` binaries are
published to the same releases repo.

On startup, runes creates `~/.runes/config.json` if it's missing or fills it in if it's blank
(empty or whitespace only). It never overwrites a nonempty config. The default is:

```json
{
  "ui": [],
  "model": "",
  "extensions": [],
  "providers": {},
  "cache": null,
  "compaction": {}
}
```

An empty `ui` leaves the UI unconfigured. Set `"ui": ["runes-tui"]` to launch the terminal UI
with `runes`, pass `runes --ui runes-tui` for one session, or use `--rpc` without a UI.
`runes login` and `runes logout` run without a UI.

For API providers, pick a model as `provider/model`, with that provider's key in the environment or in
`~/.runes/auth.json` (`chmod 600`):

```sh
export ANTHROPIC_API_KEY=sk-ant-...   # or OPENAI_API_KEY, GEMINI_API_KEY
runes -m anthropic/claude-sonnet-5-5
```

Set a default with `RUNES_MODEL` or `"model"` in `~/.runes/config.json`. `-m` overrides both.
On resume, the session's original model wins over these defaults unless you pass `-m`.

**Upgrading from 0.4:** replace `RUNES_API_KEY` with `OPENAI_API_KEY` or an `auth.json` entry.
Move `RUNES_BASE_URL` to `providers.openai.base_url` in `config.json`, then unset it. runes
refuses to start with the old URL variable set.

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
| `--list` | list sessions across projects by last activity, without starting a UI or model |
| `--running` | list live engines, including detached sessions |
| `--attach <id>` | reconnect a UI to a running session |
| `--stop <id>` | shut down an idle engine |
| `-C, --cwd <path>` | working directory for tools |
| `--ui <command>` | start this UI instead of the configured one |
| `--rpc` | no UI: speak the UI protocol on stdin/stdout, for editors and scripts |
| `-h, --help` | usage |

In runes-tui: `/help`, `/tools`, `/info`, `/clear`, `/compact [focus]`,
`/login [provider]`, `/model [provider/model]`, `/quit` (sent to runes), plus any `/commands` extensions add (`/help` lists them).

### Leave a session running

Closing the terminal or using `/quit` detaches the UI. The engine keeps working and stays alive
when idle. Run `runes` again in the same directory to reconnect to the most recently detached
session, even if it is still working. If none is available, or every engine there already has a UI,
a new session starts. `-C` selects the project; an explicit `-m`, `--resume` or `--continue`
bypasses automatic attachment. Use `runes --running` and `runes --attach <id>` to pick a specific engine.
Only one UI can be attached at a time. When you're finished, detach and run `runes --stop <id>`.
Use `--resume` for saved history after shutdown, not to reconnect to live work. `--rpc` stays
in the foreground and stops on quit or EOF.

During a turn, **Enter** steers at the next safe point. **Alt+Enter** queues a separate turn
that starts automatically. Open `/queue` or press **Ctrl+Q** to see pending messages. Select
one with **↑/↓**, press **Enter** to edit or **d** to remove it. Pending messages live in the
engine, not in saved history. If an extension asks a question, its timer pauses while detached and
the next UI receives the pending question. See the [0.8 UI protocol](docs/0.8-BACKGROUND.md).

### Manage sessions

Use `/info` to see the current session's name, log path, ID, project, message and tool counts,
and reported token usage by model. Totals include earlier turns even after `/clear` or compaction.
They count only usage recorded with assistant replies, not the current context size or a bill.

Open `/sessions` even during a turn. Type to filter by title, ID, or directory, press **Tab** to switch
between this project and all projects, then use **↑/↓** and **Enter** to resume. **Esc** closes
without switching. Live sessions are marked `[● working]`, `[running]`, or `[attached]`. Selecting a
running session reconnects to its live turn and queue without restarting it. A session already
attached to another terminal stays there.

- `/name Fix parser tests` gives the current session a `[named]` title. Otherwise `/sessions`
  and `--list` show `[prompt]` with the first prompt, or `No prompt yet` if there isn't one.
- `/new` starts a separate log in the current project using the configured model defaults.
  If the current session is busy, it keeps working in the background. Use `/sessions` to return
  to it. When idle, `/new` reuses the current engine.
- Stopping or switching removes the session you're leaving only if it is unnamed and has no
  messages. Selecting a model alone doesn't keep it. `/clear` never erases earlier history.
- `/delete` opens a deletion picker. You can also press **Delete** in `/sessions`. Only **y**
  permanently removes the selected log; **n** or **Esc** cancels. Open sessions are protected.

### Thinking history

Runes saves the thinking text a provider streams for display in the session's JSONL log, including
partial text received before cancellation or failure. Switching sessions or restarting restores it
beside the corresponding replies and tool calls. `/config` → `show_thinking` hides or shows it;
**hiding it does not disable logging**. Older sessions without these entries cannot restore them.

These display entries are not sent to the model or used for compaction. Provider-specific
reasoning data and the `/thinking` level are handled separately.

### Sign in from runes-tui

1. Enable a browser provider in `~/.runes/config.json` before starting runes. See
   [OpenRouter](#openrouter-browser-login) or [ChatGPT](#chatgpt-plan) below.
2. Type `/login` while idle. Pick a provider with ↑/↓ and Enter, or skip the picker with
   `/login openrouter` or `/login chatgpt`.
3. Open the displayed link on the same machine. Return to the TUI for progress and confirmation.
   Esc cancels the picker or login. The link disappears when the request ends.

Signing in doesn't switch the session's model. Use `/model` to pick from registered provider models
(type to filter, or run `/model <provider/model>` directly), or start runes with `-m`. Logout
remains a CLI command.

### OpenRouter browser login

Use an OpenRouter account without copying an API key or buying a ChatGPT subscription.
If you already configured `providers.openrouter` with `kind: "openai"`, choose either that
connection or this extension. Rename the API connection before enabling both.

1. Install the provider from [The-Terrans/runes-extensions](https://github.com/The-Terrans/runes-extensions) alongside the 0.6.0 engine:

   ```sh
   cargo install --locked --path /path/to/runes-extensions/runes-openrouter
   ```

2. For a new `~/.runes/config.json`, use this example. For an existing config, append only
   the `openrouter` entry to `extensions`.

   ```json
   {
     "ui": ["runes-tui"],
     "extensions": [
       { "name": "openrouter", "command": ["runes-openrouter"] }
     ]
   }
   ```

3. Run this command and open the link on the same machine. Review the credit limit and expiry
   before approving. OpenRouter issues a key that can spend your credits on paid models.

   ```sh
   runes login openrouter
   ```

4. Return to the terminal after approval. It shows progress as the extension validates the
   callback, exchanges the code, fetches and filters models, and saves your login. Wait for
   `Signed in to openrouter.` before choosing a model from the list. If available, try
   OpenRouter's free router:

   ```sh
   runes -m openrouter/openrouter/free
   ```

The first `openrouter/` selects the extension; `openrouter/free` is the upstream model ID.
The extension stores the key in `~/.runes/credentials/openrouter.json` (owner-only, not encrypted).
`runes logout openrouter` clears it locally. Delete the key in
[OpenRouter settings](https://openrouter.ai/settings/keys) to revoke it remotely. A new login
can issue another key; it doesn't revoke an earlier one.

### ChatGPT plan

1. Use the 0.6.0 engine and install the optional provider from [The-Terrans/runes-extensions](https://github.com/The-Terrans/runes-extensions) if it is not already on your `PATH`:

   ```sh
   cargo install --locked --path /path/to/runes-extensions/runes-chatgpt
   ```

2. For a new `~/.runes/config.json`, use the example below. If you already have a config,
   keep its settings and add just the `chatgpt` entry to `extensions`.

   ```json
   {
     "ui": ["runes-tui"],
     "extensions": [
       { "name": "chatgpt", "command": ["runes-chatgpt"] }
     ]
   }
   ```

3. Sign in and open the printed link in a browser on this machine within five minutes.
   Approve access to your ChatGPT plan, not just account sign-in:

   ```sh
   runes login chatgpt
   ```

4. Use a model printed after login, e.g. `runes -m chatgpt/<model>`. This uses your plan,
   not `OPENAI_API_KEY`. `openai/<model>` and bare names still use the API provider.

`runes logout chatgpt` removes local tokens. To also revoke the renewable session at OpenAI,
use `runes logout chatgpt --revoke` **instead**. Local logout deletes the token needed to revoke
later. Neither affects API keys. One account per installation; credentials live in
`~/.runes/credentials/chatgpt.json`, separate from `auth.json`. See
[login and storage](docs/0.6-PROVIDER_EXTENSIONS_DESIGN.md#login-and-logout).

### Other UIs

Any program can be the UI: set `"ui"` to it, and it gets the terminal plus a socket path in
`RUNES_SOCKET`. Or start `runes --rpc` from your program and talk on its stdin/stdout. The protocol
is in [docs/0.3-UI_DESIGN.md](docs/0.3-UI_DESIGN.md); Rust types for it are in `runes-protocol`.

### Extensions

An extension is any program that speaks newline-delimited JSON-RPC on stdin/stdout. List them in
`~/.runes/config.json`. The generated config starts no extensions.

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

Extensions can also rewrite tool calls, replace tool output, add tools and `/commands`,
[register a provider](docs/0.6-PROVIDER_EXTENSIONS_DESIGN.md#registration-and-startup), and ask
you yes/no or pick-one questions (`y`/`n`, `↑`/`↓` + `Enter`, `Esc`). Session stderr goes to
`~/.runes/logs/<name>.log`; login and logout discard extension stderr.

#### Before a turn (0.5)

The [`turn_start` hook](docs/0.2-EXTENSION_DESIGN.md#turn_start-05) replaces `context` with three
reply fields. Each extension sees the original prompt, even when another adds text.

| Reply | Effect |
|---|---|
| `system` | Set the extension's own instructions, or remove them with `""`. Only allowed when `fresh` is `session_start` (including after `/clear`) or `compacted`. Otherwise runes ignores it with a notice. |
| `message` | Add text before the prompt, tagged with the extension name. Saved with the prompt in config order. |
| `block` | Stop the turn with a reason. No prompt or extension changes are saved. A timeout with `on_timeout: {"turn_start": "block"}` does the same. |

On ordinary turns `fresh` is `null`. Resuming restores system sections in saved order even if
config changed, so the model sees the same conversation prefix. `/clear` starts a new conversation:
the log keeps earlier turns, but resuming does not bring back the cleared messages or instructions.

### Compaction

When the conversation nears the model's context window, runes summarises the older part and keeps
the newest messages word for word. It uses the provider's token counts. Anthropic, Gemini and
OpenRouter also report the window size; the `openai` models API doesn't. Extension providers
can report a window at registration. Use `/compact [focus]` to compact
by hand. Set the window or change the automatic threshold in `~/.runes/config.json`:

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
| `Enter` | send when idle; steer during a turn |
| `Alt+Enter` | queue a follow-up during a turn; new line when idle |
| `Ctrl+J` | new line |
| `Esc` | stop the running turn |
| `↑` / `↓` | move between lines, then earlier prompts |
| `PgUp` / `PgDn` | scroll the conversation |
| `Ctrl+C` | stop the turn, else clear the input, else detach |
| `Ctrl+D` | detach (empty input) |

## What works

- Engine and UI as separate programs: `hello`, a snapshot of the conversation, then live events
  with timestamps; a frozen UI is cut off at 10 MB and never stalls the engine
- Full-screen TUI (`runes-tui`): conversation, input box, status bar with elapsed time
- `Esc` stops a turn mid-reply or mid-tool. The partial reply is kept, tool calls that never ran
  get a "cancelled" result, and the next prompt works normally
- [Providers and auth](docs/0.5-PROVIDER_DESIGN.md): per-provider keys, model limits cached in
  `~/.runes/cache/models.json`, and [prompt caching](docs/0.5-PROVIDER_DESIGN.md#prompt-caching)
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
cargo test --workspace                       # engine, UI server, CLI, protocol (needs python3)
cargo build
python3 scripts/mock_provider.py &           # fake OpenAI, Anthropic and Gemini on :8799
# with "providers": {"openai": {"base_url": "http://127.0.0.1:8799/v1"}} in ~/.runes/config.json:
./target/debug/runes -m openai/mock --ui runes-tui
```

With the mock running, any prompt triggers a `read Cargo.toml` tool call, a prompt containing
"slow" streams one word every 0.2 s, for trying `Esc`, and `bash: <command>` runs that command,
for trying extensions such as `guard.py` (`bash: rm -rf build` gets blocked). The mock reports a
40k-token window and token counts; after one plain prompt, a prompt containing "big" makes the
next step compact.

## Layout

A Cargo workspace with two crates:

```
runes/                 the engine binary
  src/main.rs          arg parsing and UI launch
  src/runtime.rs       session startup and switching: model, extensions and agent
  src/agent/           the turn loop: stream → run tools → repeat, with cancellation
  src/ext/             extension host: processes, hooks, tools and commands, requests
  src/ui/              UI protocol server: socket / --rpc, hello, snapshot, queue and writer
  src/config/          provider/model selection, connection settings and API keys
  src/models/          provider lookups and the model cache
  src/provider/        OpenAI-compatible, Anthropic and Gemini requests and streams
  src/compact/         token counts, summary requests and compaction settings
  src/tools.rs         read / write / edit / bash
  src/session/         JSONL logs: ids, replay, history listing, rename and deletion
  src/settings.rs      ~/.runes/config.json
  tests/cli.rs         the binary: finding the UI, --rpc, launching a UI
runes-protocol/        shared messages and JSON-RPC framing (no I/O, no tokio)
examples/extensions/   guard.py, notify_done.py, work_hours.py
```

The first-party UI and provider extensions (`runes-tui`, `runes-chatgpt`, `runes-openrouter`) live in
[The-Terrans/runes-extensions](https://github.com/The-Terrans/runes-extensions).

The agent runs in its own task and never prints. Its events go to the UI server, which sends them
to the one UI over the socket, and to extensions, each from its own queue.

## Next

**0.9 — Multiple clients:** connect several UIs to one session.
