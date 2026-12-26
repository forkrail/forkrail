#!/usr/bin/env python3
"""WebSockets through forkrail with the packages Vercel's WebSockets docs use, end to end on a
local router (as tools/websocket-check.py): `ws` on an Express server, Socket.IO (websocket
transport, rooms), Hono's `@hono/node-ws`, a function's `export default server`, a function and a
Web handler calling `@vercel/functions`' `upgradeWebSocket()`, and FastAPI on uvicorn, as an app
and as a function in `api/`.

The packages come from where you installed them; nothing here installs anything:
    npm install --prefix /tmp/ws-frameworks ws socket.io express hono @hono/node-server @hono/node-ws @vercel/functions
    python3 -m venv /tmp/ws-py && /tmp/ws-py/bin/pip install fastapi 'uvicorn[standard]' a2wsgi

Next.js, optional: an app with `app/api/ws/route.js` answering an upgrade with `upgradeWebSocket()`
(each message back as `next:<message>:<room query>`, and `ws route page` to a plain GET), built
as a deploy builds it (`forkrail build --out OUT --request request.json APP`; FORKRAIL_BOOTSTRAP
may be any arm64 ELF header here, the local runtime runs it), its `package.zip` unzipped: pass
its `app` folder as --next-app.

Usage (after `cargo build -p forkrail-router -p forkrail-runtime`):
    python3 tools/websocket-frameworks.py [--node-modules /tmp/ws-frameworks/node_modules] [--python /tmp/ws-py/bin/python] [--next-app DIR]
Exit status 0 when every check passed.
"""

import argparse
import importlib.util
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
spec = importlib.util.spec_from_file_location("websocket_check", os.path.join(ROOT, "tools", "websocket-check.py"))
check = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check)
WS, Checks, http = check.WS, check.Checks, check.http

APPS = {
    # ws on an Express app's server, as Vercel's Express example.
    "express": ("server.mjs", {
        "server.mjs": """
import http from 'node:http';
import express from 'express';
import { WebSocketServer } from 'ws';
const app = express();
app.get('/', (req, res) => res.send('express page'));
const server = http.createServer(app);
const wss = new WebSocketServer({ server, path: '/ws' });
wss.on('connection', (ws, req) => {
  ws.send('welcome ' + req.headers['x-forwarded-for']);
  ws.on('message', (m, binary) => ws.send(binary ? m : 'express:' + m, { binary }));
});
server.listen(process.env.PORT);
""",
    }),
    # Socket.IO: rooms on one instance; clients use the websocket transport, as Vercel says.
    "sio": ("server.mjs", {
        "server.mjs": """
import http from 'node:http';
import { Server } from 'socket.io';
const server = http.createServer((req, res) => res.end('sio page'));
const io = new Server(server);
io.on('connection', (socket) => {
  socket.join('lobby');
  socket.on('chat', (msg) => io.to('lobby').emit('chat', msg));
});
server.listen(process.env.PORT);
""",
    }),
    # Hono with @hono/node-ws.
    "hono": ("server.mjs", {
        "server.mjs": """
import { Hono } from 'hono';
import { serve } from '@hono/node-server';
import { createNodeWebSocket } from '@hono/node-ws';
const app = new Hono();
const { injectWebSocket, upgradeWebSocket } = createNodeWebSocket({ app });
app.get('/', (c) => c.text('hono page'));
app.get('/ws', upgradeWebSocket((c) => ({
  onMessage(event, ws) { ws.send('hono:' + event.data + ':' + c.req.query('room')); },
})));
const server = serve({ fetch: app.fetch, port: Number(process.env.PORT), hostname: '127.0.0.1' });
injectWebSocket(server);
""",
    }),
    # Vercel's per-file functions: `export default server`, and @vercel/functions' upgradeWebSocket
    # from a Node handler and from a Web handler (as a Next.js route handler calls it).
    "fns": ("functions.mjs", {
        "api/server.mjs": """
import http from 'node:http';
import { WebSocketServer } from 'ws';
const server = http.createServer((req, res) => res.end('server page'));
const wss = new WebSocketServer({ server });
wss.on('connection', (ws) => ws.on('message', (m) => ws.send('server:' + m)));
export default server;
""",
        "api/node.mjs": """
import { upgradeWebSocket } from '@vercel/functions';
export default async function handler(req, res) {
  const response = await upgradeWebSocket((ws) => {
    ws.on('message', (m) => ws.send('node:' + m + ':' + req.query.room));
  });
  res.status(response.status).end();
}
""",
        "api/web.mjs": """
import { upgradeWebSocket, waitUntil } from '@vercel/functions';
export async function GET(request) {
  if (request.headers.get('upgrade') !== 'websocket') return new Response('web page');
  return upgradeWebSocket((ws) => {
    ws.on('message', (m) => ws.send('web:' + m + ':' + new URL(request.url).pathname));
  });
}
""",
        # Vercel's docs' Hono example: @hono/node-server's own upgradeWebSocket, `export default server`.
        "api/hono.mjs": """
import { serve, upgradeWebSocket } from '@hono/node-server';
import { Hono } from 'hono';
import { WebSocketServer } from 'ws';
const app = new Hono();
app.get('/api/hono', upgradeWebSocket(() => ({
  onMessage(event, ws) { ws.send('hono-fn:' + event.data); },
})));
const wss = new WebSocketServer({ noServer: true });
const server = serve({ fetch: app.fetch, websocket: { server: wss } });
export default server;
""",
        "functions.mjs": """
globalThis[Symbol.for('forkrail.functions')]([
  { file: 'api/server.mjs', paths: ['/api/server'], load: () => import('./api/server.mjs') },
  { file: 'api/hono.mjs', paths: ['/api/hono'], load: () => import('./api/hono.mjs') },
  { file: 'api/node.mjs', paths: ['/api/node'], load: () => import('./api/node.mjs') },
  { file: 'api/web.mjs', paths: ['/api/web'], load: () => import('./api/web.mjs') },
]);
""",
    }),
    # FastAPI on uvicorn, as Vercel's Python example.
    "fastapi": ("main.py", {
        "main.py": """
from fastapi import FastAPI, WebSocket, WebSocketDisconnect
app = FastAPI()
@app.get("/")
def page():
    return {"page": "fastapi"}
@app.websocket("/ws")
async def ws(websocket: WebSocket):
    await websocket.accept(subprotocol=(websocket.scope.get("subprotocols") or [None])[0])
    try:
        while True:
            text = await websocket.receive_text()
            await websocket.send_text("fastapi:" + text + ":" + websocket.headers.get("x-forwarded-for", ""))
    except WebSocketDisconnect:
        pass
""",
    }),
    # A Python function in api/.
    "pyfns": (".forkrail/functions.py", {
        "api/chat.py": """
from fastapi import FastAPI, WebSocket
app = FastAPI()
@app.websocket("/api/chat")
async def chat(websocket: WebSocket):
    await websocket.accept()
    text = await websocket.receive_text()
    await websocket.send_text("pyfn:" + text)
    await websocket.close(code=4000)
""",
    }),
}


