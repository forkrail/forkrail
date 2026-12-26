#!/usr/bin/env python3
"""Do apps that use Vercel Queues (`@vercel/queue`) work on forkrail unchanged? End-to-end, on a
local router with workers as local processes (the runtime and its Node shim, as on Lambda) and the
queue kept in the router's memory (`FORKRAIL_QUEUE=memory`):

- two projects (`alpha`, `beta`), each its own deployment of one Node app using the published
  package as an app would (`send`, `sendBatch`, `handleCallback`), with consumers set the way the
  build sets them from `vercel.json`;
- checks: a message reaches its consumer with Vercel's metadata; a delay holds it back; a failure
  is delivered again with the next count; maxDeliveries gives up; maxConcurrency is kept; an
  idempotency key sends once; a batch; a body too big for the line; consumer routes are private;
  a visitor's forged queue headers never reach the app; one project can't use another's receipt
  handle; and another project's consumers never see a project's messages.

Usage (after `cargo build -p forkrail-router -p forkrail-runtime`):
    python3 tools/queue-check.py [--port 28580] [--tunnel-port 28543] [--keep]
Needs node and npm (installs @vercel/queue once into a temporary folder). Exit status 0 when every
check passed. Prints one line per check.
"""

import argparse
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PACKAGE = "@vercel/queue@0.12.1"
BASE = "forkrail.test"

APP = r"""
import http from 'node:http';
import { Readable } from 'node:stream';
import { send, sendBatch, handleCallback } from '@vercel/queue';

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const seen = [];
let running = 0, maxRunning = 0, lastHandle = null;
const note = (payload, meta) => seen.push({ topic: meta.topicName, group: meta.consumerGroup, payload, deliveryCount: meta.deliveryCount, messageId: meta.messageId, at: Date.now(), region: meta.region, expiresAt: meta.expiresAt });
const consumer = handleCallback(async (payload, meta) => {
  note(payload, meta);
  if (payload && payload.failTimes && meta.deliveryCount <= payload.failTimes) throw new Error('planned failure');
});
const slow = handleCallback(async (payload, meta) => {
  running++; maxRunning = Math.max(maxRunning, running);
  await sleep(250);
  running--;
  note(payload, meta);
});
const fail = handleCallback(async (payload, meta) => { note(payload, meta); throw new Error('always'); });
const toRequest = (req) => new Request('http://' + req.headers.host + req.url, {
  method: req.method, headers: req.headers,
  body: req.method === 'GET' || req.method === 'HEAD' ? undefined : Readable.toWeb(req), duplex: 'half',
});
const text = async (req) => { let b = ''; for await (const c of req) b += c; return b; };
http.createServer(async (req, res) => {
  const json = (status, value) => { res.writeHead(status, { 'content-type': 'application/json' }); res.end(JSON.stringify(value)); };
  const reply = async (response) => { res.writeHead(response.status, Object.fromEntries(response.headers)); res.end(Buffer.from(await response.arrayBuffer())); };
  const p = new URL(req.url, 'http://x').pathname;
  try {
    if (p === '/api/consumer') { lastHandle = req.headers['ce-vqsreceipthandle'] ?? lastHandle; return reply(await consumer(toRequest(req))); }
    if (p === '/api/slow') return reply(await slow(toRequest(req)));
    if (p === '/api/fail') return reply(await fail(toRequest(req)));
    if (p === '/send') { const b = JSON.parse(await text(req)); return json(200, await send(b.topic, b.payload, b.options)); }
    if (p === '/batch') { const b = JSON.parse(await text(req)); return json(200, await sendBatch(b.topic, b.messages)); }
    if (p === '/seen') return json(200, { seen, maxRunning, lastHandle });
    if (p === '/headers') return json(200, req.headers);
    if (p === '/ack') {
      const b = JSON.parse(await text(req));
      const r = await fetch(`https://iad1.vercel-queue.com/api/v3/topic/${encodeURIComponent(b.topic)}/consumer/${b.group}/lease/${encodeURIComponent(b.handle)}`, { method: 'DELETE', headers: { authorization: 'Bearer anything' } });
      return json(200, { status: r.status, body: await r.text() });
    }
    if (p === '/receive') {
      const r = await fetch('https://iad1.vercel-queue.com/api/v3/topic/orders/consumer/mine', { method: 'POST', headers: { authorization: 'Bearer anything' } });
      return json(200, { status: r.status, body: await r.text() });
    }
    json(404, { error: 'no such page' });
  } catch (e) {
    json(500, { error: String(e), name: e?.name });
  }
}).listen(Number(process.env.PORT), '127.0.0.1');
"""

