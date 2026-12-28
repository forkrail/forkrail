#!/usr/bin/env python3
"""Drains on a running install: what arrives, how soon and signed how, and what must never go.

    python3 tools/drains-live.py write DIR      the two test apps, one folder each
    python3 tools/drains-live.py deploy DIR     deploys them to production, as PREFIX + name
    python3 tools/drains-live.py check DIR      every check, one line each (--only a,b for some)
    python3 tools/drains-live.py remove         deletes the test projects, and their drains with them

`app` is drained; `sink` is the endpoint, itself an app of the install with no drain: it keeps what
it's sent for `check` to read, under a key made by `write`. --domain is the install's apps domain
(`example.com` for `my-app.example.com`), --prefix what the test projects' names start with, --cli
the forkrail command (`forkrail --aws`). Roles, addresses and changes are asked of the control
function itself, with the AWS credentials the `aws` command finds. Only projects with the prefix
are ever changed or deleted. Needs Python 3.9, the aws CLI and no packages.
"""

import argparse
import base64
import concurrent.futures as cf
import gzip
import hashlib
import hmac
import http.client
import json
import os
import secrets
import shlex
import ssl
import subprocess
import sys
import tempfile
import time

TLS = ssl.create_default_context()
BROWSER = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36"
# What the task asks: requests and page views within about a second, builds within 7.
LOGS_S, BUILDS_S = 2.0, 7.0
ASKS = 16  # at once, of the sink: more than its environments
# Every way in to a private address that a URL can spell.
INSIDE = [
    "https://10.0.0.5/in", "https://127.0.0.1/in", "https://169.254.169.254/latest/meta-data/", "https://172.16.0.1/in", "https://192.168.1.1/in",
    "https://100.64.0.1/in", "https://0.0.0.0/in", "https://198.18.0.1/in", "https://[::1]/in", "https://[fd00:ec2::254]/latest/", "https://[fe80::1]/in",
    "https://[::ffff:169.254.169.254]/in", "https://[64:ff9b::a9fe:a9fe]/in", "https://[2002:a9fe:a9fe::1]/in", "https://localhost/in", "https://metadata.internal/in",
    "https://user:pass@example.com/in", "http://example.com/in",
]
# Public names that answer private addresses: saved, since only a look-up tells, and never dialed.
NAMES_INSIDE = ["https://169.254.169.254.nip.io/latest/meta-data/", "https://10.0.0.1.nip.io/in", "https://127.0.0.1.nip.io/in"]

