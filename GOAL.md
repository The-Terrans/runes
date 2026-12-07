# GOAL

A coding agent harness in Rust that replaces Pi for my daily work.

Written for one user — me. Not a product, not a framework, not Pi-compatible.

## The problem

Pi works. It is also a Node application: I ship a runtime, a package manager, and a dependency tree
so I can run a program that mostly reads files and calls an HTTP API.

Measured cost (fill in from your own machine before optimising further):

| | Pi | target for `runes` |
|---|---|---|
| Install | node + node_modules | one ~3 MB binary |
| Cold start | 100–300 ms | < 10 ms |
| Idle RAM | 80–150 MB | < 30 MB |
| Dependencies | npm tree | 0 at runtime |

Honest caveat: model latency is 1–30 s per turn, so this is **not** about making the agent feel faster. It is about install, startup, memory, and owning the loop.

## What "done" means

Done is a week where I never open `pi`. Concretely:

1. Every behaviour I use Pi extensions for today exists here, as a built-in or an extension:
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

1. **Frequent work stays inside runes.** Things that happen hundreds of times per reply, like each
   streamed word or token counting, are handled by runes itself. Asking an extension every time
   would slow the reply down.
2. **Extensions are subprocesses over stdio JSON-RPC.** Same transport as MCP, so one client covers
   both. An extension can be written in any language, including TypeScript, and crashing one must
   not crash the session.
3. **Small hook surface, chosen deliberately.** ~7 events, not Pi's 20+. Each new hook is a
   permanent compatibility burden, so it has to earn its place.
4. **Fail open, never hang.** Every extension hook gets a timeout. A dead extension gets disabled
   with one log line, not a stalled turn.
5. **Tools are boring.** Exact-match edit that fails on ambiguity. `cwd`-scoped paths. Output
   truncated with a pointer to the rest.
6. **The session log is the source of truth.** Append-only JSONL. The TUI is a view over it and
   can be replaced without touching the agent loop.

## Milestones

- [x] **v1** — SSE streaming, 4 tools (`read`/`write`/`edit`/`bash`), agent loop, JSONL sessions,
      resume, plain REPL
- [ ] **v1.1** — ratatui TUI over the same events; `Esc` cancels a turn; scrollback
- [ ] **v1.2** — extension host: stdio JSON-RPC, 7 hooks, per-hook timeout, crash isolation
      (see [EXTENSION_DESIGN.md](EXTENSION_DESIGN.md))
- [ ] **v1.3** — compaction when the transcript passes a token budget
- [ ] **v1.4** — second provider (native Anthropic `/v1/messages`)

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