CONSUMERS = [
    {"path": "/api/consumer", "group": "api_Sconsumer", "topic": "orders", "file": "api/consumer.mjs", "retry_after_s": 1},
    {"path": "/api/consumer", "group": "api_Sconsumer", "topic": "big", "file": "api/consumer.mjs"},
    {"path": "/api/slow", "group": "api_Sslow", "topic": "slow", "file": "api/slow.mjs", "max_concurrency": 1, "retry_after_s": 1},
    {"path": "/api/fail", "group": "api_Sfail", "topic": "fail", "file": "api/fail.mjs", "retry_after_s": 1, "max_deliveries": 2},
]


class Checks:
    def __init__(self):
        self.failed = 0

    def ok(self, name, passed, detail=""):
        print(("PASS " if passed else "FAIL ") + name + ("" if passed or not detail else f": {detail}"))
        self.failed += 0 if passed else 1


def http(port, host, method, path, body=None, headers=None, timeout=30):
    import http.client

    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        conn.putrequest(method, path, skip_host=True, skip_accept_encoding=True)
        conn.putheader("Host", host)
        for k, v in (headers or {}).items():
            conn.putheader(k, v)
        data = None if body is None else json.dumps(body).encode()
        if data is not None:
            conn.putheader("Content-Type", "application/json")
            conn.putheader("Content-Length", str(len(data)))
        conn.endheaders(data)
        r = conn.getresponse()
        raw = r.read()
        try:
            return r.status, json.loads(raw)
        except ValueError:
            return r.status, raw.decode(errors="replace")
    finally:
        conn.close()


def install_package(folder):
    subprocess.run(["npm", "install", "--no-audit", "--no-fund", "--silent", "--prefix", folder, PACKAGE], check=True)
    return os.path.join(folder, "node_modules")


class Local:
    def __init__(self, port, tunnel_port, modules):
        self.port = port
        self.dir = tempfile.mkdtemp(prefix="forkrail-queues-")
        deployments, hosts = {}, {}
        for project in ("alpha", "beta"):
            app = os.path.join(self.dir, project)
            os.makedirs(app)
            with open(os.path.join(app, "server.mjs"), "w") as f:
                f.write(APP)
            os.symlink(modules, os.path.join(app, "node_modules"))
            dpl = f"dpl{project}"
            deployments[dpl] = {
                "project": project,
                "function": "local",
                "qualifier": "1",
                "max_inflight": 50,
                "max_workers": 1,
                "idle_ms": 120000,
                "max_duration_s": 30,
                "memory_mb": 1024,
                "target": "production",
                "runtime": "nodejs24.x",
                "entry": "server.mjs",
                "queues": CONSUMERS,
                # As the build sets them (`system_env.rs`).
                "env": {"FORKRAIL_APP_DIR": app, "FORKRAIL_APP_ENTRY": "server.mjs", "VERCEL_DEPLOYMENT_ID": dpl, "VERCEL_ENV": "production", "VERCEL_REGION": "iad1"},
            }
            hosts[f"{project}.{BASE}"] = dpl
            hosts[f"{project}-{dpl}.{BASE}"] = dpl
        with open(os.path.join(self.dir, "routes.json"), "w") as f:
            json.dump({"deployments": deployments, "hosts": hosts}, f)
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
            "FORKRAIL_BASE_DOMAIN": BASE,
            "FORKRAIL_PAGES_DIR": os.path.join(self.dir, "pages"),
            "FORKRAIL_QUEUE": "memory",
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

    def call(self, project, method, path, body=None, headers=None):
        return http(self.port, f"{project}.{BASE}", method, path, body, headers)

    def seen(self, project):
        return self.call(project, "GET", "/seen")[1]

    def wait_for(self, project, test, timeout=20):
        deadline = time.time() + timeout
        while time.time() < deadline:
            got = self.seen(project)
            if test(got):
                return got
            time.sleep(0.2)
        return self.seen(project)

    def stop(self, keep):
        self.proc.terminate()
        try:
            self.proc.wait(5)
        except subprocess.TimeoutExpired:
            self.proc.kill()
        if keep:
            print("kept", self.dir)
        else:
            shutil.rmtree(self.dir, ignore_errors=True)