APP = """import http from 'node:http';
http.createServer((req, res) => {
  const url = new URL(req.url, 'http://app');
  if (url.pathname === '/error') { console.error('error: ' + url.searchParams.get('m')); res.statusCode = 500; return res.end('failed'); }
  if (url.pathname === '/print') console.log('printed ' + url.searchParams.get('m'));
  res.end('app');
}).listen(process.env.PORT);
"""
APP_CONFIG = {
    "redirects": [{"source": "/old", "destination": "/print", "permanent": False}],
    # The last one: a project with rewrites of its own has no catch-all to its server but its own.
    "rewrites": [{"source": "/elsewhere", "destination": "https://example.com/"}, {"source": "/(.*)", "destination": "/server.mjs"}],
}
SINK = """import http from 'node:http';
import { randomUUID } from 'node:crypto';
const KEY = '%s', ENV = randomUUID();
const got = [];
http.createServer(async (req, res) => {
  const url = new URL(req.url, 'http://sink');
  const parts = url.pathname.split('/').slice(1);
  const chunks = [];
  for await (const c of req) chunks.push(c);
  const end = (status, body = '', headers = {}) => { res.writeHead(status, headers); res.end(body); };
  if (parts[0] === 'seen') {
    if (req.headers['x-key'] !== KEY) return end(404);
    // Held a moment, so that asks at once reach every environment there is.
    await new Promise((done) => setTimeout(done, 400));
    return end(200, JSON.stringify({ env: ENV, got: got.filter((g) => g.name === parts[1]) }), { 'content-type': 'application/json' });
  }
  if (req.method !== 'POST') return end(404);
  if (parts[0] === 'in' || parts[0] === 'fail' || parts[0] === 'hop') got.push({ id: randomUUID(), name: parts[1], at: Date.now(), headers: req.headers, body: Buffer.concat(chunks).toString('base64') });
  while (got.length > 2000) got.shift();
  if (parts[0] === 'fail') return end(Number(parts[2] ?? 500), 'no, thanks');
  if (parts[0] === 'hop') return end(307, '', { location: 'https://' + req.headers.host + '/in/hopped' });
  end(parts[0] === 'in' ? 200 : 404);
}).listen(process.env.PORT);
"""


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
        self.app, self.sink = f"{args.prefix}app", f"{args.prefix}sink"
        self.app_host, self.sink_host = f"{self.app}.{args.domain}", f"{self.sink}.{args.domain}"
        self.dir, self.key, self.known, self.kept = getattr(args, "dir", None), None, {}, {}
        self.envs = set()
        self.since = time.time() * 1000 - 5000  # what an earlier run was sent isn't this one's
        if self.dir and os.path.exists(os.path.join(self.dir, "key")):
            self.key = open(os.path.join(self.dir, "key")).read().strip()

    def cli(self, *words, stdin=None, check=True, timeout=900):
        run = subprocess.run([*self.words, *words], capture_output=True, text=True, input=stdin, timeout=timeout)
        if check and run.returncode != 0:
            raise RuntimeError(f"forkrail {' '.join(words)}: {run.stdout[-600:]}{run.stderr[-600:]}")
        return run.returncode, run.stdout, run.stderr

    def aws(self, *words, check=True):
        run = subprocess.run([*self.aws_words, *words, "--output", "json"], capture_output=True, text=True, timeout=120)
        if check and run.returncode != 0:
            raise RuntimeError(f"aws {' '.join(words[:3])}: {run.stderr[-600:]}")
        return json.loads(run.stdout) if run.returncode == 0 and run.stdout.strip() else {"error": run.stderr.strip()}

    def control(self, op, project=None, role="owner", **rest):
        """The control function's answer to a drains op, as the dashboard asks it for `role`."""
        ask = {"action": "drains", "op": op, "project": project or self.app, "role": role, "actor": "drains-live", **rest}
        with tempfile.NamedTemporaryFile("w+", suffix=".json") as out, tempfile.NamedTemporaryFile("w", suffix=".json") as given:
            json.dump(ask, given)
            given.flush()
            self.aws("lambda", "invoke", "--function-name", "forkrail-control", "--cli-binary-format", "raw-in-base64-out", "--payload", f"file://{given.name}", out.name)
            return json.loads(open(out.name).read())

    def add(self, name, url=None, role="owner", project=None, **rest):
        """A new drain through control; its id, secret and how its first test went."""
        ask = {"type": "log", "format": "json", "gzip": True, "headers": [], **rest}
        got = self.control("create", project, role, name=name, url=url or f"https://{self.sink_host}/in/{name}", **ask)
        if got.get("ok"):
            drain = got["result"]["drain"]
            self.known[name] = {"id": drain["id"], "secret": got["result"]["secret"], "drain": drain}
        return got

    def tested(self, name, test=None, seconds=35):
        drain = self.known[name]["id"]
        test = test or self.control("test", id=drain)["result"]["test"]
        return eventually(lambda: (r := self.control("tested", id=drain, test=test).get("result", {})) and not r.get("pending") and r, seconds) or {"pending": True}

    def drop(self, *names):
        for name in names:
            if name in self.known:
                self.control("delete", id=self.known.pop(name)["id"])

    def http(self, host, path, method="GET", body=None, headers=None):
        conn = http.client.HTTPSConnection(host, timeout=60, context=TLS)
        try:
            conn.request(method, path, body=body, headers={"user-agent": BROWSER, **(headers or {})})
            r = conn.getresponse()
            return r.status, r.read()
        finally:
            conn.close()

    def seen(self, name):
        """What the sink was sent for `name`, in order: each delivery with its body, records and
        arrival. It remembers in memory, so each of its environments knows its own alone. Each takes
        one request at a time (`fluid: false`), so more asks at once than deliveries ever come at
        once reach them all."""
        with cf.ThreadPoolExecutor(ASKS) as pool:
            answers = list(pool.map(lambda _: self.http(self.sink_host, f"/seen/{name}", headers={"x-key": self.key}), range(ASKS)))
        for status, body in answers:
            if status != 200:
                raise RuntimeError(f"the sink answered {status}")
            answer = json.loads(body)
            self.envs.add(answer["env"])
            self.kept.update((d["id"], d) for d in answer["got"])
        out = []
        for d in sorted((d for d in self.kept.values() if d["name"] == name and d["at"] > self.since), key=lambda d: d["at"]):
            raw = base64.b64decode(d["body"])
            plain = gzip.decompress(raw) if d["headers"].get("content-encoding") == "gzip" else raw
            text = plain.decode()
            records = json.loads(text) if text.startswith("[") else [json.loads(line) for line in text.splitlines() if line]
            out.append({**d, "raw": raw, "plain": plain, "records": records})
        return out

    def records(self, name):
        return [{**r, "_at": d["at"]} for d in self.seen(name) for r in d["records"]]


