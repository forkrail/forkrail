#!/usr/bin/env python3
"""WebSockets through forkrail, end to end: a local router with workers as local processes (the
runtime and its Node shim, as on Lambda), and apps that take upgrades on their own `http.Server`
(no packages: the protocol written out, so what the app sees and sends is exact).

Checks, each against what a browser and the app see:

- the handshake: the router's own 101 for the visitor's key, the app's headers on it (its cookie,
  its subprotocol), the router's request id and deployment, nothing of the platform's own;
- the request the app gets is the one any request gets (the same forwarded headers, the visitor's
  cookies), with a key of the runtime's own;
- frames both ways, in order: text, a 1 MB binary message, pings, closes from either end;
- an app that refuses the upgrade, or answers it with a page: its answer, as it sent it;
- isolation: two projects' sockets at once, each only ever getting its own messages, and plain
  requests answered beside them on the same workers;
- a socket ends at its function's maxDuration with a close 1012 to both ends;
- more sockets than one worker takes (500) open on a second worker;
- backlogs: a 10 MB message reaches a visitor who reads slowly, whole, both ways; one project's
  visitors that stop reading (with megabytes waiting) never cost another project's sockets anything;
- visitors over TLS who stop reading never hold up their instance's pages and other sockets; open
  sockets count among an address's connections, and their bytes in their project's spend;
- a socket's handler reads the project's Edge Config as any request's does: the version in force
  when the socket opened, on an instance that has served nothing else, and never the router's mark;
- the same for plain downloads whose visitors stop reading: their app's pages, another app's, both
  apps' uploads and downloads go on, and one that reads on gets every byte;
- an answer an app writes in many small pieces (a CSV export) reaches slow visitors whole;
- a router told to stop closes every socket with 1012 and exits, a visitor that reads nothing
  included.

Usage (after `cargo build -p forkrail-router -p forkrail-runtime`):
    python3 tools/websocket-check.py [--port 28580] [--tunnel-port 28543] [--keep] [--many 600]
Exit status 0 when every check passed. Prints one line per check.
"""

import argparse
import base64
import concurrent.futures as cf
import hashlib
import itertools
import json
import os
import random
import re
import shutil
import signal
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"

APP = r"""
import http from 'node:http';
import crypto from 'node:crypto';
const GUID = '258EAFA5-E914-47DA-95CA-C5AB0DC85B11';
const PROJECT = process.env.PROJECT;
const stats = { closes: [], pongs: 0 };
const server = http.createServer((req, res) => {
  const url = new URL(req.url, 'http://x');
  if (url.pathname === '/headers') {
    res.writeHead(200, { 'content-type': 'application/json' });
    return res.end(JSON.stringify({ headers: req.headers, url: req.url }));
  }
  if (url.pathname === '/stats') {
    res.writeHead(200, { 'content-type': 'application/json' });
    return res.end(JSON.stringify({ ...stats, pid: process.pid }));
  }
  if (url.pathname === '/bytes') {
    const n = Number(url.searchParams.get('n'));
    res.writeHead(200, { 'content-type': 'application/octet-stream', 'content-length': n });
    return res.end(Buffer.alloc(n, 'forkrail'));
  }
  if (url.pathname === '/rows') {
    const [n, size] = [Number(url.searchParams.get('n')), Number(url.searchParams.get('size'))];
    res.writeHead(200, { 'content-type': 'text/csv' });
    let i = 0;
    const write = () => {
      while (i < n) {
        const row = String(i++).padStart(size - 1, '0') + '\n';
        if (!res.write(row)) return res.once('drain', write);
      }
      res.end();
    };
    return write();
  }
  if (req.method === 'POST') {
    let n = 0;
    req.on('data', (d) => (n += d.length));
    return req.on('end', () => res.end('took ' + n));
  }
  res.writeHead(200, { 'content-type': 'text/plain' });
  res.end('hello from ' + PROJECT + ' ' + url.search);
});

function frame(opcode, payload) {
  const len = payload.length;
  let head;
  if (len < 126) head = Buffer.from([0x80 | opcode, len]);
  else if (len < 65536) { head = Buffer.alloc(4); head[0] = 0x80 | opcode; head[1] = 126; head.writeUInt16BE(len, 2); }
  else { head = Buffer.alloc(10); head[0] = 0x80 | opcode; head[1] = 127; head.writeBigUInt64BE(BigInt(len), 2); }
  return Buffer.concat([head, payload]);
}

function close(code, reason = '') {
  const b = Buffer.alloc(2 + Buffer.byteLength(reason));
  b.writeUInt16BE(code, 0);
  b.write(reason, 2);
  return frame(8, b);
}

server.on('upgrade', (req, socket, head) => {
  const url = new URL(req.url, 'http://x');
  if (url.pathname === '/refuse') {
    return socket.end('HTTP/1.1 403 Forbidden\r\ncontent-type: text/plain\r\ncontent-length: 7\r\nx-app: refused\r\n\r\nno, sir');
  }
  if (url.pathname === '/page') {
    return socket.end('HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 12\r\nx-app: page\r\n\r\njust a page.');
  }
  if (url.pathname === '/slow-open' && !req.slowed) {
    req.slowed = true;
    return setTimeout(() => server.emit('upgrade', req, socket, head), 2000);
  }
  const accept = crypto.createHash('sha1').update(req.headers['sec-websocket-key'] + GUID).digest('base64');
  const lines = ['HTTP/1.1 101 Switching Protocols', 'Upgrade: websocket', 'Connection: Upgrade', 'Sec-WebSocket-Accept: ' + accept,
    'X-App: ' + PROJECT, 'Set-Cookie: app=' + PROJECT + '; Path=/', 'X-Forkrail-Worker: forged', 'X-Middleware-Next: 1'];
  const proto = req.headers['sec-websocket-protocol'];
  if (proto) lines.push('Sec-WebSocket-Protocol: ' + proto.split(',')[0].trim());
  socket.write(lines.join('\r\n') + '\r\n\r\n');
  let buf = head;
  let closed = false;
  const send = (opcode, payload) => { if (!closed) socket.write(frame(opcode, payload)); };
  socket.on('error', () => {});
  socket.on('data', (chunk) => {
    buf = Buffer.concat([buf, chunk]);
    for (;;) {
      if (buf.length < 2) return;
      const opcode = buf[0] & 0x0f;
      const masked = buf[1] & 0x80;
      let len = buf[1] & 0x7f;
      let at = 2;
      if (len === 126) { if (buf.length < 4) return; len = buf.readUInt16BE(2); at = 4; }
      else if (len === 127) { if (buf.length < 10) return; len = Number(buf.readBigUInt64BE(2)); at = 10; }
      if (!masked) { socket.destroy(); return; }
      if (buf.length < at + 4 + len) return;
      const mask = buf.subarray(at, at + 4);
      const payload = Buffer.from(buf.subarray(at + 4, at + 4 + len));
      for (let i = 0; i < payload.length; i++) payload[i] ^= mask[i & 3];
      buf = buf.subarray(at + 4 + len);
      if (opcode === 1) {
        const text = payload.toString();
        if (text === 'headers') send(1, Buffer.from(JSON.stringify({ headers: req.headers, url: req.url })));
        // As @vercel/edge-config reads a store, before it tries the network.
        else if (text.startsWith('edge-config:')) send(1, Buffer.from(JSON.stringify(globalThis[Symbol.for('privateEdgeConfig')]?.get(text.slice(12)) ?? null)));
        else if (text === 'pid') send(1, Buffer.from(String(process.pid)));
        else if (text.startsWith('close:')) { const [, code, reason] = text.split(':'); socket.write(close(Number(code), reason)); closed = true; }
        else if (text === 'ping-me') send(9, Buffer.from('from-app'));
        else if (text.startsWith('flood:')) send(2, Buffer.alloc(Number(text.slice(6)), 7));
        else if (text === 'drip') { const m = Buffer.alloc(60, 98); const t = setInterval(() => send(1, m), 1); socket.on('close', () => clearInterval(t)); }
        else send(1, Buffer.from(PROJECT + ':' + text));
      } else if (opcode === 2) {
        send(2, payload);
      } else if (opcode === 9) {
        send(10, payload);
      } else if (opcode === 10) {
        stats.pongs++;
      } else if (opcode === 8) {
        const code = payload.length >= 2 ? payload.readUInt16BE(0) : 1005;
        stats.closes.push(code);
        if (!closed) { socket.write(close(code)); closed = true; }
        socket.end();
      }
    }
  });
});
server.listen(Number(process.env.PORT), '127.0.0.1');
"""


