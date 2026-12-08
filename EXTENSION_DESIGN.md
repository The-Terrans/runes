# Extension design

**Status: design only. Planned for v1.2. Nothing here is implemented yet.**

An extension is a separate program. runes starts it, and the two exchange JSON messages over the
extension's stdin and stdout. Extensions can watch what the agent does, block or change tool calls,
and add slash commands and tools.

Extensions change what the agent does. They never draw: showing things is the job of the UI, a
different part with its own design in [UI_DESIGN.md](UI_DESIGN.md). A UI is not an extension. The
two share the same broadcast and delivery rules. See "Three parts" in [GOAL.md](GOAL.md).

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
- Drawing, layouts, or keyboard shortcuts. Those belong to the UI. Extensions can only ask the
  user something through `ui/notify`, `ui/confirm`, and `ui/select`.
- Display-only commands such as `/tree` or `/help`. The UI handles those itself.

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
    { "name": "guard",       "command": ["bun", "~/.runes/extensions/guard.ts"], "timeouts": { "events": 1000 } },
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
| `timeouts` | no | How long runes waits, in ms: `{"events": 3000, "tools": 120000, "commands": 120000}`. Set any subset. See "Timeouts and cancel". |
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
| `ui_prompt` | runes shows a question dialog (`ui/confirm`, `ui/select`) and waits for the answer | `{}` | nothing |

`session_start`, `session_end`, `turn_end` and `ui_prompt` are sent as **notifications** (no `id`),
so runes never waits on them. The other three wait for a reply.

### `ui_prompt`

Fires when an extension's `ui/confirm` or `ui/select` puts a dialog in front of the user, and runes
is paused until they answer. It is not sent for the normal prompt box between turns; that is
`turn_end`.

```json
{"event":"ui_prompt","data":{"kind":"confirm","title":"Allow rm -rf build?","from":"guard"}}
```

| Field | Meaning |
|---|---|
| `kind` | `confirm` or `select` |
| `title` | the question shown to the user |
| `from` | name of the extension that asked |

Typical use: send a desktop notification ("Waiting for your input") so a dialog doesn't sit unseen
while the user is in another window. The extension that asked does not get its own `ui_prompt`.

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
| `session/append` | `{"type": "...", "data": {...}}` | `{}` writes a custom entry to the session log |
| `tools/execute` | `{"name": "read", "args": {...}}` | `{"ok": true, "content": "..."}` |

The `ui/*` requests are not events. runes forwards them to the connected UI, which every UI
implements (see [UI_DESIGN.md](UI_DESIGN.md#ui-requests-runes--ui)).

`ui/confirm` and `ui/select` pause the `events` timeout while you answer, so a human is never timed
out.

`tools/execute` runs through other extensions' `tool_call` and `tool_result` hooks, but **not** the
calling extension's own, so an extension cannot loop on itself.

## Commands and tools added by extensions

Both work the same way underneath: runes sends a request, the extension does the work, then replies.
The difference is who starts it and who sees the result.

| | Tool | `/command` |
|---|---|---|
| Started by | the model | the user, by typing it |
| Arguments | JSON matching the tool's schema | the free text after the name |
| Result goes to | the model, as a tool result | the user, or it starts a turn |

- **Commands.** `/deploy staging` sends
  `{"method":"command","params":{"name":"deploy","args":"staging"}}`. The reply can be:

  | Reply | runes does |
  |---|---|
  | `{}` | nothing more |
  | `{"text": "..."}` | passes the text to the UI to show |
  | `{"prompt": "..."}` | starts a turn with that text, as if the user typed it |
  | `{"text": "...", "prompt": "..."}` | shows the text, then starts the turn |

  While a command runs, no prompt or other command can start, and the user can cancel it.
- **Tools.** When the model calls `jira_search`, runes sends
  `{"method":"tool/execute","params":{"name":"jira_search","args":{...},"call_id":"..."}}`.
  The reply is `{"content": "..."}`. An `error` reply becomes a failed tool result.
- Names that clash with built-ins or an earlier extension are rejected and logged.
- The commands of a disabled extension stop working and reply with an error naming the extension.

## Timeouts and cancel

| Key in `timeouts` | Default | Limits how long runes waits for |
|---|---|---|
| `events` | 3,000 ms | an answer to `turn_start`, `tool_call`, or `tool_result` |
| `tools` | 120,000 ms | a tool the extension added |
| `commands` | 120,000 ms | a `/command` the extension added |

These are maximums. A command that answers in 5 ms is done in 5 ms.

When runes stops waiting on a tool or command, because it timed out or the user cancelled, it tells
the extension so it can stop its work:

```json
{"jsonrpc":"2.0","method":"cancel","params":{"id":12}}
```

`id` is the id of the request being abandoned. runes ignores any later reply to it. A timed-out tool
becomes a failed tool result, and a timed-out command shows an error such as
"/deploy didn't answer within 120 s". Event answers get no `cancel`; runes just moves on as the
failure rules say.

## Failure rules

| Situation | What runes does |
|---|---|
| An event answer takes longer than `timeouts.events` | Treat as `{}` (allow). If `on_timeout` says `"block"` for that event, block instead. |
| Process exits or the pipe closes | Disable for the rest of the session, show one warning line. |
| Invalid JSON on stdout | Log the line, ignore it. After 10 bad lines, disable. |
| Reply with an unknown `id` | Log and ignore. |
| Three `events` timeouts in one session | Disable and warn. Tool and command timeouts don't count: long work is expected there. |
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
| `notify-done` | extension: `turn_end` (turn finished) + `ui_prompt` (a dialog is waiting) |
| `agent-timer` | timer on screen: the UI. Saving times to the session log: extension (`turn_start` + `turn_end` + `session/append`) |
| `tool-timeout` | extension: `turn_start` (adds a guideline) + `tool_call` (caps the timeout by rewriting args) |
| `plan-command`, `simplify`, `init` | extension commands that reply with a `prompt` (mostly prompt text) |
| `thinking-select` | a key in the UI; needs an engine command to change the thinking level (see open questions) |

## Open questions

1. **Thinking level.** Switching it, like Pi's `thinking-select`, needs an engine command that a UI
   can send. Not designed yet.
2. **Streaming tool output.** Extension tools return one final result. Progress updates can be
   added later as a `tool/progress` notification.
3. **Per-project config.** Out of scope for now. If added, `./.runes/config.json` would append
   extensions to the global list.
