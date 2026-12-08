#!/usr/bin/env python3
"""runes extension: blocks bash commands containing "rm -rf".

It sets on_timeout to "block" for tool_call, so if this script hangs or crashes
mid-check, the tool call is blocked instead of silently running.

~/.runes/config.json:
  { "extensions": [ { "name": "guard",
                      "command": ["python3", "/path/to/guard.py"],
                      "timeouts": { "events": 1000 } } ] }
"""
import json
import sys


def send(msg):
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", **msg}) + "\n")
    sys.stdout.flush()


def check(data):
    if data.get("name") != "bash":
        return {}
    command = data.get("args", {}).get("command", "")
    if "rm -rf" in command:
        return {"action": "block", "reason": "guard blocks `rm -rf`; delete files another way"}
    return {}


for line in sys.stdin:
    try:
        msg = json.loads(line)
    except json.JSONDecodeError:
        continue
    method = msg.get("method")
    if method == "initialize":
        send({"id": msg["id"], "result": {
            "protocol": 1,
            "events": ["tool_call"],
            "on_timeout": {"tool_call": "block"},
        }})
    elif method == "hook" and "id" in msg:
        params = msg["params"]
        result = check(params["data"]) if params["event"] == "tool_call" else {}
        send({"id": msg["id"], "result": result})
    elif method == "shutdown":
        break
