# Extension design

**Status: design only. Planned for v1.2. Nothing here is implemented yet.**

An extension is a separate program. runes starts it, and the two exchange JSON messages over the
extension's stdin and stdout. Extensions can watch what the agent does, block or change tool calls,
and add slash commands and tools.

Every UI, including the terminal UI `runes-tui`, is a special kind of extension, described in
[UI_DESIGN.md](UI_DESIGN.md). runes has no built-in UI. Both use the same broadcast and delivery
rules.

## Goals

- Extensions can be written in any language: Python, TypeScript via `bun`, shell, Rust.
- A crashed or stuck extension never takes down or stalls a session.
- The hook surface stays small. Every event is a permanent promise, so each one has to earn its place.
- One client in runes handles both extensions and MCP servers, because both use the same transport.

## Non-goals

- Compatibility with Pi extensions or Pi's TypeScript types.
- Loading extension code into the runes process (no WASM, Lua or embedded JS).
- Waiting on things that happen hundreds of times per reply, like each streamed word. Extensions
  can receive every word, but only as a broadcast that runes never waits on (see "Broadcasts").
- Per-project config. Everything lives in `~/.runes/` for now.

## Config

Everything lives in `~/.runes/`:

```
~/.runes/
├── config.json         extensions and MCP servers
├── extensions/         suggested home for extension scripts (not required)
├── logs/<name>.log     each extension's stderr
└── sessions/           session logs (already implemented)
```

`~/.runes/config.json`:

```json
{
  "extensions": [
    { "name": "notify-done", "command": ["python3", "~/.runes/extensions/notify_done.py"] },
    { "name": "guard",       "command": ["bun", "~/.runes/extensions/guard.ts"], "timeout_ms": 1000 },
    { "name": "old-thing",   "command": ["~/.runes/extensions/old"], "enabled": false }
  ],
  "mcp_servers": [
    { "name": "github", "command": ["github-mcp-server", "stdio"] }
  ]
}
```

| Field | Required | Meaning |
|---|---|---|
| `name` | yes | Shown in logs and errors. Must be unique. |
| `command` | yes | Program and arguments. `~` is expanded. No shell. |
| `env` | no | Extra environment variables. |
| `timeout_ms` | no | Per-event answer timeout. Default `3000`. |
| `enabled` | no | Default `true`. |

Extensions load in the order they are listed. That order is also the order their hooks run in.

JSON is used because runes already depends on `serde_json`, session logs are JSON, and the protocol
is JSON. That means one format everywhere and no new dependency. The cost is no comments; use
`"enabled": false` instead of commenting an entry out.

## Wire format

- One JSON object per line (newline-delimited), UTF-8.
- JSON-RPC 2.0 shape, so the same reader handles MCP servers.
- **stdout carries protocol messages only.** Anything else an extension prints goes to stderr,
  which runes appends to `~/.runes/logs/<name>.log`.
- A message with an `id` expects a reply with the same `id`. A message without an `id` is a
  notification and gets no reply.
- Both sides can send requests. Each side numbers its own ids.

```json
{"jsonrpc":"2.0","id":1,"method":"hook","params":{"event":"turn_end","data":{}}}
{"jsonrpc":"2.0","id":1,"result":{}}
{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"what went wrong"}}
```

## Lifecycle

1. **Spawn.** On startup runes starts every enabled extension, with the working directory set to
   the session's `cwd`.
2. **Handshake.** runes sends `initialize` and the extension replies with what it wants.
   If no reply arrives within 5 s, the extension is disabled for the session.
3. **Events.** runes sends only the events the extension subscribed to.
4. **Shutdown.** runes sends `session_end`, then the `shutdown` notification, waits 1 s, then
   kills the process.

### `initialize`

runes → extension:

```json
{"jsonrpc":"2.0","id":0,"method":"initialize","params":{
  "protocol": 1,
  "runes_version": "0.1.0",
  "session_id": "1794554005",
  "cwd": "/home/user/project",
  "model": "gpt-4o-mini"
}}
```

Extension → runes:

```json
{"jsonrpc":"2.0","id":0,"result":{
  "events": ["tool_call", "turn_end"],
  "on_timeout": { "tool_call": "block" },
  "commands": [
    { "name": "deploy", "description": "Deploy the current branch" }
  ],
  "tools": [
    { "name": "jira_search", "description": "Search Jira issues",
      "parameters": { "type": "object", "properties": { "q": { "type": "string" } }, "required": ["q"] } }
  ]
}}
```

If the reply's `protocol` does not match, runes disables the extension and logs why.

## Events (runes → extension)

All events are sent as `{"method":"hook","params":{"event": <name>, "data": {...}}}`.

| Event | Fires when | Reply | Can change |
|---|---|---|---|
| `session_start` | after the handshake | `{}` | nothing |
| `session_end` | before shutdown | `{}` | nothing |
| `turn_start` | before the first model call of a turn | `{}` or `{"context": "..."}` | adds text to the system prompt for this turn |
| `turn_end` | the agent has stopped, nothing left to do | `{}` | nothing |
| `tool_call` | before a tool runs | see below | allow, block, or rewrite args |
| `tool_result` | after a tool runs, before the model sees it | `{}` or `{"content": "..."}` | replaces the tool output |
| `ui_prompt` | runes is waiting for user input | `{}` | nothing |

`session_start`, `session_end`, `turn_end` and `ui_prompt` are sent as **notifications** (no `id`),
so runes never waits on them. The other three wait for a reply.

