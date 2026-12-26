#!/usr/bin/env python3
"""WebSockets on a running install: the framework checks of tools/websocket-frameworks.py and what
only a real install shows (spend, pauses, protection, the firewall, floods, a release's drain),
over TLS from this computer.

    python3 tools/websocket-live.py write DIR                 the test apps, one folder each
    python3 tools/websocket-live.py deploy DIR                deploys them to production, as PREFIX + name
    python3 tools/websocket-live.py check [--only a,b]        every check, one line each
    python3 tools/websocket-live.py hold [--seconds 900]      keeps sockets open and says how each ends
    python3 tools/websocket-live.py remove                    deletes the test projects

--domain is the install's apps domain (`example.com` for `my-app.example.com`), --prefix what the
test projects' names start with, --cli the forkrail command (`forkrail --aws`). Only projects with
the prefix are ever changed or deleted. Needs Python 3.9 and no packages. The install counts a
month's spend by project name, a deleted project's too: for `budget`, a prefix not used that month.
"""

import argparse
import concurrent.futures as cf
import http.client
import importlib.util
import json
import os
import shlex
import socket
import ssl
import subprocess
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("websocket_frameworks", os.path.join(HERE, "websocket-frameworks.py"))
fw = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fw)
base = fw.check
TLS = ssl.create_default_context()

NODE = {"type": "module", "private": True}
# What each app installs.
PACKAGES = {
    "express": {"express": "^5.3.0", "ws": "^8.23.0"},
    "sio": {"socket.io": "^4.8.4"},
    # @hono/node-ws asks for Hono 4: npm refuses it beside 5, which it runs with all the same.
    "hono": {"hono": "^4.6.0", "@hono/node-server": "^2.2.0", "@hono/node-ws": "^1.3.2"},
    "fns": {"@vercel/functions": "^4.0.8", "ws": "^8.23.0", "hono": "^5.0.5", "@hono/node-server": "^2.2.0"},
}
NEXT = {
    "package.json": json.dumps({"private": True, "scripts": {"build": "next build"}, "dependencies": {"next": "^16.5.3", "react": "^19.2.0", "react-dom": "^19.2.0", "@vercel/functions": "^4.0.8", "ws": "^8.23.0"}}, indent=2),
    "app/layout.js": "export default function Layout({ children }) { return <html><body>{children}</body></html>; }\n",
    "app/page.js": "export default function Page() { return <p>next home</p>; }\n",
    "app/api/ws/route.js": """import { upgradeWebSocket } from '@vercel/functions';
export const dynamic = 'force-dynamic';
export async function GET(request) {
  if (request.headers.get('upgrade') !== 'websocket') return new Response('ws route page');
  const room = new URL(request.url).searchParams.get('room');
  return upgradeWebSocket((ws) => {
    ws.on('message', (m) => ws.send(`next:${m}:${room}`));
  });
}
""",
}
# websocket-check.py's app (no packages), once for most checks, once with a short maxDuration, once
# to be paused by its own budget.
PLAIN = ("live", "short", "budget")
SHORT_S = 20


def apps():
    """Each app's files."""
    out = {}
    for name, (entry, files) in fw.APPS.items():
        files = {p: s for p, s in files.items() if p != "functions.mjs"}
        if entry.endswith(".py"):
            files["requirements.txt"] = "fastapi\n"
        else:
            files["package.json"] = json.dumps({**NODE, "dependencies": PACKAGES[name]}, indent=2)
        out[name] = files
    out["next"] = NEXT
    for name in PLAIN:
        out[name] = {"package.json": json.dumps(NODE), "server.mjs": base.APP.replace("process.env.PROJECT", json.dumps(name))}
    return out


class Live:
    """The install: stands where the local router does in the framework checks."""

    port = 443

    def __init__(self, args):
        self.domain, self.prefix, self.cli_words = args.domain, args.prefix, shlex.split(args.cli)
        self.visitor = None

    def host(self, name):
        """`express.test` (the checks' name for an app) or `express`: the app's address here."""
        name = name[: -len(".test")] if name.endswith(".test") else name
        return name if "." in name else f"{self.prefix}{name}.{self.domain}"

    def cli(self, *words, check=True, timeout=900):
        run = subprocess.run([*self.cli_words, *words], capture_output=True, text=True, timeout=timeout)
        if check and run.returncode != 0:
            raise RuntimeError(f"forkrail {' '.join(words)}: {run.stdout[-800:]}{run.stderr[-800:]}")
        return run.stdout + run.stderr


LIVE = None


