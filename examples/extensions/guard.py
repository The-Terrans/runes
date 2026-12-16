#!/usr/bin/env python3
"""runes extension: blocks bash commands containing "rm -rf".

Tell the model the rule when the system prompt can change. Check every tool
call anyway: on_timeout blocks the call if this script hangs or crashes mid-check.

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
            "events": ["turn_start", "tool_call"],
            "on_timeout": {"tool_call": "block"},
        }})
    elif method == "hook" and "id" in msg:
        params = msg["params"]
        result = {}
        if params["event"] == "turn_start" and params["data"].get("fresh"):
            result = {"system": "Do not use `rm -rf`; guard blocks it."}
        elif params["event"] == "tool_call":
            result = check(params["data"])
        send({"id": msg["id"], "result": result})
    elif method == "shutdown":
        break
