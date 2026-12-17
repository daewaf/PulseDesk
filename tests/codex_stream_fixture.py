"""Replay fixed text frames through the real Codex client. No model, keys or tasks."""
import base64
import hashlib
import json
import os
import select
import socket
import socketserver
import struct
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

HOST = "127.0.0.1"
PORT = int(sys.argv[1])
SIGNAL = Path(sys.argv[2]) if PORT else None
MODE = sys.argv[3]
USE_WS = MODE in {"ws", "stall", "baseline", "thinking"}
events = []
requests = 0
first_sent = None
before_first_ms = 0
block_reader = threading.Event()


def mark(event):
    now = 0 if first_sent is None else round((time.monotonic() - first_sent) * 1000)
    events.append((event, now))


def recv(s, n):
    data = bytearray()
    while len(data) < n:
        chunk = s.recv(n - len(data))
        if not chunk:
            raise EOFError
        data.extend(chunk)
    return bytes(data)


class Tunnel(socketserver.BaseRequestHandler):
    """Only forward to this process's local fixture, using the isolated SOCKS port."""
    def handle(self):
        a = self.request
        with socket.create_connection((HOST, PORT), timeout=5) as b:
            b.sendall(b"\x05\x01\x00")
            assert recv(b, 2) == b"\x05\x00"
            b.sendall(b"\x05\x01\x00\x01" + socket.inet_aton(HOST) +
                      struct.pack("!H", server.server_port))
            head = recv(b, 4)
            assert head[1] == 0
            recv(b, (4 if head[3] == 1 else 16) + 2)
            mark("socks")
            first = MODE == "stall" and not block_reader.is_set()
            while True:
                if first and block_reader.is_set():
                    # Fill the proxy's send queue only to the local non-reading fixture.
                    # A healthy second connection must remain untouched.
                    mark("queue_started")
                    b.settimeout(38)
                    try:
                        b.sendall(bytes(16 * 1024 * 1024))
                        mark("queue_drained")
                        b.recv(1)
                    except socket.timeout:
                        mark("fixture_timeout")
                    except ConnectionError:
                        mark("queue_reset")
                    return
                ready, _, _ = select.select([a, b], [], [], .05)
                for src in ready:
                    chunk = src.recv(32768)
                    if not chunk:
                        return
                    (b if src is a else a).sendall(chunk)


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    ws = False

    def log_message(self, *args):
        pass

    def frame(self, data, opcode=1):
        n = len(data)
        size = bytes([n]) if n < 126 else b"\x7e" + struct.pack("!H", n)
        self.wfile.write(bytes([0x80 | opcode]) + size + data)

    def send(self, typ, **obj):
        self.seq += 1
        data = json.dumps(dict(type=typ, sequence_number=self.seq, **obj)).encode()
        if self.ws:
            self.frame(data)
        else:
            self.wfile.write(b"event: " + typ.encode() + b"\ndata: " + data + b"\n\n")
        self.wfile.flush()

    def do_GET(self):
        if self.headers.get("Upgrade", "").lower() != "websocket":
            self.send_error(404)
            return
        self.ws = True
        self.close_connection = True
        key = self.headers["Sec-WebSocket-Key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
        self.send_response(101)
        self.send_header("Connection", "Upgrade")
        self.send_header("Upgrade", "websocket")
        self.send_header("Sec-WebSocket-Accept", base64.b64encode(hashlib.sha1(key.encode()).digest()).decode())
        self.end_headers()
        mark("ws101")
        while True:
            head = self.rfile.read(2)
            if len(head) < 2 or (head[0] & 15) == 8:
                return
            n = head[1] & 127
            if n >= 126:
                n = int.from_bytes(self.rfile.read(2 if n == 126 else 8), "big")
            assert n < 4 * 1024 * 1024
            mask = self.rfile.read(4) if head[1] & 128 else bytes(4)
            data = bytes(x ^ mask[i % 4] for i, x in enumerate(self.rfile.read(n)))
            if head[0] & 15 == 9:
                self.frame(data, 10)
            elif head[0] & 15 == 1:
                if not self.respond(json.loads(data).get("generate", True)):
                    return

    def do_POST(self):
        self.close_connection = True
        if not self.path.endswith("/responses"):
            self.send_error(404)
            return
        self.rfile.read(int(self.headers.get("Content-Length", "0")))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Connection", "close")
        self.end_headers()
        self.respond(True)

    def respond(self, generate):
        global requests, first_sent, before_first_ms
        self.seq = -1
        rid = "resp_test_" + str(requests + 1)
        response = dict(id=rid, object="response", created_at=int(time.time()),
                        model="gpt-5.4", status="in_progress", output=[])
        if MODE == "thinking" and generate and requests == 0:
            start = time.monotonic()
            time.sleep(13)
            before_first_ms = round(1000 * (time.monotonic() - start))
        if MODE in {"stall", "thinking"}:
            response["instructions"] = "X"*1600
        self.send("response.created", response=response)
        if not generate:
            mark("prewarm")
            response["status"] = "completed"
            self.send("response.completed", response=response)
            return True
        requests += 1
        mark("ws_request" if self.ws else "sse_request")
        item = dict(type="message", id="msg_" + str(requests), role="assistant",
                    status="in_progress", content=[])
        part = dict(type="output_text", text="", annotations=[])
        ref = dict(output_index=0, item_id=item["id"], content_index=0)
        self.send("response.output_item.added", output_index=0, item=item)
        self.send("response.content_part.added", **ref, part=part)
        self.send("response.output_text.delta", **ref, delta="TEST_")
        if requests == 1:
            first_sent = time.monotonic()
            mark("first_delta")
            time.sleep(13 if MODE == "thinking" else .35)
            if MODE not in {"baseline", "thinking"}:
                mark("break")
                if SIGNAL:
                    SIGNAL.touch(exist_ok=False)
                    if MODE == "stall":
                        block_reader.set()
                        time.sleep(48)
                        mark("release_stall")
                    else:
                        self.connection.settimeout(18)
                        while self.connection.recv(1024):
                            pass
                return False
        self.send("response.output_text.delta", **ref, delta="END")
        part["text"] = "TEST_END"
        self.send("response.output_text.done", **ref, text=part["text"])
        self.send("response.content_part.done", **ref, part=part)
        item.update(status="completed", content=[part])
        self.send("response.output_item.done", output_index=0, item=item)
        response.update(status="completed", output=[item],
                        usage=dict(input_tokens=1, output_tokens=2, total_tokens=3))
        self.send("response.completed", response=response)
        mark("completed")
        return True


def quiet(server):
    def on_error(request, addr):
        if not isinstance(sys.exc_info()[1], (EOFError, ConnectionError)):
            mark(type(sys.exc_info()[1]).__name__)
    server.handle_error = on_error
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()


server = ThreadingHTTPServer((HOST, 0), Handler)
quiet(server)
url_port = server.server_port
if PORT:
    tunnel = socketserver.ThreadingTCPServer((HOST, 0), Tunnel)
    quiet(tunnel)
    url_port = tunnel.server_address[1]
with tempfile.TemporaryDirectory(prefix="pdesk-codex-fixture-") as td:
    # Clean home, local-only provider, no external credentials or inherited MCP config.
    env = {k: v for k, v in os.environ.items() if k.upper() in {
        "SYSTEMROOT", "TEMP", "TMP", "PATH", "WINDIR", "COMSPEC", "PATHEXT", "SYSTEMDRIVE"
    }}
    env.update(CODEX_HOME=td, USERPROFILE=td, HOME=td, NO_PROXY="*", APPDATA=td, LOCALAPPDATA=td)
    Path(td, "config.toml").write_text(f'''
model_provider = "fixture"
model = "gpt-5.4"
[features]
respect_system_proxy = false
system_proxy_fallback = false
[model_providers.fixture]
name = "Loopback fixture"
base_url = "http://127.0.0.1:{url_port}/v1"
wire_api = "responses"
supports_websockets = {str(USE_WS).lower()}
''', encoding="utf-8")
    args = [os.environ["TEST_CODEX_EXE"], "exec", "--json", "--ephemeral", "--skip-git-repo-check",
            "--ignore-rules", "--sandbox", "read-only", "TEST_INPUT"]
    try:
        proc = subprocess.run(args, cwd=td, env=env, stdin=subprocess.DEVNULL,
                              capture_output=True, timeout=70, creationflags=subprocess.CREATE_NO_WINDOW)
    except subprocess.TimeoutExpired as ex:
        mark("client_timeout")
        proc = subprocess.CompletedProcess(args, 124, ex.stdout or b"", b"")
    items = [json.loads(line) for line in proc.stdout.splitlines() if line.startswith(b"{")]
    answers = [item["item"]["text"] for item in items if item.get("type") == "item.completed"
               and item.get("item", {}).get("type") == "agent_message"]
    valid = answers == ["TEST_END"] and proc.returncode == 0
    print(json.dumps(dict(mode=MODE, exit=proc.returncode, requests=requests, exactly_once=valid,
                          before_first_ms=before_first_ms, events=events, client=[x["type"] for x in items])))
    if not requests:
        print("No local fixture connection.",file=sys.stderr)
        sys.exit(2)
