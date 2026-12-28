//! What a server's owner should know before it hurts: that its disk fills up. (A backup that failed
//! says so itself.) It goes the way every event goes (`notify`).

use std::path::Path;
use std::time::Duration;

use forkrail_cli::deploy::Ctx;
use forkrail_cli::state::now_secs;
use serde_json::json;

use crate::metrics::room;
use crate::notify::DISK_LOW;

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
    }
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
    fn a_disk_is_low_before_builds_stop() {
        assert_eq!(is_low(20_000, 40_000), None);
        assert_eq!(is_low(7_000, 80_000), Some((7_000, 80_000, true)));
        assert_eq!(is_low(4_000, 10_000), Some((4_000, 10_000, false)));
    }
}