class Checks(base.Checks):
    """With the numbers of what passed too: on an install they're half the point."""

    def ok(self, name, good, detail=""):
        super().ok(f"{name}  {detail}" if good and detail else name, good, detail)


class WS(base.WS):
    """The client over TLS, to the install."""

    rcvbuf = None

    def __init__(self, port, host, path, headers=None, timeout=30, key=True, source=None):
        super().__init__(port, LIVE.host(host), path, headers, timeout, key, source)

    def connect(self, port, host, timeout, source):
        raw = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        if self.rcvbuf:
            raw.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, self.rcvbuf)
        raw.settimeout(timeout)
        raw.connect((host, port))
        return TLS.wrap_socket(raw, server_hostname=host)


class SlowWS(WS):
    rcvbuf = 16 << 10


def http_get(port, host, path, headers=None, timeout=60):
    host = LIVE.host(host)
    conn = http.client.HTTPSConnection(host, port, timeout=timeout, context=TLS)
    try:
        conn.request("GET", path, headers=headers or {})
        r = conn.getresponse()
        hs = {}
        for k, v in r.getheaders():
            hs.setdefault(k.lower(), []).append(v)
        return r.status, hs, r.read()
    finally:
        conn.close()


fw.WS, fw.http = WS, http_get


def end_of(ws, seconds):
    """How a socket ends within `seconds`, reading what comes: its close code, or `cut`."""
    until = time.time() + seconds
    try:
        while time.time() < until:
            ws.sock.settimeout(max(0.1, until - time.time()))
            opcode, payload = ws.message()
            if opcode == 8:
                return int.from_bytes(payload[:2], "big") if len(payload) >= 2 else 1005
    except socket.timeout:
        return "open"
    except (ConnectionError, OSError):
        return "cut"
    return "open"


def ends_of(sockets, seconds):
    with cf.ThreadPoolExecutor(max(1, len(sockets))) as pool:
        return list(pool.map(lambda ws: end_of(ws, seconds), sockets))


def upgrade(name, path, headers=None):
    """An upgrade's status, and the socket if it opened. `closed`: the connection was closed first."""
    try:
        ws = WS(443, name, path, headers)
    except (ConnectionError, OSError) as e:
        return "closed", e
    return ws.status, ws


def eventually(what, seconds=30, every=1.0):
    until = time.time() + seconds
    while True:
        got = what()
        if got or time.time() > until:
            return got
        time.sleep(every)


def handshake(live, checks):
    spoof = {k: "spoofed" for k in (
        "X-Forkrail-Answer-Status", "X-Forkrail-Route", "X-Forkrail-Function", "X-Forkrail-Visitor", "X-Forkrail-Loop",
        "X-Forkrail-Request-Id", "X-Vercel-IP-Country", "X-Vercel-Forwarded-For", "X-Vercel-Id", "X-Middleware-Subrequest")}
    spoof |= {"X-Forwarded-For": "6.6.6.6", "X-Real-IP": "6.6.6.6", "Cookie": "sid=1", "Origin": "https://elsewhere.example"}
    status, ws = upgrade("live", "/chat?room=1", spoof)
    checks.ok("handshake: 101", status == 101, str(status))
    checks.ok("handshake: the accept is this key's", ws.h("sec-websocket-accept") == base.accept_of(ws.key), str(ws.headers))
    leaked = [k for k in ws.headers if k.startswith("x-middleware-") or (k.startswith("x-forkrail-") and k not in ("x-forkrail-request-id", "x-forkrail-deployment"))]
    checks.ok("handshake: no platform header of the app's making reaches the visitor", not leaked, str(leaked))
    ws.text("headers")
    seen = json.loads(ws.message()[1])["headers"]
    ws.end()
    kept = {k: v for k, v in seen.items() if "spoofed" in str(v)}
    checks.ok("headers: none of 10 platform headers a visitor sends reaches the app", not kept, str(kept))
    checks.ok("headers: the visitor's address is the real one", "6.6.6.6" not in json.dumps(seen) and seen.get("x-forwarded-for") == live.visitor, f"{seen.get('x-forwarded-for')} / {live.visitor}")
    checks.ok("headers: the visitor's cookie and Origin reach the app", seen.get("cookie") == "sid=1" and seen.get("origin") == "https://elsewhere.example", str(seen))


