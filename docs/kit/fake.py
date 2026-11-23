# A fake chat-completions provider for hand tests: python3 fake.py PORT
import json, sys, time
from http.server import BaseHTTPRequestHandler, HTTPServer
REPLY = """# Result

Here is a **bold** claim and `code`, in a long paragraph that will surely need to wrap at any reasonable terminal width because it goes on and on without a break.

- first item
- second item

```sh
echo hello
```
"""
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        last = body["messages"][-1]
        text = last.get("content") if isinstance(last.get("content"), str) else json.dumps(last.get("content"))
        if last["role"] == "user" and "tool" in (text or ""):
            calls = [{"index": i, "id": f"c{i}", "type": "function", "function": {"name": "shell", "arguments": json.dumps({"command": c})}} for i, c in enumerate(["printf 'one\\ntwo\\n'", "ls /\necho done", "rm -rf /tmp/lh-nothing-here"])]
            delta, reason = {"tool_calls": calls}, "tool_calls"
        elif last["role"] == "user" and "slow" in (text or ""):
            time.sleep(20); delta, reason = {"content": "late"}, "stop"
        else:
            delta, reason = {"content": REPLY}, "stop"
        out = "data: " + json.dumps({"choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}) + "\n\ndata: [DONE]\n\n"
        data = out.encode()
        self.send_response(200); self.send_header("Content-Type", "text/event-stream"); self.send_header("Content-Length", str(len(data))); self.send_header("Connection", "close"); self.end_headers(); self.wfile.write(data)
HTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
