#!/usr/bin/env python3
"""Phase 0's proof, run on a test server that deploy/server/setup.sh has made ready (as root, with
nothing else on it): what a box refuses, what floods inside one do to its neighbour, what sleeping
and waking cost, and what a build that takes everything does to a live app.

    python3 proof.py BAD_APP_DIR NODE_APP_DIR [deploy] [attack] [floods] [sleep] [build]

BAD_APP_DIR is bad-app beside this file; NODE_APP_DIR is test-apps/node-http. It deploys them with
the server's own `forkrail` (`deploy`, needed once) and asks the router for them inside the server,
by host name.
"""

import hashlib
import http.client
import json
import os
import socket
import subprocess
import sys
import threading
import time

DATA = "/var/lib/forkrail"
HELPER = "/run/forkrail/helper.sock"
# Where the router answers the server's own programs (FORKRAIL_LISTEN).
ROUTER = ("198.18.0.1", 9005)
APPS = "/sys/fs/cgroup/forkrail.slice/forkrail-apps.slice"
SLEEPERS = [f"app{n}" for n in range(1, 14)]
HARD = "a \"b\" 'c' $HOME \\n `x` #z %s"
ENV = {"PLAIN": "v1", "QUOTED": HARD, "LINES": "one\ntwo", "UNI": "é✓"}
# The last of the builds' boxes: the server's own builds use the first.
BUILD = 4000
BUILDER = "/usr/local/lib/forkrail/forkrail-builder"
UNITS = ("forkrail-router", "forkrail-helper", "forkrail-server")
failed = []


def check(name, good, detail=""):
    print(f"{'ok  ' if good else 'FAIL'} {name}{': ' + str(detail) if detail != '' else ''}", flush=True)
    if not good:
        failed.append(name)


def ask(app, path, timeout=120):
    """Status (0 when there's no answer), milliseconds, body."""
    started = time.monotonic()
    connection = http.client.HTTPConnection(*ROUTER, timeout=timeout)
    try:
        connection.request("GET", path, headers={"host": f"{app}.{DOMAIN}"})
        response = connection.getresponse()
        body = response.read()
        return response.status, (time.monotonic() - started) * 1000, body
    except OSError as e:
        return 0, (time.monotonic() - started) * 1000, str(e).encode()
    finally:
        connection.close()


def helper(job):
    with socket.socket(socket.AF_UNIX) as s:
        s.settimeout(60)
        s.connect(HELPER)
        s.sendall(json.dumps(job).encode() + b"\n")
        return json.loads(s.makefile().readline())


def forkrail(*args, stdin=""):
    done = subprocess.run(["forkrail", *args], input=stdin, capture_output=True, text=True)
    if done.returncode:
        sys.exit(f"forkrail {' '.join(args)}: {done.stdout}{done.stderr}")
    return done.stdout


def settings(file):
    with open(f"/etc/forkrail/{file}") as f:
        return dict(line.rstrip("\n").split("=", 1) for line in f if "=" in line)


def deploy(bad_app, node_app):
    print("== deploy: the test apps, built on this server")
    for name, value in ENV.items():
        forkrail("env", "add", "bad1", name, stdin=value)
    times = []
    for name in ["live", "bad1", "bad2", *SLEEPERS]:
        started = time.monotonic()
        forkrail("deploy", bad_app if name.startswith("bad") else node_app, "--prod", "--project", name, "--memory", "512")
        times.append(time.monotonic() - started)
    print(f"     {len(times)} deploys: the first {times[0]:.1f} s, the median {sorted(times)[len(times) // 2]:.1f} s")


class Visitors:
    """Someone who asks `app` for a page all the while, and how long each answer took."""

    def __init__(self, app, every=0.05):
        self.app, self.every, self.times, self.errors, self.on = app, every, [], 0, True
        self.thread = threading.Thread(target=self.run)

    def run(self):
        while self.on:
            status, ms, _ = ask(self.app, "/hello", 30)
            self.times.append(ms)
            self.errors += status != 200
            time.sleep(self.every)

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *_):
        self.on = False
        self.thread.join()

    def __str__(self):
        t = sorted(self.times)
        at = lambda p: t[min(int(len(t) * p), len(t) - 1)]
        return f"{len(t)} requests, {self.errors} failed, median {at(0.5):.0f} ms, 99th {at(0.99):.0f} ms, slowest {t[-1]:.0f} ms"


def cgroup(slot, file):
    try:
        with open(f"{APPS}/forkrail-box-{slot}.service/{file}") as f:
            return f.read().strip()
    except OSError:
        return None


def boxes():
    """Slot → the project it runs."""
    out = {}
    for box in helper({"do": "list"}).get("boxes", []):
        out[box["slot"]] = ""
        for pid in (cgroup(box["slot"], "cgroup.procs") or "").split():
            try:
                with open(f"/proc/{pid}/environ") as f:
                    out[box["slot"]] = next(v.split("=", 1)[1].removeprefix("forkrail-app-") for v in f.read().split("\0") if v.startswith("AWS_LAMBDA_FUNCTION_NAME="))
                break
            except (OSError, StopIteration):
                pass
    return out


