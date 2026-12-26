#!/usr/bin/env python3
"""The firewall on a running install: default rules, rule groups and a project's own DDoS limits.

    python3 tools/firewall-live.py write DIR      the two test apps, one folder each
    python3 tools/firewall-live.py deploy DIR     deploys them to production, as PREFIX + name
    python3 tools/firewall-live.py check DIR      every check, one line each (--only a,b for some)
    python3 tools/firewall-live.py remove         deletes the test projects

`one` is changed by the checks; `two` never is, so that what `one` gets is seen to be its own.
--old NAME is a project deployed before default rules came, which must keep them off. --domain is
the install's apps domain (`example.com` for `my-app.example.com`), --prefix what the test
projects' names start with, --cli the forkrail command (`forkrail --aws`). Roles are asked of the
control function itself, with the AWS credentials the `aws` command finds. Only projects with the
prefix are ever changed or deleted. Needs Python 3.9, the aws CLI and no packages.
"""

import argparse
import concurrent.futures as cf
import http.client
import json
import os
import shlex
import ssl
import subprocess
import sys
import tempfile
import time

TLS = ssl.create_default_context()
NAMES = ("one", "two")
# Answers every path, so a 403 is the firewall's and never the app's.
APP = """import http from 'node:http';
http.createServer((req, res) => {
  const url = new URL(req.url, 'http://app');
  if (url.pathname.startsWith('/cached')) res.setHeader('cache-control', 'public, s-maxage=300');
  res.end('app ' + url.pathname);
}).listen(process.env.PORT);
"""
APP_CONFIG = {"rewrites": [{"source": "/(.*)", "destination": "/server.mjs"}]}
# One path for each rule that's on by default, and some for rules that aren't.
GUARDED = {
    "version_control": "/.git/config",
    "env_files": "/.env",
    "credentials": "/.aws/credentials",
    "server_config": "/wp-config.php",
    "backup_copies": "/index.php.bak",
    "backup_archives": "/backup.zip",
    "debug_pages": "/phpinfo.php",
    "path_traversal": "/static/..%2f..%2fetc/passwd",
    "metadata_probes": "/latest/meta-data/",
}
OPT_IN = {"script_files": "/index.php", "wordpress_paths": "/wp-login.php", "app_files": "/composer.lock"}
# Real paths near the guarded ones.
REAL = ["/", "/environment", "/blog/env-files", "/.well-known/security.txt", "/downloads/backup-guide", "/api/credentials"]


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
        self.dir, self.old = args.dir, args.old
        self.one, self.two = (args.prefix + n for n in NAMES)

    def cli(self, *words, check=True, timeout=900):
        run = subprocess.run([*self.words, *words], capture_output=True, text=True, timeout=timeout)
        if check and run.returncode != 0:
            raise RuntimeError(f"forkrail {' '.join(words)}: {run.stdout[-600:]}{run.stderr[-600:]}")
        return run

    def raw(self, *words):
        """A firewall command's answer as JSON."""
        return json.loads(self.cli("firewall", *words, "--raw").stdout)

    def control(self, role, op, **rest):
        """The control function's answer to a firewall op, as the dashboard asks it for `role`."""
        ask = {"action": "firewall", "op": op, "role": role, "actor": "firewall-live", **rest}
        with tempfile.NamedTemporaryFile("w+", suffix=".json") as out, tempfile.NamedTemporaryFile("w", suffix=".json") as given:
            json.dump(ask, given)
            given.flush()
            run = subprocess.run(
                [*self.aws_words, "lambda", "invoke", "--function-name", "forkrail-control", "--cli-binary-format", "raw-in-base64-out", "--payload", f"file://{given.name}", out.name],
                capture_output=True, text=True, timeout=120,
            )
            if run.returncode != 0:
                raise RuntimeError(f"aws lambda invoke: {run.stderr[-600:]}")
            return json.loads(open(out.name).read())

    def get(self, project, path, conn=None):
        """Status, what the firewall did (`x-forkrail-mitigated`) and the response cache's answer."""
        own = conn is None
        conn = conn or http.client.HTTPSConnection(f"{project}.{self.domain}", timeout=30, context=TLS)
        try:
            conn.putrequest("GET", path)
            conn.putheader("user-agent", "firewall-live")
            conn.endheaders()
            r = conn.getresponse()
            r.read()
            return r.status, r.getheader("x-forkrail-mitigated"), r.getheader("x-vercel-cache")
        finally:
            if own:
                conn.close()

    def denied(self, project, path):
        return self.get(project, path)[:2] == (403, "deny")


