#!/usr/bin/env python3
"""Queues and workflows on a running install: that apps written for Vercel run as they are, what the
CLI shows of them, and what must never work.

    python3 tools/jobs-live.py write DIR      the test app (Next.js, @vercel/queue, workflow)
    python3 tools/jobs-live.py deploy DIR     deploys it as PREFIX + one and two, and a preview of one
    python3 tools/jobs-live.py check DIR      every check, one line each (--only a,b for some)
    python3 tools/jobs-live.py late DIR       17 minutes later: the long delay, the long sleep, and the
                                              message due while paused (says what isn't due yet)
    python3 tools/jobs-live.py forget DIR     deletes the projects, as the dashboard does, and looks for what's left

Two projects run the same app, so each can try to reach the other's messages and runs. --domain is
the install's apps domain (`example.com` for `my-app.example.com`), --prefix what the test projects'
names start with, --cli the forkrail command (`forkrail --aws`). Roles and deletes are asked of the
control function itself, with the AWS credentials the `aws` command finds. Only projects with the
prefix are ever changed or deleted. Needs Python 3.9, the aws CLI and no packages.
"""

import argparse
import concurrent.futures as cf
import hashlib
import http.client
import json
import os
import re
import secrets
import shlex
import ssl
import subprocess
import sys
import tempfile
import time

TLS = ssl.create_default_context()
BROWSER = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36"
ASKS = 16  # at once, of the app: more than its environments
LONG_S = 16 * 60  # past what SQS holds back, so EventBridge Scheduler keeps it
FLOW = "/.well-known/workflow/v1/flow"
SERVICE = "https://iad1.vercel-queue.com"
ASK_TOPIC = "__wkf_workflow_forkrail-dashboard"

KEYED = "if (req.headers.get('x-key') !== process.env.JOBS_KEY) return new Response('no', { status: 404 });"
APP = {
    "package.json": json.dumps(
        {
            "name": "jobs-live",
            "private": True,
            "scripts": {"build": "next build", "start": "next start"},
            "dependencies": {"@vercel/queue": "0.12.1", "next": "16.5.3", "react": "19.2.0", "react-dom": "19.2.0", "workflow": "5.13.2"},
        },
        indent=2,
    ),
    "next.config.mjs": "import { withWorkflow } from 'workflow/next';\nexport default withWorkflow({ env: { JOBS_KEY: '%KEY%' } });\n",
    "vercel.json": json.dumps(
        {
            # One request an environment: `seen` then reaches each of them (each remembers its own).
            "fluid": False,
            "functions": {
                "app/api/orders/route.js": {"experimentalTriggers": [{"type": "queue/v2beta", "topic": "orders*", "retryAfterSeconds": 1}]},
                "app/api/slow/route.js": {"experimentalTriggers": [{"type": "queue/v2beta", "topic": "slow", "retryAfterSeconds": 1, "maxConcurrency": 1}]},
                "app/api/fail/route.js": {"experimentalTriggers": [{"type": "queue/v2beta", "topic": "fail", "retryAfterSeconds": 1, "maxDeliveries": 2}]},
            },
        },
        indent=2,
    ),
    "app/layout.js": "export default function Layout({ children }) { return <html><body>{children}</body></html>; }\n",
    "app/page.js": "export default function Page() { return <p>jobs</p>; }\n",
    "lib/seen.js": """import { randomUUID } from 'node:crypto';
export const mine = (globalThis.__jobs ??= { env: randomUUID(), seen: [] });
export const note = (meta, payload, more) => mine.seen.push({ id: randomUUID(), topic: meta.topicName, group: meta.consumerGroup, count: meta.deliveryCount, message: meta.messageId, region: meta.region, expires: meta.expiresAt, bytes: JSON.stringify(payload).length, payload: JSON.stringify(payload).length > 2000 ? null : payload, at: Date.now(), ...more });
""",
    "app/api/orders/route.js": """import { handleCallback } from '@vercel/queue';
import { headers } from 'next/headers';
import { note } from '../../../lib/seen';
export const POST = handleCallback(async (payload, meta) => {
  const handle = (await headers()).get('ce-vqsreceipthandle');
  note(meta, payload, { handle });
  if (payload?.holdMs) await new Promise((r) => setTimeout(r, payload.holdMs));
  if (payload?.failTimes >= meta.deliveryCount) throw new Error('planned failure');
});
""",
    "app/api/slow/route.js": """import { handleCallback } from '@vercel/queue';
import { note } from '../../../lib/seen';
export const POST = handleCallback(async (payload, meta) => {
  const from = Date.now();
  await new Promise((r) => setTimeout(r, 300));
  note(meta, payload, { from });
});
""",
    "app/api/fail/route.js": """import { handleCallback } from '@vercel/queue';
import { note } from '../../../lib/seen';
export const POST = handleCallback(async (payload, meta) => {
  note(meta, payload);
  if (Date.now() < payload.until) throw new Error('failing until told otherwise');
});
""",
    "app/api/seen/route.js": """import { mine } from '../../../lib/seen';
export async function GET(req) {
  %KEYED%
  // Held a moment, so that asks at once reach every environment there is.
  await new Promise((r) => setTimeout(r, 400));
  return Response.json(mine);
}
""",
    "app/api/headers/route.js": "export async function GET(req) { return Response.json(Object.fromEntries(req.headers)); }\n",
    "app/api/send/route.js": """import { send, sendBatch } from '@vercel/queue';
export async function POST(req) {
  %KEYED%
  const b = await req.json();
  try {
    return Response.json(b.messages ? await sendBatch(b.topic, b.messages) : await send(b.topic, b.payload, b.options));
  } catch (e) {
    return Response.json({ error: String(e), name: e?.name }, { status: 500 });
  }
}
""",
    # What an app that means harm would do: any call of the queue service's address, by hand.
    "app/api/raw/route.js": """export async function POST(req) {
  %KEYED%
  const b = await req.json();
  const r = await fetch('%SERVICE%' + b.path, { method: b.method ?? 'POST', headers: { authorization: 'Bearer anything', ...b.headers }, body: b.body });
  return Response.json({ status: r.status, body: (await r.text()).slice(0, 4000) });
}
""",
    "app/api/flow/route.js": """import { start, getRun, resumeHook } from 'workflow/api';
import * as flows from '../../../workflows/flows';
export async function POST(req) {
  %KEYED%
  const b = await req.json();
  try {
    if (b.op === 'start') return Response.json({ run: (await start(flows[b.workflow], b.args)).runId });
    if (b.op === 'resume') return Response.json({ run: (await resumeHook(b.token, b.payload)).runId });
    const run = getRun(b.run);
    const status = await run.status;
    return Response.json({ status, value: status === 'completed' ? await run.returnValue : undefined });
  } catch (e) {
    return Response.json({ error: String(e), name: e?.name }, { status: 500 });
  }
}
""",
    "workflows/flows.js": """import { createHook, getStepMetadata, sleep } from 'workflow';
async function price(n) {
  'use step';
  if (getStepMetadata().attempt < 2) throw new Error('planned failure');
  return n * 2;
}
async function add(a, b) {
  'use step';
  return a + b;
}
export async function order(n) {
  'use workflow';
  const first = await price(n);
  await sleep('3s');
  const [x, y] = await Promise.all([add(first, 1), add(first, 2)]);
  return x + y;
}
export async function parked(token) {
  'use workflow';
  const got = await createHook({ token });
  return await add(got.n, 1);
}
export async function later(mark) {
  'use workflow';
  const from = Date.now();
  await sleep('16m');
  return { mark, from, to: Date.now() };
}
""",
}