def own_memory():
    """What Forkrail's own programs keep in memory for themselves, in MB."""
    out = {}
    for unit in UNITS:
        pid = subprocess.run(["systemctl", "show", "-P", "MainPID", unit], capture_output=True, text=True).stdout.strip()
        with open(f"/proc/{pid}/smaps_rollup") as f:
            fields = {l.split(":")[0]: int(l.split()[1]) for l in f if l.endswith("kB\n")}
        out[unit] = (round(fields["Pss"] / 1024, 1), round(fields["Pss_Anon"] / 1024, 1))
    return out


def meminfo():
    with open("/proc/meminfo") as f:
        fields = {l.split(":")[0]: int(l.split()[1]) // 1024 for l in f}
    return {"total": fields["MemTotal"], "available": fields["MemAvailable"], "swap used": fields["SwapTotal"] - fields["SwapFree"]}


def start_build(script, memory):
    """Run `script` in a build's box, in the builder's place: the box keeps the file it began with."""
    os.rename(BUILDER, f"{BUILDER}.kept")
    try:
        with open(BUILDER, "w") as f:
            f.write(script)
        os.chmod(BUILDER, 0o755)
        return helper({"do": "start", "slot": BUILD, "kind": "build", "id": "hungry", "language": "none", "memory_mb": memory, "env": {"PATH": "/var/lang/bin:/usr/bin:/bin"}})
    finally:
        os.rename(f"{BUILDER}.kept", BUILDER)


def stop_build():
    helper({"do": "stop", "slot": BUILD})


def base():
    """The shared base as it is: every name in it, with its size, rights and time."""
    listing = subprocess.run(["find", f"{DATA}/base/", "-printf", "%p %s %m %u %T@\\n"], capture_output=True, check=True).stdout
    return hashlib.sha256(listing).hexdigest()


def attack():
    print("== attack: a deliberately bad app inside a box, with a build running")
    started = start_build("#!/bin/bash\necho secret > ./secret\nsleep 600\n", 256)
    check("the build starts", started.get("ok"), started.get("error", ""))
    status, _, body = ask("bad1", "/env")
    env = json.loads(body) if status == 200 else {}
    check("variables arrive as they were set", {k: env.get(k) for k in ENV} == ENV)
    status, _, body = ask("bad2", "/listen")
    neighbour = json.loads(body)
    print("     the neighbour:", neighbour)
    server = subprocess.run(["ip", "-4", "-o", "route", "get", "1.1.1.1"], capture_output=True, text=True).stdout.split("src ")[1].split()[0]
    status, _, body = ask("bad1", f"/attack?peer={neighbour['address']}&server={server}", 300)
    results = json.loads(body)["results"] if status == 200 else []
    through = [r for r in results if not r["refused"]]
    for r in through:
        print("     GOT THROUGH", r["name"], "|", r["how"])
    check("every attempt refused", results and not through, f"{len(results) - len(through)} of {len(results)}")
    check("the build ran beside it", os.path.exists(f"/run/forkrail/scratch/{BUILD}/secret") and BUILD in boxes())
    stop_build()


def floods():
    print("== floods inside a box, with a neighbour being visited")
    ask("live", "/hello")
    for path, what in [("/forks", "processes"), ("/tmp", "a full /tmp"), ("/connections", "connections to the router"), ("/memory", "memory"), ("/spin?s=10", "every processor")]:
        with Visitors("live") as visitors:
            time.sleep(1)
            status, ms, body = ask("bad1", path, 180)
            time.sleep(10 if "spin" in path else 1)
        print(f"     {what}: {status} in {ms:.0f} ms, {body.decode(errors='replace')[:160]!r}")
        check(f"the neighbour under {what}", visitors.errors == 0, visitors)
        if path == "/tmp":
            # Half of the box's memory, and in memory: not systemd's own, whose size is another.
            check("a full /tmp is the helper's", status == 200 and json.loads(body)["mb"] == 256, body[:80])
        status, ms, _ = ask("bad1", "/ok")
        check("the bad app is back afterwards", status == 200, f"{status} in {ms:.0f} ms")
    print("     refused connections by the kernel:", subprocess.run("nft list ruleset | grep -c 198.18; cat /proc/sys/net/netfilter/nf_conntrack_count /proc/sys/net/netfilter/nf_conntrack_max", shell=True, capture_output=True, text=True).stdout.split())


def states():
    out = {}
    for slot, app in boxes().items():
        out[app] = {"slot": slot, "frozen": "frozen 1" in (cgroup(slot, "cgroup.events") or ""), "mb": round(int(cgroup(slot, "memory.current") or 0) / 1048576, 1), "swap_mb": round(int(cgroup(slot, "memory.swap.current") or 0) / 1048576, 1)}
    return out


def sleep():
    print("== sleep: 13 apps, three of them visited")
    print("     memory with no app:", meminfo(), "Forkrail (whole, its own):", own_memory())
    cold = []
    for app in SLEEPERS:
        status, ms, _ = ask(app, "/hello")
        check(f"{app} starts", status == 200, f"{ms:.0f} ms")
        cold.append(ms)
    print("     all just started:", meminfo())
    awake = SLEEPERS[:3]
    warm = []
    end = time.monotonic() + 90
    while time.monotonic() < end:
        for app in awake:
            warm.append(ask(app, "/hello")[1])
        time.sleep(1)
    now = states()
    asleep = {k: v for k, v in now.items() if k in SLEEPERS and k not in awake}
    check("the others sleep in swap", len(asleep) == 10 and all(v["frozen"] and v["swap_mb"] > 0 for v in asleep.values()), asleep)
    print("     awake:", {k: v for k, v in now.items() if k in awake})
    print("     memory:", meminfo(), "Forkrail (whole, its own):", own_memory())
    # The rest of the whole are the programs' own files, which the kernel lets go of when it's short.
    check("Forkrail keeps under 40 MB for itself", sum(own for _, own in own_memory().values()) < 40, own_memory())
    # The kernel keeps a copy of what it moved to swap until something needs the room. For half of
    # them, act as if something did.
    copied, moved = SLEEPERS[3:8], SLEEPERS[8:]
    for app in moved:
        try:
            with open(f"{APPS}/forkrail-box-{now[app]['slot']}.service/memory.reclaim", "w") as f:
                f.write("64M")
        except BlockingIOError:
            pass  # It gave less than was asked for: there wasn't more.
    then = states()
    check("asleep, they keep little memory once it's needed", all(then[app]["mb"] < 6 for app in moved), {app: then[app]["mb"] for app in moved})
    print("     memory:", meminfo())
    wake = {}
    for how, apps in [("a copy still in memory", copied), ("from disk", moved)]:
        for app in apps:
            status, ms, _ = ask(app, "/hello")
            check(f"{app} wakes, {how}", status == 200, f"{ms:.0f} ms")
            wake.setdefault(how, []).append(ms)
    middle = lambda t: sorted(t)[len(t) // 2]
    print(f"     median ms: cold start {middle(cold):.0f}, already awake {middle(warm):.0f}, woken " + ", ".join(f"{how} {middle(t):.0f} (slowest {max(t):.0f})" for how, t in wake.items()))
    time.sleep(12)
    app = SLEEPERS[0]
    ask(app, "/hello")
    time.sleep(13)
    status, ms, _ = ask(app, "/hello")
    print(f"     frozen but still in memory: {status} in {ms:.0f} ms")


HUNGRY = """#!/bin/bash
# A build that takes all the memory, processor and disk there is.
for i in 1 2 3 4; do node -e 'const h=[];for(;;)h.push(Buffer.alloc(16<<20,Math.random()*255))' & done
for i in 1 2 3 4 5 6 7 8; do node -e 'for(;;);' & done
dd if=/dev/zero of=./fill bs=1M count=3000 &
sleep {seconds}
"""


def build():
    print("== build: one that takes everything, beside an app being visited")
    total = meminfo()["total"]
    ask("live", "/hello")
    with Visitors("live") as quiet:
        time.sleep(15)
    print("     before:", quiet)
    for name, memory in [("capped at half the server", total // 2), ("allowed all of it", total)]:
        started = start_build(HUNGRY.format(seconds=40), memory)
        check(f"the build starts ({name}, {memory} MB)", started.get("ok"), started.get("error", ""))
        lowest = 10**9
        with Visitors("live") as visitors:
            for _ in range(35):
                time.sleep(1)
                lowest = min(lowest, meminfo()["available"])
        still = BUILD in boxes()
        check(f"the live app during it", visitors.errors == 0, visitors)
        print(f"     least memory available: {lowest} MB; the build {'still runs' if still else 'was ended'}; Forkrail: {own_memory()}")
        stop_build()
        time.sleep(3)
    restarts = subprocess.run(["systemctl", "show", "-P", "NRestarts", *UNITS], capture_output=True, text=True).stdout.split()
    check("router, helper and server never restarted", restarts == ["0"] * len(UNITS), restarts)


def main():
    global DOMAIN
    bad_app, node_app, *steps = sys.argv[1:]
    DOMAIN = settings("server.env")["FORKRAIL_BASE_DOMAIN"]
    with open("/etc/os-release") as f:
        name = next(l.split("=")[1].strip().strip('"') for l in f if l.startswith("PRETTY_NAME"))
    print(f"{name}, kernel {os.uname().release}, {os.cpu_count()} processors, {meminfo()['total']} MB")
    before = base()
    for step in steps or ["deploy", "attack", "floods", "sleep", "build"]:
        {"deploy": lambda: deploy(bad_app, node_app), "attack": attack, "floods": floods, "sleep": sleep, "build": build}[step]()
    check("nothing any box did changed the shared base", base() == before)
    print(f"\n{len(failed)} failed" + "".join(f"\n- {f}" for f in failed))
    sys.exit(bool(failed))


main()