class Local:
    def __init__(self, port, tunnel_port, node_modules, python, next_app=None):
        self.port = port
        self.visitor = "127.0.0.1"
        self.dir = tempfile.mkdtemp(prefix="forkrail-ws-frameworks-")
        deployments = {}
        if next_app:
            deployments["dplnext"] = {
                "project": "next", "function": "local", "qualifier": "1", "max_inflight": 10, "max_workers": 1, "idle_ms": 60000,
                "max_duration_s": 60, "memory_mb": 1024, "target": "production", "runtime": "nodejs24.x", "entry": "forkrail-server.mjs",
                "env": {"FORKRAIL_APP_DIR": next_app, "FORKRAIL_APP_ENTRY": "forkrail-server.mjs"},
            }
        for name, (entry, files) in APPS.items():
            app = os.path.join(self.dir, name)
            for path, source in files.items():
                os.makedirs(os.path.dirname(os.path.join(app, path)), exist_ok=True)
                with open(os.path.join(app, path), "w") as f:
                    f.write(source)
            if entry.endswith(".mjs"):
                os.symlink(node_modules, os.path.join(app, "node_modules"))
            env = {"FORKRAIL_APP_DIR": app, "FORKRAIL_APP_ENTRY": entry}
            if name == "pyfns":
                # As the packager writes it (crates/cli/src/python.rs).
                os.makedirs(os.path.join(app, ".forkrail"), exist_ok=True)
                with open(os.path.join(app, entry), "w") as f:
                    f.write('FUNCTIONS = [{"file": "api/chat.py", "paths": ["/api/chat"]}]\n')
            deployments[f"dpl{name}"] = {
                "project": name, "function": "local", "qualifier": "1", "max_inflight": 10, "max_workers": 1, "idle_ms": 60000,
                "max_duration_s": 60, "memory_mb": 1024, "target": "production",
                "runtime": "python3.12" if entry.endswith(".py") else "nodejs24.x", "entry": entry, "env": env,
            }
        routes = {"deployments": deployments, "hosts": {f"{d[3:]}.test": d for d in deployments}}
        with open(os.path.join(self.dir, "routes.json"), "w") as f:
            json.dump(routes, f)
        self.log = open(os.path.join(self.dir, "router.log"), "w")
        env = {
            **os.environ,
            "FORKRAIL_RUNTIME_BIN": os.path.join(ROOT, "target/debug/forkrail-runtime"),
            "FORKRAIL_PYTHON": python,
            "FORKRAIL_LISTEN": f"127.0.0.1:{port}",
            "FORKRAIL_TUNNEL_LISTEN": f"127.0.0.1:{tunnel_port}",
            "FORKRAIL_TUNNEL_ADDR": f"127.0.0.1:{tunnel_port}",
            "FORKRAIL_ROUTES": os.path.join(self.dir, "routes.json"),
            "FORKRAIL_STATIC_DIR": self.dir,
            "FORKRAIL_DEFAULT_POOL": "0",
            "FORKRAIL_BOTS": "0",
            "FORKRAIL_HOME_REGION": "us-east-1",
            "FORKRAIL_PAGES_DIR": os.path.join(self.dir, "pages"),
            "RUST_LOG": "info",
        }
        self.proc = subprocess.Popen([os.path.join(ROOT, "target/debug/forkrail-router")], env=env, stdout=self.log, stderr=subprocess.STDOUT, cwd=ROOT)
        for _ in range(100):
            try:
                socket.create_connection(("127.0.0.1", port), timeout=0.2).close()
                return
            except OSError:
                time.sleep(0.1)
        raise RuntimeError("router didn't start: see " + self.log.name)

    def stop(self, keep):
        self.proc.terminate()
        try:
            self.proc.wait(40)
        except subprocess.TimeoutExpired:
            self.proc.kill()
        if keep:
            print("kept", self.dir)
        else:
            shutil.rmtree(self.dir, ignore_errors=True)