class Checks:
    def __init__(self):
        self.failed = 0
        self.passed = 0

    def ok(self, name, good, detail=""):
        if good:
            self.passed += 1
            print(f"PASS  {name}")
        else:
            self.failed += 1
            print(f"FAIL  {name}  {detail}")
        sys.stdout.flush()


class WS:
    """A WebSocket client written out, as a browser speaks it over HTTP/1.1."""

    def __init__(self, port, host, path, headers=None, timeout=15, key=True, source=None):
        # `source`: another loopback address (127.0.0.0/8) to come from, as another visitor would.
        self.sock = self.connect(port, host, timeout, source)
        self.key = base64.b64encode(os.urandom(16)).decode()
        lines = [f"GET {path} HTTP/1.1", f"Host: {host}", "Upgrade: websocket", "Connection: Upgrade", "Sec-WebSocket-Version: 13"]
        if key:
            lines.append(f"Sec-WebSocket-Key: {self.key}")
        for k, v in (headers or {}).items():
            lines.append(f"{k}: {v}")
        self.sock.sendall(("\r\n".join(lines) + "\r\n\r\n").encode())
        data = b""
        while b"\r\n\r\n" not in data:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise ConnectionError(f"closed before the answer's head: {data!r}")
            data += chunk
        head, self.buf = data.split(b"\r\n\r\n", 1)
        first, *rest = head.decode("latin-1").split("\r\n")
        self.status = int(first.split(" ")[1])
        self.headers = {}
        for line in rest:
            k, v = line.split(":", 1)
            self.headers.setdefault(k.strip().lower(), []).append(v.strip())
        self.body = b""
        if self.status != 101 and "chunked" in (self.h("transfer-encoding") or ""):
            while not self.buf.endswith(b"0\r\n\r\n"):
                chunk = self.sock.recv(65536)
                if not chunk:
                    break
                self.buf += chunk
            body, rest = b"", self.buf
            while True:
                size, rest = rest.split(b"\r\n", 1)
                n = int(size, 16)
                if n == 0:
                    break
                body, rest = body + rest[:n], rest[n + 2 :]
            self.body, self.buf = body, b""
        elif self.status != 101:
            length = int(self.headers.get("content-length", ["0"])[0])
            while len(self.buf) < length:
                chunk = self.sock.recv(65536)
                if not chunk:
                    break
                self.buf += chunk
            self.body, self.buf = self.buf[:length], self.buf[length:]
        self.pings = 0

    def connect(self, port, host, timeout, source):
        return socket.create_connection(("127.0.0.1", port), timeout=timeout, source_address=(source, 0) if source else None)

    def h(self, name):
        return self.headers.get(name, [None])[0]

    def send(self, opcode, payload):
        mask = os.urandom(4)
        n = len(payload)
        if n < 126:
            head = struct.pack("!BB", 0x80 | opcode, 0x80 | n)
        elif n < 65536:
            head = struct.pack("!BBH", 0x80 | opcode, 0x80 | 126, n)
        else:
            head = struct.pack("!BBQ", 0x80 | opcode, 0x80 | 127, n)
        body = bytes(b ^ mask[i & 3] for i, b in enumerate(payload)) if n < 65536 else _mask(payload, mask)
        self.sock.sendall(head + mask + body)

    def text(self, s):
        self.send(1, s.encode())

    def close(self, code, reason=b""):
        self.send(8, struct.pack("!H", code) + reason)

    def _read(self, n):
        while len(self.buf) < n:
            chunk = self.sock.recv(1 << 20)
            if not chunk:
                raise ConnectionError("closed")
            self.buf += chunk
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def frame(self):
        b0, b1 = self._read(2)
        if b1 & 0x80:
            raise ValueError("a masked frame from the server")
        n = b1 & 0x7F
        if n == 126:
            (n,) = struct.unpack("!H", self._read(2))
        elif n == 127:
            (n,) = struct.unpack("!Q", self._read(8))
        return b0 & 0x0F, self._read(n)

    def message(self):
        """The next data or close frame; pings are answered, pongs counted."""
        while True:
            opcode, payload = self.frame()
            if opcode == 9:
                self.pings += 1
                self.send(10, payload)
                continue
            if opcode == 10:
                continue
            return opcode, payload

    def closed_with(self):
        opcode, payload = self.message()
        if opcode != 8:
            return None, payload
        return (struct.unpack("!H", payload[:2])[0] if len(payload) >= 2 else 1005), payload[2:]

    def end(self):
        try:
            self.sock.close()
        except OSError:
            pass


class TlsWS(WS):
    """The same over TLS, as every visitor of an install comes."""

    def connect(self, port, host, timeout, source):
        context = ssl.create_default_context()
        context.check_hostname, context.verify_mode = False, ssl.CERT_NONE
        raw = socket.socket()
        raw.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 16 << 10)
        raw.settimeout(timeout)
        raw.connect(("127.0.0.1", port))
        return context.wrap_socket(raw, server_hostname=host)


