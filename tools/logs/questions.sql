-- What the CLI (crates/cli/src/observe.rs, remote.rs) and the routers (budgets.rs, drains.rs) ask, for
-- compare.py. The dashboard's questions come from its own code (`--listen`).
-- `@us-60` is a minute ago in microseconds, `@ms` in milliseconds; `@request`, `@worker` and `@ids` are of made-up rows.

-- logs: requests
-- hi=599
-- host=
-- limit=100
-- lo=200
-- path=/
-- project=shop
-- since=@us-86400
-- until=@us0
SELECT toUnixTimestamp64Micro(time) AS us, request, status, method, path, query, host,
    total_ms, queue_ms, attempts, outcome, router_region, region, worker
    FROM forkrail.requests
    WHERE project = {project:String}
    AND time > fromUnixTimestamp64Micro({since:Int64}, 'UTC') AND time < fromUnixTimestamp64Micro({until:Int64}, 'UTC')
    AND status BETWEEN {lo:UInt16} AND {hi:UInt16}
    AND startsWith(path, {path:String})
    AND ({host:String} = '' OR host = {host:String}) ORDER BY time DESC LIMIT {limit:UInt32};

-- logs --follow
-- hi=599
-- host=shop.example.com
-- lo=500
-- path=/items
-- project=shop
-- since=@us-7200
-- until=@us0
SELECT toUnixTimestamp64Micro(time) AS us, request, status, method, path, query, host,
    total_ms, queue_ms, attempts, outcome, router_region, region, worker
    FROM forkrail.requests
    WHERE project = {project:String}
    AND time > fromUnixTimestamp64Micro({since:Int64}, 'UTC') AND time < fromUnixTimestamp64Micro({until:Int64}, 'UTC')
    AND status BETWEEN {lo:UInt16} AND {hi:UInt16}
    AND startsWith(path, {path:String})
    AND ({host:String} = '' OR host = {host:String}) ORDER BY time ASC LIMIT 2000;

-- observe.rs:188
-- hi=@us0
-- ids=@ids
-- lo=@us-86400
-- project=shop
SELECT request, count() AS lines, countIf(level = 'error') AS errors FROM forkrail.app_logs
    WHERE project = {project:String}
    AND time >= fromUnixTimestamp64Micro({lo:Int64}, 'UTC') AND time <= fromUnixTimestamp64Micro({hi:Int64}, 'UTC')
    AND request IN {ids:Array(String)}
    GROUP BY request;

-- logs --app
-- level=
-- limit=100
-- project=shop
-- search=
-- since=@us-86400
-- until=@us0
SELECT toUnixTimestamp64Micro(time) AS us, stream, level, request, worker, line
    FROM forkrail.app_logs
    WHERE project = {project:String}
    AND time > fromUnixTimestamp64Micro({since:Int64}, 'UTC') AND time < fromUnixTimestamp64Micro({until:Int64}, 'UTC')
    AND ({search:String} = '' OR positionCaseInsensitive(line, {search:String}) > 0)
    AND ({level:String} = '' OR level = {level:String}) ORDER BY time DESC LIMIT {limit:UInt32};

-- logs --app --search
-- level=error
-- project=shop
-- search=econnREFUSED
-- since=@us-86400
-- until=@us0
SELECT toUnixTimestamp64Micro(time) AS us, stream, level, request, worker, line
    FROM forkrail.app_logs
    WHERE project = {project:String}
    AND time > fromUnixTimestamp64Micro({since:Int64}, 'UTC') AND time < fromUnixTimestamp64Micro({until:Int64}, 'UTC')
    AND ({search:String} = '' OR positionCaseInsensitive(line, {search:String}) > 0)
    AND ({level:String} = '' OR level = {level:String}) ORDER BY time ASC LIMIT 5000;

-- observe.rs:289
-- id=@request
-- project=shop
-- since=@us-86400
SELECT toUnixTimestamp64Micro(time) AS us, * EXCEPT (time) FROM forkrail.requests
    WHERE project = {project:String} AND time > fromUnixTimestamp64Micro({since:Int64}, 'UTC') AND request = {id:String}
    LIMIT 1;

