# GOAL

A coding agent harness in Rust that replaces Pi for my daily work.

Written for one user — me. Not a product, not a framework, not Pi-compatible.

## The problem

Pi works. It is also a Node application: I ship a runtime, a package manager, and a dependency tree
so I can run a program that mostly reads files and calls an HTTP API.

Measured cost (fill in from your own machine before optimising further):

| | Pi | target for `runes` |
|---|---|---|
| Install | node + node_modules | `runes` (engine) and `runes-tui`, plus optional Rust provider binaries for browser login |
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
   Every UI is a separate program, including the terminal UI `runes-tui`. See [docs/0.3-UI_DESIGN.md](docs/0.3-UI_DESIGN.md).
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
8. **History only grows.** Nothing already sent to the model is changed or removed: not the system
   prompt, not earlier messages. Extensions only add forward. This keeps the provider's prompt cache
   valid on every request. The only exception is a moment when the cache is certainly empty: before
   the first request of a conversation (including after `/clear`), and after compaction (which
   must rewrite to fit the window). Resuming replays saved system sections in their original order;
   it is not a fresh start. runes never guesses whether a cache has expired.

## Three parts

| Part | Job | Draws on screen? | Changes what the agent does? |
|---|---|---|---|
| **Engine** (`runes`) | runs the agent: model, tools, session log | no | it is the agent |
| **Extension** | plugs into the engine: blocks or changes tools, adds tools, `/commands` or a provider | no | yes |
| **UI** (`runes-tui`, web, IDE) | shows events, sends the user's input | yes | no, it only sends commands |

One rule decides where a feature goes:

- Does it change what the agent **does**? Engine or extension.
- Does it only change what the user **sees**? UI.

| Feature | Part |
|---|---|
| block `rm -rf`, a `jira_search` tool, `/deploy` | extension |
| `/clear`, `/model`, `/quit` | engine |
| ChatGPT or OpenRouter browser login and model requests | `runes-chatgpt` or `runes-openrouter` extension; the engine routes CLI login/logout and TUI `/login` |
| `/tree`, `/help`, a turn timer, keyboard shortcuts | UI |
| desktop notification when a turn ends | extension (a side effect, not drawing) |

A UI is not an extension: they connect differently and do different jobs. See
[docs/0.2-EXTENSION_DESIGN.md](docs/0.2-EXTENSION_DESIGN.md) and [docs/0.3-UI_DESIGN.md](docs/0.3-UI_DESIGN.md).

## Events

What runes reports while it works, and what it accepts. All of it is built.

### For UIs (0.3, [docs/0.3-UI_DESIGN.md](docs/0.3-UI_DESIGN.md), types in `runes-protocol`)

| Event | Waits for an answer? | Data | When |
|---|---|---|---|
| `hello` | no | session id and path, model, cwd, protocol version, extension `/commands`, tools with their source | first, once extension handshakes are done |
| `snapshot` | no | conversation so far (no system prompt), plus the turn in progress | right after `hello` |
| `turn_start` | no | the original prompt, without extension messages | a turn starts (typed, or from a `/command`) |
| `text` | no | text | each piece of the reply |
| `tool_start` | no | id, name, args | a tool starts |
| `tool_end` | no | id, ok, summary | a tool finishes |
| `notice` | no | text | information, e.g. "skipped 2 tool calls" |
| `error` | no | text | something failed |
| `turn_end` | no | outcome, elapsed_ms | always last in a turn; outcome is `done`, `cancelled`, `step_limit`, or `failed` |

Every event also carries a `ts` timestamp. Commands: `prompt`, `command` (runs an extension's
`/command`), `cancel`, `clear`, `compact`, `quit`, `queue/add`, `queue/edit`, `queue/remove`.
[Background sessions](docs/0.8-BACKGROUND.md) report pending messages via `queue/changed`.
Inside runes the engine still uses Rust enums
(`runes/src/agent/protocol.rs`); `runes/src/ui/` translates them to the wire.

### UI requests (0.2–0.3, not events)

An extension asks runes, and runes forwards the request to the UI. Every UI implements all three,
which is what lets one UI replace another. Question timeouts pause while detached.

| Request | Waits for an answer? | UI shows | Answer |
|---|---|---|---|
| `ui/confirm` | yes, up to 60 s | a yes/no question | `ok: true` or `false` |
| `ui/select` | yes, up to 60 s | a list to pick from | the choice, or `null` |
| `ui/notify` | no | a short message | none |

### For extensions (0.2 and 0.5, [docs/0.2-EXTENSION_DESIGN.md](docs/0.2-EXTENSION_DESIGN.md))