def _mask(payload, mask):
    m = (mask * (len(payload) // 4 + 1))[: len(payload)]
    return (int.from_bytes(payload, "big") ^ int.from_bytes(m, "big")).to_bytes(len(payload), "big")


def http(port, host, path, headers=None, timeout=20, body=None):
    import http.client

    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    if body is not None:
        headers = {**(headers or {}), "Content-Length": str(len(body))}
    try:
        conn.putrequest("GET" if body is None else "POST", path, skip_host=True, skip_accept_encoding=True)
        conn.putheader("Host", host)
        for k, v in (headers or {}).items():
            conn.putheader(k, v)
        conn.endheaders(body)
        r = conn.getresponse()
        hs = {}
        for k, v in r.getheaders():
            hs.setdefault(k.lower(), []).append(v)
        return r.status, hs, r.read()
    finally:
        conn.close()


class Local:
    """A router on loopback with three projects' deployments."""

    def __init__(self, port, tunnel_port, env=None, more=(), tls_port=None, budgets=None, max_inflight=10, stores=None):
        """`tls_port`: HTTPS there too, with a certificate of its own for `*.test`. `budgets`: this
        month's budget of a project, in nano-dollars. `max_inflight`: requests at once on a worker.
        `stores`: a project's Edge Config, its id and items."""
        self.port, self.tunnel_port = port, tunnel_port
        self.dir = tempfile.mkdtemp(prefix="forkrail-websocket-")
        deployments = {}
        projects = (("alpha", 60, 2), ("beta", 60, 2), ("short", 3, 1)) + tuple((p, 60, 1) for p in more)
        for project, max_duration, workers in projects:
            app = os.path.join(self.dir, project)
            os.makedirs(app)
            with open(os.path.join(app, "server.mjs"), "w") as f:
                f.write(APP)
            deployments[f"dpl{project}"] = {
                "project": project,
                "function": "local",
                "qualifier": "1",
                "max_inflight": max_inflight,
                "max_workers": workers,
                "idle_ms": 60000,
                "max_duration_s": max_duration,
                "memory_mb": 1024,
                "target": "production",
                "runtime": "nodejs24.x",
                "entry": "server.mjs",
                "env": {"FORKRAIL_APP_DIR": app, "FORKRAIL_APP_ENTRY": "server.mjs", "PROJECT": project},
            }
        # Project alpha's firewall: a rule that denies one path, which a socket must meet as any request does.
        firewall_id = "f" * 64
        os.makedirs(os.path.join(self.dir, "static/firewall"))
        rule = {"id": "r1", "name": "no sockets here", "conditionGroup": [{"conditions": [{"type": "path", "op": "eq", "value": "/blocked"}]}], "action": {"mitigate": {"action": "deny"}}}
        with open(os.path.join(self.dir, f"static/firewall/{firewall_id}.json"), "w") as f:
            json.dump({"rules": [rule]}, f)
        routes = {
            "deployments": deployments,
            "hosts": {f"{p}.test": f"dpl{p}" for p, _, _ in projects},
            "projects": {"alpha": {"firewall": firewall_id}, **{p: {"spend": {"budget_n": n}} for p, n in (budgets or {}).items()}},
        }
        for project, (store, items) in (stores or {}).items():
            routes["projects"].setdefault(project, {})["edge_configs"] = [store]
            routes.setdefault("edge_configs", {})[store] = self.edge_config(store, items, 1)
        if tls_port:
            certs = os.path.join(self.dir, "certs/test")
            os.makedirs(certs)
            made = ["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes", "-days", "300", "-subj", "/CN=test", "-addext", "subjectAltName=DNS:*.test"]
            subprocess.run([*made, "-keyout", os.path.join(certs, "key.pem"), "-out", os.path.join(certs, "cert.pem")], check=True, stderr=subprocess.DEVNULL)
            env = {"FORKRAIL_TLS_LISTEN": f"127.0.0.1:{tls_port}", "FORKRAIL_BASE_DOMAIN": "test", "FORKRAIL_TLS_CERTS": os.path.dirname(certs), **(env or {})}
        with open(os.path.join(self.dir, "routes.json"), "w") as f:
            json.dump(routes, f)
        self.log = open(os.path.join(self.dir, "router.log"), "w")
        env = {
            **os.environ,
            "FORKRAIL_RUNTIME_BIN": os.path.join(ROOT, "target/debug/forkrail-runtime"),
            "FORKRAIL_LISTEN": f"127.0.0.1:{port}",
            "FORKRAIL_TUNNEL_LISTEN": f"127.0.0.1:{tunnel_port}",
            "FORKRAIL_TUNNEL_ADDR": f"127.0.0.1:{tunnel_port}",
            "FORKRAIL_ROUTES": os.path.join(self.dir, "routes.json"),
            "FORKRAIL_STATIC_DIR": self.dir,
            "FORKRAIL_DEFAULT_POOL": "0",
            "FORKRAIL_BOTS": "0",
            "FORKRAIL_HOME_REGION": "us-east-1",
            "FORKRAIL_PAGES_DIR": os.path.join(self.dir, "pages"),
            "FORKRAIL_EDGE_CONFIG_DIR": os.path.join(self.dir, "edge-config"),
            "RUST_LOG": "info",
            # Every visitor here is one address: only `one_address` is about how many it may open.
            "FORKRAIL_SHIELD_CONNECTIONS": "10000",
            **(env or {}),
        }
        self.proc = subprocess.Popen([os.path.join(ROOT, "target/debug/forkrail-router")], env=env, stdout=self.log, stderr=subprocess.STDOUT, cwd=ROOT)
        for _ in range(100):
            try:
                for up in filter(None, (port, tls_port)):
                    socket.create_connection(("127.0.0.1", up), timeout=0.2).close()
                return
            except OSError:
                time.sleep(0.1)
        raise RuntimeError("router didn't start: see " + self.log.name)

    def edge_config(self, store, items, updated):
        """A version of an Edge Config kept as control keeps it, and its entry in the routes."""
        text = json.dumps(items).encode()
        digest = hashlib.sha256(text).hexdigest()[:32]
        folder = os.path.join(self.dir, "static/edge-config", store)
        os.makedirs(folder, exist_ok=True)
        with open(os.path.join(folder, digest + ".json"), "wb") as f:
            f.write(text)
        return {"digest": digest, "bytes": len(text), "tokens": [], "updated": updated}

    def stop(self, keep):
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(40)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        if not keep:
            shutil.rmtree(self.dir, ignore_errors=True)
        else:
            print("kept", self.dir)


def accept_of(key):
    return base64.b64encode(hashlib.sha1((key + GUID).encode()).digest()).decode()


def handshake(local, checks):
    ws = WS(local.port, "alpha.test", "/chat?room=1", {"Sec-WebSocket-Protocol": "chat, superchat", "Cookie": "sid=visitor-1", "Origin": "https://alpha.test"})
    checks.ok("handshake: 101 Switching Protocols", ws.status == 101, f"{ws.status} {ws.body!r}")
    checks.ok("handshake: Sec-WebSocket-Accept is the visitor's key's", ws.h("sec-websocket-accept") == accept_of(ws.key), str(ws.headers))
    checks.ok("handshake: Upgrade and Connection", (ws.h("upgrade") or "").lower() == "websocket" and "upgrade" in (ws.h("connection") or "").lower(), str(ws.headers))
    checks.ok("handshake: the app's subprotocol, header and cookie", ws.h("sec-websocket-protocol") == "chat" and ws.h("x-app") == "alpha" and ws.h("set-cookie") == "app=alpha; Path=/", str(ws.headers))
    checks.ok("handshake: the router's request id and deployment", bool(ws.h("x-forkrail-request-id")) and ws.h("x-forkrail-deployment") == "dplalpha", str(ws.headers))
    leaked = [k for k in ws.headers if k.startswith("x-forkrail-") and k not in ("x-forkrail-request-id", "x-forkrail-deployment")] + [k for k in ws.headers if k.startswith("x-middleware-")]
    checks.ok("handshake: no worker or middleware header of the app's or the platform's", not leaked, str(leaked))
    checks.ok("handshake: no body, no length", ws.h("content-length") is None and ws.h("transfer-encoding") is None, str(ws.headers))
    ws.text("headers")
    opcode, payload = ws.message()
    seen = json.loads(payload)
    sh = seen["headers"]
    status, _, plain = http(local.port, "alpha.test", "/headers", {"Cookie": "sid=visitor-1", "Origin": "https://alpha.test"})
    ph = json.loads(plain)["headers"]
    checks.ok("app: the path and query as sent", seen["url"] == "/chat?room=1", seen["url"])
    checks.ok("app: a key of the runtime's own, version 13", sh.get("sec-websocket-key") not in (None, ws.key) and sh.get("sec-websocket-version") == "13", str(sh))
    checks.ok("app: the visitor's cookie and origin", sh.get("cookie") == "sid=visitor-1" and sh.get("origin") == "https://alpha.test", str(sh))
    differs = {}
    for k in set(sh) | set(ph):
        # Each request's own: its id, its place in a chain of calls, its vouch.
        if k in ("sec-websocket-key", "sec-websocket-version", "sec-websocket-protocol", "upgrade", "connection", "x-vercel-id", "x-forkrail-visitor", "x-forkrail-request-id", "x-forkrail-loop"):
            continue
        if sh.get(k) != ph.get(k):
            differs[k] = (sh.get(k), ph.get(k))
    checks.ok("app: every other header as a plain request's (forwarded, geo, host)", not differs, str(differs))
    checks.ok("app: its own request id, as a plain request has", sh.get("x-forkrail-request-id") == ws.h("x-forkrail-request-id") and ("x-vercel-id" in sh) == ("x-vercel-id" in ph), f"{sh.get('x-forkrail-request-id')} {ws.h('x-forkrail-request-id')} {sh.get('x-vercel-id')} {ph.get('x-vercel-id')}")
    checks.ok("app: Upgrade: websocket, Connection: Upgrade", sh.get("upgrade") == "websocket" and (sh.get("connection") or "").lower() == "upgrade", str(sh))
    ws.end()


def frames(local, checks):
    ws = WS(local.port, "alpha.test", "/echo")
    got = []
    for i in range(200):
        ws.text(f"m{i}")
    for i in range(200):
        got.append(ws.message()[1].decode())
    checks.ok("frames: 200 text messages back in order", got == [f"alpha:m{i}" for i in range(200)], str(got[:3]))
    big = os.urandom(1 << 20)
    ws.send(2, big)
    opcode, payload = ws.message()
    checks.ok("frames: a 1 MB binary message back whole", opcode == 2 and payload == big, f"{opcode} {len(payload)}")
    ws.send(9, b"are you there")
    opcode, payload = ws.frame()
    checks.ok("frames: the app answers the visitor's ping", opcode == 10 and payload == b"are you there", f"{opcode} {payload!r}")
    ws.text("ping-me")
    opcode, payload = ws.frame()
    checks.ok("frames: the app's ping reaches the visitor", opcode == 9 and payload == b"from-app", f"{opcode} {payload!r}")
    ws.send(10, payload)
    ws.close(1000, b"done")
    code, _ = ws.closed_with()
    checks.ok("frames: the visitor's close 1000 comes back from the app", code == 1000, str(code))
    ws.end()
    ws = WS(local.port, "alpha.test", "/echo")
    ws.text("close:4001:bye")
    code, reason = ws.closed_with()
    checks.ok("frames: the app's close 4001 reaches the visitor", code == 4001 and reason == b"bye", f"{code} {reason!r}")
    ws.close(4001)
    ws.end()


def refusals(local, checks):
    ws = WS(local.port, "alpha.test", "/refuse")
    checks.ok("refused: the app's 403 and its body", ws.status == 403 and ws.body == b"no, sir" and ws.h("x-app") == "refused", f"{ws.status} {ws.body!r} {ws.headers}")
    checks.ok("refused: the router's request id on it", bool(ws.h("x-forkrail-request-id")), str(ws.headers))
    ws.end()
    ws = WS(local.port, "alpha.test", "/page")
    checks.ok("a page: the app's 200 and its body, as sent", ws.status == 200 and ws.body == b"just a page." and ws.h("x-app") == "page", f"{ws.status} {ws.body!r} {ws.headers}")
    checks.ok("a page: the platform's carrier header never shows", not any(k.startswith("x-forkrail-answer") for k in ws.headers), str(ws.headers))
    ws.end()
    ws = WS(local.port, "alpha.test", "/blocked")
    checks.ok("firewall: a rule denying the path refuses the upgrade (403), as any request", ws.status == 403, f"{ws.status} {ws.body!r}")
    ws.end()
    ws = WS(local.port, "alpha.test", "/plain?x=1", key=False)
    checks.ok("no key: the plain request it is", ws.status == 200 and ws.body.startswith(b"hello from alpha"), f"{ws.status} {ws.body!r}")
    ws.end()


def isolation(local, checks):
    def one(project, i):
        ws = WS(local.port, f"{project}.test", f"/room?u={i}")
        if ws.status != 101:
            return f"{project}/{i}: {ws.status}"
        try:
            for j in range(20):
                ws.text(f"{project}-{i}-{j}")
                time.sleep(random.random() * 0.01)
            for j in range(20):
                opcode, payload = ws.message()
                if payload.decode() != f"{project}:{project}-{i}-{j}":
                    return f"{project}/{i}: got {payload!r}"
            ws.close(1000)
            ws.closed_with()
        finally:
            ws.end()
        return None

    def plain(project, i):
        status, _, body = http(local.port, f"{project}.test", f"/?n={i}")
        if status != 200 or body != f"hello from {project} ?n={i}".encode():
            return f"plain {project}/{i}: {status} {body!r}"
        return None

    jobs = [("ws", p, i) for p in ("alpha", "beta") for i in range(60)] + [("plain", p, i) for p in ("alpha", "beta") for i in range(100)]
    random.shuffle(jobs)
    with cf.ThreadPoolExecutor(160) as pool:
        bad = [r for r in pool.map(lambda j: (one if j[0] == "ws" else plain)(j[1], j[2]), jobs) if r]
    checks.ok("isolation: 120 sockets of two projects and 200 requests beside them, each only its own", not bad, str(bad[:5]))


def max_duration(local, checks):
    ws = WS(local.port, "short.test", "/long")
    start = time.time()
    ws.text("hello")
    ws.message()
    code, _ = ws.closed_with()
    took = time.time() - start
    checks.ok("max duration: closed with 1012 at the function's 3 s", code == 1012 and 2.5 <= took <= 5, f"{code} after {took:.1f} s")
    ws.close(1012)
    ws.end()
    time.sleep(0.5)
    status, _, body = http(local.port, "short.test", "/stats")
    stats = json.loads(body)
    checks.ok("max duration: the app got the close 1012 too", 1012 in stats["closes"], str(stats))


def many(local, checks, n):
    sockets, failed = [], []
    for i in range(n):
        try:
            ws = WS(local.port, "beta.test", f"/many?i={i}")
            if ws.status != 101:
                failed.append(ws.status)
                ws.end()
            else:
                sockets.append(ws)
        except Exception as e:  # noqa: BLE001
            failed.append(str(e))
    pids = set()
    for ws in sockets:
        ws.text("pid")
        pids.add(ws.message()[1])
    checks.ok(f"many: {n} sockets on one deployment, all from one address, all open", not failed and len(sockets) == n, f"{len(sockets)} open, failed {failed[:5]}")
    checks.ok(f"many: past 500 a second worker takes them ({len(pids)} workers)", len(pids) == (2 if n > 500 else 1), str(pids))
    return sockets


def slow_message(ws, piece=64 << 10, pause=0.002):
    """The next frame, read `piece` bytes at a time with a pause between: a visitor slower than the app."""
    def read(n):
        while len(ws.buf) < n:
            chunk = ws.sock.recv(piece)
            if not chunk:
                raise ConnectionError("closed")
            ws.buf += chunk
            time.sleep(pause)
        out, ws.buf = ws.buf[:n], ws.buf[n:]
        return out
    b0, b1 = read(2)
    n = b1 & 0x7F
    if n == 126:
        (n,) = struct.unpack("!H", read(2))
    elif n == 127:
        (n,) = struct.unpack("!Q", read(8))
    return b0 & 0x0F, read(n)


def drip(local, checks, seconds=30):
    """Visitors that read nothing, with a big message held for each and then a small one every
    millisecond: the small frames behind the held ones must not end their worker's tunnel
    (h2's `too_many_data_frames`), which every socket and request of that instance shares."""
    stalled = []
    for i in range(3):
        w = WS(local.port, "alpha.test", f"/drip?i={i}", timeout=60)
        w.sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 64 << 10)
        # Past the router's 16 MB mark, with its kernel's 3.9 MB (tcp_wmem's largest) before it, so
        # each stream is left unread with most of its window still open for the small ones.
        w.text("flood:20800000")
        stalled.append(w)
    time.sleep(2)
    for w in stalled:
        w.text("drip")
    mate = WS(local.port, "alpha.test", "/drip-mate", timeout=10)
    mate.text("pid")
    pid = mate.message()[1]
    answered, failed = 0, None
    end = time.time() + seconds
    while time.time() < end:
        try:
            mate.text("still")
            got = mate.message()[1]
            answered += 1 if got == b"alpha:still" else 0
        except Exception as e:  # noqa: BLE001
            failed = repr(e)
            break
        time.sleep(0.25)
    try:
        mate.end()
        fresh = WS(local.port, "alpha.test", "/drip-fresh", timeout=10)
        fresh.text("pid")
        same = fresh.message()[1] == pid
        fresh.end()
    except Exception as e:  # noqa: BLE001
        same = repr(e)
    for w in stalled:
        w.end()
    checks.ok(f"drip: beside 3 stalled visitors sent a small message every millisecond, the same instance's socket is answered for {seconds} s", failed is None and answered >= seconds * 3, f"{answered} answers, {failed}")
    checks.ok("drip: and the next socket lands on the same instance (its tunnel lived)", same is True, str(same))


def backlogs(local, checks, stalled_n):
    # A big message to a visitor who reads, but slower than the app sends.
    ws = WS(local.port, "alpha.test", "/big", timeout=60)
    ws.sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 64 << 10)
    ws.text(f"flood:{10 << 20}")
    try:
        opcode, payload = slow_message(ws)
        got = (opcode, len(payload), payload[:1], payload[-1:])
    except Exception as e:  # noqa: BLE001
        got = repr(e)
    checks.ok("backlog: a 10 MB message reaches a visitor slower than the app, whole", got == (2, 10 << 20, b"\x07", b"\x07"), str(got))
    # And one the visitor sends: the app takes it at its pace, and it comes back.
    ws.end()
    ws = WS(local.port, "alpha.test", "/big-up", timeout=60)
    ws.sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 64 << 10)
    big = os.urandom(10 << 20)
    try:
        ws.send(2, big)
        opcode, payload = slow_message(ws)
        got = (opcode, payload == big)
    except Exception as e:  # noqa: BLE001
        got = repr(e)
    checks.ok("backlog: a 10 MB message from the visitor reaches the app and back, whole", got == (2, True), str(got))
    ws.end()
    # A few visitors that stop reading, with megabytes on the way to each, leave the rest of their
    # instance alone: its other sockets and its requests share their tunnel. (The router's kernel
    # takes about 4 MB of each before the router holds any: tcp_wmem's largest.)
    stalled = []

    def stall(n, size):
        for _ in range(n):
            w = WS(local.port, "alpha.test", f"/stalled?i={len(stalled)}", timeout=60)
            w.sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 16 << 10)
            w.text(f"flood:{size}")
            stalled.append(w)
        time.sleep(3)

    stall(10, 9_000_000)
    start = time.time()
    try:
        mate = WS(local.port, "alpha.test", "/mate", timeout=10)
        mate.send(2, b"x" * 70_000)
        opcode, back = mate.message()
        mate.end()
        status, _, body = http(local.port, "alpha.test", "/after", timeout=10)
        got = (opcode, len(back), status, body[:10])
    except Exception as e:  # noqa: BLE001
        got = repr(e)
    took = time.time() - start
    checks.ok("backlog: beside 10 of its visitors that stopped reading, the same instance's sockets and requests go on", got == (2, 70_000, 200, b"hello from") and took < 3, f"{got} in {took:.1f} s")
    # Many more of that project's visitors stop reading, more than its room may hold...
    stall(max(0, stalled_n - len(stalled)), 7_900_000)
    # ...and another project's sockets go on as if they weren't there.
    results = []
    other = WS(local.port, "beta.test", "/neighbour", timeout=30)
    for size in (100, 60 << 10, 1_500_000, 3 << 20):
        payload = os.urandom(size)
        try:
            other.send(2, payload)
            opcode, back = other.message()
            results.append((size, opcode == 2 and back == payload))
        except Exception as e:  # noqa: BLE001
            results.append((size, repr(e)))
    checks.ok(f"backlog: beside {stalled_n} stalled visitors of another project, every message of 100 B to 3 MB goes both ways", all(r is True for _, r in results), str(results))
    other.end()
    return stalled


