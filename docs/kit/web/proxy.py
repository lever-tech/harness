# proxy.py PORT UPSTREAM_BASE STEPS_JSON WAIT_S: a proxy in front of `lh serve`
# for looking at the page in headless Chrome. It passes everything through
# (events as they come), adds a script to the page that presses the keys
# of STEPS ([[after_ms, "text or \r \x1b"], ...]) as keydown events, and
# holds the page's load event for WAIT_S seconds so that a screenshot
# shows what the page came to.
import http.server, json, sys, time, urllib.request

port, base, steps, wait = int(sys.argv[1]), sys.argv[2].rstrip("/"), sys.argv[3], float(sys.argv[4])
NAMES = {"\r": "Enter", "\x1b": "Escape", "\t": "Tab", "\x7f": "Backspace"}
script = """<img src="__wait" style="display:none"><script>
const steps = %s, names = %s;
for (const [after, text] of steps) setTimeout(() => {
  for (const ch of text) dispatchEvent(new KeyboardEvent("keydown", {key: names[ch] || ch, cancelable: true}));
}, after);
</script>""" % (steps, json.dumps(NAMES))

class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"
    def log_message(self, *args): pass
    def pass_on(self, body=None):
        if self.path.endswith("/__wait"):
            time.sleep(wait)
            self.send_response(404); self.end_headers(); return
        request = urllib.request.Request(base + self.path, data=body, method=self.command)
        try:
            response = urllib.request.urlopen(request)
        except urllib.error.HTTPError as error:
            response = error
        self.send_response(response.status)
        self.send_header("content-type", response.headers.get("content-type", "text/plain"))
        self.end_headers()
        if self.path.endswith("/"):
            self.wfile.write(response.read() + script.encode()); return
        while True:
            chunk = response.read1(65536)
            if not chunk: break
            self.wfile.write(chunk); self.wfile.flush()
    def do_GET(self): self.pass_on()
    def do_POST(self): self.pass_on(self.rfile.read(int(self.headers.get("content-length", 0))))

http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