-- observe.rs:338
-- at=@us-90000
-- project=shop
-- until=@us0
-- worker=@worker
SELECT toUnixTimestamp64Micro(time) AS us, memory_mb, duration_ms, result, hedge, connect_ms, env,
    env_invocations, requests, app_start_ms, rss_peak_kb, retired
    FROM forkrail.invocations
    WHERE project = {project:String} AND time >= fromUnixTimestamp64Micro({at:Int64}, 'UTC')
    AND time < fromUnixTimestamp64Micro({until:Int64}, 'UTC') AND worker = {worker:String}
    LIMIT 1;

-- observe.rs:409
-- hi=@us0
-- id=@request
-- lo=@us-86400
-- project=shop
SELECT toUnixTimestamp64Micro(time) AS us, method, host, path, query, status, duration_ms, bytes, error
    FROM forkrail.outgoing
    WHERE project = {project:String}
    AND time >= fromUnixTimestamp64Micro({lo:Int64}, 'UTC') AND time <= fromUnixTimestamp64Micro({hi:Int64}, 'UTC')
    AND request = {id:String}
    ORDER BY time LIMIT 200;

-- observe.rs:235
-- end=@us0
-- hi=@us0
-- id=@request
-- lo=@us-86400
-- project=shop
-- start=@us-86400
-- worker=@worker
SELECT toUnixTimestamp64Micro(time) AS us, stream, level, request, worker, line FROM forkrail.app_logs
    WHERE project = {project:String}
    AND time >= fromUnixTimestamp64Micro({lo:Int64}, 'UTC') AND time <= fromUnixTimestamp64Micro({hi:Int64}, 'UTC')
    AND (request = {id:String}
    OR (request = '' AND worker = {worker:String}
    AND time BETWEEN fromUnixTimestamp64Micro({start:Int64}, 'UTC') AND fromUnixTimestamp64Micro({end:Int64}, 'UTC')))
    ORDER BY time LIMIT 500;

-- observe.rs:508
-- project=shop
-- since=@us-86400
SELECT sum(r.requests) AS requests,
    sumIf(r.requests, r.status < 300) AS s2, sumIf(r.requests, r.status BETWEEN 300 AND 399) AS s3,
    sumIf(r.requests, r.status BETWEEN 400 AND 499) AS s4, sumIf(r.requests, r.status >= 500) AS s5,
    sum(r.bytes_out) AS bytes_out, sum(r.bytes_in) AS bytes_in, sum(r.retried) AS retried,
    sum(r.waited_cold) AS waited_cold, sum(r.client_gone) AS client_gone,
    arrayMap(x -> if(isNaN(x), 0, x), quantilesTDigestMerge(0.5, 0.75, 0.95, 0.99)(r.duration)) AS q,
    toUnixTimestamp(min(r.minute)) * 1000000 AS first
    FROM forkrail.requests_1m AS r
    WHERE r.project = {project:String} AND r.minute >= toStartOfMinute(fromUnixTimestamp64Micro({since:Int64}, 'UTC'))
    AND r.entry = 'https';

-- observe.rs:565
-- project=shop
-- since=@us-86400
SELECT sum(i.invocations) AS invocations, sum(i.cold) AS cold, sum(i.hedges) AS hedges,
    sum(i.served_nothing) AS served_nothing, sum(i.failed) AS failed, sum(i.throttled) AS throttled,
    sum(i.duration_ms * i.memory_mb) / 1024 / 1000 AS gb_s, sum(i.duration_ms) / 1000 AS open_s,
    sum(i.requests) AS requests, arrayMap(x -> if(isNaN(x), 0, x), quantilesTDigestMerge(0.5, 0.95)(i.connect_ms)) AS connect
    FROM forkrail.invocations_1h AS i
    WHERE i.project = {project:String} AND i.hour >= toStartOfHour(fromUnixTimestamp64Micro({since:Int64}, 'UTC'));

-- observe.rs:604
-- project=shop
-- since=@us-86400
SELECT r.router_region AS router_region, sum(r.requests) AS requests,
    arrayMap(x -> if(isNaN(x), 0, x), quantilesTDigestMerge(0.5, 0.95)(r.duration)) AS q
    FROM forkrail.requests_1m AS r
    WHERE r.project = {project:String} AND r.minute >= toStartOfMinute(fromUnixTimestamp64Micro({since:Int64}, 'UTC'))
    AND r.entry = 'https'
    GROUP BY router_region ORDER BY requests DESC;