def loopbacks():
    """Whether visitors here can come from loopback addresses besides 127.0.0.1, as on Linux. On
    macOS each needs `sudo ifconfig lo0 alias 127.0.0.N up` (N 2 to 99 for these checks)."""
    try:
        for n in (2, 21, 99):
            socket.create_server((f"127.0.0.{n}", 0)).close()
        return True
    except OSError:
        return False


def seats(checks, port, tunnel_port, keep):
    """A router that holds 16 sockets, over every project: past them nobody gets one (a 503 asking
    to retry in 5 s), pages go on, and every way a socket ends gives its seat back, an upgrade still
    opening included. Each socket from an address of its own here (see `addresses`)."""
    if not loopbacks():
        print("SKIP  seats: needs loopback addresses besides 127.0.0.1 (see loopbacks())")
        return
    local = Local(port, tunnel_port, env={"FORKRAIL_SOCKETS_MAX": "16"})
    held = []
    sources = (f"127.0.0.{n}" for n in itertools.cycle(range(30, 100)))

    def visitor(*a, **k):
        return WS(*a, source=next(sources), **k)

    def open_until_refused(project, at_most=40):
        got = []
        for i in range(at_most):
            ws = visitor(local.port, f"{project}.test", f"/seat?i={i}")
            if ws.status != 101:
                return got, ws
            got.append(ws)
        return got, None

    try:
        alpha, _ = open_until_refused("alpha", at_most=10)
        held += alpha
        beta, refused = open_until_refused("beta")
        held += beta
        detail = f"{len(alpha)} + {len(beta)} open, then {refused and (refused.status, refused.h('retry-after'), refused.body)}"
        checks.ok("seats: two projects open 16 between them, then a 503 asking to retry in 5 s", len(alpha) == 10 and len(beta) == 6 and refused and refused.status == 503 and refused.h("retry-after") == "5", detail)
        if refused:
            refused.end()
        ws = visitor(local.port, "alpha.test", "/seat-full")
        checks.ok("seats: full for every project", ws.status == 503, str(ws.status))
        ws.end()
        status, _, body = http(local.port, "alpha.test", "/page-while-full")
        checks.ok("seats: pages go on as ever", status == 200 and body.startswith(b"hello from alpha"), f"{status} {body[:40]!r}")
        # Alpha's ten end: five closed as they should be, five cut off.
        for ws in alpha[:5]:
            ws.close(1000)
            try:
                ws.closed_with()
            except Exception:  # noqa: BLE001
                pass
            ws.end()
        for ws in alpha[5:]:
            ws.sock.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
            ws.end()
        held = list(beta)
        time.sleep(1)
        again, refused = open_until_refused("alpha")
        held += again
        checks.ok("seats: sockets that ended, closed or cut off, give their seats back", len(again) == 10, f"{len(again)} open again, then {refused and refused.status}")
        if refused:
            refused.end()
        for ws in again:
            ws.close(1000)
            try:
                ws.closed_with()
            except Exception:  # noqa: BLE001
                pass
            ws.end()
        held = list(beta)
        # Upgrades still opening hold their seats, and give them back when their visitor leaves
        # before the app has answered.
        time.sleep(1)
        opening = []
        for i in range(10):
            w = socket.create_connection(("127.0.0.1", local.port), timeout=5, source_address=(next(sources), 0))
            key = base64.b64encode(os.urandom(16)).decode()
            w.sendall(f"GET /slow-open?i={i} HTTP/1.1\r\nHost: alpha.test\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\n\r\n".encode())
            opening.append(w)
        time.sleep(0.5)
        ws = visitor(local.port, "alpha.test", "/seat")
        held_while_opening = ws.status == 503
        ws.end()
        for w in opening:
            w.close()
        time.sleep(1)
        again, refused = open_until_refused("alpha")
        held += again
        checks.ok("seats: upgrades still opening hold their seats, and give them back when their visitor leaves", held_while_opening and len(again) == 10, f"held while opening: {held_while_opening}; then {len(again)} open, then {refused and refused.status}")
        if refused:
            refused.end()
        with open(os.path.join(local.dir, "router.log")) as f:
            log = f.read()
        checks.ok("seats: the router logs that it refused, with how many are open", "WebSockets refused" in log and "too_many_sockets" in log, log[-400:])
    finally:
        for ws in held:
            ws.end()
        local.stop(keep or checks.failed > 0)


