#!/usr/bin/env python3
"""Minimal OpenAI-compatible mock for trying runes without an API key.

Reply depends on the last message:
- a tool result         -> a short text answer about it
- a prompt with "slow"  -> a long answer, one word every 0.2 s (for testing Esc)
- "bash: <command>"     -> a `bash` tool call running <command> (for trying extensions)
- any other prompt      -> a `read Cargo.toml` tool call
- a summary request     -> a short summary (runes compacting)

Every reply ends with a token count (`usage`), about 4 characters per token. A message
containing "big" adds 35,000 tokens until the conversation has been compacted, so with
the 40,000-token window from `GET /v1/models`, a turn after a "big" prompt compacts.
"""
import json
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CONTEXT_TOKENS = 40_000
BIG = 35_000
SUMMARY_HEADER = "[Summary of the earlier conversation"


def count(messages):
    text = [m.get("content") or "" for m in messages]
    tokens = sum(len(json.dumps(m)) for m in messages) // 4
    compacted = any(t.startswith(SUMMARY_HEADER) for t in text)
    if not compacted and any("big" in t for t in text):
        tokens += BIG
    return tokens


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_GET(self):
        if not self.path.endswith("/models"):
            self.send_error(404)
            return
        ids = ["gpt-4o-mini", "mock"]
        data = json.dumps({"data": [{"id": i, "context_length": CONTEXT_TOKENS} for i in ids]})
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data.encode())

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        messages = body["messages"]
        last = messages[-1]
        written = []
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()

        def send(obj):
            self.wfile.write(b"data: " + json.dumps(obj).encode() + b"\n\n")
            self.wfile.flush()

        def say(text, delay=0.0):
            written.append(text)
            for word in text.split(" "):
                send({"choices": [{"delta": {"content": word + " "}}]})
                time.sleep(delay)

        try:
            content = last.get("content") or ""
            system = messages[0].get("content") or ""
            if system.startswith("You are summarising"):
                say("The user tried runes against the mock provider; it read Cargo.toml.")
            elif last.get("role") == "tool" and content.startswith("Blocked"):
                say(f"The tool was blocked: {content}")
            elif last.get("role") == "tool" and 'name = "runes"' not in content:
                say(f"Tool said: {content.strip()[:200]}")
            elif last.get("role") == "tool":
                say("Tool said the package is runes. Done.")
            elif content.startswith("bash:"):
                args = json.dumps({"command": content[len("bash:"):].strip()})
                send({"choices": [{"delta": {"tool_calls": [
                    {"index": 0, "id": "call_b", "function": {"name": "bash", "arguments": args}}]}}]})
            elif "slow" in content:
                say(" ".join(f"word{i}" for i in range(1, 61)), delay=0.2)
            else:
                for frag in ['{"path":', '"Cargo.toml"}']:
                    send({"choices": [{"delta": {"tool_calls": [
                        {"index": 0, "id": "call_a", "function": {"name": "read", "arguments": frag}}]}}]})
            if body.get("stream_options", {}).get("include_usage"):
                prompt = count(messages)
                done = sum(len(w) for w in written) // 4 + 10
                send({"choices": [], "usage": {"prompt_tokens": prompt, "completion_tokens": done,
                                               "total_tokens": prompt + done}})
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass  # the client cancelled mid-stream
        self.close_connection = True


ThreadingHTTPServer(("127.0.0.1", 8799), H).serve_forever()
