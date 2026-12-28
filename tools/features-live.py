#!/usr/bin/env python3
"""The smaller features of a running install, through a signed-in `forkrail` and as a visitor:
redirects, routing rules, the cache, deleting and restoring a deployment, going back to an earlier
one, and private deployments with every way in.

    python3 tools/features-live.py            all of them (--only redirects,routes,... for some)
    python3 tools/features-live.py asleep     a server only: --count previews of an app that holds
                                              80 MB each, visited once and then left alone. Every
                                              one still answers, however little memory there is.
    python3 tools/features-live.py forget     deletes the test project

--project is the test project's name, --cli the forkrail command (`forkrail`). The addresses are the
ones `forkrail deploy --json` gives, so it runs with and without a domain. Certificates aren't
checked: a test install may have none that anybody trusts. Needs Python 3.9 and nothing else.
"""

import argparse
import concurrent.futures
import http.client
import importlib.util
import json
import os
import re
import shlex
import ssl
import subprocess
import sys
import tempfile
import time
from urllib.parse import urlsplit

spec = importlib.util.spec_from_file_location("jobs_live", os.path.join(os.path.dirname(os.path.abspath(__file__)), "jobs-live.py"))
jobs = importlib.util.module_from_spec(spec)
spec.loader.exec_module(jobs)
Checks, eventually = jobs.Checks, jobs.eventually

SMALL = """import http from 'node:http';
http.createServer((req, res) => {
  if (req.url === '/where') return res.end(process.env.VERCEL_PROJECT_PRODUCTION_URL);
  if (req.url.startsWith('/kept')) res.setHeader('cache-control', 's-maxage=600').setHeader('cache-tag', 'one,two');
  res.setHeader('content-type', 'text/html').end(`<p>${req.url} ${process.hrtime.bigint()} version-${process.env.WHICH ?? 'none'}</p>`);
}).listen(process.env.PORT);
"""
# What doesn't compress, as a larger app's memory; each visit reads all of it.
LARGE = """import http from 'node:http';
import { randomBytes } from 'node:crypto';
const held = Array.from({ length: 80 }, () => randomBytes(1 << 20));
http.createServer((req, res) => {
  let sum = 0;
  for (const part of held) for (let i = 0; i < part.length; i += 4096) sum += part[i];
  res.end(`held ${held.length} ${sum}`);
}).listen(process.env.PORT);
"""

ANYONE = ssl.create_default_context()
ANYONE.check_hostname, ANYONE.verify_mode = False, ssl.CERT_NONE


def get(url, headers=None, method="GET", timeout=60):
    at = urlsplit(url)
    connection = http.client.HTTPSConnection(at.hostname, at.port or 443, timeout=timeout, context=ANYONE)
    try:
        connection.request(method, (at.path or "/") + (f"?{at.query}" if at.query else ""), headers={"accept": "text/html", **(headers or {})})
        answer = connection.getresponse()
        return answer.status, {name.lower(): value for name, value in answer.getheaders()}, answer.read().decode(errors="replace")
    finally:
        connection.close()


def gone(url):
    """Answers that it isn't there, or not at all: without a domain its port closes."""
    try:
        return get(url)[0] in (404, 410)
    except OSError:
        return True


def answers(url):
    try:
        return get(url)[0] == 200
    except OSError:
        return False


class Live:
    def __init__(self, args):
        self.words, self.project = shlex.split(args.cli), args.project
        self.dir = tempfile.mkdtemp(prefix="forkrail-features-")

    def cli(self, *words, given=None, check=True):
        run = subprocess.run([*self.words, *words], capture_output=True, text=True, input=given, timeout=900)
        if check and run.returncode != 0:
            raise RuntimeError(f"forkrail {' '.join(words)}: {(run.stdout + run.stderr)[-600:]}")
        return run.stdout + run.stderr

    def write(self, source):
        for name, text in (("package.json", '{"private": true, "type": "module"}'), ("server.mjs", source)):
            with open(os.path.join(self.dir, name), "w") as f:
                f.write(text)

    def deploy(self, source, *flags):
        """The new deployment's id and first address."""
        self.write(source)
        run = subprocess.run([*self.words, "deploy", self.dir, "--project", self.project, "--json", *flags], capture_output=True, text=True, timeout=1800)
        if run.returncode != 0:
            raise RuntimeError(f"forkrail deploy: {(run.stdout + run.stderr)[-600:]}")
        made = json.loads(run.stdout)
        return made["id"], made["urls"][0]