def addresses(checks, port, tunnel_port, keep):
    """One visitor address has no socket limit of its own while the router has room (an office or a
    mobile network behind one address); once it's three quarters full, an address that holds a
    sixteenth gets 429 for more, other addresses still get theirs, and ended sockets give room back."""
    if not loopbacks():
        print("SKIP  addresses: needs loopback addresses besides 127.0.0.1 (see loopbacks())")
        return
    local = Local(port, tunnel_port, env={"FORKRAIL_SOCKETS_MAX": "16"}, more=("c1", "c2", "c3", "c4", "c5"))
    office, other = "127.0.0.21", "127.0.0.22"
    held = []
    try:
        apps = ("alpha", "beta", "c1", "c2", "c3", "c4")
        for i in range(12):
            ws = WS(local.port, f"{apps[i % 6]}.test", f"/address?i={i}", source=office)
            (held if ws.status == 101 else []).append(ws)
        checks.ok("address: one address opens 12 of the router's 16 over six apps, no limit of its own while there's room", len(held) == 12, f"{len(held)} open")
        extra = WS(local.port, "c5.test", "/address?i=12", source=office)
        checks.ok("address: past three quarters, that address's next socket gets 429, asking to retry in 5 s", extra.status == 429 and extra.h("retry-after") == "5", f"{extra.status} {extra.h('retry-after')}")
        extra.end()
        another = WS(local.port, "c5.test", "/address-other", source=other)
        checks.ok("address: another address still gets one", another.status == 101, str(another.status))
        held.append(another)
        status, _, _ = http(local.port, "alpha.test", "/page-at-its-limit")
        checks.ok("address: pages still answer", status == 200, str(status))
        for ws in held[:5]:
            ws.close(1000)
            try:
                ws.closed_with()
            except Exception:  # noqa: BLE001
                pass
            ws.end()
        held = held[5:]
        time.sleep(1)
        # 8 open now: the office gets 4 more, to three quarters, then 429 again.
        more = [WS(local.port, f"{apps[i % 6]}.test", f"/address-again?i={i}", source=office) for i in range(6)]
        opened = sum(ws.status == 101 for ws in more)
        held += more
        checks.ok("address: sockets that end give room back", opened == 4 and more[-1].status in (429, 503), f"{opened} of 6 opened, the last {more[-1].status}")
        log = re.sub(r"\x1b\[[0-9;]*m", "", open(os.path.join(local.dir, "router.log")).read())
        checks.ok("address: logged as too_many_sockets_from_address", 'outcome="too_many_sockets_from_address"' in log, "")
    finally:
        for ws in held:
            ws.end()
        local.stop(keep or checks.failed > 0)


