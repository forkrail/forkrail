//! What takes the room on the server's disk: which project's versions and disk, and what's no
//! project's. The dashboard's Usage page shows it. Nothing here is exact to the byte: it's to see
//! what to clean up.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use forkrail_common::boxes::POSTGRES_DATA;
use forkrail_common::install::FUNCTION_PREFIX;
use forkrail_local::Store;
use serde_json::{Value, json};

use crate::postgres::Postgres;

pub struct Rooms {
    store: Arc<Store>,
    data: PathBuf,
    postgres: Arc<Postgres>,
    /// Each unpacked version's size: its files never change.
    code: Mutex<HashMap<String, u64>>,
}

impl Rooms {
    pub fn new(store: Arc<Store>, data: PathBuf, postgres: Arc<Postgres>) -> Arc<Self> {
        Arc::new(Self { store, data, postgres, code: Mutex::default() })
    }

    /// `{projects: {name: {versions, disk}}, files, logs, databases, shared}`, in bytes. What the
    /// disk holds beside these is Forkrail and the system.
    pub async fn answer(self: &Arc<Self>) -> Result<Value> {
        let (this, disks, databases) = (self.clone(), forkrail_cli::disks::all().await.unwrap_or_default(), self.databases().await);
        let mut room = tokio::task::spawn_blocking(move || this.look()).await??;
        for disk in disks {
            // The one that previews share is the project's too.
            let project = disk.name.split('.').next().unwrap_or_default().to_owned();
            room.projects.entry(project).or_default().1 += disk.used_mb << 20;
        }
        let projects: HashMap<_, _> = room.projects.into_iter().map(|(name, (versions, disk))| (name, json!({"versions": versions, "disk": disk}))).collect();
        Ok(json!({"projects": projects, "files": room.files, "logs": room.logs, "shared": room.shared, "databases": databases}))
    }

    async fn databases(&self) -> u64 {
        if Path::new(POSTGRES_DATA).exists() { self.postgres.bytes().await.unwrap_or(0) } else { 0 }
    }

    fn look(&self) -> Result<Room> {
        let mut room = Room { logs: size(&self.data.join("logs")), ..Room::default() };
        let (objects, versions) = self.store.sizes()?;
        for (key, bytes) in objects {
            match whose(&key) {
                Some(Whose::Project(project)) => room.projects.entry(project.to_owned()).or_default().0 += bytes,
                Some(Whose::Files) => room.files += bytes,
                None => room.shared += bytes,
            }
        }
        let mut code = self.code.lock().unwrap_or_else(|e| e.into_inner());
        code.retain(|folder, _| versions.iter().any(|(_, f)| f == folder));
        for (function, folder) in versions {
            // The first that has it: the same code is unpacked once.
            if let Some(project) = function.strip_prefix(FUNCTION_PREFIX)
                && !room.seen.contains(&folder)
            {
                let bytes = *code.entry(folder.clone()).or_insert_with(|| size(&self.data.join("deployments").join(&folder)));
                room.projects.entry(project.to_owned()).or_default().0 += bytes;
                room.seen.insert(folder);
            }
        }
        Ok(room)
    }
}

#[derive(Default)]
struct Room {
    /// Each project's versions, and its disk.
    projects: HashMap<String, (u64, u64)>,
    /// In stores of Files.
    files: u64,
    logs: u64,
    /// Static files, which projects and versions with the same ones share, and the state.
    shared: u64,
    seen: std::collections::HashSet<String>,
}

#[derive(Debug, PartialEq)]
enum Whose<'a> {
    Project(&'a str),
    Files,
}

/// Whose an object is, by the start of its key, which is all that `Store::sizes` gives.
fn whose(key: &str) -> Option<Whose<'_>> {
    let mut parts = key.split('/');
    match (parts.next()?, parts.next()?) {
        ("files", _) => Some(Whose::Files),
        ("packages" | "sources" | "uploads", project) => Some(Whose::Project(project)),
        ("logs", "builds") => parts.next().map(Whose::Project),
        _ => None,
    }
}

/// What a folder's files take on the disk.
fn size(folder: &Path) -> u64 {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    entries.filter_map(|e| Some((e.metadata().ok()?, e.path()))).map(|(m, path)| if m.is_dir() { size(&path) } else { m.blocks() * 512 }).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_object_is_its_projects() {
        assert_eq!(whose("packages/shop/ab.zip"), Some(Whose::Project("shop")));
        assert_eq!(whose("logs/builds/shop/1.gz"), Some(Whose::Project("shop")));
        assert_eq!(whose("files/s1/a/b.png"), Some(Whose::Files));
        for shared in ["static/ab", "state/projects/shop.json", "image/x.zip", "x"] {
            assert_eq!(whose(shared), None, "{shared}");
        }
    }

    #[test]
    fn a_folder_is_as_large_as_whats_in_it() {
        let folder = std::env::temp_dir().join(format!("forkrail-room-{}", std::process::id()));
        std::fs::create_dir_all(folder.join("a/b")).unwrap();
        std::fs::write(folder.join("a/b/c"), vec![1; 10_000]).unwrap();
        std::os::unix::fs::symlink("/", folder.join("a/root")).unwrap();
        let bytes = size(&folder);
        std::fs::remove_dir_all(&folder).unwrap();
        assert!((10_000..100_000).contains(&bytes), "{bytes}");
    }
}