def frames(live, checks):
    _, ws = upgrade("live", "/echo")
    for i in range(200):
        ws.text(f"m{i}")
    got = [ws.message()[1].decode() for _ in range(200)]
    checks.ok("frames: 200 messages back in order", got == [f"live:m{i}" for i in range(200)], str(got[:3]))
    big = os.urandom(1 << 20)
    ws.send(2, big)
    checks.ok("frames: a 1 MB message back whole", ws.message() == (2, big))
    ws.text("close:4001:bye")
    code, reason = ws.closed_with()
    checks.ok("frames: the app's close 4001 reaches the visitor", (code, reason) == (4001, b"bye"), f"{code} {reason!r}")
    ws.end()
    status, ws = upgrade("live", "/refuse")
    checks.ok("refused: the app's own 403", status == 403 and ws.body == b"no, sir", f"{status}")
    status, ws = upgrade("live", "/page")
    checks.ok("refused: the app's page to an upgrade", status == 200 and ws.body == b"just a page.", f"{status}")
    status, ws = upgrade(f"{live.prefix}nobody-here.{live.domain}", "/")
    checks.ok("refused: a project that isn't there", status == 404, f"{status}")


def isolation(live, checks):
    def one(i):
        name = ("live", "budget")[i % 2]
        _, ws = upgrade(name, f"/room?i={i}")
        for n in range(20):
            ws.text(f"{i}-{n}")
        got = [ws.message()[1].decode() for _ in range(20)]
        ws.end()
        return got == [f"{name}:{i}-{n}" for n in range(20)]

    with cf.ThreadPoolExecutor(40) as pool:
        good = sum(pool.map(one, range(40)))
    checks.ok("isolation: 40 sockets of two projects at once, each only gets its own answers", good == 40, f"{good} of 40")


def limit(live, checks):
    status, ws = upgrade("short", "/limit")
    opened = time.time()
    ended = end_of(ws, SHORT_S + 15) if status == 101 else status
    took = time.time() - opened
    checks.ok(f"limit: a socket closes with 1012 at its maxDuration ({SHORT_S} s)", ended == 1012 and abs(took - SHORT_S) < 3, f"{ended} after {took:.1f} s")


def firewall(live, checks):
    name = live.prefix + "live"
    shown = live.cli("firewall", "show", name)
    if "ws-blocked" not in shown:
        live.cli("firewall", "rule", "add", name, "--name", "ws-blocked", "--if", "path eq /blocked", "--then", "deny")
        live.cli("firewall", "rule", "add", name, "--name", "ws-limited", "--if", "path eq /limited", "--then", "rate_limit", "--requests", "5", "--window", "60", "--key", "ip")
        live.cli("firewall", "publish", name)
    refused = eventually(lambda: upgrade("live", "/blocked")[0] == 403)
    checks.ok("firewall: a denied path refuses the upgrade (403)", refused)
    got = [upgrade("live", "/limited")[0] for _ in range(12)]
    # A window may turn over during the 12, never twice.
    checks.ok("firewall: a rate limit of 5 a minute counts upgrades and answers 429", 5 <= got.count(101) <= 10 and got.count(429) == 12 - got.count(101), str(got))
    status, _, _ = http_get(443, "live", "/echo")
    checks.ok("firewall: other paths go on", status == 200, str(status))


def protection(live, checks):
    name = live.prefix + "live"
    live.cli("protection", "set", name, "--scope", "all")
    try:
        got = eventually(lambda: (s := upgrade("live", "/protected")[0]) != 101 and s)
        checks.ok("protection: a protected deployment opens no socket to a stranger", got in (401, 302, 303, 307), str(got))
    finally:
        live.cli("protection", "set", name, "--scope", "off")
    checks.ok("protection: off again, sockets open", eventually(lambda: upgrade("live", "/protected")[0] == 101))


def pause(live, checks):
    name = live.prefix + "live"
    held = [upgrade("live", f"/held?i={i}")[1] for i in range(10)]
    with cf.ThreadPoolExecutor(1) as pool:
        ends = pool.submit(ends_of, held, 60)
        time.sleep(1)
        asked = time.time()
        live.cli("spend", "pause", name)
        got = ends.result()
    checks.ok("pause: every open socket closes with 1012", got == [1012] * 10, f"{got} within {time.time() - asked:.1f} s")
    try:
        status, _ = upgrade("live", "/held")
        checks.ok("pause: no new socket opens", status == 503, str(status))
    finally:
        live.cli("spend", "resume", name)
    checks.ok("pause: resumed, sockets open again", eventually(lambda: upgrade("live", "/held")[0] == 101, 60, 2))


