//! The shared role's keys are gone from the runtime's process once its app may run (rolekeys.rs):
//! on Lambda the app can read all of it.
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader, ErrorKind};
use std::os::unix::fs::FileExt;
use std::process::{Command, Stdio};

const SECRET: &str = "kE9xTq2VbW7nRz4LmY1cHs8DfJ3gPa6UoXi5Nt0Q";
const TOKEN: &str = "tOkEnVq83LzPw52MxRb71KdHs64JfGy90NcTa";

/// Where `secret` is in the environment and the writable memory of the runtime, started with those
/// keys and `shared`; None when the system lets nobody here look.
fn found(shared: bool, secret: &str) -> Option<Vec<String>> {
    let mut runtime = Command::new(env!("CARGO_BIN_EXE_forkrail-runtime"));
    runtime
        .env_clear()
        .envs([("AWS_ACCESS_KEY_ID", "ASIA-TEST-KEY-ID"), ("AWS_SECRET_ACCESS_KEY", SECRET), ("AWS_SESSION_TOKEN", TOKEN), ("AWS_REGION", "nowhere-1")])
        // Its download is asked for, signed with the keys, from a host that isn't there.
        .env("FORKRAIL_CODE_CACHE_OBJECT", "123456789012/forkrail-artifacts-123456789012/code-cache/AROATEST:forkrail-app-shop/shop-1a.pack.zst")
        .env("FORKRAIL_LOCAL_PAYLOAD", r#"{"warm":true,"hold_ms":10000}"#)
        .env("RUST_LOG", "debug")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if shared {
        runtime.env("FORKRAIL_SHARED_ROLE", "1");
    }
    let mut child = runtime.spawn().unwrap();
    // The download has been tried: whatever would use the keys has.
    let tried = BufReader::new(child.stderr.take().unwrap()).lines().map_while(Result::ok).any(|line| line.contains("wasn't downloaded"));
    let found = tried.then(|| look(child.id(), secret));
    let _ = child.kill();
    let _ = child.wait();
    match found.expect("the runtime tried its download") {
        Ok(found) => Some(found),
        Err(e) if e.kind() == ErrorKind::PermissionDenied => None,
        Err(e) => panic!("{e}"),
    }
}

fn look(pid: u32, secret: &str) -> std::io::Result<Vec<String>> {
    let has = |bytes: &[u8]| bytes.windows(secret.len()).any(|w| w == secret.as_bytes());
    let mut found = Vec::new();
    if has(&std::fs::read(format!("/proc/{pid}/environ"))?) {
        found.push("environ".to_owned());
    }
    let memory = std::fs::File::open(format!("/proc/{pid}/mem"))?;
    for line in std::fs::read_to_string(format!("/proc/{pid}/maps"))?.lines() {
        let mut fields = line.split_whitespace();
        let (Some(range), Some(access)) = (fields.next(), fields.next()) else { continue };
        let Some((from, to)) = range.split_once('-').and_then(|(a, b)| Some((u64::from_str_radix(a, 16).ok()?, u64::from_str_radix(b, 16).ok()?))) else { continue };
        if !access.starts_with("rw") {
            continue;
        }
        let mut bytes = vec![0; (to - from) as usize];
        if memory.read_exact_at(&mut bytes, from).is_ok() && has(&bytes) {
            found.push(line.to_owned());
        }
    }
    Ok(found)
}

#[test]
fn the_shared_roles_keys_are_gone_once_the_app_may_run() {
    let Some(kept) = found(false, SECRET) else {
        eprintln!("not checked: only root can look into the runtime here");
        return;
    };
    // A role of the project's own: its app is given the keys, so they stay.
    assert!(kept.contains(&"environ".to_owned()), "looking finds a key that's there: {kept:?}");
    assert_eq!(found(true, SECRET).unwrap(), Vec::<String>::new());
    // The token stays in the one request signed with it (good for that GET alone, and useless
    // without the secret), but not in the environment, where the app would look first.
    assert!(!found(true, TOKEN).unwrap().contains(&"environ".to_owned()));
}
