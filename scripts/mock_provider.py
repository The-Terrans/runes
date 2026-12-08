#!/usr/bin/env python3
"""Minimal OpenAI-compatible mock for trying runes without an API key.

Reply depends on the last message:
- a tool result         -> a short text answer about it
- a prompt with "slow"  -> a long answer, one word every 0.2 s (for testing Esc)
- any other prompt      -> a `read Cargo.toml` tool call
"""
import json
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        last = body["messages"][-1]
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()

        def send(obj):
            self.wfile.write(b"data: " + json.dumps(obj).encode() + b"\n\n")
            self.wfile.flush()

        def say(text, delay=0.0):
            for word in text.split(" "):
                send({"choices": [{"delta": {"content": word + " "}}]})
                time.sleep(delay)

        try:
            if last.get("role") == "tool":
                name = "runes" if 'name = "runes"' in last["content"] else "unknown"
                say(f"Tool said the package is {name}. Done.")
            elif "slow" in (last.get("content") or ""):
                say(" ".join(f"word{i}" for i in range(1, 61)), delay=0.2)
            else:
                for frag in ['{"path":', '"Cargo.toml"}']:
                    send({"choices": [{"delta": {"tool_calls": [
                        {"index": 0, "id": "call_a", "function": {"name": "read", "arguments": frag}}]}}]})
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass  # the client cancelled mid-stream
        self.close_connection = True


ThreadingHTTPServer(("127.0.0.1", 8799), H).serve_forever()