class Checks:
    def __init__(self):
        self.passed, self.failed = 0, []

    def ok(self, name, good, detail=""):
        print(f"{'ok  ' if good else 'FAIL'} {name}{f' ({detail})' if detail else ''}", flush=True)
        if good:
            self.passed += 1
        else:
            self.failed.append(name)
        return good


class Live:
    def __init__(self, args):
        self.domain, self.prefix, self.words, self.aws_words = args.domain, args.prefix, shlex.split(args.cli), shlex.split(args.aws)
        self.one, self.two = f"{args.prefix}one", f"{args.prefix}two"
        self.dir = args.dir
        self.server = args.server
        self.key = open(os.path.join(self.dir, "key")).read().strip()
        self.state_file = os.path.join(self.dir, "state.json")
        self.state = json.load(open(self.state_file)) if os.path.exists(self.state_file) else {}
        self.kept = {}

    def save(self, **more):
        self.state.update(more)
        with open(self.state_file, "w") as f:
            json.dump(self.state, f)

    def host(self, name):
        return f"{name}.{self.domain}"

    def cli(self, *words, check=True, timeout=900):
        run = subprocess.run([*self.words, *words], capture_output=True, text=True, timeout=timeout)
        if check and run.returncode != 0:
            raise RuntimeError(f"forkrail {' '.join(words)}: {run.stdout[-600:]}{run.stderr[-600:]}")
        return run.returncode, run.stdout, run.stderr

    def aws(self, *words, check=True):
        # IAM's simulator answers only a few questions a second: the CLI waits and asks again.
        patient = {**os.environ, "AWS_RETRY_MODE": "standard", "AWS_MAX_ATTEMPTS": "10"}
        run = subprocess.run([*self.aws_words, *words, "--output", "json"], capture_output=True, text=True, timeout=120, env=patient)
        if check and run.returncode != 0:
            raise RuntimeError(f"aws {' '.join(words[:3])}: {run.stderr[-600:]}")
        return json.loads(run.stdout) if run.returncode == 0 and run.stdout.strip() else {"error": run.stderr.strip()}

    def region(self):
        """Where the `aws` command asks: AWS_REGION before the profile's own, as it goes itself
        (`aws configure get` reads the profile's alone)."""
        named = os.environ.get("AWS_REGION") or os.environ.get("AWS_DEFAULT_REGION")
        return named or subprocess.run([*self.aws_words, "configure", "get", "region"], capture_output=True, text=True).stdout.strip() or "us-east-1"

    def control(self, action, role="owner", **rest):
        """The control function's answer, as the dashboard asks it for `role`."""
        with tempfile.NamedTemporaryFile("w+", suffix=".json") as out, tempfile.NamedTemporaryFile("w", suffix=".json") as given:
            json.dump({"action": action, "role": role, "actor": "jobs-live", **rest}, given)
            given.flush()
            self.aws("lambda", "invoke", "--function-name", "forkrail-control", "--cli-binary-format", "raw-in-base64-out", "--payload", f"file://{given.name}", out.name)
            return json.loads(open(out.name).read())

    def http(self, host, path, method="GET", body=None, headers=None):
        conn = http.client.HTTPSConnection(host, timeout=60, context=TLS)
        try:
            conn.request(method, path, body=body, headers={"user-agent": BROWSER, **(headers or {})})
            r = conn.getresponse()
            return r.status, r.read()
        finally:
            conn.close()

    def app(self, name, path, body=None):
        """An ask of the app itself: its answer, read as JSON."""
        status, raw = self.http(self.host(name), path, "GET" if body is None else "POST", None if body is None else json.dumps(body), {"x-key": self.key, "content-type": "application/json"})
        try:
            return json.loads(raw)
        except ValueError:
            return {"status": status, "text": raw[:300].decode(errors="replace")}

    def send(self, topic, payload, name=None, **options):
        return self.app(name or self.one, "/api/send", {"topic": topic, "payload": payload, "options": options})

    def flow(self, op, name=None, **rest):
        return self.app(name or self.one, "/api/flow", {"op": op, **rest})

    def raw(self, path, name=None, **rest):
        return self.app(name or self.one, "/api/raw", {"path": path, **rest})

    def seen(self, mark, name=None):
        """The deliveries of the message marked so, oldest first. Each environment knows its own
        alone, so more asks at once than there are environments reach them all."""
        name = name or self.one
        with cf.ThreadPoolExecutor(ASKS) as pool:
            for answer in pool.map(lambda _: self.app(name, "/api/seen"), range(ASKS)):
                self.kept.update((d["id"], {**d, "project": name}) for d in answer.get("seen", []))
        return sorted((d for d in self.kept.values() if d["project"] == name and (d["payload"] or {}).get("mark") == mark), key=lambda d: d["at"])

    def ended(self, run, name=None, seconds=60):
        return eventually(lambda: (r := self.flow("status", name, run=run)).get("status") in ("completed", "failed", "cancelled") and r, seconds) or self.flow("status", name, run=run)