def paused(checks, port, tunnel_port, keep):
    """A project paused by spend protection: its open sockets close with 1012 (its tunnels are shut
    at once, before the socket's keeper looks), another project's go on, and its pages get 503."""
    local = Local(port, tunnel_port)
    held = []
    try:
        mine = WS(local.port, "alpha.test", "/before-pause", timeout=10)
        other = WS(local.port, "beta.test", "/beside-pause", timeout=10)
        held += [mine, other]
        mine.text("hi")
        other.text("hi")
        opened = mine.message() == (1, b"alpha:hi") and other.message() == (1, b"beta:hi")
        checks.ok("paused: two projects' sockets open", opened, "")
        path = os.path.join(local.dir, "routes.json")
        routes = json.load(open(path))
        routes.setdefault("projects", {}).setdefault("alpha", {})["spend"] = {"paused": {"at": "2026-12-23T00:00:00Z", "reason": "manual"}}
        with open(path + ".new", "w") as f:
            json.dump(routes, f)
        os.replace(path + ".new", path)
        try:
            code, _ = mine.closed_with()
        except Exception as e:  # noqa: BLE001
            code = repr(e)
        checks.ok("paused: its open socket closes with 1012", code == 1012, str(code))
        try:
            other.text("still")
            got = other.message()
        except Exception as e:  # noqa: BLE001
            got = repr(e)
        checks.ok("paused: another project's socket goes on", got == (1, b"beta:still"), str(got))
        status, _, _ = http(local.port, "alpha.test", "/page-while-paused")
        checks.ok("paused: its pages get 503", status == 503, str(status))
        time.sleep(0.5)
        log = re.sub(r"\x1b\[[0-9;]*m", "", open(os.path.join(local.dir, "router.log")).read())
        checks.ok("paused: logged as paused", 'outcome="paused"' in log, "")
    finally:
        for ws in held:
            ws.end()
        local.stop(keep or checks.failed > 0)


def edge_config(checks, port, tunnel_port, keep):
    """A project's Edge Config in its sockets: a socket is the first thing its instance gets, so
    nothing but the socket's own request can have brought the store."""
    store = "ecfg_socketcheck0001"
    local = Local(port, tunnel_port, stores={"alpha": (store, {"flag": "one"})})
    held = []

    def reads(host, path):
        ws = WS(local.port, host, path, {"x-forkrail-edge-config": store + "=forged"}, timeout=10)
        held.append(ws)
        ws.text("edge-config:" + store)
        kept = json.loads(ws.message()[1])
        ws.text("headers")
        headers = json.loads(ws.message()[1])["headers"]
        return kept and kept["items"], [h for h in headers if "edge-config" in h]

    try:
        items, marks = reads("alpha.test", "/first")
        checks.ok("edge config: a fresh instance's first socket reads the version in force", items == {"flag": "one"}, str(items))
        checks.ok("edge config: the app never sees the router's mark, nor a visitor's", not marks, str(marks))
        items, marks = reads("beta.test", "/none")
        checks.ok("edge config: a project without the store reads nothing, and a forged mark is gone", items is None and not marks, f"{items} {marks}")
        path = os.path.join(local.dir, "routes.json")
        routes = json.load(open(path))
        routes["edge_configs"][store] = local.edge_config(store, {"flag": "two"}, 2)
        with open(path + ".new", "w") as f:
            json.dump(routes, f)
        os.replace(path + ".new", path)
        end = time.monotonic() + 10
        while (items := reads("alpha.test", "/after")[0]) != {"flag": "two"} and time.monotonic() < end:
            time.sleep(0.3)
        checks.ok("edge config: a socket opened after a change reads the new version", items == {"flag": "two"}, str(items))
    finally:
        for ws in held:
            ws.end()
        local.stop(keep or checks.failed > 0)


def stalled_tls(checks, port, tunnel_port, keep):
    """Visitors over TLS who stop reading: what the router's TLS still holds for each must never stop
    it reading their streams, which share the instance's tunnel with its pages and other sockets."""
    local = Local(port, tunnel_port, tls_port=port + 1)
    stalled = []
    try:
        for i in range(60):
            ws = TlsWS(port + 1, "alpha.test", f"/stalled?i={i}", timeout=10)
            ws.text("flood:4000000")
            stalled.append(ws)
        time.sleep(1)
        slowest, got = 0.0, []
        for i in range(5):
            start = time.time()
            try:
                status, _, _ = http(local.port, "alpha.test", f"/beside?i={i}", timeout=10)
                mate = WS(local.port, "alpha.test", "/mate", timeout=10)
                mate.text("hi")
                got.append((status, mate.message()))
                mate.end()
            except Exception as e:  # noqa: BLE001
                got.append(repr(e))
            slowest = max(slowest, time.time() - start)
        checks.ok("stalled_tls: beside 60 visitors over TLS that read nothing, the same instance's pages and sockets go on", got == [(200, (1, b"alpha:hi"))] * 5 and slowest < 3, f"{got}, the slowest in {slowest:.1f} s")
    finally:
        for ws in stalled:
            ws.end()
        local.stop(keep or checks.failed > 0)