def budget(live, checks):
    """The ledger counts sockets' bytes while they're open: a project's own budget of 2 cents ends
    the very sockets that spend it. Without the bytes, function time alone takes over half an hour.
    Needs about 1 MB/s from here: a slower connection doesn't spend it in time, and says so."""
    name, dollars = live.prefix + "budget", 0.02
    live.cli("spend", "budget", str(dollars), "--project", name)
    started, reached = time.time(), []
    got = [0] * 6

    def spend(i):
        """Megabytes, a few on their way at once, so the distance doesn't set the pace."""
        status, ws = upgrade("budget", f"/spend?i={i}")
        if status != 101:
            return status
        try:
            for _ in range(4):
                ws.text("flood:1000000")
            while time.time() - started < 400 and not (reached and time.time() - reached[0] > 20):
                opcode, payload = ws.message()
                if opcode == 8:
                    return int.from_bytes(payload[:2], "big")
                got[i] += len(payload)
                if not reached and sum(got) * 0.09e-9 >= dollars:
                    reached.append(time.time())
                ws.text("flood:1000000")
        except (ConnectionError, OSError):
            return "cut"
        return "open"

    try:
        status, quiet = upgrade("budget", "/quiet")
        with cf.ThreadPoolExecutor(len(got)) as pool:
            ends = list(pool.map(spend, range(len(got))))
        cost, took = sum(got) * 0.09e-9, time.time() - started
        late = time.time() - reached[0] if reached else 0.0
        said = f"{ends} after {sum(got) / 1e6:.0f} MB (${cost:.4f} of ${dollars}) in {took:.0f} s, {sum(got) / 1e6 / took:.1f} MB/s, {late:.1f} s past the budget"
        # A close can't go in the middle of a message, and a paused project's app sends no more of it.
        checks.ok("spend: sockets' bytes reach the ledger while they're open: the budget ends them within seconds", all(e in (1012, "cut") for e in ends) and late < 10, said)
        checks.ok("spend: a quiet socket of the project closes with 1012", status == 101 and end_of(quiet, 10) == 1012)
        shown = live.cli("spend", "show")
        line = next((l for l in shown.splitlines() if name in l), "")
        checks.ok("spend: paused by its own budget", "PAUSED" in line and "budget" in line.split("PAUSED")[-1], line)
        checks.ok("spend: other projects go on", upgrade("live", "/echo")[0] == 101)
    finally:
        live.cli("spend", "no-budget", name)
        live.cli("spend", "resume", name)


def slow(live, checks):
    """Visitors that ask for megabytes and read nothing, beside one of another project."""
    count, size = 60, 4_000_000
    stalled = []
    for i in range(count):
        try:
            ws = SlowWS(443, "live", f"/slow?i={i}")
            ws.text(f"flood:{size}")
            stalled.append(ws)
        except (ConnectionError, OSError):
            pass
    checks.ok(f"slow: {count} visitors ask for {size / 1e6:.0f} MB each and read nothing", len(stalled) == count, str(len(stalled)))
    _, ws = upgrade("budget", "/beside")
    worst, answered, pages, opened = 0.0, 0, 0, time.time()
    for i in range(15):
        at = time.time()
        ws.text(f"b{i}")
        answered += ws.message()[1] == f"budget:b{i}".encode()
        worst = max(worst, time.time() - at)
        pages += http_get(443, "live", "/")[0] == 200
        time.sleep(0.7)
    ws.end()
    checks.ok("slow: another project's socket and the same project's pages go on beside them", answered == 15 and pages == 15, f"{answered} and {pages} of 15, the slowest answer {worst * 1000:.0f} ms")
    time.sleep(max(0, 100 - (time.time() - opened)))
    # What was on its way when each was cut is still read first; none may still be open after.
    ends = ends_of(stalled, 30)
    checks.ok("slow: each is let go within a stall (60 s) and its grace", "open" not in ends, str({e: ends.count(e) for e in ends}))
    checks.ok("slow: the project's next socket opens and answers", eventually(lambda: upgrade("live", "/after")[0] == 101))


def flood(live, checks):
    """One address opening more sockets than the shield's 256 connections. Last: while they're open,
    this computer's own requests to the install are refused too."""
    with cf.ThreadPoolExecutor(50) as pool:
        got = list(pool.map(lambda i: upgrade("live", f"/flood?i={i}"), range(320)))
    held = [ws for status, ws in got if status == 101]
    checks.ok("flood: one address gets at most 256 connections", 200 <= len(held) <= 256 and len(held) < 320, f"{len(held)} of 320 opened")
    for ws in held:
        ws.end()
    checks.ok("flood: once they've gone, it's served again", eventually(lambda: upgrade("live", "/echo")[0] == 101, 60, 3))


