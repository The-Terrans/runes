#!/usr/bin/env python3
"""Minimal mock provider for trying runes without an API key. It speaks OpenAI-compatible
chat completions, Anthropic's Messages API, and Gemini's generateContent:

    python3 scripts/mock_provider.py

Point the providers here in ~/.runes/config.json, then use `runes -m openai/mock`,
`runes -m anthropic/mock`, or `runes -m gemini/mock`:

    { "providers": {
        "openai":    { "base_url": "http://127.0.0.1:8799/v1" },
        "anthropic": { "base_url": "http://127.0.0.1:8799" },
        "gemini":    { "base_url": "http://127.0.0.1:8799/v1beta" } } }

Reply depends on the last message:
- a tool result         -> a short text answer about it
- a prompt with "slow"  -> a long answer, one word every 0.2 s (for testing Esc)
- "bash: <command>"     -> a `bash` tool call running <command> (for trying extensions)
- any other prompt      -> a `read Cargo.toml` tool call
- a summary request     -> a short summary (runes compacting)

Every reply ends with a token count (`usage`), about 4 characters per token. A message
containing "big" adds 35,000 tokens until the conversation has been compacted, so with
the 40,000-token window from the models API, a turn after a "big" prompt compacts.

In Anthropic mode, replies start with a thinking block signed "mock-signature", and a
request that sends a thinking block back with any other signature gets HTTP 400, the
way Anthropic rejects thinking from another model. In Gemini mode, a function call sent
back without a signature gets HTTP 400, the way Gemini 3 rejects it.
"""
import json
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CONTEXT_TOKENS = 40_000
OUTPUT_TOKENS = 8_192
BIG = 35_000
SUMMARY_HEADER = "[Summary of the earlier conversation"
SIGNATURE = "mock-signature"


def count(messages):
    text = [json.dumps(m) for m in messages]
    tokens = sum(len(t) for t in text) // 4
    compacted = any(SUMMARY_HEADER in t for t in text)
    if not compacted and any("big" in t for t in text):
        tokens += BIG
    return tokens


def plain(content):
    """A message's text, whether a string (OpenAI) or a list of blocks (Anthropic)."""
    if isinstance(content, str):
        return content
    parts = []
    for b in content or []:
        if b.get("type") == "text":
            parts.append(b["text"])
        elif b.get("type") == "tool_result":
            parts.append(plain(b.get("content")))
    return "\n".join(parts)


