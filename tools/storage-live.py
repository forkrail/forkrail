#!/usr/bin/env python3
"""Files, Edge Config and databases on a running install: that apps written for Vercel's SDKs run as
they are, who may do what, what it costs is counted, and that nothing is left once they're deleted.

    python3 tools/storage-live.py write DIR      the test app (@vercel/blob, @vercel/edge-config, ws)
    python3 tools/storage-live.py deploy DIR     deploys it as PREFIX + one and two, makes the stores
                                                 and a database (a made-up address), connects them to
                                                 one, and deploys that again
    python3 tools/storage-live.py check DIR      every check, one line each (--only a,b for some)
    python3 tools/storage-live.py spend DIR      5 minutes later: the store's own line in the spend
    python3 tools/storage-live.py forget DIR     deletes the projects, then the stores and the
                                                 database, and looks for what's left

--domain is the install's apps domain (`example.com` for `my-app.example.com`), --dashboard its
dashboard, --prefix what the test projects', stores' and database's names start with, --cli the
forkrail command (`forkrail --aws`). Roles are asked of the control function itself, with the AWS
credentials the `aws` command finds. No provider's account is used: the databases' keys and
passwords are made up, and looked for in control's log afterwards. Only what has the prefix is ever
changed or deleted. Needs Python 3.9, the aws CLI, and Node 22+ with npm for `sdk`.
"""

import argparse
import importlib.util
import json
import os
import re
import secrets
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))