def eventually(what, seconds=20, every=0.7):
    until = time.time() + seconds
    while True:
        got = what()
        if got or time.time() > until:
            return got
        time.sleep(every)


def mark():
    return secrets.token_hex(5)


# ── the checks ────────────────────────────────────────────────────────────────────────────────


def long(live, checks):
    """Started first and looked at by `late`: what only EventBridge Scheduler can hold."""
    m = mark()
    sent = live.send("orders", {"mark": m}, delaySeconds=LONG_S)
    at = time.time()
    run = live.flow("start", workflow="later", args=[m]).get("run")
    live.save(long={"mark": m, "at": at, "run": run})
    checks.ok("long delay: a message for 16 minutes from now is taken", str(sent.get("messageId", "")).startswith("msg_"), str(sent)[:200])
    checks.ok("long sleep: a run that sleeps 16 minutes starts", bool(run))
    there = eventually(lambda: len(live.aws("scheduler", "list-schedules", "--group-name", "forkrail-queue").get("Schedules", [])) >= 2, 20)
    checks.ok("long: both wait as schedules of the queue's group", there)


def deliver(live, checks):
    m = mark()
    asked = time.time() * 1000
    sent = live.send("orders", {"mark": m})
    got = eventually(lambda: live.seen(m)) or []
    checks.ok("deliver: the app's send() reaches its consumer", len(got) == 1, str(sent)[:200])
    if got:
        d = got[0]
        checks.ok("deliver: with Vercel's metadata", d["message"] == sent.get("messageId") and d["count"] == 1 and d["topic"] == "orders" and bool(d["expires"]), json.dumps({k: d[k] for k in ("group", "region", "expires")}))
        print(f"     {(d['at'] - asked) / 1000:.2f} s from the ask to the consumer")
    checks.ok("deliver: the other project's consumer never sees it", not live.seen(m, live.two))
    waits = []
    for _ in range(5):
        m = mark()
        asked = time.time() * 1000
        live.send("orders", {"mark": m})
        got = eventually(lambda: live.seen(m))
        waits += [(d["at"] - asked) / 1000 for d in got or []]
    checks.ok("deliver: five more, each within 3 s", len(waits) == 5 and max(waits) < 3, " ".join(f"{w:.2f}" for w in sorted(waits)))


def options(live, checks):
    a, b, c, d = mark(), mark(), mark(), mark()
    at = time.time() * 1000
    live.send("orders", {"mark": a}, delaySeconds=4)
    live.send("orders", {"mark": b, "failTimes": 1})
    same = [live.send("orders", {"mark": c}, idempotencyKey=f"key-{c}") for _ in range(2)]
    batch = live.app(live.one, "/api/send", {"topic": "orders", "messages": [{"payload": {"mark": d, "n": i}} for i in range(3)]})
    whole = live.send("orders-big", {"mark": "big", "text": "x" * 300_000})
    got = eventually(lambda: live.seen(a), 15) or []
    checks.ok("options: a delay of 4 s holds a message back", len(got) == 1 and got[0]["at"] - at >= 3900, f"{(got[0]['at'] - at) / 1000:.2f} s" if got else "never came")
    got = eventually(lambda: len(live.seen(b)) >= 2 and live.seen(b), 15) or live.seen(b)
    checks.ok("options: a failed delivery comes again, with count 2", [g["count"] for g in got] == [1, 2], str([g["count"] for g in got]))
    checks.ok("options: an idempotency key sends once", same[0].get("messageId") and same[0] == same[1] and len(live.seen(c)) == 1, str(same)[:160])
    checks.ok("options: a batch of 3 arrives", isinstance(batch, list) and len(live.seen(d)) == 3, str(batch)[:160])
    big = eventually(lambda: live.seen(d) and [x for x in live.kept.values() if x["topic"] == "orders-big"], 15) or []
    checks.ok("options: a 300 KB message arrives whole", whole.get("messageId") in [x["message"] for x in big] and max(x["bytes"] for x in big) > 300_000, str(whole)[:120])


