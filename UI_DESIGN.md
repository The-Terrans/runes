# UI design

**Status: implemented in 0.3**, for one UI at a time (multiple clients are 0.8). Where the build
had to pick something this design left open, see "Implementation notes (0.3)" at the end.

runes is a pure engine. It never draws anything. It broadcasts what happens (each streamed word,
tool calls, turn start and end) and accepts commands (prompt, cancel). A UI is any program that
reads the broadcast and sends commands.

**runes has no built-in UI** (decided 2026-12-08). The terminal UI is a separate program,
`runes-tui`, that connects like any other UI.

**A UI is not an extension.** Extensions change what the agent does (block a tool, add a tool or a
`/command`). A UI only shows things and sends the user's input. If a feature only changes what the
user sees, it belongs in the UI. See "Three parts" in [GOAL.md](GOAL.md).

## Goals

- Any program can be the UI: a terminal UI, a web page, a desktop app, an editor panel. It can be
  written in any language.
- A slow, frozen, or crashed UI never slows down or stops the engine.
- A UI that starts late or reconnects sees the whole conversation, not just what happens next.
- `runes-tui` gets no special access. It uses the same protocol as any other UI, which also proves
  the protocol is complete.

## Non-goals

- More than one UI at a time, until 0.8 (multiple clients).
- UI-specific features in the engine: no layouts, colors, keybindings, or widgets in the protocol.
- A built-in UI. The engine binary contains no drawing code.
- A scripting-language terminal UI as the usual setup. That would bring back Node or Python, which
  runes exists to avoid. `runes-tui` is written in Rust.

## Layout

The repo is a Cargo workspace with three crates:

| Crate | Is | Depends on |
|---|---|---|
| `runes/` | the engine binary; draws nothing | `runes-protocol`, tokio, reqwest |
| `runes-tui/` | the terminal UI binary; talks to the engine only through the socket | `runes-protocol`, tokio, ratatui |
| `runes-protocol/` | the message types and JSON-RPC framing both share; no I/O, no tokio | serde |

Plain mode is gone; scripts and tests use `runes --rpc`. Both binaries are Rust, so the usual setup
needs no runtime.

```sh
cargo install --path runes          # the engine
cargo install --path runes-tui      # the terminal UI
```

A UI in another language doesn't need `runes-protocol`; the JSON below is the whole contract.

## Two ways to connect

The messages are identical. Only who starts whom differs.

| | You type | Who starts whom | Messages travel over |
|---|---|---|---|
| **Started by runes** | `runes` | runes starts the UI from config | a Unix socket |
| **RPC mode** | (the UI starts runes) | the UI runs `runes --rpc` | runes' stdin/stdout |

**Started by runes.** Set it in `~/.runes/config.json`:

```json
{
  "ui": ["bun", "~/.runes/ui/my-ui.ts"]
}
```

runes creates a socket at `~/.runes/run/<pid>.sock`, starts the UI with the terminal
(stdin, stdout, stderr) handed to it, and sets `RUNES_SOCKET` to the socket path. The UI draws on
the terminal and talks to runes through the socket. A terminal UI needs stdin and stdout for the
screen, which is why messages can't use them.

runes starts the UI first and waits up to 10 s for it to connect, before creating the session or
starting extensions. The socket file is removed as soon as the UI connects, so no other program can
connect later. Run on its own, `runes-tui` explains how to start it and exits.

`--ui <command>` overrides the config for one run, for example `runes --ui runes-tui`.

If no UI is set and `--rpc` isn't used, runes starts nothing. It prints the config line to add and
exits:

```text
runes: no UI configured. Add this to ~/.runes/config.json:
  { "ui": ["runes-tui"] }
or run `runes --ui runes-tui`.
```

**RPC mode.** For UIs that already exist before runes does, such as an editor panel or a web
server. The UI starts `runes --rpc` as a child process and talks to it over its stdin and stdout.
runes draws nothing.

When the UI exits or disconnects, runes cancels any running turn, writes the session log, and exits.

## Events and UI requests

runes sends a UI two kinds of message.

| Kind | Waits for a reply? | Examples | How often |
|---|---|---|---|
| **Event** (broadcast) | never | each streamed word, tool started, tool finished, turn ended | hundreds per reply |
| **UI request** | `ui/confirm` and `ui/select` do | an extension's "confirm?", "pick one", or a message to show | a few per session |

An event is like a TV signal: runes sends it and moves on. Nothing the UI says about it changes
what runes does next, so there is nothing to wait for.

A UI request is addressed to the UI and has a fixed meaning that every UI implements, so any UI
can stand in for any other. `ui/confirm` and `ui/select` are like a referee review: the game pauses
until there is an answer. They are rare and always have a timeout.

## Delivery: queue and writer

Writing straight into a pipe or socket can get stuck. It holds about 64 KB, and if the UI stops
reading, the next write waits until there is room. If the engine did that write itself, a frozen
UI would freeze the engine.

So each connected UI gets a queue in memory and a writer task:

1. **The engine adds a message** to the back of the queue. This takes microseconds and never waits.
2. **The writer takes the front message** and writes it to the UI.
3. **If the pipe is full, only the writer waits.** The engine keeps working.
4. **Text is merged.** When the engine adds text and the last waiting message is also text, the two
   become one. No words are lost; a slow UI gets them in bigger chunks.
5. **Nothing else is dropped or merged.** Tool and turn events keep their order.
6. **Frozen UIs are cut off.** If a queue passes 10 MB, the UI is disconnected and runes treats it
   as gone (see above).

Example: the UI freezes for a moment.

| Time | Engine | Waiting in the queue | Writer |
|---|---|---|---|
| 0 ms | sends "Hel" | `"Hel"` | writes "Hel" to the UI |
| 5 ms | (UI freezes) | | |
| 10 ms | sends "lo" | `"lo"` | stuck: pipe full |
| 20 ms | sends " world" | `"lo world"` (merged) | stuck |
| 30 ms | starts tool `bash` | `"lo world"`, `tool_start` | stuck |
| 40 ms | (UI recovers) | | writes both; the UI shows "Hello world", then the tool |

### Why deltas, not snapshots

Sending the full text so far each time ("Hel", "Hello", "Hello world") would make lost messages
harmless, because the next one repairs them. But each snapshot repeats everything before it, so the
cost grows with the square of the reply length: 1,000 pieces means about 500,000 words sent instead
of 1,000. runes sends deltas live, and a snapshot only once, when a UI connects.

## Catching up: snapshot, then live

When a UI connects, runes sends:

1. `hello`: session id and path, model, working directory, protocol version, extension commands,
   and tools. It waits until every extension handshake has finished or timed out (at most 5 s), so
   the lists are complete; with no extensions it goes out at once.
2. `snapshot`: the conversation so far, the same messages as the session log without the system
   prompt, plus the reply and tools in progress if a turn is running.
3. Then live events, starting right after the snapshot. Nothing in between is missed.

This is how a UI that crashed and restarted, or connected mid-turn, shows the full picture.

## Wire format

Same as extensions: one JSON object per line, JSON-RPC 2.0 shape. Broadcasts are notifications
(no `id`). Commands, `ui/confirm`, and `ui/select` are requests (with `id`) and get a reply.
`ui/notify` is a notification.

Every broadcast carries `ts`, milliseconds since the Unix epoch, so UIs can show exact timers.

## Broadcasts (runes → UI)

Sent as `{"jsonrpc":"2.0","method":"event","params":{"type": ..., "ts": ..., ...}}`.

| `type` | Fields | Meaning |
|---|---|---|
| `hello` | `session_id`, `session_path`, `model`, `cwd`, `protocol`, `commands`, `tools` | first message after connecting; `commands` lists every `/command` (runes' own first, then the extensions') and `tools` every tool the model can call, both as `{name, description, from}` with `from` `"runes"` for built-ins; runes' commands may add `args`, a usage hint such as `"[focus]"` |
| `snapshot` | `messages`, `running` | conversation so far; `running` is the in-progress turn or `null` |
| `turn_start` | `prompt` | a turn started |
| `text` | `text` | the next piece of the reply |
| `tool_start` | `id`, `name`, `args` | a tool started |
| `tool_end` | `id`, `ok`, `summary` | a tool finished |
| `notice` | `text` | information for the user |
| `error` | `text` | something failed |
| `turn_end` | `outcome`, `elapsed_ms` | `done`, `cancelled`, `step_limit`, or `failed` |

`running` has `prompt`, `started_ts` (ms since the epoch, so a UI shows the right timer), `text`
(the reply so far), and `tools`: each `{id, name, args, state, summary}` with `state` one of
`running`, `ok`, `failed`.

```json
{"jsonrpc":"2.0","method":"event","params":{"type":"turn_start","ts":1796629546000,"prompt":"fix the test"}}
{"jsonrpc":"2.0","method":"event","params":{"type":"text","ts":1796629546410,"text":"Looking at "}}
{"jsonrpc":"2.0","method":"event","params":{"type":"tool_start","ts":1796629546900,"id":"c1","name":"bash","args":{"command":"cargo test"}}}
{"jsonrpc":"2.0","method":"event","params":{"type":"tool_end","ts":1796629549100,"id":"c1","ok":false,"summary":"exit 101"}}
{"jsonrpc":"2.0","method":"event","params":{"type":"turn_end","ts":1796629550200,"outcome":"done","elapsed_ms":4200}}
```

## Commands (UI → runes)