def stalled_downloads(checks, port, tunnel_port, keep):
    """Visitors who stop reading a download: what the router holds for them must never be all it has
    for others, nor what they leave unread hold up their instance (one of 50 requests at once here,
    the most it takes)."""
    size = 30 << 20
    whole = b"forkrail" * (size // 8)
    # A smaller buffer than a box's 512 MB, so fewer visitors and less memory show the same.
    local = Local(port, tunnel_port, env={"FORKRAIL_BUFFER_TOTAL_BYTES": str(64 << 20)}, more=("solo", "bystander"), max_inflight=50)
    stalled = []
    try:
        for _ in range(40):
            s = socket.socket()
            s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 16 << 10)
            s.settimeout(20)
            s.connect(("127.0.0.1", local.port))
            s.sendall(f"GET /bytes?n={size} HTTP/1.1\r\nHost: solo.test\r\nConnection: close\r\n\r\n".encode())
            stalled.append(s)
        time.sleep(3)
        for project, whose in [("solo", "their own app"), ("bystander", "another app")]:
            for what, path, body, expected in [
                ("page", "/x", None, f"hello from {project} ".encode()),
                ("upload of 60 KB", "/up", b"u" * 60_000, b"took 60000"),
                ("upload of 3 MB", "/up", b"u" * 3_000_000, b"took 3000000"),
                ("download of 30 MB", f"/bytes?n={size}", None, whole),
            ]:
                start = time.time()
                try:
                    status, _, got = http(local.port, f"{project}.test", path, timeout=15, body=body)
                    right, said = status == 200 and got == expected, f"{status}, {len(got)} bytes"
                except Exception as e:  # noqa: BLE001
                    right, said = False, repr(e)
                took = time.time() - start
                checks.ok(f"stalled_downloads: beside 40 of them, {whose}'s {what} goes on", right and took < 5, f"{said} in {took:.1f} s")
        got = b""
        while piece := stalled[0].recv(1 << 20):
            got += piece
        checks.ok("stalled_downloads: one that reads on gets all of it", got.partition(b"\r\n\r\n")[2] == whole, f"{len(got)} bytes")
    finally:
        for s in stalled:
            s.close()
        local.stop(keep or checks.failed > 0)


def small_pieces(checks, port, tunnel_port, keep):
    """Visitors slower than an app that writes its answer in small pieces: h2 takes only so many small
    frames unread before it ends the tunnel, with every request on it."""
    local = Local(port, tunnel_port, more=("solo",))
    try:
        for visitors, size, n in ((8, 100, 200_000), (3, 12, 500_000)):
            held = []
            for _ in range(visitors):
                s = socket.socket()
                s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 16 << 10)
                s.settimeout(30)
                s.connect(("127.0.0.1", local.port))
                s.sendall(f"GET /rows?n={n}&size={size} HTTP/1.1\r\nHost: solo.test\r\nConnection: close\r\n\r\n".encode())
                held.append(s)
            # Long enough for the app to write all that's taken ahead of them.
            time.sleep(10)

            def rest(s):
                import http.client

                r = http.client.HTTPResponse(s)
                r.begin()
                try:
                    body = r.read()
                except (OSError, http.client.HTTPException) as e:
                    return repr(e)[:80]
                finally:
                    s.close()
                rows = body.split(b"\n")
                return len(rows) == n + 1 and all(int(row) == i for i, row in enumerate(rows[:-1]))

            with cf.ThreadPoolExecutor(8) as pool:
                got = list(pool.map(rest, held))
            checks.ok(f"small_pieces: {n:,} rows of {size} bytes reach {visitors} slow visitors, whole and in order", got == [True] * visitors, str(got))
    finally:
        local.stop(keep or checks.failed > 0)


def one_address(checks, port, tunnel_port, keep):
    """Open sockets count among the connections one address may have open, as long as they're open."""
    local = Local(port, tunnel_port, env={"FORKRAIL_SHIELD_CONNECTIONS": "20"})
    held = []

    def open_until_refused():
        for i in range(30):
            try:
                ws = WS(local.port, "alpha.test", f"/mine?i={i}", timeout=5)
            except (ConnectionError, OSError):
                return
            held.append(ws)

    try:
        time.sleep(0.5)
        open_until_refused()
        checks.ok("one_address: 20 sockets open, and no 21st", len(held) == 20 and all(ws.status == 101 for ws in held), str(len(held)))
        for ws in held[:5]:
            ws.close(1000)
            ws.closed_with()
            ws.end()
        del held[:5]
        time.sleep(1)
        open_until_refused()
        checks.ok("one_address: five close, five more open", len(held) == 20, str(len(held)))
    finally:
        for ws in held:
            ws.end()
        local.stop(keep or checks.failed > 0)


def spent(checks, port, tunnel_port, keep):
    """A socket's bytes are on the spend ledger while it's open: its project's budget closes it."""
    budget_n = 5_000_000
    local = Local(port, tunnel_port, budgets={"alpha": budget_n})
    ws = other = None
    try:
        other = WS(local.port, "beta.test", "/beside", timeout=10)
        ws = WS(local.port, "alpha.test", "/spend", timeout=10)
        got, ended, start = 0, None, time.time()
        while ended is None and time.time() - start < 40:
            ws.text("flood:1000000")
            try:
                opcode, payload = ws.message()
            except (ConnectionError, OSError) as e:
                ended = repr(e)
                break
            if opcode == 8:
                ended = int.from_bytes(payload[:2], "big")
            got += len(payload)
            time.sleep(0.05)
        # The internet's price per byte ($0.09 a GB), and what goes by until the budget is looked at.
        cost_n = got * 0.09
        checks.ok("spent: a socket's own bytes reach its project's budget, which closes it with 1012", ended == 1012 and 0.5 * budget_n < cost_n < 2 * budget_n, f"{ended} after {got / 1e6:.0f} MB, {cost_n / budget_n:.0%} of the budget")
        other.text("still")
        checks.ok("spent: another project's socket goes on", other.message() == (1, b"beta:still"), "")
    finally:
        for w in filter(None, (ws, other)):
            w.end()
        local.stop(keep or checks.failed > 0)


def ends(local, checks):
    """How a socket's end is logged: a visitor that closes properly ends `ok`, and one that drops
    its connection without a close ends `closed_abruptly`."""
    clean = WS(local.port, "alpha.test", "/end-clean")
    dropped = WS(local.port, "alpha.test", "/end-dropped")
    try:
        for ws in (clean, dropped):
            ws.text("hi")
            ws.message()
        clean.close(1000)
        code, _ = clean.closed_with()
        checks.ok("ends: a close is answered", code == 1000, str(code))
    finally:
        clean.end()
        dropped.end()

    def outcome(path):
        # A visitor gone without a close leaves the socket half closed: the router gives the app
        # HALF_CLOSED_GRACE (10 s) to finish before it cuts, so wait past that.
        deadline = time.time() + 15
        while time.time() < deadline:
            log = re.sub(r"\x1b\[[0-9;]*m", "", open(os.path.join(local.dir, "router.log")).read())
            line = next((l for l in log.splitlines() if f"path={path} " in l and "status=101" in l), None)
            if line:
                found = re.search(r'outcome="([a-z_]+)"', line)
                return found.group(1) if found else line
            time.sleep(0.2)
        return "not logged"

    got = outcome("/end-clean")
    checks.ok("ends: a visitor's close is logged ok", got == "ok", got)
    got = outcome("/end-dropped")
    checks.ok("ends: a visitor gone without a close is logged closed_abruptly", got == "closed_abruptly", got)


