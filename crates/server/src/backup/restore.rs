//! Bringing a backup back: `forkrail server restore` (crates/cli) runs this as the store's user
//! with two folders to fill, and puts them in the place of the server's own once everything is in
//! them. Projects' disks and Postgres's data are filled by the helper, and wait there. Until then
//! nothing on the server has changed.
//!
//! Before a move (`forkrail server move`) the folders are filled once ahead, while the other server
//! still runs: the last copy then finds nearly everything there, and visitors wait less.
//!
//! What to do comes as JSON on its input, and what it says, a line each, goes to its output.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use forkrail_common::boxes::{Disk, Job};
use forkrail_local::Store;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::bucket::{Access, Bucket, Place};
use super::seal::Recovery;
use super::{AT_ONCE, About, FILES, SETS, sets, unpack};

/// In a restored store until its server has started once: that it's another server's from now on.
pub const MARK: &str = "restored.json";

#[derive(Deserialize)]
struct Ask {
    place: Place,
    access: Access,
    recovery: String,
    /// A backup's name; the newest without one.
    #[serde(default)]
    name: Option<String>,
    /// Only say which there are.
    #[serde(default)]
    list: bool,
    /// Another one, newer than this, will be put over it: without what only the last one is good for.
    #[serde(default)]
    ahead: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Mark {
    pub name: String,
    pub about: About,
}

fn say(line: Value) {
    println!("{line}");
}

/// Fill `store` and `code` from a backup. They're empty, or have what one before it left there.
pub async fn run(store: &Path, code: &Path) -> Result<()> {
    let ask: Ask = serde_json::from_reader(std::io::stdin().lock()).context("what to bring back")?;
    let recovery = Recovery::read(&ask.recovery).context("that isn't a recovery key: it has 32 letters and digits, in groups of four")?;
    let (place, names) = find(ask.place, &ask.access).await?;
    let bucket = Bucket::new(place.clone(), &ask.access);
    if ask.list {
        return Ok(say(json!({"folder": place.folder, "backups": names})));
    }
    let name = match ask.name {
        Some(name) => names.into_iter().find(|n| *n == name).with_context(|| format!("there's no backup {name}"))?,
        None => names.into_iter().next().context("there's no backup")?,
    };
    say(json!({"step": "database", "name": name, "folder": place.folder}));
    for entry in std::fs::read_dir(store)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            std::fs::remove_file(entry.path())?;
        }
    }
    let to = store.to_owned();
    let (about, files, folders) = bucket.get(&format!("{SETS}{name}"), &recovery, move |from| unpack(from, &to)).await?;
    say(json!({"about": about, "files": files.len(), "bytes": files.values().sum::<u64>()}));

    let there = keep(&store.join("files"), &files)?;
    let mut files = files.into_iter().filter(|(file, _)| !there.contains(file)).collect::<Vec<_>>().into_iter();
    let (all, mut done) = (files.len(), 0);
    let mut coming = tokio::task::JoinSet::new();
    loop {
        while coming.len() < AT_ONCE
            && let Some((file, size)) = files.next()
        {
            let (bucket, recovery, folder) = (bucket.clone(), recovery.clone(), store.join("files").join(&file[..2]));
            coming.spawn(async move {
                std::fs::create_dir_all(&folder)?;
                let to = folder.join(&file);
                let got = bucket
                    .get(&format!("{FILES}{file}"), &recovery, move |from| {
                        let mut out = std::fs::File::create_new(&to)?;
                        let got = std::io::copy(from, &mut out)?;
                        out.sync_all()?;
                        Ok(got)
                    })
                    .await?;
                if got != size {
                    bail!("{file} has {got} bytes instead of {size}");
                }
                Ok(())
            });
        }
        let Some(one) = coming.join_next().await else { break };
        one??;
        done += 1;
        if done % 25 == 0 || done == all {
            say(json!({"step": "files", "done": done, "of": all}));
        }
    }

    say(json!({"step": "code"}));
    let (database, key) = (store.join(forkrail_local::FILE), store.join("store.key"));
    let has = tokio::task::spawn_blocking(move || Store::check(&database, &key)).await?.map_err(anyhow::Error::msg)?;
    let opened: Arc<Store> = Store::open(store, code).map_err(anyhow::Error::msg)?;
    // This server's own comes with its release: the start makes it again.
    forkrail_local::forget(&opened, crate::setup::IMAGE_FUNCTION).await.map_err(|e| anyhow::anyhow!("{}", e.message))?;
    let missing = forkrail_local::unpack_missing(&opened).await.map_err(|e| anyhow::anyhow!("{}", e.message))?;
    if ask.ahead {
        return Ok(say(json!({"done": name, "versions": has.versions, "missing": missing})));
    }
    for kept in folders.disks {
        say(json!({"step": "disk", "name": kept.name, "bytes": kept.bytes}));
        let (name, job) = (kept.name.clone(), Job::FillDisk(Disk { name: kept.name.clone(), gb: kept.gb }));
        super::disk::bring_back(&bucket, &recovery, job, kept).await.with_context(|| format!("the disk of {name}"))?;
    }
    if let Some(kept) = folders.postgres {
        say(json!({"step": "postgres", "bytes": kept.bytes}));
        super::disk::bring_back(&bucket, &recovery, Job::FillPostgres {}, kept).await.context("Postgres's data")?;
    }
    std::fs::write(store.join(MARK), serde_json::to_vec(&Mark { name: name.clone(), about })?)?;
    say(json!({"done": name, "versions": has.versions, "missing": missing}));
    Ok(())
}

