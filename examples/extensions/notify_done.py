#!/usr/bin/env python3
"""runes extension: a desktop notification when a turn ends, or when another
extension's question is waiting for an answer.

~/.runes/config.json:
  { "extensions": [ { "name": "notify-done",
                      "command": ["python3", "/path/to/notify_done.py"] } ] }
"""
import json
import subprocess
import sys


def send(msg):
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", **msg}) + "\n")
    sys.stdout.flush()


def notify(title, body):
    try:
        subprocess.run(["notify-send", title, body], timeout=5, check=False)
    except (OSError, subprocess.TimeoutExpired) as e:
        print(f"notify-send failed: {e}", file=sys.stderr)  # goes to ~/.runes/logs/


for line in sys.stdin:
    try:
        msg = json.loads(line)
    except json.JSONDecodeError:
        continue
    method = msg.get("method")
    if method == "initialize":
        send({"id": msg["id"], "result": {"protocol": 1, "events": ["turn_end", "ui_prompt"]}})
    elif method == "hook":
        event, data = msg["params"]["event"], msg["params"]["data"]
        if event == "turn_end":
            secs = data.get("elapsed_ms", 0) / 1000
            notify("runes", f"Turn {data.get('outcome', 'done')} after {secs:.1f}s")
        elif event == "ui_prompt":
            notify("runes", f"{data.get('from')} is waiting: {data.get('title')}")
    elif method == "shutdown":
        break
