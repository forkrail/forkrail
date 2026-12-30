//! On a server that's connected to Forkrail Cloud (`connected.rs`): how much of its processors, its
//! memory and its disk is taken right now, for Cloud's page about the server. It's asked every few
//! seconds while somebody looks at that page, with a pass that is good for this alone (`load_pass`).
//! This router answers from the kernel's own counts, so that nobody's looking wakes the dashboard, which
//! sleeps and takes memory of its own.

use std::path::Path;

use forkrail_common::connected::LOAD;
use hyper::header::{CACHE_CONTROL, CONTENT_TYPE, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use serde::Serialize;

use crate::boxes::kb;
use crate::proxy::ResponseBody;

/// Where the server keeps what it stores.
const DATA: &str = "/var/lib/forkrail";

#[derive(Debug, Default, PartialEq, Serialize)]
struct Load {
    #[serde(skip_serializing_if = "Option::is_none")]
    cpu: Option<Cpu>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory: Option<Taken>,
    #[serde(skip_serializing_if = "Option::is_none")]
    disk: Option<Taken>,
}

/// All processors together since the server started, in the kernel's ticks: what they were busy with
/// between two answers is for whoever asked twice to work out.
#[derive(Debug, PartialEq, Serialize)]
struct Cpu {
    busy: u64,
    all: u64,
}

/// In bytes.
#[derive(Debug, PartialEq, Serialize)]
struct Taken {
    used: u64,
    total: u64,
}

impl Taken {
    fn of(total: u64, free: u64) -> Self {
        Self { used: total.saturating_sub(free), total }
    }
}

impl Load {
    fn of(stat: &str, meminfo: &str, disk: Option<(u64, u64)>) -> Self {
        Self {
            cpu: cpu(stat),
            // What the kernel keeps of files in memory goes as soon as anything needs the room.
            memory: kb(meminfo, "MemTotal:").zip(kb(meminfo, "MemAvailable:")).map(|(total, free)| Taken::of(total << 10, free << 10)),
            disk: disk.map(|(total, free)| Taken::of(total, free)),
        }
    }

    async fn now() -> Self {
        let read = async |path| tokio::fs::read_to_string(path).await.unwrap_or_default();
        let (stat, meminfo) = tokio::join!(read("/proc/stat"), read("/proc/meminfo"));
        let disk = tokio::task::spawn_blocking(|| crate::cache::room(Path::new(DATA)).or_else(|| crate::cache::room(Path::new("/")))).await.ok().flatten();
        Self::of(&stat, &meminfo, disk)
    }
}

/// `/proc/stat`'s first line: user, nice, system, idle, iowait, irq, softirq, steal, and two that user
/// and nice hold already.
fn cpu(stat: &str) -> Option<Cpu> {
    let line = stat.lines().next()?.strip_prefix("cpu ")?;
    let ticks: Vec<u64> = line.split_whitespace().take(8).map(|n| n.parse().ok()).collect::<Option<_>>()?;
    let all = ticks.iter().sum();
    Some(Cpu { busy: all - ticks.get(3)? - ticks.get(4)?, all })
}

/// The answer to a request with a `load_pass`, which opens nothing else.
pub async fn answer<B>(req: &Request<B>) -> Response<ResponseBody> {
    let (status, body) = match req.method() == Method::GET && req.uri().path() == LOAD {
        true => (StatusCode::OK, serde_json::to_value(Load::now().await).unwrap_or_default()),
        false => (StatusCode::NOT_FOUND, serde_json::json!({"error": "this pass is only for how busy the server is"})),
    };
    let mut response = Response::new(crate::files::full(body.to_string()));
    *response.status_mut() = status;
    response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAT: &str = "cpu  100 5 40 800 50 0 3 2 7 0\ncpu0 100 5 40 800 50 0 3 2 7 0\nintr 1 2 3\n";
    const MEMINFO: &str = "MemTotal:        2000 kB\nMemFree:          100 kB\nMemAvailable:    1500 kB\n";

    #[test]
    fn what_is_taken_is_read_from_the_kernels_files() {
        let load = Load::of(STAT, MEMINFO, Some((1_000, 250)));
        assert_eq!(serde_json::to_value(&load).unwrap(), serde_json::json!({
            "cpu": {"busy": 150, "all": 1_000}, "memory": {"used": 500 << 10, "total": 2_000 << 10}, "disk": {"used": 750, "total": 1_000},
        }));
        // What can't be read is left out, never a zero.
        assert_eq!(serde_json::to_value(Load::of("", "MemTotal: 5 kB\n", None)).unwrap(), serde_json::json!({}));
        assert_eq!((cpu("cpu  1 2 3\n"), cpu("cpu  1 2 x 4 5\n"), cpu("cpu0 1 2 3 4 5\n")), (None, None, None));
    }

    #[tokio::test]
    async fn its_pass_asks_for_nothing_else() {
        let ask = |method: Method, uri: &str| Request::builder().method(method).uri(uri).body(()).unwrap();
        let said = answer(&ask(Method::GET, "/api/v1/load?x=1")).await;
        assert_eq!((said.status(), said.headers()[CACHE_CONTROL].to_str().unwrap()), (StatusCode::OK, "no-store"));
        for (method, uri) in [(Method::POST, "/api/v1/load"), (Method::GET, "/api/v1/projects"), (Method::GET, "/"), (Method::GET, "/api/v1/load/")] {
            assert_eq!(answer(&ask(method, uri)).await.status(), StatusCode::NOT_FOUND, "{uri}");
        }
    }
}