/// The names of those of `files` that `folder` has whole. What else is in it goes.
fn keep(folder: &Path, files: &BTreeMap<String, u64>) -> Result<BTreeSet<String>> {
    let mut there = BTreeSet::new();
    if !folder.is_dir() {
        return Ok(there);
    }
    for shelf in std::fs::read_dir(folder)? {
        for file in std::fs::read_dir(shelf?.path())? {
            let file = file?;
            // One never changes once it's written, so only one that was cut short isn't the same.
            match file.file_name().into_string() {
                Ok(name) if files.get(&name) == Some(&file.metadata()?.len()) => drop(there.insert(name)),
                _ => std::fs::remove_file(file.path())?,
            }
        }
    }
    Ok(there)
}

/// The backups at `place`, or, when it's the folder above servers' own, in the only one there.
async fn find(mut place: Place, access: &Access) -> Result<(Place, Vec<String>)> {
    place.folder = place.folder.trim_matches('/').to_owned();
    let names = sets(&Bucket::new(place.clone(), access)).await?;
    if !names.is_empty() {
        return Ok((place, names));
    }
    let above = Place { folder: format!("{}/_", place.folder), ..place.clone() };
    let mut found = Vec::new();
    for folder in Bucket::new(above, access).folders().await? {
        let place = Place { folder, ..place.clone() };
        let names = sets(&Bucket::new(place.clone(), access)).await?;
        if !names.is_empty() {
            found.push((place, names));
        }
    }
    match found.len() {
        0 => bail!("there's no backup under {}/{}", place.bucket, place.folder),
        1 => Ok(found.remove(0)),
        _ => bail!("more than one server has backups there, say which: {}", found.iter().map(|(p, names)| format!("{}/{} (the newest is of {})", p.bucket, p.folder, names[0])).collect::<Vec<_>>().join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_fetched_ahead_is_kept_and_the_rest_goes() {
        let folder = std::env::temp_dir().join(format!("forkrail-ahead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        assert!(keep(&folder, &BTreeMap::new()).unwrap().is_empty());
        for (name, text) in [("aa01", "whole"), ("aa02", "cut sh"), ("bb01", "gone since")] {
            std::fs::create_dir_all(folder.join(&name[..2])).unwrap();
            std::fs::write(folder.join(&name[..2]).join(name), text).unwrap();
        }
        let files = BTreeMap::from([("aa01".to_owned(), 5), ("aa02".to_owned(), 9), ("cc01".to_owned(), 3)]);
        assert_eq!(keep(&folder, &files).unwrap(), BTreeSet::from(["aa01".to_owned()]));
        assert!(folder.join("aa/aa01").exists() && !folder.join("aa/aa02").exists() && !folder.join("bb/bb01").exists());
        std::fs::remove_dir_all(folder).unwrap();
    }
}
