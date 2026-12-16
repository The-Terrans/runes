#!/usr/bin/env python3
"""runes extension: add the local time to prompts, or block outside 09:00–17:00.

~/.runes/config.json:
  { "extensions": [ { "name": "work-hours",
                      "command": ["python3", "/path/to/work_hours.py"] } ] }
"""
import json
import sys
from datetime import datetime


def turn_start(data):
    now = datetime.fromtimestamp(data["ts"] / 1000)
    if not 9 <= now.hour < 17:
        return {"block": "Outside working hours (09:00–17:00 local time)."}
    return {"message": f"Local time: {now:%Y-%m-%d %H:%M}."}


for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        result = {
            "protocol": 1,
            "events": ["turn_start"],
            "on_timeout": {"turn_start": "block"},
        }
    elif method == "hook" and msg["params"]["event"] == "turn_start":
        result = turn_start(msg["params"]["data"])
    elif method == "shutdown":
        break
    else:
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