| Method | Params | Result |
|---|---|---|
| `prompt` | `{"text": "..."}` | `{}` once accepted; an error if a turn or command is already running |
| `command` | `{"name": "deploy", "args": "staging"}` | Runs any command from `hello.commands`, runes' or an extension's. `{"text": "..."}` to show, or `{}`; if the extension asked for a turn, `turn_start` follows, always after this reply. An error if busy or unknown. For runes' own, it does what that name's method below does; `compact`'s `args` become its `focus` |
| `cancel` | `{}` | `{}`; stops the running turn (it ends with `turn_end` / `cancelled`) or command |
| `clear` | `{}` | `{}`; an error while a turn or command is running |
| `compact` | `{}` or `{"focus": "..."}` | `{}` once the older conversation is summarised; an error if busy, cancelled, failed, or there is nothing to compact. Since 0.4; see [COMPACTION_DESIGN.md](COMPACTION_DESIGN.md#uis) |

`clear`, `compact`, and `quit` can be sent directly, or as `command` with that `name`: one way to
send every `/command` is enough for a UI.
| `quit` | `{}` | `{}`; runes cancels, writes the log, and exits |

`prompt`, `cancel`, and `clear` match the engine's existing commands; `command` and `quit` are new.
For extensions' `/commands`, see
[EXTENSION_DESIGN.md](EXTENSION_DESIGN.md#commands-and-tools-added-by-extensions).

### Slash commands in a UI

When the user types `/name args`, the UI looks for `name` in this order:

1. **Its own commands**, like `/tree` or `/help`. These only change the display, so the engine never
   sees them.
2. **Commands from `hello`**, runes' (`/clear`, `/compact`, `/quit`) and the extensions': sends
   `command` with `name` and the rest of the line as `args`.
3. **Not found**: the UI says so.

The UI's own commands win a name clash. A UI should warn when an extension command is hidden by one
of its own.

## UI requests (runes → UI)

These three are not events. When an extension calls `ui/confirm`, `ui/select`, or `ui/notify`
(see [EXTENSION_DESIGN.md](EXTENSION_DESIGN.md)), runes forwards it to the UI. Every UI implements
all three; that shared set is what lets one UI replace another.

| Method | Waits? | Params | UI replies |
|---|---|---|---|
| `ui/confirm` | yes, up to 60 s | `{"text": "...", "from": "guard"}` | `{"ok": true}` or `{"ok": false}` |
| `ui/select` | yes, up to 60 s | `{"title": "...", "options": [...], "from": "..."}` | `{"choice": "..."}` or `{"choice": null}` |
| `ui/notify` | no | `{"text": "...", "level": "info", "from": "..."}` | nothing; it is a notification |

`from` is the extension's name, so the UI can show who is asking.

- **No answer in 60 s:** runes answers for the UI: `ok: false` and `choice: null`.
- **A UI that can't show dialogs**, such as a script driving `runes --rpc`, answers `ok: false` or
  `choice: null` right away instead of letting the question wait 60 s.
- **Who does what:** runes carries the request, runs the timer, and sends `ui_prompt` to other
  extensions. The UI only draws it and returns the answer.

An extension can let the model ask questions too: it adds a tool, such as `ask_user`, that calls
`ui/select` and returns the choice as the tool result. No new protocol is needed.

## Failure rules

| Situation | What runes does |
|---|---|
| UI stops reading | Its queue grows; text merges. At 10 MB, disconnect. |
| UI disconnects or exits | Cancel the running turn, write the log, exit. |
| UI sends invalid JSON | Log the line to `~/.runes/logs/runes.log` and ignore it. |
| UI sends an unknown method or bad params | Reply with a JSON-RPC error (`-32601`, `-32602`). |
| UI sends `prompt`, `command`, or `clear` during a turn or command | Reply with an error; the running work is unaffected. |
| Configured `ui` fails to start, exits before connecting, or doesn't connect within 10 s | Print the error and exit (status 1). Nothing has run yet: no session, no extensions. |

## Open questions

1. **Find `runes-tui` automatically?** When no UI is configured, runes could start `runes-tui` if
   it's installed next to it. That saves one config line, but quietly makes it a default UI again.
   This design says no: runes prints the config line instead.
2. **Reconnecting** (planned for 0.7, background mode). This design exits when the UI disconnects. Keeping the engine alive so a UI can
   reattach (like `tmux attach`) needs a way to find running sessions.

## Implementation notes (0.3)

Where the build had to choose something this design didn't say.

- **Socket name.** `~/.runes/run/<pid>.sock` instead of `<session-id>.sock`: the UI starts before
  the session exists, so a UI that fails leaves no session behind. The directory is mode `0700`.
- **`snapshot.running` is always `null` for now.** The one UI connects before any turn can start.
  runes still tracks the running turn from its events, ready for 0.7 and 0.8; runes-tui already
  draws it (tested).
- **Exit status.** No UI configured, or a UI that never connects: exit 1. Otherwise 0. With `--rpc`,
  stdout carries protocol lines only; elsewhere runes prints `session <id> · <path>` after the UI
  has exited.
- **Reserved name.** An extension can't be named `runes`, since `hello.tools` uses it for built-ins.
- **Engine and TUI slash commands.** Extensions still can't take `help`, `tools`, `session`, `clear`,
  `quit`, `q`, or `exit`, so runes-tui never has to hide one; its "hidden command" warning isn't
  needed yet.
- **`ui_prompt` and timeouts** live in runes, as designed; runes-tui only draws questions. It shows
  them in the transcript and takes `y`/`n` or `↑`/`↓` + `Enter`, `1`–`9`, and `Esc`.