-- stats: over time
-- project=shop
-- since=@us-604800
SELECT toUnixTimestamp(toStartOfHour(r.minute)) * 1000000 AS at, sum(r.requests) AS requests,
    sumIf(r.requests, r.status >= 500) AS errors, sum(r.bytes_out) AS bytes_out,
    arrayMap(x -> if(isNaN(x), 0, x), quantilesTDigestMerge(0.5, 0.95)(r.duration)) AS q
    FROM forkrail.requests_1m AS r
    WHERE r.project = {project:String} AND r.minute >= toStartOfMinute(fromUnixTimestamp64Micro({since:Int64}, 'UTC'))
    AND r.entry = 'https'
    GROUP BY at ORDER BY at;

-- stats: over time
-- project=shop
-- since=@us-604800
SELECT toUnixTimestamp(toStartOfDay(r.minute)) * 1000000 AS at, sum(r.requests) AS requests,
    sumIf(r.requests, r.status >= 500) AS errors, sum(r.bytes_out) AS bytes_out,
    arrayMap(x -> if(isNaN(x), 0, x), quantilesTDigestMerge(0.5, 0.95)(r.duration)) AS q
    FROM forkrail.requests_1m AS r
    WHERE r.project = {project:String} AND r.minute >= toStartOfMinute(fromUnixTimestamp64Micro({since:Int64}, 'UTC'))
    AND r.entry = 'https'
    GROUP BY at ORDER BY at;

-- observe.rs:669
-- project=shop
-- since=@us-86400
SELECT p.path AS path, sum(p.requests) AS requests, sumIf(p.requests, p.status >= 500) AS errors,
    arrayMap(x -> if(isNaN(x), 0, x), quantilesTDigestMerge(0.5, 0.95)(p.duration)) AS q,
    sum(p.cpu_us) / greatest(sum(p.cpu_measured), 1) / 1000 AS cpu_ms
    FROM forkrail.requests_paths_1h AS p
    WHERE p.project = {project:String} AND p.hour >= toStartOfHour(fromUnixTimestamp64Micro({since:Int64}, 'UTC'))
    GROUP BY path ORDER BY requests DESC LIMIT 12;

-- stats: places
-- project=shop
-- since=@us-86400
SELECT g.country AS key, sum(g.requests) AS requests, sum(g.errors) AS errors,
    sum(g.requests) * 100 / sum(sum(g.requests)) OVER () AS share,
    arrayMap(x -> if(isNaN(x), 0, x), quantilesTDigestMerge(0.5, 0.95)(g.duration)) AS q
    FROM forkrail.requests_geo_1h AS g
    WHERE g.project = {project:String} AND g.hour >= toStartOfHour(fromUnixTimestamp64Micro({since:Int64}, 'UTC'))
    GROUP BY key ORDER BY requests DESC LIMIT 10;

-- stats: places
-- project=shop
-- since=@us-86400
SELECT concat('AS', toString(g.asn), ' ', g.as_org) AS key, sum(g.requests) AS requests, sum(g.errors) AS errors,
    sum(g.requests) * 100 / sum(sum(g.requests)) OVER () AS share,
    arrayMap(x -> if(isNaN(x), 0, x), quantilesTDigestMerge(0.5, 0.95)(g.duration)) AS q
    FROM forkrail.requests_geo_1h AS g
    WHERE g.project = {project:String} AND g.hour >= toStartOfHour(fromUnixTimestamp64Micro({since:Int64}, 'UTC'))
    GROUP BY key ORDER BY requests DESC LIMIT 10;

-- observe.rs:745
-- project=shop
-- since=@us-86400
SELECT o.host AS host, sum(o.calls) AS calls, sum(o.failed) AS failed,
    sumIf(o.calls, o.status >= 400) AS http_errors,
    arrayMap(x -> if(isNaN(x), 0, x), quantilesTDigestMerge(0.5, 0.95)(o.duration)) AS q
    FROM forkrail.outgoing_1h AS o
    WHERE o.project = {project:String} AND o.hour >= toStartOfHour(fromUnixTimestamp64Micro({since:Int64}, 'UTC'))
    GROUP BY host ORDER BY calls DESC LIMIT 10;

