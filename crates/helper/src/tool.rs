//! Taking away a pack of tools that nothing uses any more (`crates/server/src/tools.rs`, which knows
//! that). Its folder is control's, but one that Postgres ran from has folders of root's in it too:
//! systemd makes those that its box mounts something on.

use std::path::Path;

/// Remove `folder` of those in `tools`, unless a tool's link leads to it.
pub fn remove(tools: &Path, folder: &str) -> Result<(), String> {
    if !is_packs(folder) {
        return Err("not a tool's folder".to_owned());
    }
    let failed = |e: std::io::Error| format!("{}: {e}", tools.join(folder).display());
    for entry in std::fs::read_dir(tools).map_err(failed)? {
        if std::fs::read_link(entry.map_err(failed)?.path()).is_ok_and(|to| to.as_os_str() == folder) {
            return Err("it's in use".to_owned());
        }
    }
    // It follows no link that's in there, or is there in its place.
    match std::fs::remove_dir_all(tools.join(folder)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(failed(e)),
        _ => Ok(()),
    }
}

/// `<tool>-<16 digits of its pack's hash>`.
fn is_packs(folder: &str) -> bool {
    folder.rsplit_once('-').is_some_and(|(tool, hash)| {
        let named = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.';
        tool.starts_with(|c: char| c.is_ascii_lowercase()) && tool.bytes().all(named) && hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_pack_that_nothing_uses_goes() {
        let tools = std::env::temp_dir().join(format!("forkrail-tool-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tools);
        let (old, new) = ("postgres18-0123456789abcdef", "postgres18-fedcba9876543210");
        for folder in [old, new] {
            std::fs::create_dir_all(tools.join(folder).join("run/systemd")).unwrap();
        }
        std::fs::create_dir_all(tools.join("other")).unwrap();
        std::os::unix::fs::symlink(new, tools.join("postgres18")).unwrap();
        // A link in its place goes itself, not what it leads to.
        std::os::unix::fs::symlink(tools.join("other"), tools.join("go-0123456789abcdef")).unwrap();
        for bad in ["", ".", "..", "other", "postgres18", "../x-0123456789abcdef", "a/b-0123456789abcdef", ".new-0123456789abcdef", "go-012345", "-0123456789abcdef"] {
            assert!(remove(&tools, bad).is_err(), "{bad:?}");
        }
        assert_eq!(remove(&tools, new), Err("it's in use".to_owned()));
        assert_eq!((remove(&tools, old), remove(&tools, old)), (Ok(()), Ok(())));
        assert!(remove(&tools, "go-0123456789abcdef").is_ok_and(|()| tools.join("other").is_dir()));
        assert!(!tools.join(old).exists() && tools.join(new).join("run/systemd").is_dir());
        std::fs::remove_dir_all(&tools).unwrap();
    }
}