def say(ws, text):
    ws.text(text)
    opcode, payload = ws.message()
    return payload.decode(errors="replace") if opcode == 1 else f"<{opcode}> {payload!r}"


def express(local, checks):
    ws = WS(local.port, "express.test", "/ws")
    checks.ok("express + ws: 101", ws.status == 101, f"{ws.status} {ws.body!r}")
    welcome = ws.message()[1].decode()
    checks.ok("express + ws: the visitor's address, as the app is told it", welcome == f"welcome {local.visitor}", welcome)
    checks.ok("express + ws: text both ways", say(ws, "hi") == "express:hi")
    big = os.urandom(300_000)
    ws.send(2, big)
    opcode, payload = ws.message()
    checks.ok("express + ws: a 300 KB binary message", opcode == 2 and payload == big, f"{opcode} {len(payload)}")
    ws.close(1000)
    code, _ = ws.closed_with()
    checks.ok("express + ws: a clean close", code == 1000, str(code))
    ws.end()
    status, _, body = http(local.port, "express.test", "/")
    checks.ok("express + ws: pages as before", status == 200 and body == b"express page", f"{status} {body!r}")


def sio_connect(local):
    ws = WS(local.port, "sio.test", "/socket.io/?EIO=4&transport=websocket")
    if ws.status != 101:
        return ws, None
    opened = ws.message()[1].decode()  # 0{"sid":...}
    ws.text("40")
    connected = ws.message()[1].decode()  # 40{"sid":...}
    return ws, (opened, connected)


def sio_next_event(ws):
    while True:
        text = ws.message()[1].decode()
        if text == "2":  # Engine.IO ping
            ws.text("3")
            continue
        return text


def socketio(local, checks):
    a, opened_a = sio_connect(local)
    b, opened_b = sio_connect(local)
    checks.ok("socket.io: both clients connect over the websocket transport", opened_a and opened_b and opened_a[0].startswith("0{") and opened_a[1].startswith("40"), f"{a.status} {opened_a} {opened_b}")
    a.text('42["chat","hello room"]')
    got_a, got_b = sio_next_event(a), sio_next_event(b)
    checks.ok("socket.io: a room's message reaches every client in it", got_a == got_b == '42["chat","hello room"]', f"{got_a} {got_b}")
    a.end()
    b.end()