def eventually(what, seconds=20, every=0.5):
    until = time.time() + seconds
    while True:
        got = what()
        if got or time.time() > until:
            return got
        time.sleep(every)


def late(records):
    """How long after they happened records arrived, in seconds: the middle one and the last."""
    waits = sorted((r["_at"] - r["timestamp"]) / 1000 for r in records)
    return (waits[len(waits) // 2], waits[-1]) if waits else (999.0, 999.0)


# ── the checks ────────────────────────────────────────────────────────────────────────────────


def logs(live, checks):
    # As a person adds one, header value from stdin; the secret is printed once.
    _, out, err = live.cli("drains", "add", live.app, "logs", f"https://{live.sink_host}/in/logs", "--headers-stdin", stdin="X-Api-Key: h3ader-v4lue\n")
    secret = out.strip()
    checks.ok("cli: add prints the signing secret alone on stdout", len(secret) >= 16 and " " not in secret and "\n" not in secret, f"{len(secret)} characters")
    checks.ok("cli: add's test record was delivered", "Test record delivered" in err, err.strip().splitlines()[-1])
    drain = next(d for d in live.control("list")["result"]["drains"] if d["name"] == "logs")
    live.known["logs"] = {"id": drain["id"], "secret": secret, "drain": drain}
    mark = secrets.token_hex(4)
    # Six requests of each kind, spread so that they fall in several batches.
    for i in range(6):
        live.http(live.app_host, f"/print?m={mark}-{i}&token=hide-me")
        live.http(live.app_host, f"/error?m={mark}-{i}")
        time.sleep(0.7)
    live.http(live.app_host, "/old")
    live.http(live.app_host, "/elsewhere")

    def mine():
        rs = live.records("logs")
        lines = [r for r in rs if mark in r["message"] and r.get("type") in ("stdout", "stderr")]
        reqs = [r for r in rs if "proxy" in r]
        return (lines, reqs, rs) if len(lines) >= 12 and {"redirect", "external"} <= {r["source"] for r in reqs} else None

    lines, reqs, rs = eventually(mine, 20) or ([], [], live.records("logs"))
    checks.ok("logs: each printed line arrived once", len(lines) == 12 and len({r["id"] for r in lines}) == 12, f"{len(lines)} of 12")
    checks.ok("logs: requests, redirects and rewrites arrived, by source", {"lambda", "redirect", "external"} <= {r["source"] for r in reqs}, str(sorted({r["source"] for r in rs})))
    mid, last = late(lines + reqs)
    checks.ok(f"logs: within {LOGS_S:g} s of happening", mid <= LOGS_S, f"middle {mid:.2f} s, slowest {last:.2f} s, of {len(lines + reqs)}")
    checks.ok("logs: a line carries its request's id", {r.get("requestId") for r in lines} <= {r["requestId"] for r in reqs} and all(r.get("requestId") for r in lines))
    checks.ok("logs: an error is one", all(r["level"] == "error" for r in lines if r["message"].startswith("error:")) and any(r["proxy"]["statusCode"] == 500 for r in reqs))
    checks.ok("logs: a query's token is masked", "hide-me" not in json.dumps(reqs) and f"m={mark}-0" in json.dumps(reqs))
    checks.ok("logs: only this project's", {r["projectId"] for r in rs} == {live.app}, str({r["projectId"] for r in rs}))
    signed(live, checks, "logs", secret)
    checks.ok("logs: the custom header goes with each", all(d["headers"].get("x-api-key") == "h3ader-v4lue" for d in live.seen("logs")))


def signed(live, checks, name, secret):
    deliveries = live.seen(name)
    def good(d):
        want = hmac.new(secret.encode(), d["plain"], hashlib.sha1).hexdigest()
        return hmac.compare_digest(want, d["headers"].get("x-vercel-signature", ""))
    checks.ok(f"{name}: every payload's x-vercel-signature is its body's, with the secret", bool(deliveries) and all(map(good, deliveries)), f"{len(deliveries)} payloads")
    checks.ok(f"{name}: another secret's signature doesn't match", not any(hmac.new(b"another secret 123", d["plain"], hashlib.sha1).hexdigest() == d["headers"].get("x-vercel-signature") for d in deliveries))


def firewall(live, checks):
    if "drains-blocked" not in live.cli("firewall", "show", live.app)[1]:
        live.cli("firewall", "rule", "add", live.app, "--name", "drains-blocked", "--if", "path eq /blocked", "--then", "deny")
        live.cli("firewall", "publish", live.app)
    eventually(lambda: live.http(live.app_host, "/blocked")[0] == 403)
    got = eventually(lambda: [r for r in live.records("logs") if r["source"] == "firewall"], 10) or []
    checks.ok("firewall: a refused request arrives as the firewall's", bool(got) and got[-1]["proxy"].get("wafAction") == "deny", json.dumps(got[-1].get("proxy", {}))[:160] if got else "none")


def analytics(live, checks):
    live.cli("project", live.app, "--analytics", "on")
    got = live.add("views", type="analytics", format="ndjson", gzip=False)
    if not checks.ok("analytics: a drain of page views is added", got.get("ok"), str(got.get("error", ""))):
        return
    mark = secrets.token_hex(4)
    time.sleep(3)
    for i in range(5):
        view = {"o": f"https://{live.app_host}/page-{mark}-{i}?utm_source=live", "sv": "0.1.3", "sdkn": "@vercel/analytics/next", "ts": int(time.time() * 1000), "r": "https://news.example.com/x"}
        status, _ = live.http(live.app_host, "/_vercel/insights/view", "POST", json.dumps(view), {"content-type": "text/plain"})
        time.sleep(0.7)
    event = {"o": f"https://{live.app_host}/page-{mark}", "ts": int(time.time() * 1000), "en": f"Signup {mark}", "ed": {"plan": "x"}}
    live.http(live.app_host, "/_vercel/insights/event", "POST", json.dumps(event), {"content-type": "text/plain"})
    rs = eventually(lambda: (r := [x for x in live.records("views") if mark in json.dumps(x)]) and len(r) >= 6 and r, 15) or [x for x in live.records("views") if mark in json.dumps(x)]
    checks.ok("analytics: 5 page views and an event arrived", [r["eventType"] for r in rs].count("pageview") == 5 and [r["eventType"] for r in rs].count("event") == 1, f"beacon {status}, {len(rs)} records")
    mid, last = late(rs)
    checks.ok(f"analytics: within {LOGS_S:g} s", mid <= LOGS_S, f"middle {mid:.2f} s, slowest {last:.2f} s")
    checks.ok("analytics: Vercel's shape", all(r["schema"] == "vercel.analytics.v2" and r["origin"] == f"https://{live.app_host}" and r["projectId"] == live.app for r in rs))
    checks.ok("analytics: no logs in it, and no page views in the logs drain", all("schema" in r for r in live.records("views")) and not any("schema" in r for r in live.records("logs")))
    signed(live, checks, "views", live.known["views"]["secret"])
    live.drop("views")


def builds(live, checks):
    live.add("builds", sources=["build"], environments=["production"])
    live.add("previews", sources=["build"], environments=["preview"])
    # A lease is taken within a few seconds of the first drain that takes builds.
    time.sleep(8)
    live.cli("deploy", os.path.join(live.dir, "app"), "--project", live.app, "--prod")
    time.sleep(9)
    rs = [r for r in live.records("builds") if not r["id"].startswith("test-")]
    mid, last = late(rs)
    checks.ok("builds: the build's lines arrived", len(rs) >= 3 and all(r["source"] == "build" and r["environment"] == "production" for r in rs), f"{len(rs)} lines")
    checks.ok("builds: each once", len({r["id"] for r in rs}) == len(rs))
    checks.ok(f"builds: within {BUILDS_S:g} s", last <= BUILDS_S, f"middle {mid:.2f} s, slowest {last:.2f} s")
    checks.ok("builds: none for a drain of previews alone", not [r for r in live.records("previews") if not r["id"].startswith("test-")])
    live.drop("builds", "previews")


def inside(live, checks):
    refused = {url: live.add("inside", url) for url in INSIDE}
    checks.ok(f"addresses: control saves none of {len(INSIDE)} private or unsafe URLs", not any(r.get("ok") for r in refused.values()), str([u for u, r in refused.items() if r.get("ok")]))
    live.drop("inside")
    for i, url in enumerate(NAMES_INSIDE):
        got = live.add(f"name{i}", url)
        if not got.get("ok"):
            checks.ok(f"addresses: {url} refused on save", True)
            continue
        t = live.tested(f"name{i}", got["result"]["drain"]["test"]["id"])
        checks.ok(f"addresses: {url.split('/')[2]} is never dialed", t.get("ok") is False and "no public address" in str(t.get("error")), str(t.get("error")))
        live.drop(f"name{i}")
    got = live.add("hop", f"https://{live.sink_host}/hop/hop")
    t = live.tested("hop", got["result"]["drain"]["test"]["id"])
    checks.ok("addresses: a redirect isn't followed", t.get("status") == 307 and not live.seen("hopped"), str(t.get("status")))
    live.drop("hop")


def roles(live, checks):
    drain = live.known["logs"]["id"]
    for role in ("viewer", "developer"):
        asks = [live.add("mine", role=role), live.control("update", role=role, id=drain, paused=True), live.control("test", role=role, id=drain), live.control("delete", role=role, id=drain)]
        checks.ok(f"roles: a {role} adds, changes, tests and deletes none", all(a.get("code") == "role" for a in asks), str([a.get("error", "")[:60] for a in asks if a.get("code") != "role"]))
        checks.ok(f"roles: a {role} sees them", live.control("list", role=role).get("ok"))
    shown = json.dumps(live.control("list", role="viewer"))
    checks.ok("roles: a list holds no secret and no header value", live.known["logs"]["secret"] not in shown and "h3ader-v4lue" not in shown and "x-api-key" in shown)
    # The dashboard's own project (it runs as forkrail's role) is an owner's to drain. The address
    # is one control refuses anyway, so nothing is made whichever way this goes.
    got = live.control("create", "forkrail-web", "member", name="x", type="log", url="https://10.0.0.5/in", format="json")
    checks.ok("roles: a member can't drain the dashboard's own project", got.get("code") == "role", got.get("error", "")[:90])
    moved = live.control("update", role="member", id=drain, url="https://elsewhere.example.com/in/logs")
    checks.ok("headers: a drain can't take its hidden values to another host", not moved.get("ok") and "give them again" in moved.get("error", ""), moved.get("error", "")[:110])
    same = live.control("update", role="member", id=drain, url=f"https://{live.sink_host}/in/logs?again=1")
    checks.ok("headers: on the same host it keeps them", same.get("ok"), same.get("error", ""))
    other = live.control("test", f"{live.prefix}sink", id=drain)
    checks.ok("projects: another project can't use this one's drain", not other.get("ok"), other.get("error", "")[:80])


def failing(live, checks):
    got = live.add("fails", f"https://{live.sink_host}/fail/fails/401")
    t = live.tested("fails", got["result"]["drain"]["test"]["id"])
    checks.ok("failing: a test says what the endpoint answered", t.get("ok") is False and t.get("status") == 401, str(t))
    started = time.time()
    served = [live.http(live.app_host, f"/print?m=still-{i}") for i in range(5)]
    checks.ok("failing: its project goes on being served, and its other drain sent to", all(s == 200 for s, _ in served) and eventually(lambda: "still-4" in json.dumps(live.records("logs")), 10), f"{time.time() - started:.1f} s")
    live.drop("fails")


def paused(live, checks):
    drain = live.known["logs"]["id"]
    live.control("update", id=drain, paused=True)
    time.sleep(4)
    live.http(live.app_host, "/print?m=while-paused")
    time.sleep(4)
    checks.ok("pause: a paused drain is sent nothing", "while-paused" not in json.dumps(live.records("logs")))
    live.control("update", id=drain, paused=False)
    time.sleep(3)
    live.http(live.app_host, "/print?m=after-pause")
    checks.ok("pause: resumed, it's sent what comes", eventually(lambda: "after-pause" in json.dumps(live.records("logs")), 10))
    live.cli("spend", "pause", live.app)
    try:
        stopped = eventually(lambda: live.http(live.app_host, "/print?m=over-budget")[0] == 503)
        time.sleep(4)
        before = len(live.seen("logs"))
        for _ in range(5):
            live.http(live.app_host, "/print?m=over-budget")
        t = live.tested("logs")
        time.sleep(3)
        checks.ok("budget: a project paused by its budget sends nothing", stopped and len(live.seen("logs")) == before, f"{len(live.seen('logs')) - before} payloads while paused")
        checks.ok("budget: its test says so", t.get("ok") is False and "paused" in str(t.get("error")), str(t.get("error")))
    finally:
        live.cli("spend", "resume", live.app)
    checks.ok("budget: resumed, it sends again", eventually(lambda: live.http(live.app_host, "/print?m=back-again")[0] == 200 and "back-again" in json.dumps(live.records("logs")), 20))


def rights(live, checks):
    """Who may open a drain's secret, by IAM's own simulator and the key's policy."""
    account = live.aws("sts", "get-caller-identity")["Account"]
    region = subprocess.run([*live.aws_words, "configure", "get", "region"], capture_output=True, text=True).stdout.strip() or "us-east-1"
    key = live.aws("kms", "describe-key", "--key-id", "alias/forkrail-install")["KeyMetadata"]["Arn"]
    def may(role, action, context):
        entries = [{"ContextKeyName": "kms:ResourceAliases", "ContextKeyValues": ["alias/forkrail-install"], "ContextKeyType": "stringList"}, {"ContextKeyName": "aws:RequestedRegion", "ContextKeyValues": [region], "ContextKeyType": "string"}]
        entries += [{"ContextKeyName": f"kms:EncryptionContext:{k}", "ContextKeyValues": [v], "ContextKeyType": "string"} for k, v in context.items()]
        got = live.aws("iam", "simulate-principal-policy", "--policy-source-arn", f"arn:aws:iam::{account}:role/{role}", "--action-names", action, "--resource-arns", key, "--context-entries", json.dumps(entries))
        return got["EvaluationResults"][0]["EvalDecision"] == "allowed"
    drain, other = {"forkrail": "drain-secret", "drain": "drn_0123456789abcdef", "part": "secret"}, {"forkrail": "something-else"}
    roles_there = {r["RoleName"] for r in live.aws("iam", "list-roles", "--query", "Roles[?starts_with(RoleName, `forkrail-`)].{RoleName: RoleName}")}
    print("     roles:", ", ".join(sorted(roles_there)))
    checks.ok("rights: control seals", may("forkrail-control", "kms:Encrypt", drain))
    checks.ok("rights: control can't open", not may("forkrail-control", "kms:Decrypt", drain))
    checks.ok("rights: control seals nothing else with the key through this right", not may("forkrail-control", "kms:Encrypt", other))
    router = next(r for r in sorted(roles_there) if r in ("forkrail-router", "forkrail-test"))
    checks.ok(f"rights: the routers ({router}) open", may(router, "kms:Decrypt", drain))
    checks.ok("rights: the routers open nothing else through this right", not may(router, "kms:Decrypt", other))
    for role in sorted(roles_there & {"forkrail-worker", "forkrail-builder", "forkrail-dashboard", "forkrail-screenshot", "forkrail-image", "forkrail-notify"}):
        checks.ok(f"rights: {role} can't open", not may(role, "kms:Decrypt", drain))


def told(live, checks):
    """What the Drains page and `drains ls` show, and that nothing secret is written down."""
    _, out, _ = live.cli("drains", "ls", live.app)
    checks.ok("cli: ls shows the drain", "logs" in out and live.known["logs"]["id"] in out and "h3ader" not in out, out.strip().splitlines()[-1][:120])
    code, _, err = live.cli("drains", "add", live.app, "bad", "https://169.254.169.254/", check=False)
    checks.ok("cli: an inside address is refused with a reason", code != 0 and "private" in err, err.strip()[-90:])
    five = [live.add(f"more{i}") for i in range(5)]
    checks.ok("limit: five drains a project, not six", [bool(a.get("ok")) for a in five] == [True] * 4 + [False], five[-1].get("error", "")[:80])
    live.drop(*[f"more{i}" for i in range(5)])


CHECKS = {f.__name__: f for f in (logs, firewall, analytics, builds, inside, roles, failing, paused, rights, told)}


def check(live, only):
    checks = Checks()
    for drain in live.control("list")["result"]["drains"]:
        live.control("delete", id=drain["id"])
    # The other checks look at what `logs` made.
    for name in ["logs", *[n for n in CHECKS if n != "logs" and (not only or n in only)]]:
        started = time.time()
        print(f"── {name}", flush=True)
        try:
            CHECKS[name](live, checks)
        except Exception as e:  # noqa: BLE001 (one check's failure isn't the others')
            checks.ok(f"{name}: ran to its end", False, f"{type(e).__name__}: {str(e)[:300]}")
        print(f"     {time.time() - started:.0f} s", flush=True)
    print(f"\nthe sink ran in {len(live.envs)} environments")
    print(f"{checks.passed} passed, {len(checks.failed)} failed" + "".join(f"\n  {f}" for f in checks.failed))
    return 1 if checks.failed else 0


def write(folder):
    key = secrets.token_hex(16)
    apps = {
        "app": {"package.json": json.dumps({"type": "module", "private": True}), "server.mjs": APP, "vercel.json": json.dumps(APP_CONFIG, indent=2)},
        "sink": {"package.json": json.dumps({"type": "module", "private": True}), "server.mjs": SINK % key, "vercel.json": json.dumps({"fluid": False})},
    }
    for name, files in apps.items():
        os.makedirs(os.path.join(folder, name), exist_ok=True)
        for path, text in files.items():
            with open(os.path.join(folder, name, path), "w") as f:
                f.write(text)
    with open(os.path.join(folder, "key"), "w") as f:
        f.write(key)


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("what", choices=["write", "deploy", "check", "remove"])
    p.add_argument("dir", nargs="?")
    p.add_argument("--domain", default="")
    p.add_argument("--prefix", default="drains-")
    p.add_argument("--cli", default="forkrail --aws")
    p.add_argument("--aws", default="aws")
    p.add_argument("--only", default="")
    p.add_argument("--server", action="store_true", help="the install is a server of one's own: leaves out what asks AWS itself")
    args = p.parse_args()
    if args.server and args.aws == "aws":
        # Else what looks into the install would ask whichever AWS account this computer is signed in to.
        p.error("--server needs --aws too: a command that runs the AWS CLI with the server's own store as its AWS_ENDPOINT_URL")
    if args.what != "remove" and not args.dir:
        p.error("which folder?")
    if args.what == "write":
        return write(args.dir)
    live = Live(args)
    if args.what == "deploy":
        with cf.ThreadPoolExecutor(2) as pool:
            for done in [pool.submit(live.cli, "deploy", os.path.join(args.dir, n), "--project", args.prefix + n, "--prod") for n in ("app", "sink")]:
                print(done.result()[1].strip())
        return 0
    if args.what == "remove":
        for name in (live.app, live.sink):
            print(live.cli("rm", "--project", name, "--yes", check=False)[2].strip())
        return 0
    if not args.domain:
        p.error("--domain is the install's apps domain")
    only = [n for n in args.only.split(",") if n]
    if args.server:
        only = [n for n in only or CHECKS if n != "rights"]
    return check(live, only)


if __name__ == "__main__":
    sys.exit(main())