def tool(name):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), os.path.join(HERE, f"{name}.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


jobs, sockets = tool("jobs-live"), tool("websocket-live")
Checks, eventually, mark = jobs.Checks, jobs.eventually, jobs.mark

APP = {
    "package.json": json.dumps({"private": True, "type": "module", "dependencies": {"@vercel/blob": "3.0.0", "@vercel/edge-config": "1.5.1", "ws": "^8.23.0"}}, indent=2),
    # The body is read by hand and the config client made once, as an app would.
    "server.mjs": """import http from 'node:http';
import { createClient } from '@vercel/edge-config';
import { del, head, put } from '@vercel/blob';
import { WebSocketServer } from 'ws';

const config = process.env.EDGE_CONFIG ? createClient(process.env.EDGE_CONFIG) : null;
const inside = (req) => Object.keys(req.headers).filter((h) => h.startsWith('x-forkrail-edge'));
const read = async (key) => (config ? ((await config.get(key)) ?? null) : 'no store');

const server = http.createServer(async (req, res) => {
  const say = (status, value) => res.writeHead(status, { 'content-type': 'application/json' }).end(JSON.stringify(value));
  if (req.headers['x-key'] !== '%KEY%') return say(404, { error: 'no' });
  const url = new URL(req.url, 'http://app');
  let body = '';
  for await (const chunk of req) body += chunk;
  const asked = body ? JSON.parse(body) : {};
  try {
    if (url.pathname === '/flag') return say(200, { flag: await read('flag'), inside: inside(req) });
    if (url.pathname === '/put') return say(200, await put(asked.path, asked.text, { access: 'public', allowOverwrite: true }));
    if (url.pathname === '/head') return say(200, await head(asked.url));
    if (url.pathname === '/del') return say(200, { done: (await del(asked.url)) ?? true });
    // Which there are, and only what isn't secret of them.
    if (url.pathname === '/env') {
      const names = Object.keys(process.env).filter((n) => /BLOB|EDGE_CONFIG|DATABASE|REDIS|POSTGRES/.test(n)).sort();
      const db = process.env.DATABASE_URL ? new URL(process.env.DATABASE_URL) : null;
      return say(200, { names, db: db && { host: db.hostname, user: db.username }, api: process.env.VERCEL_BLOB_API_URL ?? null, webhook: process.env.BLOB_WEBHOOK_PUBLIC_KEY ?? null });
    }
    return say(200, { ok: true });
  } catch (e) {
    return say(500, { error: e.constructor.name, message: String(e.message).slice(0, 300) });
  }
});

const wss = new WebSocketServer({ server, path: '/ws' });
wss.on('connection', (ws, req) => ws.on('message', async () => ws.send(JSON.stringify({ flag: await read('flag'), inside: inside(req) }))));
server.listen(process.env.PORT);
""",
}
STORES = ("sdk", "private", "app")  # sdk.test.mjs reads a whole store, so it has two of its own


class Live(jobs.Live):
    def __init__(self, args):
        super().__init__(args)
        self.dashboard = args.dashboard or f"dashboard.{args.domain}"
        self.storage = f"storage.{args.domain}"

    def name(self, what):
        return f"{self.prefix}{what}"

    def ask(self, action, op, role="owner", **rest):
        """What control answers, or the error it gives."""
        return self.control(action, role, op=op, **rest)

    def did(self, action, op, **rest):
        answer = self.ask(action, op, **rest)
        if not answer.get("ok"):
            raise RuntimeError(f"{action} {op}: {json.dumps(answer)[:300]}")
        return answer["result"]

    def flag(self, name=None, headers=None):
        status, raw = self.http(self.host(name or self.one), "/flag", headers={"x-key": self.key, **(headers or {})})
        try:
            return json.loads(raw)
        except ValueError:
            return {"status": status, "text": raw[:200].decode(errors="replace")}

    def socket_flag(self, name=None, headers=None):
        """The flag as a new socket's handler reads it."""
        sockets.LIVE = self
        ws = sockets.WS(443, name or self.one, "/ws", headers)
        try:
            if ws.status != 101:
                return {"status": ws.status}
            ws.text("flag")
            return json.loads(ws.message()[1])
        finally:
            ws.sock.close()

    def under(self, prefix):
        """How many objects the install's bucket keeps under `prefix`."""
        return len(self.aws("s3api", "list-objects-v2", "--bucket", f"forkrail-artifacts-{self.account()}", "--prefix", prefix, "--max-items", "50").get("Contents", []))

    def account(self):
        if "account" not in self.state:
            self.save(account=self.aws("sts", "get-caller-identity")["Account"])
        return self.state["account"]


# ── the checks ────────────────────────────────────────────────────────────────────────────────


def sdk(live, checks):
    """Vercel's SDKs' own check (tools/files-check), against this install."""
    folder = os.path.join(HERE, "files-check")
    if not os.path.isdir(os.path.join(folder, "node_modules")):
        subprocess.run(["npm", "install", "--no-audit", "--no-fund"], cwd=folder, check=True, capture_output=True)
    made = live.did("edge_config", "create", name=live.name("sdk"), items={"flag": True, "greeting": "hello"})
    try:
        env = {
            **os.environ,
            "FILES_LIVE": "1",
            "FILES_API_URL": f"https://{live.storage}/_api",
            "FILES_TOKEN": live.did("files", "token_create", id=live.state["stores"]["sdk"], label="sdk")["token"],
            "FILES_PRIVATE_TOKEN": live.did("files", "token_create", id=live.state["stores"]["private"], label="sdk")["token"],
            "FILES_WEBHOOK_KEY": live.app(live.two, "/env")["webhook"],
            "EDGE_CONFIG": live.did("edge_config", "token_create", id=made["id"], label="sdk")["connectionString"],
        }
        run = subprocess.run(["node", "--test", "sdk.test.mjs"], cwd=folder, env=env, capture_output=True, text=True, timeout=600)
        for line in run.stdout.splitlines():
            if re.match(r"\s*(✖|not ok|✔|ok) ", line):
                print(f"     {line.strip()}")
        failed = re.search(r"^(?:#|ℹ) fail (\d+)", run.stdout, re.M)
        checks.ok("sdk: @vercel/blob and @vercel/edge-config, unchanged", run.returncode == 0 and failed and failed.group(1) == "0", run.stdout[-1500:] if run.returncode else "")
    finally:
        live.did("edge_config", "delete", id=made["id"])


def app(live, checks):
    """A connected app writes and reads files with nothing but the env vars connecting set."""
    env = live.app(live.one, "/env")
    want = ["BLOB_READ_WRITE_TOKEN", "BLOB_WEBHOOK_PUBLIC_KEY", "EDGE_CONFIG", "VERCEL_BLOB_API_URL"]
    checks.ok("app: connecting set its env vars", all(n in env.get("names", []) for n in want) and env.get("api") == f"https://{live.storage}/_api", str(env.get("names")))
    text = f"hello {mark()}"
    started = time.time()
    made = live.app(live.one, "/put", {"path": "app/hello.txt", "text": text})
    took = time.time() - started
    url = made.get("url", "")
    checks.ok("app: put() from a function", url == f"https://{live.storage}/{live.state['stores']['app']}/app/hello.txt", f"{took * 1000:.0f} ms, {str(made)[:200]}")
    status, body = live.http(live.storage, f"/{live.state['stores']['app']}/app/hello.txt?v={mark()}")
    checks.ok("app: the file is served at its URL", (status, body.decode(errors="replace")) == (200, text), str(status))
    listed = live.did("files", "browse", id=live.state["stores"]["app"], flat=True)
    checks.ok("app: the dashboard lists it", [b["pathname"] for b in listed["blobs"]] == ["app/hello.txt"], str(listed)[:200])
    # The other project has a store of its own: this one's file isn't its token's to read or delete.
    other = live.app(live.two, "/head", {"url": url})
    checks.ok("app: another project's token can't read this store's file", other.get("error") == "BlobNotFoundError", str(other)[:200])
    live.app(live.two, "/del", {"url": url})
    checks.ok("app: nor delete it", live.app(live.one, "/head", {"url": url}).get("size") == len(text))
    with open(os.path.join(live.dir, "note.txt"), "w") as f:
        f.write("from the command line")
    code, out, err = live.cli("files", "put", live.name("app"), os.path.join(live.dir, "note.txt"), "--pathname", "cli/note.txt", check=False)
    checks.ok("app: forkrail files put", code == 0 and out.strip().endswith("/cli/note.txt"), (out + err)[-200:])
    out = live.cli("files", "ls", live.name("app"), "-r")[1]
    checks.ok("app: forkrail files ls", "cli/note.txt" in out and "app/hello.txt" in out, out[-200:])
    checks.ok("app: forkrail files rm", "1 deleted" in live.cli("files", "rm", live.name("app"), "cli/note.txt")[1])


def edge_config(live, checks):
    """An app's requests and sockets read the version in force, and nobody outside picks another."""
    store = live.state["edge_config"]
    for value in ("one", "two"):
        started = time.time()
        live.cli("edge-config", "set", live.name("config"), "flag", value)
        set_s = time.time() - started
        started = time.time()
        # Sockets first: the first thing an environment gets may be one.
        seen = eventually(lambda: live.socket_flag().get("flag") == value, 20, 0.3)
        checks.ok(f"edge config: a new socket reads {value!r}", seen, f"{time.time() - started:.1f} s after the change, which took {set_s:.1f} s; {live.socket_flag()}")
        checks.ok("edge config: so does a request", eventually(lambda: live.flag().get("flag") == value, 10, 0.3), str(live.flag()))
    steady = [live.flag().get("flag") for _ in range(20)] + [live.socket_flag().get("flag") for _ in range(5)]
    checks.ok("edge config: every environment has the last version", set(steady) == {"two"}, str(set(steady)))
    for what, got in (("a request", live.flag(headers={"x-forkrail-edge-config": f"{store}=0" * 2})), ("a socket", live.socket_flag(headers={"x-forkrail-edge-config": f"{store}=0" * 2}))):
        checks.ok(f"edge config: {what} from outside that names a version is answered as any other", got.get("flag") == "two" and got.get("inside") == [], str(got))
    checks.ok("edge config: a project that isn't connected has none", live.flag(live.two).get("flag") == "no store", str(live.flag(live.two)))
    good = live.did("edge_config", "token_create", id=store, label="outside")
    path = lambda token: f"/{store}/item/flag?token={token}"
    checks.ok("edge config: read from outside with a token", eventually(lambda: live.http(live.storage, path(good["token"])) == (200, b'"two"'), 5, 0.3))
    for what, token in (("no token", ""), ("a wrong one", good["token"][:-4] + "0000"), ("another store's", live.did("files", "token_create", id=live.state["stores"]["app"], label="x")["token"])):
        checks.ok(f"edge config: {what} is refused", live.http(live.storage, path(token))[0] in (401, 403))
    live.did("edge_config", "token_delete", id=store, token=good["id"])
    checks.ok("edge config: a deleted token stops", eventually(lambda: live.http(live.storage, path(good["token"]))[0] in (401, 403), 30))
    versions = live.did("edge_config", "versions", id=store)["versions"]
    checks.ok("edge config: its versions are kept", len(versions) >= 3, str(len(versions)))
    old = next(v for v in versions if not v.get("live"))
    live.did("edge_config", "restore", id=store, digest=old["digest"])
    was = live.did("edge_config", "version", id=store, digest=old["digest"])["flag"]
    checks.ok("edge config: an older one restored is read", eventually(lambda: live.flag().get("flag") == was, 20), str(live.flag()))


def databases(live, checks):
    """A database with a made-up address: connected, masked everywhere but to those who may see it."""
    secret, db = live.state["password"], live.state["database"]
    env = live.app(live.one, "/env")
    checks.ok("databases: the app has the connection", env.get("db") == {"host": "db.example.com", "user": "app"}, str(env.get("db")))
    checks.ok("databases: the project that isn't connected hasn't", "DATABASE_URL" not in live.app(live.two, "/env").get("names", ["DATABASE_URL"]))
    for what, words in (("ls", ("db", "ls")), ("show", ("db", "show", live.name("db")))):
        out = "".join(live.cli(*words)[1:])
        checks.ok(f"databases: forkrail db {what} hides the password", live.name("db") in out and secret not in out, out[-300:] if secret not in out else "SHOWN")
    checks.ok("databases: forkrail db url shows it to who may see it", secret in live.cli("db", "url", live.name("db"))[1])
    for op in ("list", "get"):
        got = json.dumps(live.ask("databases", op, "viewer", id=db))
        checks.ok(f"databases: a viewer's {op} has it hidden", '"ok": true' in got and secret not in got, got[:200] if secret not in got else "SHOWN")
    checks.ok("databases: a member may read it", secret in json.dumps(live.ask("databases", "secret", "member", id=db)))
    for partner, key in live.state["keys"].items():
        rest = {"email": "someone@example.com"} if partner == "upstash" else {}
        got = live.ask("databases", "link", partner=partner, key=key, **rest)
        checks.ok(f"databases: a made-up {partner} key is refused, and not said back", got.get("ok") is False and key not in json.dumps(got), str(got.get("error"))[:160])
    checks.ok("databases: and none is linked", live.did("databases", "list")["links"] == [])
    there = live.aws("ssm", "get-parameters-by-path", "--path", "/forkrail/databases/", "--recursive", "--query", "Parameters[].Name")
    checks.ok("databases: nor kept", not [n for n in there if "/links/" in n or any(p in n for p in live.state["keys"])], str(there))


def roles(live, checks):
    """Viewers and developers look, and change nothing of any of the three."""
    files, config, db = live.state["stores"]["app"], live.state["edge_config"], live.state["database"]
    refused = lambda got: got.get("ok") is False and got.get("code") == "role"
    asks = {
        "databases": [("secret", {"id": db}), ("rename", {"id": db, "name": "x"}), ("delete", {"id": db}), ("connect", {"id": db, "project": live.two}), ("disconnect", {"id": db, "project": live.one}), ("link", {"partner": "neon", "key": live.state["keys"]["neon"]}), ("unlink", {"partner": "neon"}), ("create", {"kind": "postgres", "partner": "url", "name": live.name("x"), "url": f"postgres://a:{live.state['password']}@db.example.com/x"})],
        "files": [("create", {"name": live.name("x")}), ("rename", {"id": files, "name": "x"}), ("delete", {"id": files}), ("token_create", {"id": files}), ("token_delete", {"id": files, "token": "x"}), ("connect", {"id": files, "project": live.two}), ("disconnect", {"id": files, "project": live.one}), ("delete_files", {"id": files, "urls": ["app/hello.txt"]}), ("upload_token", {"id": files, "pathname": "x.txt"})],
        "edge_config": [("create", {"name": live.name("x")}), ("rename", {"id": config, "name": "x"}), ("delete", {"id": config}), ("patch", {"id": config, "items": [{"operation": "upsert", "key": "flag", "value": "theirs"}]}), ("replace", {"id": config, "items": {}}), ("token_create", {"id": config}), ("token_delete", {"id": config, "token": "x"}), ("connect", {"id": config, "project": live.two}), ("disconnect", {"id": config, "project": live.one}), ("restore", {"id": config, "digest": "0" * 32})],
    }
    before = {a: json.dumps(live.did(a, "list"), sort_keys=True) for a in asks}
    for action, ops in asks.items():
        for role in ("viewer", "developer"):
            wrong = [op for op, rest in ops if not refused(live.ask(action, op, role, **rest))]
            checks.ok(f"roles: a {role} is refused all {len(ops)} changes of {action}", not wrong, ", ".join(wrong))
            checks.ok(f"roles: a {role} may look at {action}", live.ask(action, "list", role).get("ok") is True)
        checks.ok(f"roles: {action} is as it was", json.dumps(live.did(action, "list"), sort_keys=True) == before[action])
    shown = json.dumps([live.ask("files", "get", "viewer", id=files), live.ask("edge_config", "get", "viewer", id=config)])
    checks.ok("roles: what a viewer sees has no token", not re.search(r"vercel_blob_rw_\w+_\w{20}|token=", shown))


def outside(live, checks):
    """What the dashboard and the storage host say to someone with no sign-in and no token."""
    for page in ("/storage", "/settings/integrations"):
        status, _ = live.http(live.dashboard, page)
        checks.ok(f"outside: the dashboard's {page} answers, or asks for a sign-in", status in (200, 302, 303, 307), str(status))
    for path in ("databases/op", "files/op", "edge-config/op"):
        status, body = live.http(live.dashboard, f"/api/v1/{path}", "POST", json.dumps({"op": "list"}), {"content-type": "application/json"})
        checks.ok(f"outside: POST /api/v1/{path} without a token", status == 401, f"{status} {body[:120]!r}")
    store = live.state["stores"]["app"]
    for what, method, path in (
        ("a list", "GET", "/_api?limit=10"),
        ("an upload", "PUT", "/_api/?pathname=x.txt"),
        ("control's numbers", "GET", "/_api/_stats"),
        ("control's emptying", "POST", "/_api/_empty"),
        ("control's expiry run", "POST", "/_api/_expire"),
    ):
        status, _ = live.http(live.storage, path, method, "x" if method != "GET" else None, {"x-api-version": "12", "x-vercel-blob-store-id": store})
        checks.ok(f"outside: {what} without a token", status in (401, 403), str(status))
    for path in (f"/{store}/../{live.state['stores']['private']}/x", f"/{store}/..%2f..%2fstate/release.json", "/_ttl/x", f"/{store}/%2e%2e/%2e%2e/state/files/{store}.json", "/state/release.json"):
        status, body = live.http(live.storage, path)
        checks.ok(f"outside: {path.replace(store, 'STORE')} is no file", status in (400, 403, 404), f"{status} {body[:80]!r}")


def rights(live, checks):
    """What each of the install's roles may do with the files and the secrets, by IAM's simulator."""
    account, region = live.account(), live.region()
    bucket = f"arn:aws:s3:::forkrail-artifacts-{account}"
    param = lambda name: f"arn:aws:ssm:{region}:{account}:parameter/forkrail/{name}"
    key, state = "files/token-key", "state/files/x.json"
    install_key = live.aws("kms", "describe-key", "--key-id", "alias/forkrail-install")["KeyMetadata"]["Arn"]

    def may(role, action, resource, context):
        entries = [{"ContextKeyName": k, "ContextKeyValues": [v], "ContextKeyType": "stringList" if k == "kms:ResourceAliases" else "string"} for k, v in {"aws:RequestedRegion": region, **context}.items()]
        got = live.aws("iam", "simulate-principal-policy", "--policy-source-arn", f"arn:aws:iam::{account}:role/{role}", "--action-names", action, "--resource-arns", resource, "--context-entries", json.dumps(entries))
        return got["EvaluationResults"][0]["EvalDecision"] == "allowed"

    there = {r["RoleName"] for r in live.aws("iam", "list-roles", "--query", "Roles[?starts_with(RoleName, `forkrail-`)].{RoleName: RoleName}")}
    router = next(r for r in sorted(there) if r in ("forkrail-router", "forkrail-test"))
    through = lambda name, via="ssm": {"kms:ResourceAliases": "alias/forkrail-install", "kms:ViaService": f"{via}.{region}.amazonaws.com", "kms:EncryptionContext:PARAMETER_ARN": param(name)}
    asks = [
        (router, "s3:PutObject", f"{bucket}/files/s1/x", {}, True),
        (router, "s3:DeleteObject", f"{bucket}/files/s1/x", {}, True),
        (router, "s3:DeleteObject", f"{bucket}/{state}", {}, False),
        (router, "s3:DeleteObject", f"{bucket}/images/files.s1/x", {}, True),
        (router, "s3:DeleteObject", f"{bucket}/images/shop/x", {}, False),
        (router, "s3:PutObject", f"{bucket}/state/edge-config/x.json", {}, False),
        (router, "ssm:GetParameter", param(key), {}, True),
        (router, "ssm:GetParameter", param("databases/install/x"), {}, False),
        ("forkrail-control", "s3:PutObject", f"{bucket}/{state}", {}, True),
        ("forkrail-control", "s3:PutObject", f"{bucket}/state/edge-config/x.json", {}, True),
        ("forkrail-control", "s3:PutObject", f"{bucket}/state/databases/install.json", {}, True),
        ("forkrail-control", "s3:PutObject", f"{bucket}/files/s1/x", {}, False),
        ("forkrail-control", "s3:DeleteObject", f"{bucket}/files/s1/x", {}, False),
        ("forkrail-control", "s3:DeleteObject", f"{bucket}/static/edge-config/x/y.json", {}, True),
        ("forkrail-control", "ssm:GetParameter", param(key), {}, True),
        ("forkrail-control", "ssm:PutParameter", param(key), {}, False),
        ("forkrail-control", "ssm:PutParameter", param("databases/install/x"), {}, True),
        ("forkrail-control", "kms:Decrypt", install_key, through(key), True),
        ("forkrail-control", "kms:Decrypt", install_key, through("drains/x"), False),
        ("forkrail-control", "kms:Decrypt", install_key, through(key, "s3"), False),
        ("forkrail-control", "kms:Decrypt", install_key, {"kms:ResourceAliases": "alias/forkrail-install"}, False),
    ]
    others = {"forkrail-worker", "forkrail-builder", "forkrail-dashboard", "forkrail-screenshot", "forkrail-notify"}
    for role in sorted(r for r in there if r in others or r.startswith("forkrail-image")):
        # The dashboard asks control and the routers: it holds neither the files nor the keys.
        for action, resource in (("s3:GetObject", f"{bucket}/files/s1/x"), ("s3:PutObject", f"{bucket}/files/s1/x"), ("s3:PutObject", f"{bucket}/{state}"), ("ssm:GetParameter", param(key)), ("ssm:GetParameter", param("databases/install/x"))):
            asks.append((role, action, resource, {}, False))
    wrong = [f"{r} {a} {res.split(':')[-1]} {ctx or ''}: {'may' if want is False else 'may not'}" for r, a, res, ctx, want in asks if may(r, a, res, ctx) != want]
    checks.ok(f"rights: {len(asks)} questions of IAM's simulator answered as meant", not wrong, "; ".join(wrong))


def logged(live, checks):
    """Run last: no made-up password, key or store token of this run is in control's log."""
    since = str(int((live.state["at"] - 60) * 1000))
    group = "/aws/lambda/forkrail-control"
    count = lambda text: len(live.aws("logs", "filter-log-events", "--log-group-name", group, "--start-time", since, "--filter-pattern", json.dumps(text), "--max-items", "20").get("events", []))
    # The log is seconds behind: what this run did is there before its absence of secrets says anything.
    checks.ok("log: control wrote this run's asks down", eventually(lambda: count(live.state["database"]) > 0, 90, 5))
    time.sleep(10)
    tokens = [live.did("files", "token_create", id=live.state["stores"]["app"], label="logged")["token"], live.did("edge_config", "token_create", id=live.state["edge_config"], label="logged")["token"]]
    time.sleep(20)
    for what, secret in [("the database's password", live.state["password"]), *((f"the {p} key", k) for p, k in live.state["keys"].items()), ("a Files token", tokens[0]), ("an Edge Config token", tokens[1])]:
        checks.ok(f"log: {what} isn't in it", count(secret) == 0)


CHECKS = {f.__name__: f for f in (sdk, app, edge_config, databases, roles, outside, rights, logged)}


def deploy(live):
    app_dir = os.path.join(live.dir, "app")
    jobs.deployment_of(live.cli("deploy", app_dir, "--project", live.one, "--prod")[1], live.one)
    jobs.deployment_of(live.cli("deploy", app_dir, "--project", live.two, "--prod")[1], live.two)
    password = f"pw{secrets.token_hex(16)}"
    made_up = lambda start: f"{start}{secrets.token_hex(32)}"
    live.save(at=time.time(), password=password, keys={"neon": made_up("napi_"), "supabase": f"sbp_{secrets.token_hex(20)}", "prisma": made_up("prisma_"), "upstash": made_up("up"), "turso": made_up("tu")})
    stores = {name: live.did("files", "create", name=live.name(name), access="private" if name == "private" else "public")["id"] for name in STORES}
    config = live.did("edge_config", "create", name=live.name("config"), items={"flag": "zero"})["id"]
    database = live.did("databases", "create", kind="postgres", partner="url", name=live.name("db"), url=f"postgres://app:{password}@db.example.com/shop?sslmode=require")["id"]
    live.save(stores=stores, edge_config=config, database=database)
    live.cli("files", "connect", live.name("app"), live.one)
    live.cli("files", "connect", live.name("sdk"), live.two)
    live.cli("edge-config", "connect", live.name("config"), live.one)
    live.cli("db", "connect", live.name("db"), live.one)
    for name in (live.one, live.two):
        live.cli("deploy", app_dir, "--project", name, "--prod")
    print(json.dumps({"stores": stores, "edge_config": config, "database": database}))
    return 0


def spend(live):
    """Files' requests have a line of their own, by the store (its id cut short there)."""
    checks = Checks()
    out = live.cli("usage", "--since", "24h")[1]
    lines = [line.strip() for line in out.splitlines() if "files:" in line]
    print("\n".join(f"     {line}" for line in lines))
    for name in STORES:
        checks.ok(f"spend: the {name} store has its line", any(f"files:{live.state['stores'][name][:9]}" in line for line in lines))
    return jobs.result(checks)


def forget(live):
    """The projects through control, as the dashboard does: what was connected to them lets go of
    them at once. Then the stores and the database, and what's left of any of it."""
    checks = Checks()
    store, config, db = live.state["stores"]["app"], live.state["edge_config"], live.state["database"]
    connected = lambda: {p["project"] for a in ("files", "edge_config") for s in live.did(a, "list")["stores"] for p in s.get("projects", [])} | {p["project"] for d in live.did("databases", "list")["databases"] for p in d.get("projects", [])}
    checks.ok("delete: both projects are connected before", {live.one, live.two} <= connected())
    got = live.control("project_delete", "owner", project=live.one)
    checks.ok("delete: control deletes the first", got.get("ok"), str(got)[:200])
    checks.ok("delete: the stores and the database let go of it", live.one not in connected() and live.two in connected(), str(connected()))
    got = live.control("project_delete", "owner", project=live.two)
    checks.ok("delete: the second goes too", got.get("ok") and live.two not in connected(), str(got)[:200])
    checks.ok("delete: the stores themselves stay", live.did("files", "browse", id=store, flat=True)["blobs"] != [])
    for name in STORES:
        out = live.cli("files", "delete", live.name(name), "--yes")[1]
        print(f"     {out.strip()}")
    live.cli("edge-config", "delete", live.name("config"), "--yes")
    live.cli("db", "rm", live.name("db"), "--yes")
    left = {p: n for p in [f"{of}{s}/" for of in ("files/", "files/_ttl/", "images/files.") for s in live.state["stores"].values()] + [f"static/edge-config/{config}/"] if (n := live.under(p))}
    checks.ok("delete: no file, marker, resized picture or version is left in the bucket", not left, str(left))
    checks.ok("delete: a deleted store's files aren't served", eventually(lambda: live.http(live.storage, f"/{store}/app/hello.txt?v={mark()}")[0] == 404, 30))
    names = live.aws("ssm", "get-parameters-by-path", "--path", "/forkrail/databases/", "--recursive", "--query", "Parameters[].Name")
    checks.ok("delete: nor a secret of the database", not [n for n in names if db in n], str(names))
    listed = json.dumps([live.did(a, "list") for a in ("files", "edge_config", "databases")])
    checks.ok("delete: nor anything with the prefix", f'"{live.prefix}' not in listed, listed[:300])
    return jobs.result(checks)


def write(folder):
    key = secrets.token_hex(16)
    for path, text in APP.items():
        path = os.path.join(folder, "app", path)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w") as f:
            f.write(text.replace("%KEY%", key))
    with open(os.path.join(folder, "key"), "w") as f:
        f.write(key)


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("what", choices=["write", "deploy", "check", "spend", "forget"])
    p.add_argument("dir")
    p.add_argument("--domain", default="")
    p.add_argument("--dashboard", default="")
    p.add_argument("--prefix", default="storage-check-")
    p.add_argument("--cli", default="forkrail --aws")
    p.add_argument("--aws", default="aws")
    p.add_argument("--only", default="")
    p.add_argument("--server", action="store_true", help=jobs.SERVER)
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
        jobs.CHECKS = CHECKS
        return jobs.run_checks(live, [n for n in CHECKS if (not only or n in only) and not (args.server and n in ("rights", "logged"))])
    return {"deploy": deploy, "spend": spend, "forget": forget}[args.what](live)


if __name__ == "__main__":
    sys.exit(main())