def eventually(what, seconds=20, every=0.5):
    """Changes reach every router within about a second."""
    until = time.time() + seconds
    while not what():
        if time.time() > until:
            return False
        time.sleep(every)
    return True


def fresh(live, checks):
    """A new project: the rules on by default, from its first deployment."""
    for project in (live.one, live.two):
        view = live.raw("defaults", "ls", project)
        on = {r["id"] for r in view["rules"] if r["on"]}
        checks.ok(f"new project {project}: default rules on", view["on"] is True and on == set(GUARDED), f"{len(on)} on")
    got = {rule: live.get(live.one, path)[:2] for rule, path in GUARDED.items()}
    wrong = {r: g for r, g in got.items() if g != (403, "deny")}
    checks.ok("new project: each default rule denies its path (403)", not wrong, str(wrong or ""))
    open_ = {p: live.get(live.one, p)[0] for p in [*REAL, *OPT_IN.values()]}
    checks.ok("new project: real paths and the opt-in rules' paths reach the app", set(open_.values()) == {200}, str({p: s for p, s in open_.items() if s != 200} or ""))


def old(live, checks):
    """A project from before default rules keeps every path."""
    if not live.old:
        return print("skip old: give --old NAME")
    view = live.raw("defaults", "ls", live.old)
    checks.ok(f"old project {live.old}: default rules off", view["on"] is False and not any(r["on"] for r in view["rules"]))
    got = {path: live.get(live.old, path) for path in GUARDED.values()}
    stopped = {p: g for p, g in got.items() if g[1]}
    checks.ok(f"old project {live.old}: no path is denied", not stopped, str({p: g[0] for p, g in got.items()}))


def switches(live, checks):
    """One rule, then all of them, off and on; and a deployment doesn't turn them back on."""
    view = live.raw("defaults", "off", live.one, "env_files")
    checks.ok("env_files off: the CLI says so", next(r["on"] for r in view["rules"] if r["id"] == "env_files") is False)
    checks.ok("env_files off: /.env reaches the app", eventually(lambda: live.get(live.one, "/.env")[0] == 200))
    checks.ok("env_files off: /.git/config is still denied", live.denied(live.one, "/.git/config"))
    checks.ok("env_files off: the other project's /.env is still denied", live.denied(live.two, "/.env"))
    live.cli("firewall", "defaults", "on", live.one, "default_script_files")
    checks.ok("script_files on, by its id in the logs: /index.php is denied", eventually(lambda: live.denied(live.one, "/index.php")))
    live.cli("firewall", "defaults", "off", live.one)
    checks.ok("all off: /.git/config reaches the app", eventually(lambda: live.get(live.one, "/.git/config")[0] == 200))
    live.cli("deploy", os.path.join(live.dir, "one"), "--prod", "--project", live.one)
    checks.ok("all off: still off after a new deployment", live.raw("defaults", "ls", live.one)["on"] is False and live.get(live.one, "/.git/config")[0] == 200)
    live.cli("firewall", "defaults", "on", live.one)
    checks.ok("on again: /.git/config is denied, with the choices made before", eventually(lambda: live.denied(live.one, "/.git/config")) and live.get(live.one, "/.env")[0] == 200 and live.denied(live.one, "/index.php"))
    live.cli("firewall", "defaults", "on", live.one, "env_files")
    live.cli("firewall", "defaults", "off", live.one, "script_files")
    checks.ok("back as they come", eventually(lambda: live.denied(live.one, "/.env") and live.get(live.one, "/index.php")[0] == 200))