def turns(live, checks):
    m = mark()
    for i in range(6):
        live.send("slow", {"mark": m, "n": i})
    got = eventually(lambda: len(live.seen(m)) >= 6 and live.seen(m), 40) or live.seen(m)
    spans = sorted((g["from"], g["at"]) for g in got)
    over = [1 for (_, end), (start, _) in zip(spans, spans[1:]) if start < end - 20]
    checks.ok("maxConcurrency 1: all 6 delivered, never two at once", len(got) == 6 and not over, f"{len(got)} delivered, {len(over)} overlaps")


def gave_up(live, checks):
    m = mark()
    until = time.time() * 1000 + 14_000
    live.send("fail", {"mark": m, "until": until})
    got = eventually(lambda: len(live.seen(m)) >= 2 and live.seen(m), 12) or live.seen(m)
    listed = lambda: next((x for x in live.control("queues", "viewer", op="gave_up", project=live.one, topic="fail").get("result", {}).get("messages", []) if m in x.get("preview", "")), None)
    one = eventually(listed, 15)
    checks.ok("maxDeliveries 2: tried twice, then given up on and kept", [g["count"] for g in got] == [1, 2] and bool(one), str([g["count"] for g in got]))
    if not one:
        return
    out = eventually(lambda: one["ref"] in (o := live.cli("queues", "inspect", live.one, "fail")[1]) and o, 15) or ""
    checks.ok("cli: queues inspect shows the message, its consumer and why", one["ref"] in out and "2 tries" in out and "/api/fail" in out, out.strip().splitlines()[0][:140] if out else "nothing")
    out = eventually(lambda: re.search(r"^orders\S*\s", (o := live.cli("queues", "ls", live.one)[1]), re.M) and o, 15) or ""
    checks.ok("cli: queues ls shows the topics with their numbers", all(re.search(rf"^{t}\S*\s+\d+\s+\d+", out, re.M) for t in ("orders", "slow", "fail")), out.strip()[:80])
    for role in ("viewer", "developer"):
        r = live.control("queues", role, op="resend", project=live.one, topic="fail", refs=[one["ref"]])
        checks.ok(f"roles: a {role} can't send messages again", r.get("code") == "role", r.get("error", "")[:90])
    r = live.control("queues", "member", op="resend", project=live.two, topic="fail", refs=[one["ref"]])
    checks.ok("projects: another project can't send it again", (r.get("result") or {}).get("sent", 0) == 0, json.dumps(r)[:140])
    for ref in ("../../../" + live.one, one["ref"] + "/../x", ""):
        r = live.control("queues", "member", op="resend", project=live.two, topic="fail", refs=[ref])
        checks.ok(f"refs: {ref[:24]!r} is refused", not r.get("ok") or (r.get("result") or {}).get("sent", 0) == 0, r.get("error", "")[:80])
    time.sleep(max(0.0, until / 1000 - time.time() + 0.5))
    # Through control as a member asks it: control's own rights, not this computer's.
    r = live.control("queues", "member", op="resend", project=live.one, topic="fail", refs=[one["ref"]])
    checks.ok("send again: a member may, through control", (r.get("result") or {}).get("sent") == 1, json.dumps(r)[:140])
    again = eventually(lambda: len(live.seen(m)) >= 3 and live.seen(m), 12) or live.seen(m)
    checks.ok("send again: its consumer gets it, its tries reset", len(again) == 3 and again[-1]["count"] == 1, str([g["count"] for g in again]))
    checks.ok("send again: it's off the list", not listed())
    out = eventually(lambda: ", 0 waiting, 0 given up on" in (o := live.cli("queues", "inspect", live.one, "fail")[1]) and o, 15) or live.cli("queues", "inspect", live.one, "fail")[1]
    checks.ok("cli: queues inspect counts it as given up on no more", ", 0 waiting, 0 given up on" in out, out.strip().splitlines()[0][:140])


