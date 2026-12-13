"""Run a scratch lh HTTP bridge with a loopback provider whose replies pause midway."""

import argparse
from contextlib import ExitStack
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import select
import socket
import subprocess
import sys
import tempfile
from threading import Event, Thread
import time


class Provider(HTTPServer):
    def __init__(self):
        super().__init__(("127.0.0.1", 0), Reply)
        self.count = 0
        self.finish = Event()

    def get_request(self):
        peer, address = super().get_request()
        peer.settimeout(5)
        return peer, address


class Reply(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        length = self.headers.get("Content-Length", "")
        if not length.isascii() or not length.isdecimal() or len(length) > 7:
            self.send_error(400)
            return
        if not 0 < int(length) <= 1_048_576:
            self.send_error(413)
            return
        if len(self.rfile.read(int(length))) != int(length):
            return

        self.server.count += 1
        number = self.server.count
        first = delta(f"Reply {number}: first part.", None)
        last = delta("\n\nSecond part.", "stop") + b"data: [DONE]\n\n"
        self.server.finish.clear()

        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(first) + len(last)))
        self.end_headers()
        self.wfile.write(first)
        self.wfile.flush()

        print(f"Reply {number} started. Press Enter here to finish it.", file=sys.stderr, flush=True)
        self.server.finish.wait(120)
        self.wfile.write(last)


def delta(text, reason):
    event = {"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": reason}]}
    return f"data: {json.dumps(event)}\n\n".encode()


def stop(process):
    process.terminate()
    try:
        process.wait(timeout=10)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=5)


def wait_for_owner(owner, path):
    for _ in range(100):
        if owner.poll() is not None:
            break
        with socket.socket(socket.AF_UNIX) as peer:
            peer.settimeout(0.1)
            try:
                peer.connect(str(path))
                return
            except (FileNotFoundError, ConnectionRefusedError, TimeoutError):
                time.sleep(0.05)
    raise RuntimeError("the scratch daemon did not start")


def run(lh, port):
    with ExitStack() as cleanup:
        root = Path(cleanup.enter_context(tempfile.TemporaryDirectory(prefix="lh-phone-")))
        state = root / "state"
        config = root / "lh.json"
        provider = cleanup.enter_context(Provider())
        endpoint = f"http://127.0.0.1:{provider.server_port}/v1/chat/completions"
        config.write_text(json.dumps({
            "default": "fixture",
            "allow_http": True,
            "providers": {"fixture": {"endpoint": endpoint, "api_key_command": "echo fixture"}},
            "models": {"fixture": {"id": "fixture", "provider": "providers/fixture"}},
            "profiles": {"fixture": {"model": "models/fixture", "shells": {}}},
        }), encoding="utf-8")

        thread = Thread(target=provider.serve_forever, daemon=True)
        thread.start()
        common = ["--config", str(config), "--state-dir", str(state)]
        owner = subprocess.Popen([lh, "daemon", *common, "--rest", "0"], cwd=root)
        cleanup.callback(stop, owner)
        wait_for_owner(owner, state / "daemon.sock")

        command = [lh, "serve", *common, "--listen", f"127.0.0.1:{port}"]
        page = subprocess.Popen(command, cwd=root, stdout=subprocess.PIPE)
        cleanup.callback(stop, page)
        cleanup.callback(page.stdout.close)
        readable, _, _ = select.select([page.stdout], [], [], 15)
        address = os.read(page.stdout.fileno(), 512) if readable else b""
        if not address.startswith(b"http://127.0.0.1:") or not address.endswith(b"\n"):
            raise RuntimeError("lh serve did not print a loopback address")
        print(address.decode(), end="", flush=True)

        # EOF or Ctrl-C closes the page and its scratch owner.
        for _ in sys.stdin:
            provider.finish.set()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lh", type=Path, default=Path(__file__).resolve().parents[3] / "target/debug/lh")
    parser.add_argument("--port", type=int, default=10804, help="loopback port (0 picks a free port)")
    args = parser.parse_args()
    try:
        run(str(args.lh.resolve()), args.port)
    except KeyboardInterrupt:
        pass
    except (OSError, RuntimeError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
