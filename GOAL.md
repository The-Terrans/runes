# GOAL

A coding agent harness in Rust that replaces Pi for my daily work.

Written for one user — me. Not a product, not a framework, not Pi-compatible.

## The problem

Pi works. It is also a Node application: I ship a runtime, a package manager, and a dependency tree
so I can run a program that mostly reads files and calls an HTTP API.

Measured cost (fill in from your own machine before optimising further):

| | Pi | target for `runes` |
|---|---|---|
| Install | node + node_modules | two small Rust binaries: `runes` (engine) and `runes-tui` |
| Cold start | 100–300 ms | < 10 ms |
| Idle RAM | 80–150 MB | < 30 MB |
| Dependencies | npm tree | 0 at runtime |

Honest caveat: model latency is 1–30 s per turn, so this is **not** about making the agent feel faster. It is about install, startup, memory, and owning the loop.

## What "done" means

Done is a week where I never open `pi`. Concretely:

1. Every behaviour I use Pi extensions for today exists here, in the engine, an extension, or the UI:
   session timer, done-notification, `/plan`, `/simplify`, `/init`, thinking-level toggle,
   tool timeouts.
2. `runes` starts in under 10 ms and the release binary stays under 10 MB.
3. I can kill it, reboot, and `runes --continue` without losing a turn.
4. `Esc` cancels a turn mid-stream, leaving a usable transcript.
5. It runs on this machine from `cargo build --release`, with no other moving parts.

## Non-goals

Writing these down so they stop eating weekends:

- **Pi extension compatibility.** My TypeScript extensions are rewritten, not shimmed. Different
  hook names, different types, no `@earendil-works/*` imports.
- **A plugin marketplace.** Extensions are executables I point at a config file.
- **Themes, web UI, subagents, plan modes I did not ask for.** Add when the week is boring.
- **Windows and macOS distribution.** Linux first. Signing, notarising, brew taps: never, unless
  someone else needs it.
- **Feature parity with Pi.** Parity with *my usage*, which is a much smaller set.

## Principles

1. **runes is a pure engine with no built-in UI.** It broadcasts what happens and takes commands.
   Every UI is a separate program, including the terminal UI `runes-tui`. See [UI_DESIGN.md](UI_DESIGN.md).
2. **Never wait on frequent events.** Each streamed word is broadcast to UIs and extensions without
   waiting for a reply. Each receiver gets its own queue, so a slow one can't stall the engine.
3. **Extensions are subprocesses over stdio JSON-RPC.** Same transport as MCP, so one client covers
   both. An extension can be written in any language, including TypeScript, and crashing one must
   not crash the session.
4. **Small hook surface, chosen deliberately.** ~7 events, not Pi's 20+. Each new hook is a
   permanent compatibility burden, so it has to earn its place.
5. **Fail open, never hang.** Every extension hook gets a timeout. A dead extension gets disabled
   with one log line, not a stalled turn.
6. **Tools are boring.** Exact-match edit that fails on ambiguity. `cwd`-scoped paths. Output
   truncated with a pointer to the rest.
7. **The session log is the source of truth.** Append-only JSONL. A UI that connects late gets it
   as a snapshot, then live events.

## Three parts

| Part | Job | Draws on screen? | Changes what the agent does? |
|---|---|---|---|
| **Engine** (`runes`) | runs the agent: model, tools, session log | no | it is the agent |
| **Extension** | plugs into the engine: blocks or changes tools, adds tools and `/commands` | no | yes |
| **UI** (`runes-tui`, web, IDE) | shows events, sends the user's input | yes | no, it only sends commands |

One rule decides where a feature goes:

- Does it change what the agent **does**? Engine or extension.
- Does it only change what the user **sees**? UI.

| Feature | Part |
|---|---|
| block `rm -rf`, a `jira_search` tool, `/deploy` | extension |
| `/clear`, `/quit` | engine |
| `/tree`, `/help`, a turn timer, keyboard shortcuts | UI |
| desktop notification when a turn ends | extension (a side effect, not drawing) |

A UI is not an extension: they connect differently and do different jobs. See
[EXTENSION_DESIGN.md](EXTENSION_DESIGN.md) and [UI_DESIGN.md](UI_DESIGN.md).

## Events

What runes reports while it works. Today's events are built; the rest are designed but not built.

### Built (v1.2, `src/agent/protocol.rs`)

| Event | Waits for an answer? | Data | When |
|---|---|---|---|
| `TurnStart` | no | prompt | a turn starts (typed, or from a `/command`) |
| `Text` | no | text | each piece of the reply |
| `ToolStart` | no | id, name, args | a tool starts |
| `ToolEnd` | no | id, ok, summary | a tool finishes |
| `Notice` | no | text | information, e.g. "skipped 2 tool calls" |
| `Error` | no | text | something failed |
| `TurnEnd` | no | elapsed, outcome | always last in a turn; outcome is `done`, `cancelled`, `step_limit`, or `failed` |
| `Commands` | no | name, description, from | extensions' `/commands`, once their handshakes finish |
| `UiRequest` | yes, up to 60 s | id, from, confirm or select | an extension's `ui/confirm` or `ui/select` |
| `Notify` | no | from, level, text | an extension's `ui/notify` |