| Event | Waits for an answer? | Extension can |
|---|---|---|
| `session_start` / `session_end` | no | set up / clean up |
| `turn_start` | yes | set its system prompt section (only when `fresh`), add a `message` in front of the prompt, or block the turn (0.5) |
| `turn_end` | no | react, e.g. send a notification |
| `tool_call` | yes | allow, block, or change the args |
| `tool_result` | yes | replace the output |
| `ui_prompt` | no | react when a question dialog is waiting for the user's answer |
| `text`, `tool_start`, `tool_end`, `notice`, `error` | no | watch the live broadcast |

At [`turn_start`](docs/0.2-EXTENSION_DESIGN.md#turn_start-05), runes checks for compaction first,
then asks all subscribers together. Only an allowed turn saves the prompt, tagged messages and
system section changes. A block (including a blocking timeout) leaves `fresh` for the next prompt.

### Provider requests (0.6)

A provider extension registers its own name in `initialize`. The engine sends `provider/stream`
for one model reply, including compaction summaries. CLI login/logout and TUI `/login` use a
separate authentication process. These are [provider requests](docs/0.6-PROVIDER_EXTENSIONS_DESIGN.md), not new hooks
or UI commands. A provider failure ends the request; it never switches billing to an API key.

### Gap between built and designed

- The UI socket is `~/.runes/run/<pid>.sock`, not `<session-id>.sock`: it stays available
  across UI disconnects and session switches. Only one UI can attach at a time.
- MCP servers are not built; `mcp_servers` in the config is ignored.
- Where a build chose something its design left open, see "Implementation notes" in
  [docs/0.2-EXTENSION_DESIGN.md](docs/0.2-EXTENSION_DESIGN.md) and [docs/0.3-UI_DESIGN.md](docs/0.3-UI_DESIGN.md).

## Milestones

- [x] **0.0** — SSE streaming, 4 tools (`read`/`write`/`edit`/`bash`), agent loop, JSONL sessions,
      resume, plain REPL
- [x] **0.1** — ratatui TUI over the same events; `Esc` cancels a turn; scrollback
- [x] **0.2** — extension host: stdio JSON-RPC, 7 hooks, timeouts and cancel, crash isolation
      (see [docs/0.2-EXTENSION_DESIGN.md](docs/0.2-EXTENSION_DESIGN.md))
- [x] **0.3** — pure engine: UI protocol and `runes --rpc`; the TUI moves out into `runes-tui`;
      plain mode removed (see [docs/0.3-UI_DESIGN.md](docs/0.3-UI_DESIGN.md))
- [x] **0.4** — compaction when the transcript passes a token budget
      (see [docs/0.4-COMPACTION_DESIGN.md](docs/0.4-COMPACTION_DESIGN.md))
- [x] **0.5** — providers and auth: Anthropic and Gemini built in, one API key per provider
      (env var or `~/.runes/auth.json`), models picked as `provider/model`, prompt caching;
      [model cache](docs/0.5-PROVIDER_DESIGN.md#model-cache) and
      [`turn_start`](docs/0.2-EXTENSION_DESIGN.md#turn_start-05) with `fresh`, `system`, `message`
      and `block` instead of `context`
      (see [docs/0.5-PROVIDER_DESIGN.md](docs/0.5-PROVIDER_DESIGN.md))
- [x] **0.6.0** — [provider extensions](docs/0.6-PROVIDER_EXTENSIONS_DESIGN.md): registration,
      streaming, CLI login/logout and TUI `/login` for ChatGPT and OpenRouter.
      - [x] Verify [the full flow](docs/0.6-PROVIDER_EXTENSIONS_DESIGN.md#implementation-and-acceptance-checks)
            with live ChatGPT and OpenRouter accounts before release.
- [x] **0.7** — session management: `--list`, searchable `/sessions` picker, `/new`,
      `/name` and confirmed `/delete`
- [x] **0.8** — [background mode and message queue](docs/0.8-BACKGROUND.md)
      - [x] Keep the engine running after the last UI closes. List running sessions, reattach a UI,
            and shut down idle sessions manually.
      - [x] Keep pending messages in the engine per session so disconnecting a UI doesn't lose them.
      - [x] Deliver steering messages at the next safe point during the current turn. Send follow-ups
            automatically after the turn finishes successfully.
      - [x] Let users view, edit and remove pending messages in the TUI.
- [ ] **0.9** — multiple clients: several UIs on one session (first answer to a `ui/*` request
      wins; the engine stays up while any UI is connected)
- [ ] **1.0** — consistent naming and stable contracts. Use the same name for the same concept
      across `config.json`, CLI flags, Rust types, session logs and the UI, extension and provider
      protocols.
      - [ ] Review names for clarity. For example, distinguish prompt caching from the model
            catalog cache, and a provider name from its API format.
      - [ ] Document each setting's default and what an omitted, empty or `null` value means.
      - [ ] Update examples and contract tests, and document how to migrate renamed settings
            and protocol fields before declaring the 1.0 contracts stable.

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
- Compaction: model-summarised, or a structural truncation I can predict? 0.4 summarises with the
  model; truncation is being researched (cli-todo task 228).
