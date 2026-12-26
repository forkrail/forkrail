#!/usr/bin/env python3
"""Do apps that use the Workflow SDK (`workflow`) work on forkrail unchanged? End-to-end, on a local
router with workers as local processes (the runtime and its Node shim, as on Lambda), queue
messages and workflow storage kept in the router's memory (`FORKRAIL_QUEUE=memory`):

- the SDK's own test app and test suite (`@workflow/world-testing`, Vercel's kit for anyone who
  writes a backend for the SDK), the app deployed as an app would be: the runtime gives it
  forkrail's backend (workflow-world.mjs, by `WORKFLOW_TARGET_WORLD`), and the deployment's queue
  consumer is the one the build adds for the SDK's flow route (workflows.rs). Every test of the
  suite calls the app through the router, so every step, sleep, hook and stream goes through the
  router's queue and the router's workflow store;
- then checks of our own: a second project can't read, resume or list the first one's runs, the
  flow route is private, and deliveries are in the access log.

Usage (after `cargo build -p forkrail-router -p forkrail-runtime`):
    python3 tools/workflow-check.py [--port 28590] [--tunnel-port 28553] [--keep] [--only addition]
Needs node and npm (installs the kit once into a temporary folder). Exit status 0 when every check
passed. The suite's tests that need a capability our backend doesn't claim (the in-band fence) or
another queue auth mode than ours (`skip`: only the router delivers) are skipped by the suite itself.
"""

import argparse
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
KIT = "@workflow/world-testing@5.1.19"
VITEST = "vitest@5.1.2"
BASE = "forkrail.test"
FLOW = "/.well-known/workflow/v1/flow"
KIT_DIST = "node_modules/@workflow/world-testing/dist"

# As the build adds it for an app that uses the SDK (workflows.rs `fallback`).
CONSUMERS = [{"path": FLOW, "group": "default", "topic": "__wkf_workflow_*", "file": "workflow", "retry_after_s": 5, "initial_delay_s": 0}]

# The suite's `startServer` spawns the kit's server itself; here the server is the deployment's
# app, behind the router, so it answers with the router's port instead (`localhost` is the
# deployment's host). Each test still gets its runs to itself: they're told apart by run id.
UTIL_PATCH = """export async function startServer(opts) {
    if (process.env.FORKRAIL_ROUTER_PORT) {
        return { state: 'listening', info: { port: Number(process.env.FORKRAIL_ROUTER_PORT) }, dataDir: '', getOutput: () => '' };
    }
"""

# The kit's app gets one route more: the dashboard's ask of a run (Cancel run, Run again), put on the
# flow route's line as the platform puts it (crates/cli/src/workflows.rs), the app's own World sending.
SERVER_HOOK = "    .post('/invoke', async (ctx) => {\n"
SERVER_PATCH = """    .post('/_ask', async (ctx) => {
    const { messageId } = await (await getWorld()).queue('__wkf_workflow_forkrail-dashboard', await ctx.req.json());
    return ctx.json({ messageId });
})
""" + SERVER_HOOK

SUITE = """import { createTestSuite } from '@workflow/world-testing';
createTestSuite(process.env.WORKFLOW_TARGET_WORLD || 'forkrail');
"""

VITEST_CONFIG = """export default { test: { testTimeout: 90000, hookTimeout: 90000, fileParallelism: false, maxConcurrency: 4 } };
"""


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


def install_kit(folder):
    with open(os.path.join(folder, "package.json"), "w") as f:
        json.dump({"name": "workflow-check", "private": True, "type": "module"}, f)
    subprocess.run(["npm", "install", "--no-audit", "--no-fund", "--silent", "--ignore-scripts", KIT, VITEST], cwd=folder, check=True)
    util = os.path.join(folder, KIT_DIST, "src/util.mjs")
    with open(util) as f:
        text = f.read()
    head = "export async function startServer(opts) {\n"
    if head not in text:
        raise RuntimeError("the kit's startServer changed: update UTIL_PATCH")
    with open(util, "w") as f:
        f.write(text.replace(head, UTIL_PATCH, 1))
    patch_server(folder)
    with open(os.path.join(folder, "world.test.mjs"), "w") as f:
        f.write(SUITE)
    with open(os.path.join(folder, "vitest.config.mjs"), "w") as f:
        f.write(VITEST_CONFIG)


def patch_server(folder):
    server = os.path.join(folder, KIT_DIST, "src/server.mjs")
    with open(server) as f:
        text = f.read()
    if "'/_ask'" in text:
        return
    if SERVER_HOOK not in text:
        raise RuntimeError("the kit's server changed: update SERVER_PATCH")
    with open(server, "w") as f:
        f.write(text.replace(SERVER_HOOK, SERVER_PATCH, 1))


