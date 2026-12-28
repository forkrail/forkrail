//! How the server itself is doing, every 15 seconds, as rows of the log store's `host_metrics`: what
//! Vector's `host_metrics` source writes on AWS's routers (deploy/aws/vector/vector.yaml), by the
//! same names, read from the kernel's files. Of forkrail's cgroups there's each service and, one row
//! together, all the apps' boxes and all the builds'.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use forkrail_logs::Logs;
use serde_json::json;
use tracing::warn;

const EVERY: Duration = Duration::from_secs(15);
const CGROUPS: &str = "/sys/fs/cgroup";
/// The cgroups worth a row: forkrail's own services, one by one, and the slices with the rest.
const SERVICES: &str = "forkrail.slice/forkrail-core.slice";
const TOGETHER: [&str; 2] = ["forkrail.slice/forkrail-apps.slice", "forkrail.slice/forkrail-builds.slice"];
/// What `/proc/stat` counts for each processor, in its order.
const MODES: [&str; 8] = ["user", "nice", "system", "idle", "iowait", "irq", "softirq", "steal"];
/// The states of `/proc/net/tcp`, by number.
const STATES: [(&str, &str); 4] = [("01", "established"), ("06", "time_wait"), ("08", "close_wait"), ("0A", "listen")];

/// Write them until the process ends. `router` is what the router calls itself on its rows.
pub async fn start(logs: Arc<Logs>, region: &'static str, router: String, disk: PathBuf) {
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        let (logs, router, disk) = (logs.clone(), router.clone(), disk.clone());
        let written = tokio::task::spawn_blocking(move || {
            let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64();
            let mut rows = Rows { text: String::with_capacity(8192), start: json!({"time": time, "router_region": region, "router": router}) };
            read(&mut rows, &disk);
            logs.insert("host_metrics", rows.text.as_bytes())
        });
        match written.await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => warn!(error = %e, "the server's own numbers can't be written"),
            Err(e) => warn!(error = %e, "the server's own numbers can't be read"),
        }
    }
}

struct Rows {
    text: String,
    start: serde_json::Value,
}

impl Rows {
    /// A number as it is now; one that only goes up counts from when the server started.
    fn add(&mut self, name: &str, tags: serde_json::Value, value: f64) {
        let mut row = self.start.clone();
        row["name"] = name.into();
        row["kind"] = "absolute".into();
        row["tags"] = tags;
        row["value"] = value.into();
        let _ = writeln!(self.text, "{row}");
    }
}

/// Whatever can be read: a number that isn't there has no row.
fn read(rows: &mut Rows, disk: &Path) {
    let file = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    load(rows, &file("/proc/loadavg"), &file("/proc/uptime"));
    memory(rows, &file("/proc/meminfo"));
    // SAFETY: it only answers a number.
    processors(rows, &file("/proc/stat"), unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64);
    network(rows, &file("/proc/net/dev"));
    connections(rows, &file("/proc/net/tcp"));
    if let Some((total, free)) = room(disk) {
        rows.add("filesystem_total_bytes", json!({"mountpoint": "/"}), total);
        rows.add("filesystem_free_bytes", json!({"mountpoint": "/"}), free);
        rows.add("filesystem_used_bytes", json!({"mountpoint": "/"}), total - free);
    }
    let services = std::fs::read_dir(Path::new(CGROUPS).join(SERVICES)).into_iter().flatten().flatten().filter_map(|e| e.file_name().into_string().ok());
    let services = services.filter(|name| name.ends_with(".service")).map(|name| format!("{SERVICES}/{name}"));
    for name in services.chain(TOGETHER.map(str::to_owned)) {
        cgroup(rows, &name, &Path::new(CGROUPS).join(&name));
    }
}

fn load(rows: &mut Rows, loadavg: &str, uptime: &str) {
    for (name, value) in ["load1", "load5", "load15"].into_iter().zip(loadavg.split_whitespace()) {
        if let Ok(value) = value.parse() {
            rows.add(name, json!({}), value);
        }
    }
    if let Some(Ok(value)) = uptime.split_whitespace().next().map(str::parse) {
        rows.add("uptime", json!({}), value);
    }
}

fn memory(rows: &mut Rows, meminfo: &str) {
    for (named, name) in [("MemTotal:", "memory_total_bytes"), ("MemAvailable:", "memory_available_bytes"), ("SwapTotal:", "memory_swap_total_bytes"), ("SwapFree:", "memory_swap_free_bytes")] {
        let kb = meminfo.lines().find_map(|l| l.strip_prefix(named)?.trim().strip_suffix("kB")?.trim().parse::<f64>().ok());
        if let Some(kb) = kb {
            rows.add(name, json!({}), kb * 1024.0);
        }
    }
}

fn processors(rows: &mut Rows, stat: &str, ticks: f64) {
    for line in stat.lines() {
        let mut parts = line.split_whitespace();
        // The first line, `cpu`, is all of them together.
        let Some(cpu) = parts.next().and_then(|name| name.strip_prefix("cpu")).filter(|n| !n.is_empty()) else { continue };
        for (mode, count) in MODES.into_iter().zip(parts) {
            if let Ok(count) = count.parse::<f64>() {
                rows.add("cpu_seconds_total", json!({"cpu": cpu, "mode": mode}), count / ticks);
            }
        }
    }
}