def decide(system, last_role, content):
    """("say", text, delay) or ("call", tool, args, json fragments)."""
    if system.startswith("You are summarising"):
        return ("say", "The user tried runes against the mock provider; it read Cargo.toml.", 0.0)
    if last_role == "tool" and content.startswith("Blocked"):
        return ("say", f"The tool was blocked: {content}", 0.0)
    if last_role == "tool" and 'name = "runes"' not in content:
        return ("say", f"Tool said: {content.strip()[:200]}", 0.0)
    if last_role == "tool":
        return ("say", "Tool said the package is runes. Done.", 0.0)
    if content.startswith("bash:"):
        args = json.dumps({"command": content[len("bash:"):].strip()})
        return ("call", "bash", [args])
    if "slow" in content:
        return ("say", " ".join(f"word{i}" for i in range(1, 61)), 0.2)
    return ("call", "read", ['{"path":', '"Cargo.toml"}'])


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def json_reply(self, status, obj):
        data = json.dumps(obj).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path.endswith("/models"):
            ids = ["gpt-4o-mini", "mock"]
            self.json_reply(200, {"data": [{"id": i, "context_length": CONTEXT_TOKENS} for i in ids]})
        elif "/v1beta/models/" in self.path:
            self.json_reply(200, {
                "name": "models/" + self.path.rsplit("/", 1)[-1], "inputTokenLimit": CONTEXT_TOKENS,
                "outputTokenLimit": OUTPUT_TOKENS, "thinking": True,
            })
        elif "/v1/models/" in self.path:
            self.json_reply(200, {
                "type": "model", "id": self.path.rsplit("/", 1)[-1],
                "max_input_tokens": CONTEXT_TOKENS, "max_tokens": OUTPUT_TOKENS,
                "capabilities": {"thinking": {"supported": True, "types": {"adaptive": {"supported": True}}}},
            })
        else:
            self.send_error(404)

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path.endswith("/v1/messages"):
            self.anthropic(body)
        elif ":streamGenerateContent" in self.path:
            self.gemini(body)
        else:
            self.openai(body)
        self.close_connection = True

    def stream(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()

    def send(self, obj, event=None):
        head = f"event: {event}\n".encode() if event else b""
        self.wfile.write(head + b"data: " + json.dumps(obj).encode() + b"\n\n")
        self.wfile.flush()

    def openai(self, body):
        messages = body["messages"]
        last = messages[-1]
        action = decide(messages[0].get("content") or "", last.get("role"), last.get("content") or "")
        self.stream()
        written = []
        try:
            if action[0] == "say":
                _, text, delay = action
                written.append(text)
                for word in text.split(" "):
                    self.send({"choices": [{"delta": {"content": word + " "}}]})
                    time.sleep(delay)
            else:
                _, tool, frags = action
                for frag in frags:
                    self.send({"choices": [{"delta": {"tool_calls": [
                        {"index": 0, "id": f"call_{tool}", "function": {"name": tool, "arguments": frag}}]}}]})
            if body.get("stream_options", {}).get("include_usage"):
                prompt = count(messages)
                done = sum(len(w) for w in written) // 4 + 10
                self.send({"choices": [], "usage": {"prompt_tokens": prompt, "completion_tokens": done,
                                                    "total_tokens": prompt + done}})
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass  # the client cancelled mid-stream

    def anthropic(self, body):
        messages = body["messages"]
        for m in messages:
            for b in m["content"] if isinstance(m["content"], list) else []:
                if b.get("type") == "thinking" and b.get("signature") != SIGNATURE:
                    self.json_reply(400, {"type": "error", "error": {
                        "type": "invalid_request_error", "message": "Invalid signature in thinking block"}})
                    return
        last = messages[-1]
        blocks = last["content"] if isinstance(last["content"], list) else []
        role = "tool" if any(b.get("type") == "tool_result" for b in blocks) else last["role"]
        system = plain(body.get("system") or [])
        action = decide(system, role, plain(last["content"]))
        prompt = count(messages) + len(system) // 4
        self.stream()
        try:
            self.send({"type": "message_start", "message": {"usage": {
                "input_tokens": prompt // 10, "cache_read_input_tokens": prompt - prompt // 10,
                "cache_creation_input_tokens": 0, "output_tokens": 1}}}, "message_start")
            index = 0
            if body.get("thinking"):
                self.send({"type": "content_block_start", "index": 0,
                           "content_block": {"type": "thinking", "thinking": ""}}, "content_block_start")
                self.send({"type": "content_block_delta", "index": 0,
                           "delta": {"type": "signature_delta", "signature": SIGNATURE}}, "content_block_delta")
                self.send({"type": "content_block_stop", "index": 0}, "content_block_stop")
                index = 1
            if action[0] == "say":
                _, text, delay = action
                self.send({"type": "content_block_start", "index": index,
                           "content_block": {"type": "text", "text": ""}}, "content_block_start")
                for word in text.split(" "):
                    self.send({"type": "content_block_delta", "index": index,
                               "delta": {"type": "text_delta", "text": word + " "}}, "content_block_delta")
                    time.sleep(delay)
                stop, done = "end_turn", len(text) // 4 + 10
            else:
                _, tool, frags = action
                self.send({"type": "content_block_start", "index": index, "content_block": {
                    "type": "tool_use", "id": f"toolu_{tool}", "name": tool, "input": {}}}, "content_block_start")
                for frag in frags:
                    self.send({"type": "content_block_delta", "index": index,
                               "delta": {"type": "input_json_delta", "partial_json": frag}}, "content_block_delta")
                stop, done = "tool_use", 10
            self.send({"type": "content_block_stop", "index": index}, "content_block_stop")
            self.send({"type": "message_delta", "delta": {"stop_reason": stop},
                       "usage": {"output_tokens": done}}, "message_delta")
            self.send({"type": "message_stop"}, "message_stop")
        except (BrokenPipeError, ConnectionResetError):
            pass

    def gemini(self, body):
        contents = body["contents"]
        for c in contents:
            calls = [p for p in c["parts"] if "functionCall" in p]
            if calls and not calls[0].get("thoughtSignature"):
                self.json_reply(400, {"error": {"code": 400, "status": "INVALID_ARGUMENT",
                    "message": "Function call is missing a thought_signature"}})
                return
        last = contents[-1]["parts"]
        responses = [p["functionResponse"]["response"]["result"] for p in last if "functionResponse" in p]
        text = "\n".join(p.get("text", "") for p in last)
        system = "".join(p["text"] for p in body.get("systemInstruction", {}).get("parts", []))
        action = decide(system, "tool" if responses else "user", responses[-1] if responses else text)
        prompt = count(contents) + len(system) // 4
        self.stream()
        try:
            if action[0] == "say":
                _, text, delay = action
                for word in text.split(" "):
                    self.send({"candidates": [{"content": {"role": "model", "parts": [{"text": word + " "}]}}]})
                    time.sleep(delay)
                parts = [{"text": "", "thoughtSignature": SIGNATURE}]
            else:
                _, tool, frags = action
                parts = [{"functionCall": {"name": tool, "args": json.loads("".join(frags))},
                          "thoughtSignature": SIGNATURE}]
            self.send({"candidates": [{"content": {"role": "model", "parts": parts}, "finishReason": "STOP"}],
                       "usageMetadata": {"promptTokenCount": prompt, "cachedContentTokenCount": prompt // 2,
                                         "candidatesTokenCount": 10}})
        except (BrokenPipeError, ConnectionResetError):
            pass


ThreadingHTTPServer(("127.0.0.1", 8799), H).serve_forever()