class Local:
    def __init__(self, port, tunnel_port, kit):
        self.port = port
        self.dir = tempfile.mkdtemp(prefix="forkrail-workflows-")
        deployments, hosts = {}, {}
        for project in ("alpha", "beta"):
            app = os.path.join(self.dir, project)
            os.makedirs(app)
            os.symlink(os.path.join(kit, "node_modules"), os.path.join(app, "node_modules"))
            dpl = f"dpl{project}"
            deployments[dpl] = {
                "project": project,
                "function": "local",
                "qualifier": "1",
                "max_inflight": 50,
                "max_workers": 1,
                "idle_ms": 600000,
                "max_duration_s": 60,
                "memory_mb": 2048,
                "target": "production",
                "runtime": "nodejs24.x",
                "entry": f"{KIT_DIST}/src/server.mjs",
                "queues": CONSUMERS,
                # As the build sets them (`system_env.rs`).
                "env": {"FORKRAIL_APP_DIR": app, "FORKRAIL_APP_ENTRY": f"{KIT_DIST}/src/server.mjs", "VERCEL_DEPLOYMENT_ID": dpl, "VERCEL_ENV": "production", "VERCEL_REGION": "iad1"},
            }
            hosts[f"{project}.{BASE}"] = dpl
            hosts[f"{project}-{dpl}.{BASE}"] = dpl
        # The suite calls `http://localhost:<port>`.
        hosts["localhost"] = "dplalpha"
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

    def call(self, project, method, path, body=None, headers=None, timeout=30):
        return http(self.port, f"{project}.{BASE}", method, path, body, headers, timeout)

    def wait_run(self, project, run_id, timeout=30):
        deadline = time.time() + timeout
        while time.time() < deadline:
            status, run = self.call(project, "GET", f"/runs/{run_id}")
            if status == 200 and isinstance(run, dict) and run.get("status") in ("completed", "failed", "cancelled"):
                return run
            time.sleep(0.3)
        return self.call(project, "GET", f"/runs/{run_id}")[1]

    def lines(self):
        with open(self.log.name) as f:
            return [re.sub(r"\x1b\[[0-9;]*m", "", l) for l in f]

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