/// The server's own cards: not the loopback, the boxes' (`frb…`, and the network they're told of)
/// or other programs' bridges.
fn network(rows: &mut Rows, dev: &str) {
    for line in dev.lines() {
        let Some((device, counts)) = line.split_once(':') else { continue };
        let device = device.trim();
        if !device.starts_with("en") && !device.starts_with("eth") {
            continue;
        }
        let counts: Vec<f64> = counts.split_whitespace().filter_map(|n| n.parse().ok()).collect();
        for (name, at) in [("network_receive_bytes_total", 0), ("network_transmit_bytes_total", 8)] {
            if let Some(bytes) = counts.get(at) {
                rows.add(name, json!({"device": device}), *bytes);
            }
        }
    }
}

fn connections(rows: &mut Rows, tcp: &str) {
    for (code, state) in STATES {
        let count = tcp.lines().skip(1).filter(|l| l.split_whitespace().nth(3) == Some(code)).count();
        rows.add("tcp_connections_total", json!({"state": state}), count as f64);
    }
}

fn cgroup(rows: &mut Rows, name: &str, dir: &Path) {
    let file = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
    if let Ok(bytes) = file("memory.current").trim().parse::<f64>() {
        // Without the files it has read, which the kernel keeps there only until something needs
        // the room: most of what the store's process would seem to take.
        let stat = file("memory.stat");
        let cached: f64 = ["active_file ", "inactive_file "].iter().filter_map(|of| stat.lines().find_map(|l| l.strip_prefix(of)?.parse::<f64>().ok())).sum();
        rows.add("cgroup_memory_current_bytes", json!({"cgroup": name}), (bytes - cached).max(0.0));
    }
    let used = file("cpu.stat").lines().find_map(|l| l.strip_prefix("usage_usec ")?.parse::<f64>().ok());
    if let Some(used) = used {
        rows.add("cgroup_cpu_usage_seconds_total", json!({"cgroup": name}), used / 1e6);
    }
}

/// The disk's size, and what's free of it for anyone but root.
pub fn room(path: &Path) -> Option<(f64, f64)> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: the kernel fills the struct in when it answers 0, and it's only read then.
    let s = unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(path.as_ptr(), &raw mut s) == 0).then_some(s)?
    };
    Some((s.f_blocks as f64 * s.f_frsize as f64, s.f_bavail as f64 * s.f_frsize as f64))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(fill: impl FnOnce(&mut Rows)) -> Vec<serde_json::Value> {
        let mut rows = Rows { text: String::new(), start: json!({"time": 1.5, "router_region": "us-east-1", "router": "box"}) };
        fill(&mut rows);
        rows.text.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    #[test]
    fn the_kernels_files_are_rows_by_vectors_names() {
        let got = rows(|r| {
            load(r, "0.42 0.10 0.05 1/123 4567\n", "3600.25 7000.00\n");
            memory(r, "MemTotal:        2000000 kB\nMemFree:           50000 kB\nMemAvailable:     200000 kB\n");
            processors(r, "cpu  10 0 20 300 4 0 0 0 0 0\ncpu0 10 0 20 300 4 0 0 0 0 0\nintr 5\n", 100.0);
            network(
                r,
                "Inter-|   Receive |  Transmit\n face |bytes packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed\n    lo: 9 1 0 0 0 0 0 0 9 1 0 0 0 0 0 0\n  eth0: 111 1 0 0 0 0 0 0 222 2 0 0 0 0 0 0\n frb12: 5 1 0 0 0 0 0 0 6 1 0 0 0 0 0 0\n",
            );
            connections(r, "  sl  local_address rem_address   st tx_queue\n   0: 0100007F:1F90 00000000:0000 0A 0\n   1: 0100007F:1F90 0100007F:9C40 01 0\n");
        });
        let value = |name: &str, tag: &str, is: &str| got.iter().find(|r| r["name"] == name && (tag.is_empty() || r["tags"][tag] == is)).map(|r| r["value"].as_f64().unwrap());
        assert_eq!((value("load1", "", ""), value("uptime", "", "")), (Some(0.42), Some(3600.25)));
        assert_eq!((value("memory_total_bytes", "", ""), value("memory_available_bytes", "", "")), (Some(2_048_000_000.0), Some(204_800_000.0)));
        assert_eq!((value("cpu_seconds_total", "mode", "idle"), value("cpu_seconds_total", "mode", "system")), (Some(3.0), Some(0.2)));
        assert_eq!(got.iter().filter(|r| r["name"] == "cpu_seconds_total").count(), 8, "one processor's, not the sum's");
        assert_eq!((value("network_receive_bytes_total", "device", "eth0"), value("network_transmit_bytes_total", "device", "eth0")), (Some(111.0), Some(222.0)));
        assert!(value("network_receive_bytes_total", "device", "frb12").is_none() && value("network_receive_bytes_total", "device", "lo").is_none());
        assert_eq!((value("tcp_connections_total", "state", "established"), value("tcp_connections_total", "state", "listen")), (Some(1.0), Some(1.0)));
        assert!(got.iter().all(|r| r["router"] == "box" && r["time"] == 1.5));
    }

    #[test]
    fn files_kept_in_memory_arent_a_programs() {
        let dir = std::env::temp_dir().join(format!("forkrail-metrics-{}", forkrail_common::random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("memory.current"), "327000000\n").unwrap();
        std::fs::write(dir.join("memory.stat"), "anon 20000000\nfile 272000000\ninactive_anon 5\ninactive_file 200000000\nactive_file 72000000\n").unwrap();
        let got = rows(|r| cgroup(r, "forkrail-server", &dir));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(got.iter().find(|r| r["name"] == "cgroup_memory_current_bytes").unwrap()["value"], 55_000_000.0);
    }
}