-- hosts
-- since=@us-3600
SELECT c.router_region AS router_region, c.router AS router,
    max(c.seconds) AS seconds,
    1 - sumIf(c.used, c.name = 'cpu_seconds_total' AND c.mode IN ('idle', 'iowait'))
    / greatest(sumIf(c.used, c.name = 'cpu_seconds_total'), 1e-9) AS cpu_busy,
    sumIf(c.used, c.name = 'cpu_seconds_total') / greatest(max(c.seconds), 1) AS cpus,
    maxIf(c.last, c.name = 'load1') AS load1,
    maxIf(c.last, c.name = 'memory_total_bytes') AS mem_total,
    maxIf(c.last, c.name = 'memory_available_bytes') AS mem_available,
    maxIf(c.last, c.name = 'filesystem_used_bytes') AS disk_used,
    maxIf(c.last, c.name = 'filesystem_total_bytes') AS disk_total,
    sumIf(c.used, c.name = 'network_receive_bytes_total') / greatest(max(c.seconds), 1) AS rx,
    sumIf(c.used, c.name = 'network_transmit_bytes_total') / greatest(max(c.seconds), 1) AS tx,
    maxIf(c.last, c.name = 'tcp_connections_total' AND c.state = 'established') AS tcp_established,
    sumIf(c.last, c.name = 'cgroup_memory_current_bytes' AND c.cgroup LIKE '%forkrail-router@%') AS router_mem,
    sumIf(c.used, c.name = 'cgroup_cpu_usage_seconds_total' AND c.cgroup LIKE '%forkrail-router@%') / greatest(max(c.seconds), 1) AS router_cpu,
    sumIf(c.last, c.name = 'cgroup_memory_current_bytes' AND c.cgroup LIKE '%forkrail-vector%') AS vector_mem,
    sumIf(c.used, c.name = 'cgroup_cpu_usage_seconds_total' AND c.cgroup LIKE '%forkrail-vector%') / greatest(max(c.seconds), 1) AS vector_cpu,
    max(c.latest) AS latest
    FROM (
    SELECT h.router_region AS router_region, h.router AS router, h.name AS name,
    h.tags['cpu'] AS cpu, h.tags['mode'] AS mode, h.tags['state'] AS state,
    h.tags['cgroup'] AS cgroup, h.tags['device'] AS device,
    greatest(argMax(h.value, h.time) - argMin(h.value, h.time), 0) AS used,
    argMax(h.value, h.time) AS last,
    dateDiff('millisecond', min(h.time), max(h.time)) / 1000 AS seconds,
    toUnixTimestamp64Micro(max(h.time)) AS latest
    FROM forkrail.host_metrics AS h
    WHERE h.time >= fromUnixTimestamp64Micro({since:Int64}, 'UTC') AND (h.tags['mountpoint'] = '/' OR h.name NOT LIKE 'filesystem%')
    GROUP BY router_region, router, name, cpu, mode, state, cgroup, device
    ) AS c
    GROUP BY router_region, router ORDER BY router_region;

-- observe.rs:848
-- since=@us-86400
SELECT t.router_region AS router_region, sum(t.n) AS requests, max(t.n) AS peak_minute
    FROM (SELECT r.router_region AS router_region, r.minute AS minute, sum(r.requests) AS n
    FROM forkrail.requests_1m AS r
    WHERE r.minute >= toStartOfMinute(fromUnixTimestamp64Micro({since:Int64}, 'UTC'))
    GROUP BY router_region, minute) AS t
    GROUP BY router_region;

-- usage
-- project=
-- since=@us-604800
WITH
    req AS (SELECT project AS k, sum(requests) AS requests, sum(bytes_out) AS bytes_out, sum(bytes_in) AS bytes_in
    FROM (SELECT minute AS t, * FROM forkrail.requests_1m)
    WHERE minute >= toStartOfMinute(fromUnixTimestamp64Micro({since:Int64}, 'UTC')) AND entry = 'https'
    AND ({project:String} = '' OR project = {project:String})
    GROUP BY k),
    inv AS (SELECT project AS k, sum(invocations) AS invocations, sum(cold) AS cold,
    sum(duration_ms * memory_mb) / 1024 / 1000 AS gb_s, sum(duration_ms) / 1000 AS open_s
    FROM (SELECT hour AS t, * FROM forkrail.invocations_1h)
    WHERE hour >= toStartOfHour(fromUnixTimestamp64Micro({since:Int64}, 'UTC'))
    AND ({project:String} = '' OR project = {project:String})
    GROUP BY k),
    cpu AS (SELECT k, sum(requests * cpu_ms) / 1000 AS cpu_s FROM (
    SELECT project AS k, path, sum(requests) AS requests,
    sum(cpu_us) / greatest(sum(cpu_measured), 1) / 1000 AS cpu_ms
    FROM (SELECT hour AS t, * FROM forkrail.requests_paths_1h)
    WHERE hour >= toStartOfHour(fromUnixTimestamp64Micro({since:Int64}, 'UTC'))
    AND ({project:String} = '' OR project = {project:String})
    GROUP BY k, path)
    GROUP BY k)
    SELECT if(req.k != '', req.k, inv.k) AS key, req.requests AS requests, req.bytes_out AS bytes_out,
    req.bytes_in AS bytes_in, inv.invocations AS invocations, inv.cold AS cold, inv.gb_s AS gb_s,
    inv.open_s AS open_s, cpu.cpu_s AS cpu_s
    FROM req FULL OUTER JOIN inv ON req.k = inv.k LEFT JOIN cpu ON cpu.k = if(req.k != '', req.k, inv.k)
    WHERE key != ''
    ORDER BY bytes_out + requests * 1000 DESC;