def tcp_pages():
    if not os.path.exists("/proc/net/sockstat"):
        return None
    for line in open("/proc/net/sockstat"):
        if line.startswith("TCP:"):
            words = line.split()
            return int(words[words.index("mem") + 1])
    return None


def pressure(checks, port, tunnel_port, keep):
    """While the box's TCP memory is past its mark, sockets whose visitors hold much of it end and
    no new socket opens; sockets keeping up, and pages, go on. Linux only (/proc/net/sockstat)."""
    if tcp_pages() is None:
        print("SKIP  pressure: no /proc/net/sockstat here")
        return
    # The visitors here are on this box too: their own receive buffers (about 300 pages for 40)
    # stay until they're read, so the mark sits above them.
    mark = tcp_pages() + 600
    local = Local(port, tunnel_port, env={"FORKRAIL_SOCKETS_TCP_PAGES": str(mark)})
    stalled = []
    try:
        mate = WS(local.port, "beta.test", "/keeps-up", timeout=10)
        # Each stalled visitor's 200 KB fits the rooms; what the kernel holds for 40 of them is
        # past the mark.
        for i in range(40):
            w = WS(local.port, "alpha.test", f"/stalled?i={i}", timeout=30)
            w.sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 16 << 10)
            w.text("flood:200000")
            stalled.append(w)
        log_path = os.path.join(local.dir, "router.log")
        read_log = lambda: re.sub(r"\x1b\[[0-9;]*m", "", open(log_path).read())  # noqa: E731
        deadline = time.time() + 15
        while time.time() < deadline and read_log().count('outcome="too_slow"') < 30:
            time.sleep(0.5)
        try:
            mate.text("still here")
            got = mate.message()
        except Exception as e:  # noqa: BLE001
            got = repr(e)
        checks.ok("pressure: a socket that keeps up goes on", got == (1, b"beta:still here"), str(got))
        mate.end()
        reset = 0
        for w in stalled:
            w.sock.settimeout(0.3)
            try:
                while w.sock.recv(1 << 20):
                    pass
            except ConnectionResetError:
                reset += 1
            except OSError:
                pass
        checks.ok("pressure: their connections are reset, so the kernel lets go at once", reset >= 30, f"{reset} of 40 reset")
        # The visitors, on this box too, have read what their own kernel held for them: the box
        # comes back under.
        deadline = time.time() + 15
        while time.time() < deadline and "back under its mark" not in read_log():
            time.sleep(0.5)
        log = read_log()
        cut = log.count('outcome="too_slow"')
        checks.ok("pressure: past the mark, the sockets whose visitors hold the kernel's memory end, and it comes back under", "past its mark" in log and "back under its mark" in log and cut >= 30, f"{cut} ended too_slow; mark {mark}, now {tcp_pages()} pages")
        ws = WS(local.port, "alpha.test", "/after-pressure")
        checks.ok("pressure: once under the mark, new sockets open again", ws.status == 101, str(ws.status))
        ws.end()
    finally:
        for w in stalled:
            w.end()
        local.stop(keep or checks.failed > 0)
    # A mark of 0 pages: always past it. Every upgrade is refused, pages answer.
    local = Local(port, tunnel_port, env={"FORKRAIL_SOCKETS_TCP_PAGES": "0"})
    try:
        time.sleep(2)
        ws = WS(local.port, "alpha.test", "/while-short")
        status, _, body = http(local.port, "alpha.test", "/page-while-short")
        checks.ok("pressure: while the box is short, a new socket gets 503 and a page its answer", ws.status == 503 and status == 200, f"{ws.status} {status}")
        ws.end()
    finally:
        local.stop(keep or checks.failed > 0)


def drain(local, checks, sockets, stalled=()):
    for ws in sockets:
        ws.sock.settimeout(40)
    start = time.time()
    local.proc.send_signal(signal.SIGTERM)

    def wait(ws):
        try:
            code, _ = ws.closed_with()
            ws.close(code)
            return code, time.time() - start
        except Exception as e:  # noqa: BLE001
            return str(e), time.time() - start

    with cf.ThreadPoolExecutor(64) as pool:
        ends = list(pool.map(wait, sockets))
    codes = {}
    for code, _ in ends:
        codes[code] = codes.get(code, 0) + 1
    last = max((t for _, t in ends), default=0)
    first = min((t for _, t in ends), default=0)
    checks.ok("drain: every socket closed with 1012", list(codes) == [1012], str(codes))
    checks.ok("drain: spread over the release, within 26 s", last <= 26 and last - first >= 5, f"first {first:.1f} s, last {last:.1f} s")
    try:
        local.proc.wait(35)
        exited = time.time() - start
    except subprocess.TimeoutExpired:
        exited = None
    # A visitor that reads nothing holds no socket past the spread and its grace.
    checks.ok("drain: the router exits after, visitors that read nothing included", exited is not None and exited <= 27, str(exited))
    for ws in list(sockets) + list(stalled):
        ws.end()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, default=28580)
    parser.add_argument("--tunnel-port", type=int, default=28543)
    parser.add_argument("--many", type=int, default=600)
    parser.add_argument("--stalled", type=int, default=80)
    parser.add_argument("--only", default="", help="comma-separated checks to run, such as drip,backlogs (default all)")
    parser.add_argument("--keep", action="store_true")
    args = parser.parse_args()
    checks = Checks()
    local = Local(args.port, args.tunnel_port)
    try:
        only = set(filter(None, args.only.split(",")))

        def run(name):
            return not only or name in only

        for name, check in [("handshake", handshake), ("frames", frames), ("refusals", refusals), ("isolation", isolation), ("max_duration", max_duration), ("drip", drip), ("ends", ends)]:
            if run(name):
                check(local, checks)
        stalled = backlogs(local, checks, args.stalled) if run("backlogs") else []
        if run("many") or run("drain"):
            sockets = many(local, checks, args.many)
            drain(local, checks, sockets, stalled)
    finally:
        local.stop(args.keep or checks.failed > 0)
    if run("seats"):
        seats(checks, args.port + 2, args.tunnel_port + 2, args.keep)
    if run("addresses"):
        addresses(checks, args.port + 6, args.tunnel_port + 6, args.keep)
    if run("pressure"):
        pressure(checks, args.port + 4, args.tunnel_port + 4, args.keep)
    if run("paused"):
        paused(checks, args.port + 8, args.tunnel_port + 8, args.keep)
    if run("stalled_tls"):
        stalled_tls(checks, args.port + 10, args.tunnel_port + 10, args.keep)
    if run("stalled_downloads"):
        stalled_downloads(checks, args.port + 16, args.tunnel_port + 16, args.keep)
    if run("small_pieces"):
        small_pieces(checks, args.port + 18, args.tunnel_port + 18, args.keep)
    if run("one_address"):
        one_address(checks, args.port + 12, args.tunnel_port + 12, args.keep)
    if run("edge_config"):
        edge_config(checks, args.port + 20, args.tunnel_port + 20, args.keep)
    if run("spent"):
        spent(checks, args.port + 14, args.tunnel_port + 14, args.keep)
    print(f"{checks.passed} passed, {checks.failed} failed")
    sys.exit(1 if checks.failed else 0)


if __name__ == "__main__":
    main()