def of(got, topic, key=None, value=None):
    return [s for s in got["seen"] if s["topic"] == topic and (key is None or (s["payload"] or {}).get(key) == value)]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=28580)
    ap.add_argument("--tunnel-port", type=int, default=28543)
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()
    packages = tempfile.mkdtemp(prefix="forkrail-queue-package-")
    modules = install_package(packages)
    local = Local(args.port, args.tunnel_port, modules)
    checks = Checks()
    try:
        # One message, as an app sends it.
        status, sent = local.call("alpha", "POST", "/send", {"topic": "orders", "payload": {"order": 1}})
        checks.ok("send: the app's send() gets a message id", status == 200 and str(sent.get("messageId", "")).startswith("msg_"), f"{status} {sent}")
        got = local.wait_for("alpha", lambda g: of(g, "orders", "order", 1))
        first = of(got, "orders", "order", 1)
        checks.ok("delivery: the consumer gets the message", len(first) == 1, json.dumps(got)[:300])
        if first:
            m = first[0]
            checks.ok(
                "delivery: with Vercel's metadata (id, count, group, region, expiry)",
                m["messageId"] == sent.get("messageId") and m["deliveryCount"] == 1 and m["group"] == "api_Sconsumer" and m["region"] == "iad1" and m["expiresAt"],
                json.dumps(m),
            )
        checks.ok("isolation: the other project's consumer never sees it", not of(local.seen("beta"), "orders"), json.dumps(local.seen("beta"))[:300])

        # A delay.
        started = time.time()
        local.call("alpha", "POST", "/send", {"topic": "orders", "payload": {"order": 2}, "options": {"delaySeconds": 2}})
        got = local.wait_for("alpha", lambda g: of(g, "orders", "order", 2))
        delayed = of(got, "orders", "order", 2)
        checks.ok("delay: held back for its delay", delayed and delayed[0]["at"] / 1000 - started >= 1.9, json.dumps(delayed))

        # A failure goes again, with the next count.
        local.call("alpha", "POST", "/send", {"topic": "orders", "payload": {"order": 3, "failTimes": 1}})
        got = local.wait_for("alpha", lambda g: len(of(g, "orders", "order", 3)) >= 2)
        tries = of(got, "orders", "order", 3)
        checks.ok("retry: a failed delivery goes again with deliveryCount 2", [t["deliveryCount"] for t in tries] == [1, 2], json.dumps(tries))
        if len(tries) == 2:
            gap = (tries[1]["at"] - tries[0]["at"]) / 1000
            checks.ok("retry: after the consumer's retryAfterSeconds (1 s)", 0.9 <= gap <= 4, f"{gap:.2f} s")

        # maxDeliveries.
        local.call("alpha", "POST", "/send", {"topic": "fail", "payload": {"n": 1}})
        time.sleep(5)
        fails = of(local.seen("alpha"), "fail")
        checks.ok("maxDeliveries: 2 deliveries, then it's given up", [f["deliveryCount"] for f in fails] == [1, 2], json.dumps(fails))

        # maxConcurrency.
        for i in range(6):
            local.call("alpha", "POST", "/send", {"topic": "slow", "payload": {"i": i}})
        got = local.wait_for("alpha", lambda g: len(of(g, "slow")) >= 6, timeout=30)
        checks.ok("maxConcurrency 1: all 6 delivered, never two at once", len(of(got, "slow")) == 6 and got["maxRunning"] == 1, f"{len(of(got, 'slow'))} delivered, at most {got['maxRunning']} at once")

        # Idempotency.
        a = local.call("alpha", "POST", "/send", {"topic": "orders", "payload": {"order": 4}, "options": {"idempotencyKey": "k-4"}})[1]
        b = local.call("alpha", "POST", "/send", {"topic": "orders", "payload": {"order": 4}, "options": {"idempotencyKey": "k-4"}})[1]
        time.sleep(1.5)
        checks.ok("idempotency: the same key gets the same id and one delivery", a.get("messageId") and a == b and len(of(local.seen("alpha"), "orders", "order", 4)) == 1, f"{a} {b}")

        # A batch.
        status, results = local.call("alpha", "POST", "/batch", {"topic": "orders", "messages": [{"payload": {"order": 10 + i}} for i in range(3)]})
        got = local.wait_for("alpha", lambda g: all(of(g, "orders", "order", 10 + i) for i in range(3)))
        checks.ok("batch: sendBatch's 3 messages are sent and delivered", status == 200 and len(results) == 3 and all(r.get("status") == "sent" for r in results) and all(of(got, "orders", "order", 10 + i) for i in range(3)), f"{status} {results}")

        # A body too big for the line.
        big = "x" * (300 * 1024)
        local.call("alpha", "POST", "/send", {"topic": "big", "payload": {"big": big}})
        got = local.wait_for("alpha", lambda g: of(g, "big"))
        checks.ok("a 300 KB message arrives whole", of(got, "big") and of(got, "big")[0]["payload"]["big"] == big)

        # Consumer routes are private.
        status, _ = local.call("alpha", "POST", "/api/consumer", {"x": 1}, {"ce-type": "com.vercel.queue.v2beta", "ce-vqsqueuename": "orders", "ce-vqsconsumergroup": "api_Sconsumer", "ce-vqsmessageid": "msg_forged"})
        checks.ok("private: a visitor's request to a consumer route is 404", status == 404, str(status))
        status, _ = local.call("alpha", "POST", "/api/consumer/", {"x": 1})
        checks.ok("private: with a trailing slash too", status == 404, str(status))
        status, headers = local.call("alpha", "GET", "/headers", None, {"ce-vqsreceipthandle": "forged", "ce-vqsdeliverycount": "9", "x-forkrail-delivery": "forged"})
        forged = [k for k in headers if k.startswith("ce-vqs") or k == "x-forkrail-delivery"] if isinstance(headers, dict) else ["?"]
        checks.ok("visitors' queue headers never reach the app", status == 200 and not forged, str(forged))
        status, _ = http(args.port, f"alpha.{BASE}", "GET", "/seen", None, {"x-forkrail-delivery": "anything"})
        checks.ok("the loopback-only delivery token means nothing on the tester's port", status == 200, str(status))

        # Another project's receipt handle.
        handle = local.seen("alpha")["lastHandle"]
        _, tried = local.call("beta", "POST", "/ack", {"topic": "orders", "group": "api_Sconsumer", "handle": handle})
        checks.ok("isolation: beta can't acknowledge alpha's message", handle and tried.get("status") == 403, json.dumps(tried))
        _, tampered = local.call("alpha", "POST", "/ack", {"topic": "orders", "group": "api_Sconsumer", "handle": (handle or "x")[:-3] + "AAA"})
        checks.ok("a changed receipt handle is refused", tampered.get("status") == 400, json.dumps(tampered))
        _, polled = local.call("alpha", "POST", "/receive")
        checks.ok("poll mode: answered plainly as not available yet", polled.get("status") == 501 and "poll mode" in polled.get("body", ""), json.dumps(polled)[:200])

        checks.ok("isolation: beta's consumers got nothing at all", not local.seen("beta")["seen"], json.dumps(local.seen("beta"))[:300])
        import re

        with open(local.log.name) as f:
            lines = [re.sub(r"\x1b\[[0-9;]*m", "", l) for l in f]
        deliveries = [l for l in lines if ' request ' in l and 'entry="queue"' in l]
        checks.ok("deliveries are in the access log with entry queue, topic and count", deliveries and all("queue_topic=" in l and "queue_delivery=" in l for l in deliveries), f"{len(deliveries)} lines")
        events = [l for l in lines if l.rstrip().endswith(" queue") or ' queue\n' in l or 'event=' in l]
        gave_up = [l for l in events if 'event="gave_up"' in l or "event=gave_up" in l]
        checks.ok("the message given up on is recorded, once, for its consumer", len(gave_up) == 1 and "api_Sfail" in gave_up[0], "".join(gave_up)[:300])
        done = [l for l in events if 'event="done"' in l or "event=done" in l]
        checks.ok("finished deliveries are recorded as done", len(done) >= 6, f"{len(done)} done")
    finally:
        local.stop(args.keep)
        shutil.rmtree(packages, ignore_errors=True)
    print("all passed" if not checks.failed else f"{checks.failed} failed")
    sys.exit(1 if checks.failed else 0)


if __name__ == "__main__":
    main()
