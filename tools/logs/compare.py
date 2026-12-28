#!/usr/bin/env python3
"""The server's own log store (crates/logs) beside ClickHouse: the same made-up rows into both, the
same questions to both, and what differs between the answers.

    pip install chdb
    cargo build --release -p forkrail-logs --example serve
    tools/logs/compare.py --serve target/release/examples/serve [--rows 60000] [--listen 8181]

Without `--listen` it asks what's in tools/logs/questions.sql. With it, it answers POSTs of
{"sql": ..., "params": {...}} with the store's rows, compares each on the way, and stops at a POST
to /stop: for running the dashboard's own code against it.
"""

import argparse, base64, http.server, json, math, os, random, re, shutil, subprocess, sys, tempfile, time, urllib.error, urllib.parse, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
SCHEMA = os.path.join(HERE, "../../deploy/aws/clickhouse/schema.sql")
# Each store's own: its version, its files, its hash of a line, how late it's asked.
OWN = {"version", "stored", "disk_free", "h", "lag_s"}
APPROXIMATE = re.compile(r"quantile|uniq|topK|TDigest", re.I)


def rows(n, seed, now):
    """Rows like a server's, for each table: skewed to a few projects and to the last hours."""
    r = random.Random(seed)
    span = 8 * 86400
    projects = ["shop", "blog", "api", "docs", "it's-a \"test\""]
    deployments = {p: ["%08x" % r.getrandbits(32) for _ in range(4)] for p in projects}
    paths = ["/", "/about", "/openapi.json", "/api/items", "/_next/static/chunks/main.js", "/blog/größe"] + ["/items/%d" % i for i in range(300)]
    agents = ["Mozilla/5.0 (Macintosh) Chrome/143", "Mozilla/5.0 (iPhone) Safari/26", "curl/8.9", "Googlebot/2.1", ""]
    clients = ["203.0.113.%d" % i for i in range(1, 200)] + ["2001:db8::%x" % i for i in range(1, 60)]
    places = [("US", "NA", "VA", "Ashburn", 39.04, -77.49, 14618, "Amazon"), ("DE", "EU", "BY", "Nuremberg", 49.45, 11.08, 24940, "Hetzner"), ("BD", "AS", "13", "Dhaka", 23.81, 90.41, 17494, "BTCL"), ("", "", "", "", None, None, 0, "")]

    def pick(*weighted):
        values, weights = zip(*weighted)
        return r.choices(values, weights)[0]

    def when():
        return now - 120 - span * r.random() ** 3

    def project():
        return pick(*zip(projects, (50, 20, 20, 8, 2)))

    def rid():
        return "%016x" % r.getrandbits(64)

    out = {t: [] for t in ("requests invocations app_logs outgoing router_events host_metrics usage web_events build_logs drain_deliveries queue_events workflow_events edge_requests".split())}
    where = {"router_region": "us-east-1", "router": "i-1"}
    for _ in range(n):
        p, t = project(), when()
        d = r.choice(deployments[p])
        entry = pick(("https", 90), ("queue", 4), ("schedule", 3), ("internal", 3))
        outcome = pick(("ok", 60), ("static", 15), ("cache", 12), ("not_found", 3), ("firewall", 3), ("client_gone", 1), ("app_error", 2), ("redirect", 1), ("image_hit", 1), ("image_miss", 1), ("external", 1))
        status = {"not_found": 404, "firewall": 403, "client_gone": 499, "app_error": 500, "redirect": 308}.get(outcome) or pick((200, 90), (304, 5), (404, 3), (502, 2))
        total = int(r.lognormvariate(3.5, 1.2))
        ran = outcome in ("ok", "app_error", "client_gone")
        country, continent, sub, city, lat, lon, asn, org = r.choice(places)
        q = {"time": t, "request": rid(), "project": p, "deployment": d, "host": "%s.example.com" % p.split("'")[0], "entry": entry, "region": "us-east-1" if ran else "", **where,
             "method": pick(("GET", 80), ("POST", 15), ("HEAD", 5)), "path": r.choice(paths) if r.random() < 0.9 else "/x/" + rid(), "query": pick(("", 80), ("a=1&b=%C3%BC", 20)), "client": r.choice(clients), "proto": "h2",
             "agent": r.choice(agents), "accept_encoding": "gzip, br", "encoding": pick(("br", 50), ("", 50)), "status": status, "outcome": outcome, "attempts": pick((1, 97), (2, 3)), "queue_ms": pick((0, 80), (r.randrange(1200), 20)),
             "total_ms": total, "bytes_out": r.randrange(200_000), "environment": pick(("production", 80), ("preview", 20)), "country": country, "continent": continent, "subdivision": sub, "city": city, "latitude": lat, "longitude": lon,
             "asn": asn, "as_org": org, "via": pick(("", 80), ("cloudfront", 20)), "ja4": pick(("", 50), ("t13d1516h2_8daaf6152771_b186095e22b6", 50)), "referer": pick(("", 70), ("https://news.example.org/a?b=1", 30))}
        if r.random() < 0.9:
            q |= {"ttfb_ms": total // 2, "bytes_in": r.randrange(3000)}
        if ran:
            q |= {"worker": rid(), "worker_ms": total, "cpu_us": r.randrange(90_000), "busy_us": r.randrange(120_000), "mem_kb": r.randrange(40_000, 300_000), "rss_kb": r.randrange(40_000, 300_000), "start": pick(("warm", 90), ("cold", 7), ("thaw", 3)),
                  "route": pick(("/items/[id]", 60), ("/", 20), ("", 20)), "runtime": pick(("nodejs26.x", 70), ("python3.14", 30)), "entrypoint": "server.js", "memory_mb": pick((1024, 70), (2048, 30)), "max_duration_s": 300}
        if outcome == "cache":
            q |= {"cache": pick(("HIT", 50), ("STALE", 15), ("PRERENDER", 25), ("MISS", 10))}
        elif ran:
            q |= {"cache": pick(("", 70), ("MISS", 20), ("BYPASS", 10)), "middleware": pick(("", 80), ("next", 15), ("failed", 5)), "middleware_ms": r.randrange(40) if r.random() < 0.3 else None}
        if outcome == "firewall" or r.random() < 0.02:
            q |= {"firewall": pick(("deny", 50), ("challenge", 20), ("log", 20), ("rate_limit", 10)), "firewall_rule": pick(("rule_a", 50), ("ip:203.0.113.9", 30), ("", 20))}
        if outcome == "redirect":
            q |= {"rule": pick(("project rule 3", 40), ("project bulk redirects", 30), ("bulk redirects", 30))}
        if entry == "schedule":
            q |= {"schedule": r.choice(["/api/cron@0 * * * *", "/api/nightly@0 3 * * *"]), "schedule_run": rid(), "schedule_delay_ms": r.randrange(4000), "schedule_queue_ms": r.randrange(300)}
        if entry == "queue":
            q |= {"queue_topic": "orders", "queue_consumer": r.choice(["ship", "mail"]), "queue_message": rid(), "queue_delivery": r.randrange(1, 4)}
        if r.random() < 0.01:
            q |= {"lines_dropped": r.randrange(40), "calls_dropped": r.randrange(9)}
        out["requests"].append(q)
        if ran:
            for i in range(pick((0, 40), (1, 30), (3, 20), (6, 10))):
                line = pick(("GET /items took %d ms" % total, 60), ("Error: ECONNREFUSED 127.0.0.1:%d" % r.randrange(9999), 10), ("Warning: slow query", 10), ('{"level":"info","msg":"größe \\u00fc","n":%d}' % r.randrange(99), 15), ("tab\there \\ and 'quotes' \"too\"\x1b[31m", 5))
                out["app_logs"].append({"time": t + i / 1000, "received": t + 1, "project": p, "deployment": d, "worker": q["worker"], "request": q["request"] if r.random() < 0.9 else "", "region": "us-east-1", **where, "stream": pick(("stdout", 70), ("stderr", 30)), "line": line})
            if r.random() < 0.25:
                failed = r.random() < 0.05
                out["outgoing"].append({"time": t, "received": t + 1, "project": p, "deployment": d, "worker": q["worker"], "request": q["request"], "region": "us-east-1", **where, "method": "GET", "host": r.choice(["api.stripe.com", "db.example.net:5432", "s3.amazonaws.com"]),
                                        "path": "/v1/%d" % r.randrange(20), "query": "", "status": 0 if failed else pick((200, 90), (500, 10)), "duration_ms": round(r.lognormvariate(3, 1), 3), "error": "timed out" if failed else "", **({} if failed else {"bytes": r.randrange(9000)})})
        if r.random() < 0.06:
            requests = r.randrange(60)
            out["invocations"].append({"time": t, "worker": rid(), "project": p, "deployment": d, "region": "us-east-1", **where, "memory_mb": pick((1024, 70), (2048, 30)), "duration_ms": r.randrange(1000, 700_000), "result": pick(("ok", 92), ("failed", 5), ("throttled", 3)), "hedge": r.random() < 0.05,
                                       "retired": "idle", "idle_ms": r.randrange(9000), "died": r.random() < 0.02, "env": rid(), "env_invocations": r.randrange(1, 5), "requests": requests, "app_start_ms": r.randrange(900), "active_ms": r.randrange(9000), "end_reason": pick(("idle", 80), ("deadline", 20)), "rss_peak_kb": r.randrange(300_000), "error": "",
                                       "max_duration_s": 300, "environment": "production", "runtime": "nodejs26.x", "entrypoint": "server.js", "tunnel_bytes_in": r.randrange(10**7), "tunnel_bytes_out": r.randrange(10**7), **({"connect_ms": r.randrange(900)} if r.random() < 0.9 else {})})
        if r.random() < 0.05:
            message = pick(("shield", 40), ("late drops", 20), ("flood refused", 20), ("certificate renewed", 20))
            fields = {"ip": r.choice(clients), "refused": r.randrange(500), "blocks": r.randrange(5), "addresses": r.randrange(50), "lines_dropped": r.randrange(9), "calls_dropped": r.randrange(4), "requests": r.randrange(900), "connections": r.randrange(90), "kind": pick(("requests", 1), ("connections", 1)), "project": p}
            out["router_events"].append({"time": t, "level": pick(("INFO", 70), ("WARN", 30)), "target": "forkrail_router::shield", "message": message, **where, "fields": json.dumps(fields)})
        for meter in r.sample(["requests", "gb_second_ns", "inter_region_bytes", "tunnel_bytes", "egress_bytes", "edge_log_lines"], 1 if r.random() < 0.5 else 0):
            out["usage"].append({"time": int(t), "project": p, "deployment": d, "region": "us-east-1", **where, "meter": meter, "zone": pick(("", 60), ("us", 20), ("eu", 20)), "quantity": r.randrange(10**7), "cost_n": r.randrange(-1000, 10**6)})
        if r.random() < 0.3:
            event = r.random() < 0.15
            out["web_events"].append({"time": round(t, 3), "kind": "event" if event else "view", "project": p, "deployment": d, "environment": q["environment"], "host": q["host"], "path": r.choice(paths[:20]), "route": "", "referrer": pick(("", 50), ("google.com", 30), ("news.example.org", 20)), "utm_source": pick(("", 80), ("x", 20)),
                                      "utm_medium": "", "utm_campaign": pick(("", 80), ("launch", 20)), "country": country, "device": pick(("desktop", 60), ("mobile", 40)), "browser": pick(("Chrome", 60), ("Safari", 40)), "os": pick(("macOS", 50), ("iOS", 50)), "visitor": r.getrandbits(64) if r.random() < 0.5 else 2**63 + r.randrange(500),
                                      "event": pick(("signup", 50), ("buy", 50)) if event else "", "properties": {"plan": r.choice(["pro", "free"]), "n": str(r.randrange(5))} if event else {}, "flags": {"new-nav": r.choice(["on", "off"])} if r.random() < 0.3 else {}, "sdk": "1", "request_host": q["host"], "entry": "https", "region": "", **where,
                                      "status": 204, "bytes_in": 300, "bytes_out": 90, "total_ms": 1})
        if r.random() < 0.05:
            out["queue_events"].append({"time": round(t, 3), **where, "project": p, "deployment": d, "topic": "orders", "consumer": pick(("ship", 50), ("mail", 30), ("", 20)), "message": rid(), "event": pick(("sent", 50), ("done", 30), ("gave_up", 5), ("expired", 5), ("retry", 10)), "detail": "", "consumers": 2, "deliveries": r.randrange(4), "bytes": r.randrange(5000)})
        if r.random() < 0.05:
            run = "wrun_%d" % r.randrange(200)
            out["workflow_events"].append({"time": round(t, 3), **where, "project": p, "environment": "production", "deployment": d, "run": run, "workflow": "workflow//./src/flows/signup.ts//signup", "status": pick(("running", 50), ("completed", 40), ("failed", 10)), "event": pick(("run_created", 20), ("step_created", 30), ("step_completed", 30), ("wait_created", 20)),
                                           "step": pick(("", 40), ("step//./src/flows/signup.ts//mail", 60)), "correlation": "step_%d" % r.randrange(9), "slot": r.randrange(9), "until": int(t * 1000) + 5000, "bytes": r.randrange(900)})
        if r.random() < 0.02:
            out["drain_deliveries"].append({"time": round(t, 3), "drain": r.choice(["dr_1", "dr_2"]), "project": p, **where, "records": r.randrange(500), "bytes": r.randrange(10**6), "sent": r.randrange(10**5), "status": pick((200, 90), (500, 10)), "ok": pick((1, 90), (0, 10)), "ms": r.randrange(900), "tries": 1, "dropped": 0, "error": "", "test": pick((0, 95), (1, 5))})
        if r.random() < 0.2:
            out["edge_requests"].append({"time": round(t, 3), "project": p, "location": pick(("IAD89-C1", 50), ("FRA56-P2", 40), ("-", 10)), "result": pick(("Hit", 60), ("Miss", 30), ("Error", 10)), "status": status, "ttfb_ms": round(r.random() * 90, 3), "bytes": r.randrange(10**5), "country": country, "requests": r.randrange(1, 9)})
    for d in [d for ds in deployments.values() for d in ds][:6]:
        for seq in range(200):
            out["build_logs"].append({"deployment": d, "project": "shop", "seq": seq, "time": round(now - 9000 + seq / 10, 3), "stream": pick(("stdout", 80), ("stderr", 20)), "text": "line %d of the build" % seq})
    for i in range(24 * 60):
        t = now - 120 - 60 * i
        many = [("load1", {}, r.random()), ("memory_total_bytes", {}, 4e9), ("memory_available_bytes", {}, 2e9 + r.random() * 1e9), ("cgroup_memory_current_bytes", {"cgroup": "/system.slice/forkrail-router.service"}, 3e7 + i), ("cgroup_cpu_usage_seconds_total", {"cgroup": "/system.slice/forkrail-router.service"}, (24 * 60 - i) * 0.7),
                ("network_transmit_bytes_total", {"device": "ens5"}, (24 * 60 - i) * 1e6), ("network_receive_bytes_total", {"device": "ens5"}, (24 * 60 - i) * 2e6), ("filesystem_total_bytes", {"mountpoint": "/"}, 4e10), ("filesystem_used_bytes", {"mountpoint": "/"}, 1e10), ("tcp_connections_total", {"state": "established"}, 100 + i % 7)]
        many += [("cpu_seconds_total", {"cpu": str(c), "mode": m}, (24 * 60 - i) * k) for c in (0, 1) for m, k in (("idle", 50.5), ("iowait", 0.5), ("user", 7.25), ("system", 1.75))]
        out["host_metrics"] += [{"time": round(t, 3), **where, "name": name, "tags": tags, "kind": "counter" if "total" in name else "gauge", "value": v} for name, tags, v in many]
    return out


class Clickhouse:
    def __init__(self, folder):
        from chdb import session

        self.s = session.Session(folder)
        for statement in split(open(SCHEMA).read()):
            self.s.query(statement)
        self.s.query("USE forkrail")

    def insert(self, table, body):
        self.s.query("INSERT INTO forkrail.%s SETTINGS date_time_input_format = 'best_effort', input_format_skip_unknown_fields = 1 FORMAT JSONEachRow\n%s" % (table, body))

    def ask(self, sql, params):
        settings = " SETTINGS output_format_json_quote_64bit_integers = 0, output_format_json_quote_denormals = 0"
        # Settings of its own come last in a query: ours join them.
        sql = sql.strip().rstrip(";")
        sql, format = named(sql)
        found = re.search(r"\bSETTINGS\b(?!.*\bSETTINGS\b)(?![\s\S]*\))", sql)
        sql = sql + "," + settings[10:] if found else sql + settings
        return parse(self.s.query(sql, format, params=params).bytes().decode(), format)


class Ours:
    def __init__(self, serve, folder, address="127.0.0.1:8199"):
        self.args, self.address = [serve, folder, address], address
        self.start()

    def start(self):
        self.p = subprocess.Popen(self.args)
        for _ in range(100):
            try:
                return urllib.request.urlopen("http://%s/ping" % self.address).read()
            except OSError:
                time.sleep(0.1)
        sys.exit("the store doesn't start")

    def stop(self, how="terminate"):
        getattr(self.p, how)()
        self.p.wait()

    def post(self, args, body):
        auth = base64.b64encode(b"t:t").decode()
        request = urllib.request.Request("http://%s/?%s" % (self.address, urllib.parse.urlencode(args)), body.encode(), {"Authorization": "Basic " + auth})
        try:
            return urllib.request.urlopen(request).read().decode()
        except urllib.error.HTTPError as e:
            raise RuntimeError(e.read().decode().strip()) from None

    def insert(self, table, body):
        self.post({"query": "INSERT INTO %s FORMAT JSONEachRow" % table}, body)

    def ask(self, sql, params):
        return parse(self.post({"database": "forkrail", "default_format": "JSONEachRow", **{"param_" + k: v for k, v in params.items()}}, sql), named(sql)[1])


def split(text):
    """Statements, without their comments; no string in the schema has a `;` or a `--`."""
    text = re.sub(r"--[^\n]*", "", text)
    return [s for s in (s.strip() for s in text.split(";")) if s]


def named(sql):
    """A query without the format at its end, and that format."""
    found = re.search(r"\s+FORMAT\s+(\w+)$", sql)
    return (sql[: found.start()], found[1]) if found else (sql, "JSONEachRow")


def parse(text, format):
    # Lines only: text in rows may have other signs that end one.
    lines = [line for line in text.split("\n") if line]
    return [{str(i): v for i, v in enumerate(line.split("\t"))} for line in lines] if format == "TabSeparated" else [json.loads(line) for line in lines]


def same(a, b, loose):
    if isinstance(a, bool) or isinstance(b, bool) or a is None or b is None:
        return a == b
    if isinstance(a, (int, float)) and isinstance(b, (int, float)):
        return a == b or math.isclose(a, b, rel_tol=0.05 if loose else 1e-6, abs_tol=2.0 if loose else 1e-6)
    if isinstance(a, list) and isinstance(b, list):
        return len(a) == len(b) and all(same(x, y, loose) for x, y in zip(a, b))
    if isinstance(a, dict) and isinstance(b, dict):
        return list(a) == list(b) and all(same(a[k], b[k], loose) for k in a if k not in OWN)
    return a == b


def ordered_by(sql):
    """The names in a query's ORDER BYs, without their table."""
    return {w.split(".")[-1] for part in re.findall(r"ORDER BY ([^()]*?)(?:LIMIT|SETTINGS|\)|$)", sql) for w in re.findall(r"[a-z_][\w.]*", part)}


def differs(theirs, ours, loose, sql):
    """What's different between two answers, or None. Rows in another order are the same where the
    query leaves it open, and so are other rows that tie for the last places of a LIMIT."""
    if len(theirs) != len(ours):
        return "%d rows, not %d" % (len(ours), len(theirs))
    if all(same(a, b, loose) for a, b in zip(theirs, ours)):
        return None
    if not all(list(a) == list(b) for a, b in zip(theirs, ours)):
        return "other columns: %s, not %s" % (list(ours[0]), list(theirs[0]))
    by = [k for k in theirs[0] if k in ordered_by(sql)]
    for a, b in zip(theirs, ours) if by and "UNION" not in sql else []:
        if not all(same(a[k], b[k], loose) for k in by):
            return "another order: ours %s, theirs %s" % ({k: b[k] for k in by}, {k: a[k] for k in by})
    identity = lambda row: json.dumps([v for k, v in row.items() if k not in OWN and isinstance(v, str) or k in ("t", "seq", "cur")])
    there = {}
    for row in theirs:
        there.setdefault(identity(row), []).append(row)
    others = 0
    for row in ours:
        near = there.get(identity(row))
        if not near:
            others += 1
        elif not any(same(a, row, loose) for a in near):
            return "ours   %s\n    theirs %s" % (json.dumps(row, ensure_ascii=False)[:600], json.dumps(near[0], ensure_ascii=False)[:600])
    if others and "LIMIT" not in sql:
        return "%d rows of ours aren't there, as %s" % (others, json.dumps(next(r for r in ours if identity(r) not in there), ensure_ascii=False)[:600])
    if others and "UNION" in sql:
        key = lambda rows: sorted(json.dumps([r[k] for k in by + ["facet"] if k in r]) for r in rows)
        if key(theirs) != key(ours):
            return "other rows, and not from a tie"
    return None


class Both:
    def __init__(self, theirs, ours):
        self.theirs, self.ours, self.seen, self.bad, self.spent = theirs, ours, {}, 0, []

    def ask(self, sql, params):
        shape = re.sub(r"\s+", " ", sql).strip()
        answers = []
        for who in (self.theirs, self.ours):
            at = time.time()
            try:
                answers.append((who.ask(sql, params), None, time.time() - at))
            except Exception as e:
                answers.append((None, str(e)[:500], time.time() - at))
        (theirs, no, their_time), (ours, refused, our_time) = answers
        self.spent.append((our_time, their_time, shape))
        if no and refused:
            verdict = "both refuse: %s | %s" % (no[:200], refused[:200]) if "Unknown" not in refused else None
        elif no or refused:
            verdict = "only %s refuses: %s" % ("ClickHouse" if no else "ours", no or refused)
        else:
            verdict = differs(theirs, ours, bool(APPROXIMATE.search(sql)) or "duration" in sql or "clients" in sql, sql)
        self.seen[shape] = self.seen.get(shape, 0) + 1
        if verdict:
            self.bad += 1
            print("--- %s\n    %s\n    %s" % (verdict, shape[:3000], json.dumps(params)[:600]), flush=True)
        return ours if ours is not None else theirs, refused

    def summary(self):
        ours, theirs = sum(s[0] for s in self.spent), sum(s[1] for s in self.spent)
        size = sum(os.path.getsize(os.path.join(self.ours.args[1], f)) for f in os.listdir(self.ours.args[1]))
        status = open("/proc/%d/status" % self.ours.p.pid).read()
        print("ours: %.1f MB on disk, memory %s kB, at most %s kB" % (size / 1e6, *(re.search(k + r":\s+(\d+)", status)[1] for k in ("VmRSS", "VmHWM"))))
        print("%d questions (%d different), %d answers differ; ours took %.2f s, ClickHouse %.2f s" % (len(self.spent), len(self.seen), self.bad, ours, theirs))
        for ours, theirs, shape in sorted(self.spent, reverse=True)[:5]:
            print("  %.0f ms (ClickHouse %.0f ms): %s" % (ours * 1000, theirs * 1000, shape[:160]))


def questions(path, made, now):
    """`-- name=value` lines are the parameters of what follows, up to a `;`."""
    ran = [q for q in made["requests"] if q["project"] == "shop" and "worker" in q and now - q["time"] < 80_000]
    known = {"@request": ran[0]["request"], "@worker": made["invocations"][0]["worker"], "@ids": "['%s']" % "','".join(q["request"] for q in ran[:500]), "@deployment": made["build_logs"][0]["deployment"]}

    def value(v):
        at = re.fullmatch(r"@(us|ms)(-?\d+)", v)
        return str(int((now + int(at[2])) * {"us": 1_000_000, "ms": 1000}[at[1]])) if at else known.get(v, v)

    for piece in open(path).read().split(";\n"):
        params = {k: value(v) for k, v in re.findall(r"^-- (\w+)=(.*)$", piece, re.M)}
        sql = re.sub(r"^--.*$", "", piece, flags=re.M).strip()
        if sql:
            yield sql, params


def main():
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument("--serve", required=True)
    a.add_argument("--rows", type=int, default=20_000)
    a.add_argument("--seed", type=int, default=1)
    a.add_argument("--listen", type=int)
    a.add_argument("--questions", default=os.path.join(HERE, "questions.sql"))
    o = a.parse_args()
    folder = tempfile.mkdtemp(prefix="logs-")
    try:
        now = time.time()
        ours, theirs = Ours(os.path.abspath(o.serve), folder + "/ours"), Clickhouse(folder + "/theirs")
        made = rows(o.rows, o.seed, now)
        spent = {ours: 0.0, theirs: 0.0}
        r = random.Random(o.seed)
        for table, all in made.items():
            i = 0
            while i < len(all):
                n = r.choice((1, 7, 300, 4000, 9000))
                body = "\n".join(json.dumps(row, ensure_ascii=False) for row in all[i : i + n])
                i += n
                for who in (ours, theirs):
                    at = time.time()
                    who.insert(table, body)
                    spent[who] += time.time() - at
                # Now and then it stops, or is killed, between two batches: rows end up in several
                # files, and none may be lost.
                if r.random() < 0.05:
                    ours.stop(r.choice(("terminate", "kill")))
                    ours.start()
        print("%d rows in; ours took %.1f s, ClickHouse %.1f s" % (sum(map(len, made.values())), spent[ours], spent[theirs]))
        both = Both(theirs, ours)
        if o.listen:
            listen(both, o.listen)
        else:
            # From memory and from the file of arrivals, then again from disk.
            for how in ("in memory", "after a stop and a start"):
                print(how)
                for sql, params in questions(o.questions, made, now):
                    both.ask(sql, params)
                ours.stop()
                ours.start()
        both.summary()
        ours.stop()
        return bool(both.bad)
    finally:
        shutil.rmtree(folder, ignore_errors=True)


def listen(both, port):
    class Handler(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            body = self.rfile.read(int(self.headers["content-length"] or 0))
            if self.path == "/stop":
                self.server.stopping = True
                rows, refused = [], None
            else:
                asked = json.loads(body)
                rows, refused = both.ask(asked["sql"], asked.get("params", {}))
            out = json.dumps({"rows": rows, "refused": refused}).encode()
            self.send_response(200)
            self.send_header("content-length", str(len(out)))
            self.end_headers()
            self.wfile.write(out)

        def log_message(self, *_):
            pass

    server = http.server.HTTPServer(("127.0.0.1", port), Handler)
    server.stopping = False
    print("listening", flush=True)
    while not server.stopping:
        server.handle_request()


if __name__ == "__main__":
    sys.exit(main())