def private(live, checks):
    """What a visitor can do: nothing, however the route or the headers are spelled."""
    forged = {"ce-type": "com.vercel.queue.v2beta", "ce-specversion": "1.0", "ce-vqsqueuename": "orders", "ce-vqsconsumergroup": "x", "ce-vqsmessageid": "msg_forged", "ce-vqsreceipthandle": "x", "ce-vqsdeliverycount": "1", "x-forkrail-delivery": "x", "content-type": "application/json"}
    host = live.host(live.one)
    ways = [("POST", "/api/orders"), ("POST", "/api/orders/"), ("POST", "/api/orders?x=1"), ("POST", "//api/orders"), ("POST", "/api/%6frders"), ("POST", "/api/./orders"), ("POST", "/x/../api/orders"), ("GET", "/api/orders"), ("PUT", "/api/orders"), ("POST", "/api/fail"), ("POST", FLOW), ("GET", FLOW), ("POST", FLOW + "/")]
    got = [(way, live.http(host, way[1], way[0], json.dumps({"mark": "forged"}) if way[0] != "GET" else None, forged)[0]) for way in ways]
    # A redirect to the plain spelling is no way in either: the plain one is 404.
    bad = [f"{m} {p}: {s}" for (m, p), s in got if s not in (404, 308, 307, 400)]
    checks.ok(f"private: consumers' routes and the flow route are 404 to a visitor, {len(ways)} ways", not bad, "; ".join(bad) or " ".join(str(s) for _, s in got))
    up = live.http(host, "/api/orders", "GET", None, {**forged, "connection": "Upgrade", "upgrade": "websocket", "sec-websocket-version": "13", "sec-websocket-key": "dGhlIHNhbXBsZSBub25jZQ=="})[0]
    checks.ok("private: nor by a WebSocket upgrade", up == 404, str(up))
    checks.ok("private: no forged message reached a consumer", not live.seen("forged"))
    status, raw = live.http(host, "/api/headers", "GET", None, {**forged, "Ce-Vqs-Anything": "x", "ce_vqsmessageid": "x"})
    arrived = [k for k in json.loads(raw) if re.sub("[^a-z]", "", k).startswith("cevqs") or "delivery" in k] if status == 200 else [str(status)]
    checks.ok("private: a visitor's queue headers never reach the app", not arrived, str(arrived))


def isolation(live, checks):
    """What one project's own code can do to another's messages and runs, by hand: nothing."""
    m = mark()
    live.send("orders", {"mark": m, "holdMs": 9000})
    # Longer than it's held: a worker of one request at a time answers what it saw only after it.
    held = eventually(lambda: [g for g in live.seen(m) if g.get("handle")], 14) or []
    if checks.ok("isolation: a held message's receipt is known to the test", bool(held)):
        group, handle = held[0]["group"], held[0]["handle"]
        lease = lambda h, t="orders": f"/api/v3/topic/{t}/consumer/{group}/lease/{http_quote(h)}"
        r = live.raw(lease(handle), live.two, method="DELETE")
        checks.ok("isolation: another project can't acknowledge it", r.get("status") == 403, str(r)[:160])
        r = live.raw(lease(handle[:-4] + "AAAA"), method="DELETE")
        checks.ok("isolation: a changed receipt is refused", r.get("status") in (400, 403), str(r)[:160])
    ids = {n: live.state["deployments"][n] for n in ("one", "two", "preview")}
    say = lambda name, to: live.raw("/api/v3/topic/orders", name, headers={"vqs-deployment-id": to, "content-type": "application/json"}, body=json.dumps({"mark": "crossed"}))
    r = say(live.two, ids["one"])
    checks.ok("isolation: another project can't send to a deployment", r.get("status", 0) >= 400, str(r)[:160])
    preview = f"{live.one}-{ids['preview']}"
    r = say(preview, ids["one"])
    checks.ok("isolation: a preview can't send to production's", r.get("status", 0) >= 400, str(r)[:160])
    run = live.flow("start", workflow="parked", args=[f"tok-{m}"]).get("run", "")
    eventually(lambda: live.flow("status", run=run).get("status") == "running", 10)
    for who, name in (("another project", live.two), ("a preview", preview)):
        r = live.flow("status", name, run=run)
        checks.ok(f"isolation: {who} can't read a run", "error" in r, str(r)[:140])
        r = live.flow("resume", name, token=f"tok-{m}", payload={"n": 1})
        checks.ok(f"isolation: nor resume its hook", "error" in r, str(r)[:140])
        store = lambda call, body: live.raw(f"/forkrail/v1/workflow/{call}", name, headers={"content-type": "application/json"}, body=json.dumps(body))
        reached = []
        for pk in (f"run/{run}", f"{live.one}/production/run/{run}", f"../../{live.one}/production/run/{run}", f"../production/run/{run}"):
            r = store("query", {"pk": pk, "limit": 10})
            if r.get("status") == 200 and json.loads(r["body"]).get("items"):
                reached.append(pk)
        checks.ok("isolation: nor its items by hand", not reached, str(reached))
        store("finish", {"run": run})
        live.raw(f"/api/v3/topic/{ASK_TOPIC}", name, headers={"content-type": "application/json"}, body=json.dumps({"forkrail": "cancel", "runId": run}))
    time.sleep(3)
    checks.ok("isolation: the run still waits after all of it", live.flow("status", run=run).get("status") == "running")
    kept = live.aws("dynamodb", "get-item", "--table-name", "forkrail-workflows", "--key", json.dumps({"pk": {"S": f"{live.one}/waiting"}, "sk": {"S": run}}))
    checks.ok("isolation: and is still on its project's list, which keeps its deployment", bool(kept.get("Item")))
    checks.ok("isolation: nothing crossed over", not live.seen("crossed"))
    r = live.flow("resume", token=f"tok-{m}", payload={"n": 41})
    done = live.ended(run)
    checks.ok("hook: its own project resumes it", done.get("status") == "completed" and done.get("value") == 42, str(done)[:140])


def http_quote(text):
    from urllib.parse import quote

    return quote(text, safe="")