def redirects(live, checks, app, _):
    live.cli("redirects", "add", live.project, "/old", "/new?x=1")
    checks.ok("a redirect isn't live before it's published", get(app + "/old")[0] == 200)
    live.cli("redirects", "publish", live.project)
    checks.ok("a published redirect is", eventually(lambda: get(app + "/old")[0] in (307, 308) and get(app + "/old")[1]["location"].endswith("/new?x=1")))
    live.cli("redirects", "rm", live.project, "/old")
    live.cli("redirects", "publish", live.project)
    checks.ok("and gone once it's removed", eventually(lambda: get(app + "/old")[0] == 200))


def routes(live, checks, app, _):
    live.cli("routes", "add", live.project, "gone", "--src", "/teapot", "--status", "418")
    live.cli("routes", "publish", live.project)
    checks.ok("a routing rule answers", eventually(lambda: get(app + "/teapot")[0] == 418))


def cache(live, checks, app, _):
    first = get(app + "/kept/1")[2]
    checks.ok("an answer is kept", get(app + "/kept/1")[2] == first)
    live.cli("cache", "dangerously-delete", "--project", live.project, "--tag", "one", "--yes")
    checks.ok("and made again once its tag is deleted", eventually(lambda: get(app + "/kept/1")[2] != first))
    second = get(app + "/kept/2")[2]
    live.cli("cache", "purge", "--project", live.project, "--yes")
    checks.ok("and after a purge", eventually(lambda: get(app + "/kept/2")[2] != second))


def retention(live, checks, app, preview):
    (name, url) = preview
    live.cli("rm", name, "--yes")
    checks.ok("a deleted deployment is gone", eventually(lambda: gone(url)))
    live.cli("restore", name)
    checks.ok("and answers again once it's restored", eventually(lambda: answers(url)))


def rollback(live, checks, app, _):
    before = re.search(r"version-(\w+)", get(app)[2]).group(1)
    live.cli("env", "rm", live.project, "WHICH", check=False)
    live.cli("env", "add", live.project, "WHICH", given="second")
    live.deploy(SMALL, "--prod")
    checks.ok("the next version is live when `deploy` ends", "version-second" in get(app)[2])
    began = time.time()
    live.cli("rollback", live.project)
    checks.ok("the one before is live when `rollback` ends", f"version-{before}" in get(app)[2], f"{time.time() - began:.1f} s")
    live.cli("env", "rm", live.project, "WHICH", check=False)