FRAMEWORKS = (fw.express, fw.socketio, fw.hono, fw.functions, fw.fastapi, fw.nextjs)
CHECKS = {
    "frameworks": lambda live, checks: [guarded(run, live, checks) for run in FRAMEWORKS],
    "handshake": handshake, "frames": frames, "isolation": isolation, "limit": limit, "firewall": firewall,
    "protection": protection, "pause": pause, "budget": budget, "slow": slow, "flood": flood,
}


def guarded(run, live, checks):
    try:
        run(live, checks)
    except Exception as e:  # noqa: BLE001
        checks.ok(f"{run.__name__}: ran", False, repr(e))


def check(live, only):
    checks = Checks()
    live.visitor = json.loads(http_get(443, "live", "/headers")[2])["headers"]["x-forwarded-for"]
    for name, run in CHECKS.items():
        if not only or name in only:
            guarded(run, live, checks) if name != "frameworks" else run(live, checks)
    print(f"{checks.passed} passed, {checks.failed} failed")
    return checks.failed


def hold(live, seconds, count):
    """Sockets held through a release: how and when each ends, and that a new one opens after. A
    page of the same app is asked for every half second meanwhile."""
    until, lock, tally = time.time() + seconds, threading.Lock(), {}
    pages = {"ok": 0, "failed": []}

    def say(text):
        with lock:
            print(f"{time.strftime('%H:%M:%S')} {text}", flush=True)

    def visitor(i):
        while time.time() < until:
            status, ws = upgrade("live", f"/hold?i={i}")
            if status != 101:
                say(f"socket {i}: refused, {status}")
                time.sleep(5)
                continue
            opened = time.time()
            ended = end_of(ws, until - time.time())
            ws.end()
            with lock:
                tally[ended] = tally.get(ended, 0) + 1
            say(f"socket {i}: {ended} after {time.time() - opened:.1f} s")
            time.sleep(1)

    def page():
        while time.time() < until:
            try:
                status = http_get(443, "live", "/", timeout=10)[0]
            except OSError as e:
                status = repr(e)
            if status == 200:
                pages["ok"] += 1
            else:
                pages["failed"].append(status)
                say(f"page: {status}")
            time.sleep(0.5)

    threads = [threading.Thread(target=visitor, args=(i,)) for i in range(count)] + [threading.Thread(target=page)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    print(f"sockets ended: {tally}; pages: {pages['ok']} answered 200, {len(pages['failed'])} not")


def main():
    global LIVE
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("what", choices=("write", "deploy", "check", "hold", "remove"))
    parser.add_argument("dir", nargs="?")
    parser.add_argument("--domain", default="example.com")
    parser.add_argument("--prefix", default="wstest-")
    parser.add_argument("--cli", default="forkrail")
    parser.add_argument("--only", default="", help="comma-separated: " + ", ".join(CHECKS))
    parser.add_argument("--seconds", type=int, default=900)
    parser.add_argument("--count", type=int, default=20)
    args = parser.parse_args()
    if len(args.prefix) < 3:
        parser.error("--prefix: at least 3 characters, so nothing else is ever touched")
    LIVE = live = Live(args)
    names = list(apps())
    if args.what in ("write", "deploy") and not args.dir:
        parser.error(f"{args.what} DIR")
    if args.what == "write":
        for name, files in apps().items():
            for path, source in files.items():
                path = os.path.join(args.dir, name, path)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w") as f:
                    f.write(source)
    elif args.what == "deploy":
        def one(name):
            project = live.prefix + name
            at = time.time()
            try:
                if name == "short":
                    # A project has settings once it exists: they take effect with its next deployment.
                    live.cli("deploy", os.path.join(args.dir, name), "--prod", "--project", project)
                    live.cli("project", project, "--max-duration", str(SHORT_S))
                live.cli("deploy", os.path.join(args.dir, name), "--prod", "--project", project)
            except Exception as e:  # noqa: BLE001
                return f"FAILED {project}: {e}"
            return f"deployed {project} in {time.time() - at:.0f} s"

        with cf.ThreadPoolExecutor(3) as pool:
            done = []
            for line in pool.map(one, names):
                print(line, flush=True)
                done.append(line)
        sys.exit(any(l.startswith("FAILED") for l in done))
    elif args.what == "check":
        sys.exit(1 if check(live, set(filter(None, args.only.split(",")))) else 0)
    elif args.what == "hold":
        hold(live, args.seconds, args.count)
    else:
        for name in names:
            print(live.prefix + name, live.cli("rm", "--project", live.prefix + name, "--yes", check=False).strip()[-300:])


if __name__ == "__main__":
    main()