def runs(live, checks):
    started = time.time()
    run = live.flow("start", workflow="order", args=[10]).get("run", "")
    done = live.ended(run)
    checks.ok("run: steps, a retry, a sleep and two at once give the right answer", done.get("status") == "completed" and done.get("value") == 43, f"{str(done)[:120]}, {time.time() - started:.1f} s")
    out = eventually(lambda: "Completed" in (o := live.cli("workflows", "inspect", live.one, run, check=False)[1]) and o, 15) or ""
    checks.ok("cli: workflows inspect shows its steps, the retry and the sleep", "step price" in out and "2 tries" in out and "sleep" in out and out.count("step add") == 2, out.strip().splitlines()[0][:120] if out else "nothing")
    parked = live.flow("start", workflow="parked", args=[f"cancel-{mark()}"]).get("run", "")
    out = eventually(lambda: re.search(rf"^{parked}\s+parked\s+Waiting", (o := live.cli("workflows", "ls", live.one)[1]), re.M) and o, 20) or ""
    checks.ok("cli: workflows ls shows a run waiting on its hook, and the completed one", parked in out and run in out, out.strip().splitlines()[0][:120] if out else "nothing")
    dpl, dpl2 = live.state["deployments"]["one"], live.state["deployments"]["two"]
    for role in ("viewer", "developer"):
        got = [live.control("workflows", role, op=op, project=live.one, run=parked, deployment=dpl).get("code") for op in ("cancel", "rerun")]
        checks.ok(f"roles: a {role} can't cancel or run again", got == ["role", "role"], str(got))
    r = live.control("workflows", "member", op="cancel", project=live.two, run=parked, deployment=dpl)
    checks.ok("projects: a run can't be asked for through another project", not r.get("ok"), r.get("error", "")[:90])
    live.control("workflows", "member", op="cancel", project=live.two, run=parked, deployment=dpl2)
    time.sleep(3)
    checks.ok("projects: nor by another project's own deployment", live.flow("status", run=parked).get("status") == "running")
    r = live.control("workflows", "member", op="cancel", project=live.one, run=parked, deployment=dpl)
    checks.ok("cancel: a member may, through control, and the run ends", r.get("ok") and live.ended(parked, seconds=20).get("status") == "cancelled", str(r)[:120])
    ended = lambda: set(re.findall(r"^(wrun_\w+)\s+order\s+Completed", live.cli("workflows", "ls", live.one, "--workflow", "order")[1], re.M))
    before = eventually(lambda: run in (e := ended()) and e, 10) or set()
    live.cli("workflows", "rerun", live.one, run)
    new = eventually(lambda: ended() - before, 40) or set()
    checks.ok("cli: workflows rerun starts a new run, with the same answer", len(new) == 1 and live.flow("status", run=next(iter(new))).get("value") == 43, str(new))


def paused(live, checks):
    m = mark()
    live.send("orders", {"mark": m}, delaySeconds=12)
    live.cli("spend", "pause", live.one)
    try:
        stopped = eventually(lambda: live.http(live.host(live.one), "/")[0] == 503, 20)
        time.sleep(14)
        checks.ok("budget: a paused project is served and sent nothing", bool(stopped))
    finally:
        live.cli("spend", "resume", live.one)
    eventually(lambda: live.http(live.host(live.one), "/")[0] == 200, 20)
    checks.ok("budget: a message due meanwhile wasn't delivered", not live.seen(m))
    live.save(paused={"mark": m, "at": time.time()})