def protection(live, checks, app, preview):
    project, preview = live.project, preview[1]

    def closed(url, **how):
        status, _, body = get(url, **how)
        return status in (302, 303, 307, 401) and "version-" not in body

    try:
        live.cli("protection", "set", project, "--scope", "standard", "--members", "on")
        checks.ok("a preview asks for a sign-in", eventually(lambda: closed(preview)))
        checks.ok("production doesn't", get(app)[0] == 200)
        live.cli("protection", "set", project, "--scope", "all")
        checks.ok("production does too, once it's protected", eventually(lambda: closed(app)))
        for name, url in (("production", app), ("a preview", preview)):
            checks.ok(f"`forkrail curl` gets in to {name}", " 200" in live.cli("curl", url, "--", "-ski").splitlines()[0])

        secret = re.search(r"\b[A-Za-z0-9_-]{24,}\b", live.cli("protection", "bypass", "add", project)).group(0)
        by = {"x-forkrail-protection-bypass": secret}
        checks.ok("a bypass secret gets in", eventually(lambda: get(app, by)[0] == 200))
        checks.ok("another doesn't", closed(app, headers={"x-forkrail-protection-bypass": secret[:-2] + "xx"}))
        checks.ok("nor none", closed(app))
        checks.ok("it does under Vercel's own name", get(app, {"x-vercel-protection-bypass": secret})[0] == 200)
        status, headers, _ = get(app, {**by, "x-forkrail-set-bypass-cookie": "true"})
        cookie = headers.get("set-cookie", "").split(";")[0]
        checks.ok("and gives a cookie that gets in by itself", bool(cookie) and get(app, {"cookie": cookie})[0] == 200, status)
        kept = re.search(r"\b[0-9a-f]{8,}\b", live.cli("protection", "show", project)).group(0)
        live.cli("protection", "bypass", "rm", project, kept)
        checks.ok("a removed one doesn't get in", eventually(lambda: closed(app, headers=by)))
        checks.ok("nor its cookie", closed(app, headers={"cookie": cookie}))

        live.cli("protection", "set", project, "--options-paths", "/api")
        checks.ok("OPTIONS passes on the paths that allow it", eventually(lambda: get(app + "/api/x", method="OPTIONS")[0] == 200))
        checks.ok("and nothing else does there", closed(app + "/api/x"))
    finally:
        live.cli("protection", "set", project, "--options-paths", "", "--scope", "off", check=False)
    checks.ok("open again", eventually(lambda: get(app)[0] == 200 and get(preview)[0] == 200))


def asleep(live, checks, count, at_once):
    began, urls = time.time(), []
    live.write(LARGE)
    for n in range(count):
        # Its last address, with AWS credentials too, for which there's no JSON.
        urls.append(re.findall(r"^https://\S+$", live.cli("deploy", live.dir, "--project", live.project), re.M)[-1])
        status, _, body = get(urls[-1])
        print(f"     {n + 1} of {count} at {time.time() - began:.0f} s: {status} {body[:7]}", flush=True)

    def visit(url):
        t = time.time()
        try:
            status, _, body = get(url, timeout=120)
            return status == 200 and body.startswith("held 80"), time.time() - t
        except OSError as e:
            return False, repr(e)

    for name, workers in (("one after the other", 1), (f"{at_once} at once", at_once)):
        with concurrent.futures.ThreadPoolExecutor(workers) as pool:
            seen = list(pool.map(visit, urls))
        took = sorted(t for good, t in seen if good)
        checks.ok(f"each of {count} previews answers, {name}", all(good for good, _ in seen), f"half in {took[len(took) // 2]:.2f} s, the slowest {took[-1]:.2f} s" if took else seen[:3])


ALL = {f.__name__: f for f in (redirects, routes, cache, retention, rollback, protection)}


def main():
    ask = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ask.add_argument("what", nargs="?", choices=("check", "asleep", "forget"), default="check")
    ask.add_argument("--project", default="features-live")
    ask.add_argument("--cli", default="forkrail")
    ask.add_argument("--only", help=f"some of {','.join(ALL)}")
    ask.add_argument("--count", type=int, default=30, help="previews for `asleep`")
    ask.add_argument("--at-once", type=int, default=6, help="visits at the same time for `asleep`")
    args = ask.parse_args()
    live, checks = Live(args), Checks()
    if args.what == "forget":
        return print(live.cli("rm", "--project", args.project, "--yes"))
    if args.what == "asleep":
        asleep(live, checks, args.count, args.at_once)
    else:
        only = args.only.split(",") if args.only else list(ALL)
        made, preview = live.deploy(SMALL, "--prod")[1], live.deploy(SMALL)
        app = f"https://{get(made + '/where')[2]}"
        checks.ok("deployed", get(app)[0] == 200 and get(preview[1])[0] == 200, app)
        for name in only:
            try:
                ALL[name](live, checks, app, preview)
            except Exception as e:  # the others still run
                checks.ok(f"{name} to its end", False, e)
    print(f"{checks.passed} passed, {len(checks.failed)} failed" + "".join(f"\n  {name}" for name in checks.failed))
    sys.exit(1 if checks.failed else 0)


if __name__ == "__main__":
    main()