-- usage
-- project=shop
-- since=@us-604800
WITH
    req AS (SELECT toString(toDate(t)) AS k, sum(requests) AS requests, sum(bytes_out) AS bytes_out, sum(bytes_in) AS bytes_in
    FROM (SELECT minute AS t, * FROM forkrail.requests_1m)
    WHERE minute >= toStartOfMinute(fromUnixTimestamp64Micro({since:Int64}, 'UTC')) AND entry = 'https'
    AND ({project:String} = '' OR project = {project:String})
    GROUP BY k),
    inv AS (SELECT toString(toDate(t)) AS k, sum(invocations) AS invocations, sum(cold) AS cold,
    sum(duration_ms * memory_mb) / 1024 / 1000 AS gb_s, sum(duration_ms) / 1000 AS open_s
    FROM (SELECT hour AS t, * FROM forkrail.invocations_1h)
    WHERE hour >= toStartOfHour(fromUnixTimestamp64Micro({since:Int64}, 'UTC'))
    AND ({project:String} = '' OR project = {project:String})
    GROUP BY k),
    cpu AS (SELECT k, sum(requests * cpu_ms) / 1000 AS cpu_s FROM (
    SELECT toString(toDate(t)) AS k, path, sum(requests) AS requests,
    sum(cpu_us) / greatest(sum(cpu_measured), 1) / 1000 AS cpu_ms
    FROM (SELECT hour AS t, * FROM forkrail.requests_paths_1h)
    WHERE hour >= toStartOfHour(fromUnixTimestamp64Micro({since:Int64}, 'UTC'))
    AND ({project:String} = '' OR project = {project:String})
    GROUP BY k, path)
    GROUP BY k)
    SELECT if(req.k != '', req.k, inv.k) AS key, req.requests AS requests, req.bytes_out AS bytes_out,
    req.bytes_in AS bytes_in, inv.invocations AS invocations, inv.cold AS cold, inv.gb_s AS gb_s,
    inv.open_s AS open_s, cpu.cpu_s AS cpu_s
    FROM req FULL OUTER JOIN inv ON req.k = inv.k LEFT JOIN cpu ON cpu.k = if(req.k != '', req.k, inv.k)
    WHERE key != ''
    ORDER BY key;

-- remote.rs: a build's lines
-- after=50
-- id=@deployment
SELECT seq, toUnixTimestamp64Milli(time) AS t, stream, text FROM build_logs WHERE deployment = {id:String} AND seq > {after:UInt32} ORDER BY seq LIMIT 1 BY seq LIMIT 5000;

-- budgets.rs: MONTH_SQL
SELECT project, sum(cost_n), sumIf(cost_n, meter IN ('fn_mb_ms', 'fn_x86_mb_ms')), toUnixTimestamp(min(hour)) FROM usage_1h WHERE hour >= toStartOfMonth(now('UTC')) GROUP BY project FORMAT TabSeparated;

-- budgets.rs: METERS_SQL
SELECT meter, sum(cost_n), sum(quantity) FROM usage_1h WHERE hour >= toStartOfMonth(now('UTC')) GROUP BY meter FORMAT TabSeparated;

-- budgets.rs: HOUR_SQL
SELECT project, sum(cost_n) FROM usage WHERE time > now('UTC') - 3600 GROUP BY project FORMAT TabSeparated;