def groups(live, checks):
    """A bypass in a group lets its path past the default rules, for its own project alone."""
    path, name = "/docs/.env", live.one
    if "live-bypass" not in live.cli("firewall", "show", name).stdout:
        live.cli("firewall", "rule", "add", name, "--name", "live-bypass", "--if", f"path eq {path}", "--then", "bypass")
        live.cli("firewall", "rule", "add", name, "--name", "live-deny", "--if", "path eq /closed", "--then", "deny")
        live.cli("firewall", "group", "add", name, "live-group", "--description", "from the live check")
        live.cli("firewall", "group", "put", name, "live-bypass", "live-group")
    made = live.raw("group", "ls", name)
    group = next((g for g in made["groups"] if g["name"] == "live-group"), None)
    checks.ok("group: holds the rule put in it, and the other stays loose", bool(group) and len(group["rules"]) == 1 and len(made["ungrouped"]) == 1, str(made))
    checks.ok("group: a draft changes nothing yet", live.denied(name, path))
    live.cli("firewall", "publish", name)
    checks.ok("bypass: its path gets past the default rules", eventually(lambda: live.get(name, path)[0] == 200))
    checks.ok("bypass: /.env itself is still denied", live.denied(name, "/.env"))
    checks.ok("bypass: the same path on the other project is still denied", live.denied(live.two, path))
    checks.ok("the project's own deny still denies", live.denied(name, "/closed"))
    live.cli("firewall", "group", "rename", name, "live-group", "live-renamed")
    live.cli("firewall", "group", "rm", name, "live-renamed")
    live.cli("firewall", "publish", name)
    left = live.raw("group", "ls", name)
    checks.ok("group removed: its rule stays, in no group", not left["groups"] and len(left["ungrouped"]) == 2 and live.get(name, path)[0] == 200)


