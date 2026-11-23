# A fake chat-completions provider that shows every role: python3 fake2.py PORT
import json, sys, time
from http.server import BaseHTTPRequestHandler, HTTPServer
REPLY = """## What I found

The retry loop in `daemon/owner.rs` gives up **too early**: it counts *attempts*, not time. See [the budget notes](https://example.org/budget) for why that matters, and ***do not*** raise the count.

1. Count time, not attempts
   - the budget is five minutes
   - a slow provider is not a dead one
2. Say what was tried

| place | before | after |
|---|---|---|
| owner | 3 tries | 5 min |
| client | none | 3 s |

```rust
let deadline = started + budget;
while clock.now() < deadline {
    attempt()?;
}
```

> A quote, to see how one sits.

That is all.
"""
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        last = body["messages"][-1]
        text = last.get("content") if isinstance(last.get("content"), str) else json.dumps(last.get("content"))
        if last["role"] == "user" and "tool" in (text or ""):
            calls = [{"index": i, "id": f"c{i}", "type": "function", "function": {"name": "shell", "arguments": json.dumps({"command": c})}} for i, c in enumerate(["printf 'one\\ntwo\\n'", "ls /nowhere-at-all", "rm -rf /tmp/lh-nothing-here"])]
            delta, reason = {"content": "Let me look.", "tool_calls": calls}, "tool_calls"
        elif last["role"] == "user" and "boom" in (text or ""):
            self.send_response(500); self.send_header("Content-Length", "4"); self.end_headers(); self.wfile.write(b"boom"); return
        else:
            delta, reason = {"content": REPLY}, "stop"
        out = "data: " + json.dumps({"choices": [{"index": 0, "delta": delta, "finish_reason": reason}], "usage": {"prompt_tokens": 212345, "completion_tokens": 512, "prompt_tokens_details": {"cached_tokens": 200000}}}) + "\n\ndata: [DONE]\n\n"
        data = out.encode()
        self.send_response(200); self.send_header("Content-Type", "text/event-stream"); self.send_header("Content-Length", str(len(data))); self.send_header("Connection", "close"); self.end_headers(); self.wfile.write(data)
HTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