### Broadcasts

An extension can also subscribe to the live broadcast a UI gets, by listing these types in
`events` during the handshake:

| Event | Fields |
|---|---|
| `text` | `text`: the next piece of the reply |
| `tool_start` | `id`, `name`, `args` |
| `tool_end` | `id`, `ok`, `summary` |
| `notice` | `text` |
| `error` | `text` |

These are notifications, and every one carries `ts` (milliseconds since the Unix epoch). runes
never waits on them, so subscribing to `text` cannot slow a reply down. The fields match the UI
broadcasts in [UI_DESIGN.md](UI_DESIGN.md#broadcasts-runes--ui).

### Delivery

Everything runes sends to an extension goes through that extension's own queue in memory, emptied
into its pipe by a separate writer. The engine only adds to the queue, so a slow extension never
stalls it. Waiting `text` pieces are merged; nothing else is merged or dropped. See
[UI_DESIGN.md](UI_DESIGN.md#delivery-queue-and-writer) for the full rules.

### `tool_call`

```json
{"event":"tool_call","data":{"call_id":"call_a","name":"bash","args":{"command":"rm -rf build"}}}
```

Replies:

```json
{}                                                     // allow unchanged
{"action":"block","reason":"rm -rf needs approval"}    // the model gets the reason as the tool result
{"action":"rewrite","args":{"command":"rm -r build"}}  // run with these args instead
```

### How several extensions combine

- `tool_call`: runs in config order. The first `block` stops the chain and the tool does not run.
  A `rewrite` passes the new args to the next extension.
- `tool_result`: runs in config order. Each extension sees the previous one's output.
- `turn_start`: every returned `context` is appended, in config order.

## Requests (extension → runes)

An extension may call these at any time, including while runes is waiting on its hook reply.

| Method | Params | Result |
|---|---|---|
| `ui/notify` | `{"text": "...", "level": "info" \| "warn" \| "error"}` | `{}` |
| `ui/confirm` | `{"text": "..."}` | `{"ok": true}` |
| `ui/select` | `{"title": "...", "options": ["a", "b"]}` | `{"choice": "a"}` or `{"choice": null}` |

The `ui/*` requests are forwarded to the connected UI as asks
(see [UI_DESIGN.md](UI_DESIGN.md#asks-runes--ui)).
| `session/append` | `{"type": "...", "data": {...}}` | `{}` writes a custom entry to the session log |
| `tools/execute` | `{"name": "read", "args": {...}}` | `{"ok": true, "content": "..."}` |

`ui/confirm` and `ui/select` pause the hook timeout while you answer, so a human is never timed out.

`tools/execute` runs through other extensions' `tool_call` and `tool_result` hooks, but **not** the
calling extension's own, so an extension cannot loop on itself.

## Commands and tools added by extensions

- **Commands.** `/deploy args` sends `{"method":"command","params":{"name":"deploy","args":"args"}}`.
  The reply may contain `{"prompt": "..."}` to start a turn with that text.
- **Tools.** When the model calls `jira_search`, runes sends
  `{"method":"tool/execute","params":{"name":"jira_search","args":{...},"call_id":"..."}}`.
  The reply is `{"content": "..."}`. An `error` reply becomes a failed tool result.
- Names that clash with built-ins or an earlier extension are rejected and logged.
- Extension tools use `timeout_ms` from config, or 120 s if not set, not the 3 s hook timeout.

## Failure rules

| Situation | What runes does |
|---|---|
| Hook reply takes longer than `timeout_ms` | Treat as `{}` (allow). If `on_timeout` says `"block"` for that event, block instead. |
| Process exits or the pipe closes | Disable for the rest of the session, show one warning line. |
| Invalid JSON on stdout | Log the line, ignore it. After 10 bad lines, disable. |
| Reply with an unknown `id` | Log and ignore. |
| Three timeouts in one session | Disable and warn. |
| Its queue passes 10 MB (it stopped reading) | Disable and warn. |

A disabled extension is never restarted during that session. Restart runes to retry.

Default is fail open (allow). A safety extension, such as one that blocks `rm -rf`, should set
`"on_timeout": {"tool_call": "block"}` so a hang blocks the tool instead of silently letting it run.

## Example extension

`~/.runes/extensions/notify_done.py`: sends a desktop notification when a turn ends.

```python
#!/usr/bin/env python3
import json, subprocess, sys

def send(msg):
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", **msg}) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        send({"id": msg["id"], "result": {"events": ["turn_end"]}})
    elif method == "hook" and msg["params"]["event"] == "turn_end":
        subprocess.run(["notify-send", "runes", "Turn finished"])
    elif method == "shutdown":
        break
```

## Mapping current Pi extensions

| Pi extension | In runes |
|---|---|
| `notify-done` | extension: `turn_end` |
| `agent-timer` | extension: `turn_start` + `turn_end` + `session/append` (or built-in) |
| `tool-timeout` | extension: `tool_call` + `ui_prompt` |
| `plan-command`, `simplify`, `init` | built-in commands (mostly prompt text) |
| `thinking-select` | built-in shortcut, part of the TUI |

## Open questions

1. **Shortcuts.** Extensions cannot add keyboard shortcuts until the TUI exists (v1.1).
2. **Streaming tool output.** Extension tools return one final result. Progress updates can be
   added later as a `tool/progress` notification.
3. **Per-project config.** Out of scope for now. If added, `./.runes/config.json` would append
   extensions to the global list.