def run_suite(kit, port, only):
    env = {**os.environ, "FORKRAIL_ROUTER_PORT": str(port)}
    command = ["npx", "vitest", "run", "--reporter=verbose"]
    if only:
        command += ["-t", only]
    done = subprocess.run(command, cwd=kit, env=env, capture_output=True, text=True, timeout=1800)
    out = re.sub(r"\x1b\[[0-9;]*m", "", done.stdout + done.stderr)
    passed = re.search(r"Tests\s+(?:(\d+) failed \| )?(\d+) passed(?: \| (\d+) skipped)?", out)
    return done.returncode, out, passed


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=28590)
    ap.add_argument("--tunnel-port", type=int, default=28553)
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--only", help="run only the suite's tests whose name matches (vitest -t)")
    ap.add_argument("--kit", help="a folder this script installed the kit into before (kept with --keep)")
    args = ap.parse_args()
    kit = args.kit or tempfile.mkdtemp(prefix="forkrail-workflow-kit-")
    if not args.kit:
        install_kit(kit)
    patch_server(kit)
    local = Local(args.port, args.tunnel_port, kit)
    checks = Checks()
    try:
        # The app starts, and its backend is ours.
        status, caps = local.call("alpha", "GET", "/_queue-auth")
        checks.ok("the app's backend is forkrail's (queue auth `skip`: only the router delivers)", status == 200 and caps.get("queueAuthMode") == "skip", f"{status} {caps}")

        # The SDK's suite, through the router.
        code, out, counts = run_suite(kit, args.port, args.only)
        failed = int(counts.group(1) or 0) if counts else -1
        passed = int(counts.group(2)) if counts else 0
        skipped = int(counts.group(3) or 0) if counts else 0
        checks.ok(f"the SDK's own test suite through the router: {passed} passed, {skipped} skipped", code == 0 and counts and failed == 0 and passed > 0, out[-4000:])
        for line in out.splitlines():
            if line.strip().startswith(("×", "✗", "FAIL")):
                print("   ", line.strip())

        # A run of our own, then what another project can do with it.
        status, started = local.call("alpha", "POST", "/invoke", {"file": "workflows/addition.ts", "workflow": "addition", "args": [20, 22]})
        run_id = started.get("runId", "") if isinstance(started, dict) else ""
        run = local.wait_run("alpha", run_id) if run_id else {}
        checks.ok("a run started through the router completes", status == 200 and isinstance(run, dict) and run.get("status") == "completed", f"{status} {started} {run}")
        status, other = local.call("beta", "GET", f"/runs/{run_id}")
        checks.ok("isolation: another project can't read the run", status != 200 or not (isinstance(other, dict) and other.get("runId") == run_id), f"{status} {str(other)[:200]}")
        status, events = local.call("beta", "GET", f"/runs/{run_id}/events")
        checks.ok("isolation: nor list its events", not (status == 200 and isinstance(events, dict) and events.get("events")), f"{status} {str(events)[:200]}")
        status, mine = local.call("alpha", "GET", f"/runs/{run_id}/events")
        checks.ok("its own project lists its events", status == 200 and isinstance(mine, dict) and len(mine.get("events", [])) >= 4, f"{status} {str(mine)[:200]}")

        # The dashboard's asks, as the app's deployment gets them on the flow route's line.
        token = f"check-{int(time.time() * 1000)}"
        status, parked = local.call("alpha", "POST", "/invoke", {"file": "workflows/hooks.ts", "workflow": "collectWithHook", "args": [token, "data"]})
        parked_id = parked.get("runId", "") if isinstance(parked, dict) else ""
        time.sleep(2)
        local.call("beta", "POST", "/_ask", {"forkrail": "cancel", "runId": parked_id})
        time.sleep(2)
        status, still = local.call("alpha", "GET", f"/runs/{parked_id}")
        told = [l for l in local.lines() if 'project="beta"' in l and "ask couldn't be done" in l]
        checks.ok("isolation: another project's ask can't cancel the run", status == 200 and isinstance(still, dict) and still.get("status") not in ("cancelled",) and told, f"{status} {str(still)[:160]}; beta told: {len(told)}")
        local.call("alpha", "POST", "/_ask", {"forkrail": "cancel", "runId": parked_id})
        run = local.wait_run("alpha", parked_id)
        checks.ok("Cancel run: a run waiting on a hook is cancelled", isinstance(run, dict) and run.get("status") == "cancelled", str(run)[:300])
        local.call("alpha", "POST", "/_ask", {"forkrail": "rerun", "runId": run_id})
        again = ""
        for _ in range(50):
            found = [re.search(r"started again from the dashboard, as (wrun_[0-9A-Za-z]+)", l) for l in local.lines()]
            found = [m.group(1) for m in found if m]
            if found:
                again = found[0]
                break
            time.sleep(0.2)
        rerun = local.wait_run("alpha", again) if again else {}
        same = isinstance(rerun, dict) and isinstance(run_once := local.call("alpha", "GET", f"/runs/{run_id}")[1], dict) and rerun.get("output") == run_once.get("output") and rerun.get("output") is not None
        checks.ok(
            "Run again: a new run of the same workflow, same input, same answer, marked as a re-run",
            again and isinstance(rerun, dict) and rerun.get("status") == "completed" and same and (rerun.get("executionContext") or {}).get("replayedFromRunId") == run_id,
            f"{again} {str(rerun)[:300]}",
        )

        # The flow route takes only the router's deliveries.
        status, _ = local.call("alpha", "POST", FLOW, {"runId": run_id}, {"ce-type": "com.vercel.queue.v2beta", "ce-vqsmessageid": "msg_forged", "ce-vqsqueuename": "__wkf_workflow_addition"})
        checks.ok("private: a visitor's request to the flow route is 404", status == 404, str(status))

        # The app's storage calls can't name another project's keys: the router scopes them.
        status, got = local.call("beta", "POST", "/_fence-probe")
        checks.ok("a second project's runs work beside the first's", status == 200, f"{status} {str(got)[:200]}")

        lines = local.lines()
        deliveries = [l for l in lines if " request " in l and 'entry="queue"' in l and "__wkf_workflow_" in l]
        checks.ok("deliveries are in the access log with entry queue and the workflow topic", len(deliveries) > 0, f"{len(deliveries)} lines")
        panics = [l for l in lines if "panicked" in l]
        checks.ok("the router didn't panic", not panics, "".join(panics)[:300])
    finally:
        local.stop(args.keep)
        if not args.kit and not args.keep:
            shutil.rmtree(kit, ignore_errors=True)
        elif not args.kit:
            print("kit kept", kit)
    print("all passed" if not checks.failed else f"{checks.failed} failed")
    sys.exit(1 if checks.failed else 0)


if __name__ == "__main__":
    main()