def rights(live, checks):
    """What each of the install's roles may do with the queue and its stores, by IAM's own simulator."""
    who = live.aws("sts", "get-caller-identity")
    account = who["Account"]
    region = live.region()
    queue, bucket = f"arn:aws:sqs:{region}:{account}:forkrail-queue", f"arn:aws:s3:::forkrail-queue-{account}-{region}"
    table = lambda name: f"arn:aws:dynamodb:{region}:{account}:table/{name}"
    ctx = lambda **kv: json.dumps([{"ContextKeyName": k.replace("_", ":", 1), "ContextKeyValues": [v], "ContextKeyType": "string"} for k, v in {"aws_RequestedRegion": region, **kv}.items()])

    def may(role, action, resource, **kv):
        got = live.aws("iam", "simulate-principal-policy", "--policy-source-arn", f"arn:aws:iam::{account}:role/{role}", "--action-names", action, "--resource-arns", resource, "--context-entries", ctx(**kv))
        return got["EvaluationResults"][0]["EvalDecision"] == "allowed"

    there = {r["RoleName"] for r in live.aws("iam", "list-roles", "--query", "Roles[?starts_with(RoleName, `forkrail-`)].{RoleName: RoleName}")}
    print("     roles:", ", ".join(sorted(there)))
    router = next(r for r in sorted(there) if r in ("forkrail-router", "forkrail-test"))
    scheduler = f"arn:aws:iam::{account}:role/forkrail-queue-scheduler"
    group = f"arn:aws:scheduler:{region}:{account}:schedule"
    asks = [
        (router, "sqs:ReceiveMessage", queue, {}, True),
        (router, "s3:PutObject", f"{bucket}/queue/x/y", {}, True),
        (router, "s3:PutObject", f"{bucket}/elsewhere/x", {}, False),
        (router, "s3:DeleteObject", f"{bucket}/queue/x/y", {}, False),
        (router, "sqs:PurgeQueue", queue, {}, False),
        (router, "dynamodb:Query", table("forkrail-workflows"), {}, True),
        (router, "dynamodb:Scan", table("forkrail-workflows"), {}, False),
        (router, "dynamodb:DeleteTable", table("forkrail-workflows"), {}, False),
        (router, "scheduler:CreateSchedule", f"{group}/forkrail-queue/x", {}, True),
        (router, "scheduler:CreateSchedule", f"{group}/default/x", {}, False),
        (router, "iam:PassRole", scheduler, {"iam_PassedToService": "scheduler.amazonaws.com"}, True),
        (router, "iam:PassRole", scheduler, {"iam_PassedToService": "lambda.amazonaws.com"}, False),
        (router, "iam:PassRole", f"arn:aws:iam::{account}:role/forkrail-control", {"iam_PassedToService": "scheduler.amazonaws.com"}, False),
        ("forkrail-control", "sqs:SendMessage", queue, {}, True),
        ("forkrail-control", "sqs:ReceiveMessage", queue, {}, False),
        ("forkrail-control", "s3:DeleteObject", f"{bucket}/queue/x/gave-up/y/z", {}, True),
        ("forkrail-control", "s3:DeleteObject", f"{bucket}/queue/x/y", {}, False),
        ("forkrail-control", "s3:ListBucket", bucket, {"s3_prefix": "queue/x/gave-up/"}, True),
        ("forkrail-control", "s3:ListBucket", bucket, {"s3_prefix": "queue/x/"}, False),
        ("forkrail-control", "dynamodb:BatchWriteItem", table("forkrail-workflows"), {}, True),
        ("forkrail-queue-scheduler", "sqs:SendMessage", queue, {}, True),
        ("forkrail-queue-scheduler", "sqs:ReceiveMessage", queue, {}, False),
        ("forkrail-queue-scheduler", "sqs:SendMessage", f"arn:aws:sqs:{region}:{account}:forkrail-schedules", {}, False),
    ]
    others = {"forkrail-worker", "forkrail-builder", "forkrail-dashboard", "forkrail-screenshot", "forkrail-notify"}
    # The image optimizer's role is one a region, named after it.
    for role in sorted(r for r in there if r in others or r.startswith("forkrail-image")):
        for action, resource in (("sqs:SendMessage", queue), ("sqs:ReceiveMessage", queue), ("s3:GetObject", f"{bucket}/queue/x/y"), ("dynamodb:Query", table("forkrail-workflows")), ("dynamodb:GetItem", table("forkrail-workflows")), ("scheduler:CreateSchedule", f"{group}/forkrail-queue/x")):
            asks.append((role, action, resource, {}, False))
    with cf.ThreadPoolExecutor(3) as pool:
        got = list(pool.map(lambda a: may(a[0], a[1], a[2], **a[3]), asks))
    wrong = [f"{r} {a} {res.split(':')[-1]} {kv or ''}: {'may' if g else 'may not'}" for (r, a, res, kv, want), g in zip(asks, got) if g != want]
    checks.ok(f"rights: {len(asks)} questions of IAM's simulator answered as meant", not wrong, "; ".join(wrong))
    # Beyond a role's own rights, the queue and the bucket name who may come in at all.
    for what, words in (("queue", ("sqs", "get-queue-attributes", "--queue-url", f"https://sqs.{region}.amazonaws.com/{account}/forkrail-queue", "--attribute-names", "Policy")), ("bucket", ("s3api", "get-bucket-policy", "--bucket", bucket.split(":::")[1]))):
        got = live.aws(*words)
        policy = json.loads((got.get("Attributes") or got)["Policy"])
        checks.ok(f"rights: the {what}'s own policy refuses everyone else", any(s["Effect"] == "Deny" and "forkrail-control" in json.dumps(s.get("Condition", {})) for s in policy["Statement"]))


CHECKS = {f.__name__: f for f in (long, deliver, options, turns, gave_up, private, isolation, runs, paused, rights)}


SERVER = "the install is a server of one's own: leaves out what asks AWS itself"
AWS_ALONE = {"rights"}


def run_checks(live, names):
    checks = Checks()
    for name in names:
        started = time.time()
        print(f"── {name}", flush=True)
        try:
            CHECKS[name](live, checks)
        except Exception as e:  # noqa: BLE001 (one check's failure isn't the others')
            checks.ok(f"{name}: ran to its end", False, f"{type(e).__name__}: {str(e)[:300]}")
        print(f"     {time.time() - started:.0f} s", flush=True)
    return result(checks)


def result(checks):
    print(f"\n{checks.passed} passed, {len(checks.failed)} failed" + "".join(f"\n  {f}" for f in checks.failed))
    return 1 if checks.failed else 0


def late(live):
    checks = Checks()
    long = live.state["long"]
    due = [("the long ones", long["at"] + LONG_S + 25)] + ([("the paused one", live.state["paused"]["at"] + 900 + 20)] if "paused" in live.state else [])
    early = [f"{what}: {at - time.time():.0f} s to go" for what, at in due if at > time.time()]
    if early:
        print("; ".join(early))
        return 2
    done = live.ended(long["run"], seconds=40)
    value = done.get("value") or {}
    slept = (value.get("to", 0) - value.get("from", 0)) / 1000
    checks.ok("long sleep: the run woke by itself and ended", done.get("status") == "completed" and LONG_S - 1 <= slept < LONG_S + 10, f"slept {slept:.0f} s, {str(done)[:100]}")
    # Its environment may be gone by now, with what it remembers: the project's own numbers then say it.
    got = live.seen(long["mark"])
    if got:
        checks.ok("long delay: the message came when due", LONG_S - 2 <= got[0]["at"] / 1000 - long["at"] < LONG_S + 10, f"{got[0]['at'] / 1000 - long['at']:.0f} s")
    else:
        checks.ok("long delay: the message came when due", False, "not in any environment's memory: look at `forkrail queues inspect`")
    left = live.aws("scheduler", "list-schedules", "--group-name", "forkrail-queue").get("Schedules", [])
    checks.ok("long: the schedules are gone once used", not left, f"{len(left)} left")
    if "paused" in live.state:
        checks.ok("budget: resumed, the message that was due while paused came", bool(live.seen(live.state["paused"]["mark"])))
    return result(checks)