def limits(live, checks):
    """A project's own limits stop an address there and nowhere else."""
    before = live.raw("limits", "--project", live.one)
    checks.ok("limits: a new project has the install's", before["custom"] is False and before["requests"] == before["defaults"]["requests"], str(before["requests"]))
    over = live.cli("firewall", "limits", "--project", live.one, "--connections", "4097", check=False)
    checks.ok("limits: more than 4,096 connections is refused", over.returncode != 0, over.stderr.strip()[-160:])

    def burst(project, count, workers=8):
        def some(n):
            conn, out = http.client.HTTPSConnection(f"{project}.{live.domain}", timeout=30, context=TLS), []
            for _ in range(n):
                try:
                    out.append(live.get(project, "/", conn)[0])
                except (OSError, http.client.HTTPException):
                    conn.close()  # a refused request closes its connection
                    out.append(0)
            conn.close()
            return out

        with cf.ThreadPoolExecutor(workers) as pool:
            return [s for part in pool.map(some, [count // workers] * workers) for s in part]

    try:
        view = live.raw("limits", "--project", live.one, "--requests", "100", "--block", "1m")
        checks.ok("limits: set to 100 requests in 10 s", (view["requests"], view["block_s"], view["custom"]) == (100, 60, True))
        time.sleep(3)
        got = burst(live.one, 400)
        checks.ok("limits: past its own, the address gets 429 there", got.count(200) >= 90 and got.count(429) > 0, f"{got.count(200)} answered, {got.count(429)} refused")
        other = burst(live.two, 200)
        checks.ok("limits: the other project answers every request meanwhile", other.count(200) == len(other), f"{other.count(200)} of {len(other)}")
        checks.ok("limits: still blocked", live.get(live.one, "/")[0] == 429)
    finally:
        live.cli("firewall", "limits", "--project", live.one, "--reset")
    checks.ok("limits: reset lets the address back in", eventually(lambda: live.get(live.one, "/")[0] == 200))
    checks.ok("limits: the install's again", live.raw("limits", "--project", live.one)["custom"] is False)

    held = []
    try:
        live.cli("firewall", "limits", "--project", live.one, "--connections", "16")
        time.sleep(3)
        def at_once(count):
            # All at once: one after the other they take longer from far away than an idle one is kept.
            conns = [http.client.HTTPSConnection(f"{live.one}.{live.domain}", timeout=30, context=TLS) for _ in range(count)]
            held.extend(conns)
            with cf.ThreadPoolExecutor(count) as pool:
                return list(pool.map(lambda conn: live.get(live.one, "/", conn)[0], conns))

        # An address with more open than the limit gets no answer on any of them until it's back under it.
        seen = at_once(24)
        checks.ok("limits: 24 connections at once with a limit of 16 are refused", seen.count(200) <= 16 and seen.count(429) == 24 - seen.count(200), f"{seen.count(200)} answered, {seen.count(429)} refused")
        for conn in held:
            conn.close()
        checks.ok("limits: back under it, the address is answered again", eventually(lambda: at_once(4).count(200) == 4))
    finally:
        for conn in held:
            conn.close()
        live.cli("firewall", "limits", "--project", live.one, "--reset")


def roles(live, checks):
    """Who may change them: members and owners a project's, owners alone the install's."""
    def refused(answer):
        return answer.get("ok") is False and answer.get("code") == "role"

    for role in ("viewer", "developer"):
        for op, rest in (("default_rules", {"on": False}), ("default_rule", {"id": "env_files", "on": False}), ("limits", {"requests": 200_000})):
            checks.ok(f"roles: a {role} can't change {op}", refused(live.control(role, op, project=live.one, **rest)))
    checks.ok("roles: a member can't change the install's limits", refused(live.control("member", "limits", requests=6000)))
    checks.ok("roles: nothing they asked for happened", live.raw("defaults", "ls", live.one)["on"] is True and live.raw("limits", "--project", live.one)["custom"] is False and live.denied(live.one, "/.env"))
    answer = live.control("member", "default_rule", project=live.one, id="env_files", on=True)
    checks.ok("roles: a member can change a project's default rules", answer.get("ok") is True, json.dumps(answer)[:160])


def cache(live, checks):
    """Traffic for the CDN page: hits, misses, denials."""
    path = f"/cached-{int(time.time())}"
    seen = [live.get(live.one, path)[2] for _ in range(20)]
    checks.ok("cache: the routers' cache answers after the first request", seen[0] == "MISS" and seen.count("HIT") >= 15, str(seen))
    for i in range(20):
        live.get(live.one, f"/page/{i}")


CHECKS = {f.__name__: f for f in (fresh, old, switches, groups, limits, roles, cache)}


def check(live, only):
    checks = Checks()
    for name, run in CHECKS.items():
        if only and name not in only:
            continue
        try:
            run(live, checks)
        except Exception as e:  # noqa: BLE001
            checks.ok(f"{name}: ran to its end", False, repr(e)[:800])
    print(f"{checks.passed} passed, {len(checks.failed)} failed{': ' + '; '.join(checks.failed) if checks.failed else ''}")
    return checks.failed


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("what", choices=("write", "deploy", "check", "remove"))
    parser.add_argument("dir", nargs="?")
    parser.add_argument("--domain", default="example.com")
    parser.add_argument("--prefix", default="fwtest-")
    parser.add_argument("--old", default="")
    parser.add_argument("--cli", default="forkrail")
    parser.add_argument("--aws", default="aws")
    parser.add_argument("--only", default="", help="comma-separated: " + ", ".join(CHECKS))
    args = parser.parse_args()
    if len(args.prefix) < 3:
        parser.error("--prefix: at least 3 characters, so nothing else is ever touched")
    if args.what != "remove" and not args.dir:
        parser.error(f"{args.what} DIR")
    live = Live(args)
    if args.what == "write":
        for name in NAMES:
            os.makedirs(os.path.join(args.dir, name), exist_ok=True)
            for path, text in {"package.json": json.dumps({"private": True, "type": "module"}), "vercel.json": json.dumps(APP_CONFIG, indent=2), "server.mjs": APP}.items():
                with open(os.path.join(args.dir, name, path), "w") as f:
                    f.write(text)
    elif args.what == "deploy":
        def one(name):
            live.cli("deploy", os.path.join(args.dir, name), "--prod", "--project", live.prefix + name)
            return f"deployed {live.prefix}{name}"

        with cf.ThreadPoolExecutor(2) as pool:
            for line in pool.map(one, NAMES):
                print(line, flush=True)
    elif args.what == "check":
        sys.exit(1 if check(live, set(filter(None, args.only.split(",")))) else 0)
    else:
        for name in NAMES:
            print(live.prefix + name, live.cli("rm", "--project", live.prefix + name, "--yes", check=False).stdout.strip()[-300:])


if __name__ == "__main__":
    main()