Commands the engine accepts: `Prompt` (text, plus a cancel switch), `Run` (an extension's
`/command`, with a cancel switch and a reply), `Answer` (to a `UiRequest`), and `Clear`.

### Designed for UIs (v1.3, [UI_DESIGN.md](UI_DESIGN.md))

| Event | Waits for an answer? | New? | Data |
|---|---|---|---|
| `hello` | no | new | session id, model, cwd, protocol version, extension `/commands` |
| `snapshot` | no | new | conversation so far, plus the turn in progress |
| `turn_start` | no | new | the prompt |
| `text`, `tool_start`, `tool_end`, `notice`, `error`, `turn_end` | no | same as built | same data |

Every event also carries a `ts` timestamp. Commands: `prompt`, `command` (runs an extension's
`/command`), `cancel`, `clear`, `quit`.

### UI requests (built in-process in v1.2; over the wire in v1.3; not events)

An extension asks runes, and runes forwards the request to the UI. Every UI implements all three,
which is what lets one UI replace another.

| Request | Waits for an answer? | UI shows | Answer |
|---|---|---|---|
| `ui/confirm` | yes, up to 60 s | a yes/no question | `ok: true` or `false` |
| `ui/select` | yes, up to 60 s | a list to pick from | the choice, or `null` |
| `ui/notify` | no | a short message | none |

### Built for extensions (v1.2, [EXTENSION_DESIGN.md](EXTENSION_DESIGN.md))

| Event | Waits for an answer? | Extension can |
|---|---|---|
| `session_start` / `session_end` | no | set up / clean up |
| `turn_start` | yes | add text to the model's instructions |
| `turn_end` | no | react, e.g. send a notification |
| `tool_call` | yes | allow, block, or change the args |
| `tool_result` | yes | replace the output |
| `ui_prompt` | no | react when a question dialog is waiting for the user's answer |
| `text`, `tool_start`, `tool_end`, `notice`, `error` | no | watch the live broadcast |

### Gap between built and designed

For UIs (v1.3):

- The engine sends `turn_start` now, but not `hello` or `snapshot`.
- Events to extensions carry `ts`; the in-process events to the TUI don't yet.
- Commands, UI requests, and their answers are Rust types on channels, not JSON-RPC. `Commands`
  stands in for `hello.commands`. There is no `quit` command; the UI just stops.
- The TUI still marks a typed prompt's start itself when Enter is pressed.

For extensions (v1.2):

- MCP servers are not built; `mcp_servers` in the config is ignored.
- `/tools` lists only built-in tools. Extension tools reach the model but aren't listed, because
  no event tells the UI about them.
- Where the build chose something the design left open, see "Implementation notes (v1.2)" in
  [EXTENSION_DESIGN.md](EXTENSION_DESIGN.md).

## Milestones

- [x] **v1** — SSE streaming, 4 tools (`read`/`write`/`edit`/`bash`), agent loop, JSONL sessions,
      resume, plain REPL
- [x] **v1.1** — ratatui TUI over the same events; `Esc` cancels a turn; scrollback
- [x] **v1.2** — extension host: stdio JSON-RPC, 7 hooks, timeouts and cancel, crash isolation
      (see [EXTENSION_DESIGN.md](EXTENSION_DESIGN.md))
- [ ] **v1.3** — pure engine: UI protocol and `runes --rpc`; the TUI moves out into `runes-tui`;
      plain mode removed (see [UI_DESIGN.md](UI_DESIGN.md))
- [ ] **v1.4** — compaction when the transcript passes a token budget
- [ ] **v1.5** — multiple clients: several UIs on one session (first answer to a `ui/*` request
      wins; the engine stays up while any UI is connected)
- [ ] **v1.6** — background mode: the engine keeps running after the last UI closes, and a UI can
      reattach (needs a way to list running sessions and an idle shutdown)
- [ ] **v1.7** — providers and auth: Anthropic and Gemini built in, one API key per provider
      (env var or `~/.runes/auth.json`), models picked as `provider/model`
      (see [PROVIDER_DESIGN.md](PROVIDER_DESIGN.md))

## Drift signals

If any of these become true, the project lost its point:

- The release binary passes 15 MB.
- A runtime dependency appears (Node, Python, JVM).
- The hook surface passes a dozen events.
- Startup crosses 100 ms.
- An extension can hang a turn.
- I spend a weekend on themes.

## Open questions

- Do I need a second snapshotting layer (files before edits), or is the session log enough?
- Compaction: model-summarised, or a structural truncation I can predict?
