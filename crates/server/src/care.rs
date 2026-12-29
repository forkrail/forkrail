//! What a server's owner should know before it hurts: that its disk fills up, or a project's own. (A
//! backup that failed says so itself.) It goes the way every event goes (`notify`).

use std::path::Path;
use std::time::Duration;

use forkrail_cli::deploy::Ctx;
use forkrail_cli::disks;
use forkrail_cli::state::now_secs;
use forkrail_common::boxes::{DiskUse, Fills};
use serde_json::{Value, json};

use crate::metrics::room;
use crate::notify::{APP_DISK_LOW, DISK_LOW};

const LOOK: Duration = Duration::from_secs(600);
/// Below this no build starts (the helper's `scratch.rs`).
const FOR_A_BUILD_MB: u64 = 4096;
/// It's told again after so many days, for as long as it's so.
const AGAIN_DAYS: u64 = 3;

/// Look at the disk under `data` for as long as the process runs.
pub async fn start(ctx: &'static Ctx, data: std::path::PathBuf) {
    loop {
        tokio::time::sleep(LOOK).await;
        if let Some((free_mb, total_mb, builds)) = low(&data) {
            // Told once in that time, by its name; and once more when builds stop.
            let id = format!("disk-low-{}{}", now_secs() / 86_400 / AGAIN_DAYS, if builds { "" } else { "-no-builds" });
            forkrail_cli::events::emit_as(ctx, Some(id), DISK_LOW, json!({"freeMb": free_mb, "totalMb": total_mb, "builds": builds})).await;
        }
        let (disks, room_gb) = disks::all_and_room().await.unwrap_or_default();
        for (id, payload) in disks.iter().filter_map(|disk| filling(disk, room_gb, now_secs())) {
            forkrail_cli::events::emit_as(ctx, Some(id), APP_DISK_LOW, payload).await;
        }
    }
}

/// What's told of a project's `disk` that fills up, and the name it's told by once in that time:
/// another when it's full, and when it was made larger since. The one that previews share holds
/// nobody's own files, and the check-up says so of it.
fn filling(disk: &DiskUse, room_gb: u64, now: u64) -> Option<(String, Value)> {
    let (project, production) = disk.project();
    let full = disk.fills().filter(|_| production)? == Fills::Full;
    let id = format!("app-disk-low-{project}-{}-{}{}", disk.gb, now / 86_400 / AGAIN_DAYS, if full { "-full" } else { "" });
    Some((id, json!({"project": {"name": project}, "gb": disk.gb, "freeMb": disk.left_mb(), "full": full, "larger": disk.larger(room_gb)})))
}

fn low(data: &Path) -> Option<(u64, u64, bool)> {
    let (total, free) = room(data)?;
    is_low((free / 1_048_576.0) as u64, (total / 1_048_576.0) as u64)
}

/// What's left of what, in MB, and whether builds still start; None while there's enough.
fn is_low(free_mb: u64, total_mb: u64) -> Option<(u64, u64, bool)> {
    let builds = free_mb >= FOR_A_BUILD_MB;
    (!builds || free_mb * 10 < total_mb).then_some((free_mb, total_mb, builds))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_projects_disk_is_told_of_when_it_fills_and_when_its_full() {
        let disk = |name: &str, free| DiskUse { name: name.into(), gb: 10, used_mb: 9_000, free_mb: Some(free) };
        let told = |disk: &DiskUse, now| filling(disk, 4, now);
        assert_eq!(told(&disk("shop", 2_000), 0), None);
        let (nearly, said) = told(&disk("shop", 900), 0).unwrap();
        assert_eq!(said, json!({"project": {"name": "shop"}, "gb": 10, "freeMb": 900, "full": false, "larger": 14}));
        assert_eq!(told(&disk("shop", 800), 86_400).unwrap().0, nearly, "once in three days");
        assert_ne!(told(&disk("shop", 800), 4 * 86_400).unwrap().0, nearly);
        let (full, said) = told(&disk("shop", 10), 0).unwrap();
        assert!(full != nearly && said["full"] == true);
        assert_eq!(told(&disk("shop.previews", 10), 0), None);
    }

    #[test]
    fn a_disk_is_low_before_builds_stop() {
        assert_eq!(is_low(20_000, 40_000), None);
        assert_eq!(is_low(7_000, 80_000), Some((7_000, 80_000, true)));
        assert_eq!(is_low(4_000, 10_000), Some((4_000, 10_000, false)));
    }
}
