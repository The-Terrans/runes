#!/usr/bin/env python3
"""Minimal OpenAI-compatible mock: first call asks for a tool, second answers."""
import json
from http.server import BaseHTTPRequestHandler, HTTPServer

STATE = {"n": 0}


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        STATE["n"] += 1
        saw_tool_result = any(m.get("role") == "tool" for m in body["messages"])
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()

        def send(obj):
            self.wfile.write(b"data: " + json.dumps(obj).encode() + b"\n\n")
            self.wfile.flush()

        if not saw_tool_result:
            for frag in ['{"path":', '"Cargo.toml"}']:
                send({"choices": [{"delta": {"tool_calls": [
                    {"index": 0, "id": "call_a", "function": {"name": "read", "arguments": frag}}]}}]})
        else:
            tool = [m for m in body["messages"] if m.get("role") == "tool"][0]["content"]
            name = "runes" if 'name = "runes"' in tool else "unknown"
            for word in f"Tool said the package is {name}. Done.".split(" "):
                send({"choices": [{"delta": {"content": word + " "}}]})
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()
        self.close_connection = True


HTTPServer(("127.0.0.1", 8799), H).serve_forever()