def forget(live):
    """Deletes both projects through control, as the dashboard does, with runs that wait, runs that
    ended and a message given up on: control's rights must be enough, and nothing may be left."""
    checks = Checks()
    region = live.region()
    bucket = f"forkrail-queue-{live.aws('sts', 'get-caller-identity')['Account']}-{region}"

    def left(name):
        items = live.aws("dynamodb", "scan", "--table-name", "forkrail-workflows", "--filter-expression", "begins_with(pk, :p)", "--expression-attribute-values", json.dumps({":p": {"S": f"{name}/"}}), "--projection-expression", "pk, sk").get("Items", [])
        kept = live.aws("s3api", "list-objects-v2", "--bucket", bucket, "--prefix", f"queue/{name}/gave-up/").get("Contents", [])
        return len(items), len(kept)

    for name in (live.one, live.two):
        live.flow("start", name, workflow="parked", args=[f"left-{mark()}"])
        live.flow("start", name, workflow="order", args=[1])
        live.send("fail", {"mark": "left", "until": time.time() * 1000 + 3_600_000}, name)
    ready = eventually(lambda: all(min(left(n)) > 0 for n in (live.one, live.two)), 30)
    checks.ok("delete: both projects have runs and a message given up on", ready, f"{left(live.one)} and {left(live.two)} items")
    time.sleep(6)
    other = left(live.two)
    r = live.control("project_delete", "owner", project=live.one)
    checks.ok("delete: control deletes the first", r.get("ok"), str(r)[:200])
    checks.ok("delete: none of its runs or messages are left", left(live.one) == (0, 0), str(left(live.one)))
    checks.ok("delete: the other project's are untouched", left(live.two) == other, f"{other} before, {left(live.two)} after")
    r = live.control("project_delete", "owner", project=live.two)
    checks.ok("delete: the second goes too", r.get("ok") and left(live.two) == (0, 0), f"{str(r)[:120]} {left(live.two)}")
    time.sleep(5)
    checks.ok("delete: and nothing comes back", left(live.one) == left(live.two) == (0, 0))
    return result(checks)


def write(folder):
    key = secrets.token_hex(16)
    for path, text in APP.items():
        path = os.path.join(folder, "app", path)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w") as f:
            f.write(text.replace("%KEYED%", KEYED).replace("%KEY%", key).replace("%SERVICE%", SERVICE))
    with open(os.path.join(folder, "key"), "w") as f:
        f.write(key)


def deploy(live):
    app = os.path.join(live.dir, "app")
    jobs = {"one": (live.one, "--prod"), "two": (live.two, "--prod")}
    ids = {}
    with cf.ThreadPoolExecutor(2) as pool:
        for name, run in [(n, pool.submit(live.cli, "deploy", app, "--project", *words)) for n, words in jobs.items()]:
            ids[name] = deployment_of(run.result()[1], jobs[name][0])
    # A preview needs its project first, and is open to this script.
    live.cli("protection", "set", live.one, "--scope", "off")
    ids["preview"] = deployment_of(live.cli("deploy", app, "--project", live.one)[1], live.one)
    if live.server:
        # `seen` asks every copy of the app only where each takes a few requests; a server's takes them all.
        for name in (live.one, live.two):
            live.cli("project", name, "--copies", "1")
    live.save(deployments=ids)
    print(json.dumps(ids))
    return 0


def deployment_of(out, project):
    found = re.search(rf"{re.escape(project)}-([a-z0-9]+)\.", out)
    if not found:
        raise RuntimeError(f"no deployment address in: {out[-400:]}")
    return found.group(1)


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("what", choices=["write", "deploy", "check", "late", "forget"])
    p.add_argument("dir")
    p.add_argument("--domain", default="")
    p.add_argument("--prefix", default="jobs-")
    p.add_argument("--cli", default="forkrail --aws")
    p.add_argument("--aws", default="aws")
    p.add_argument("--only", default="")
    p.add_argument("--server", action="store_true", help=SERVER)
    args = p.parse_args()
    if args.server and args.aws == "aws":
        # Else what looks into the install would ask whichever AWS account this computer is signed in to.
        p.error("--server needs --aws too: a command that runs the AWS CLI with the server's own store as its AWS_ENDPOINT_URL")
    if args.what == "write":
        return write(args.dir)
    if not args.domain:
        p.error("--domain is the install's apps domain")
    live = Live(args)
    if args.what == "check":
        only = [n for n in args.only.split(",") if n]
        return run_checks(live, [n for n in CHECKS if (not only or n in only) and not (args.server and n in AWS_ALONE)])
    return {"deploy": deploy, "late": late, "forget": forget}[args.what](live)


if __name__ == "__main__":
    sys.exit(main())