def hono(local, checks):
    ws = WS(local.port, "hono.test", "/ws?room=7")
    checks.ok("hono: 101", ws.status == 101, f"{ws.status} {ws.body!r}")
    checks.ok("hono: text both ways, with the request's query", say(ws, "hey") == "hono:hey:7")
    ws.end()
    status, _, body = http(local.port, "hono.test", "/")
    checks.ok("hono: pages as before", status == 200 and body == b"hono page", f"{status} {body!r}")


def functions(local, checks):
    for path, want in (("/api/server", "server:x"), ("/api/hono", "hono-fn:x"), ("/api/node?room=3", "node:x:3"), ("/api/web", "web:x:/api/web")):
        ws = WS(local.port, "fns.test", path)
        got = say(ws, "x") if ws.status == 101 else f"{ws.status} {ws.body!r}"
        checks.ok(f"functions: {path} over a socket", got == want, got)
        ws.end()
    status, _, body = http(local.port, "fns.test", "/api/web")
    checks.ok("functions: the Web handler's page as before", status == 200 and body == b"web page", f"{status} {body!r}")
    status, _, body = http(local.port, "fns.test", "/api/server")
    checks.ok("functions: the exported server's page", status == 200 and body == b"server page", f"{status} {body!r}")


def fastapi(local, checks):
    ws = WS(local.port, "fastapi.test", "/ws", {"Sec-WebSocket-Protocol": "chat"})
    checks.ok("fastapi: 101 with the subprotocol", ws.status == 101 and ws.h("sec-websocket-protocol") == "chat", f"{ws.status} {ws.headers} {ws.body!r}")
    checks.ok("fastapi: text both ways, with the visitor's address", say(ws, "py") == f"fastapi:py:{local.visitor}")
    ws.close(1000)
    code, _ = ws.closed_with()
    checks.ok("fastapi: a clean close", code == 1000, str(code))
    ws.end()
    status, _, body = http(local.port, "fastapi.test", "/")
    checks.ok("fastapi: pages as before", status == 200 and json.loads(body) == {"page": "fastapi"}, f"{status} {body!r}")
    ws = WS(local.port, "pyfns.test", "/api/chat")
    got = say(ws, "a") if ws.status == 101 else f"{ws.status} {ws.body!r}"
    checks.ok("python function: over a socket", got == "pyfn:a", got)
    if ws.status == 101:
        code, _ = ws.closed_with()
        checks.ok("python function: its close 4000", code == 4000, str(code))
    ws.end()
    ws = WS(local.port, "pyfns.test", "/api/none")
    # The functions' server refuses it with 403; on an install the project's routes do first, with 404.
    checks.ok("python function: no function at the path refuses the upgrade", ws.status in (403, 404), f"{ws.status} {ws.body!r}")
    ws.end()


def nextjs(local, checks):
    ws = WS(local.port, "next.test", "/api/ws?room=5")
    got = say(ws, "hi") if ws.status == 101 else f"{ws.status} {ws.body!r}"
    checks.ok("next.js: a route handler's upgradeWebSocket()", got == "next:hi:5", got)
    if ws.status == 101:
        checks.ok("next.js: and again on the same socket", say(ws, "two") == "next:two:5")
    ws.end()
    status, _, body = http(local.port, "next.test", "/api/ws")
    checks.ok("next.js: the route's plain GET as before", status == 200 and body == b"ws route page", f"{status} {body!r}")
    status, _, body = http(local.port, "next.test", "/")
    checks.ok("next.js: pages as before", status == 200 and b"next home" in body, f"{status} {body[:200]!r}")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, default=28680)
    parser.add_argument("--tunnel-port", type=int, default=28643)
    parser.add_argument("--node-modules", default="/tmp/ws-frameworks/node_modules")
    parser.add_argument("--python", default="/tmp/ws-py/bin/python")
    parser.add_argument("--next-app")
    parser.add_argument("--keep", action="store_true")
    args = parser.parse_args()
    checks = Checks()
    local = Local(args.port, args.tunnel_port, args.node_modules, args.python, args.next_app)
    try:
        for run in (express, socketio, hono, functions, fastapi) + ((nextjs,) if args.next_app else ()):
            try:
                run(local, checks)
            except Exception as e:  # noqa: BLE001
                checks.ok(f"{run.__name__}: ran", False, repr(e))
    finally:
        local.stop(args.keep or checks.failed > 0)
    print(f"{checks.passed} passed, {checks.failed} failed")
    sys.exit(1 if checks.failed else 0)


if __name__ == "__main__":
    main()