-- budgets.rs: cause
SELECT meter, sum(cost_n) AS n, sum(sum(cost_n)) OVER () FROM usage WHERE project = 'shop' AND time > now('UTC') - 3600 GROUP BY meter ORDER BY n DESC LIMIT 1 FORMAT TabSeparated;

-- budgets.rs: cause
SELECT if(route != '', route, path) AS what, sum(bytes_out) AS w, sum(sum(bytes_out)) OVER () FROM requests WHERE project = 'shop' AND time > now('UTC') - 3600 GROUP BY what ORDER BY w DESC LIMIT 1 FORMAT TabSeparated;

-- budgets.rs: cause
SELECT if(position(client, ':') > 0, concat(arrayStringConcat(arraySlice(splitByChar(':', client), 1, 3), ':'), '::/48'), concat(arrayStringConcat(arraySlice(splitByChar('.', client), 1, 3), '.'), '.0/24')) AS net, any(asn) > 0, sum(bytes_out) AS w, sum(sum(bytes_out)) OVER () FROM requests WHERE project = 'shop' AND time > now('UTC') - 3600 GROUP BY net ORDER BY w DESC LIMIT 1 FORMAT TabSeparated;

-- budgets.rs: cause
SELECT if(route != '', route, path) AS what, sum(bytes_out + ifNull(bytes_in, 0)) AS w, sum(sum(bytes_out + ifNull(bytes_in, 0))) OVER () FROM requests WHERE project = 'shop' AND time > now('UTC') - 3600 GROUP BY what ORDER BY w DESC LIMIT 1 FORMAT TabSeparated;

-- budgets.rs: cause
SELECT if(position(client, ':') > 0, concat(arrayStringConcat(arraySlice(splitByChar(':', client), 1, 3), ':'), '::/48'), concat(arrayStringConcat(arraySlice(splitByChar('.', client), 1, 3), '.'), '.0/24')) AS net, any(asn) > 0, sum(bytes_out + ifNull(bytes_in, 0)) AS w, sum(sum(bytes_out + ifNull(bytes_in, 0))) OVER () FROM requests WHERE project = 'shop' AND time > now('UTC') - 3600 GROUP BY net ORDER BY w DESC LIMIT 1 FORMAT TabSeparated;

-- budgets.rs: cause
SELECT if(route != '', route, path) AS what, sum(total_ms * memory_mb) AS w, sum(sum(total_ms * memory_mb)) OVER () FROM requests WHERE project = 'shop' AND time > now('UTC') - 3600 GROUP BY what ORDER BY w DESC LIMIT 1 FORMAT TabSeparated;

-- budgets.rs: cause
SELECT if(position(client, ':') > 0, concat(arrayStringConcat(arraySlice(splitByChar(':', client), 1, 3), ':'), '::/48'), concat(arrayStringConcat(arraySlice(splitByChar('.', client), 1, 3), '.'), '.0/24')) AS net, any(asn) > 0, sum(total_ms * memory_mb) AS w, sum(sum(total_ms * memory_mb)) OVER () FROM requests WHERE project = 'shop' AND time > now('UTC') - 3600 GROUP BY net ORDER BY w DESC LIMIT 1 FORMAT TabSeparated;

-- drains.rs: builds
SELECT deployment, project, seq, toUnixTimestamp64Milli(time) AS t, stream, text, toUnixTimestamp64Milli(received) > 0 AS r, environment FROM forkrail.build_logs WHERE project IN ('shop','it\'s') AND received > fromUnixTimestamp64Milli(1000) AND received <= fromUnixTimestamp64Milli(99999999999999) ORDER BY deployment, seq LIMIT 1 BY deployment, seq LIMIT 500 FORMAT JSONEachRow;

-- every column of requests
SELECT count() AS n FROM (SELECT * FROM requests);

-- every column of web_events
SELECT count() AS n FROM (SELECT * FROM web_events);

-- every column of app_logs
SELECT count() AS n FROM (SELECT * FROM app_logs);

-- every column of outgoing
SELECT count() AS n FROM (SELECT * FROM outgoing);

-- every column of invocations
SELECT count() AS n FROM (SELECT * FROM invocations);

-- every column of router_events
SELECT count() AS n FROM (SELECT * FROM router_events);

-- every column of host_metrics
SELECT count() AS n FROM (SELECT * FROM host_metrics);

-- every column of build_logs
SELECT count() AS n FROM (SELECT * FROM build_logs LIMIT 1 BY deployment, seq);
