//! Caches a function answered with (zipped packs), made one as the control function makes them:
//!
//!   cargo run -p forkrail-common --features codecache --example code_cache -- OUT IN...
//!
//! Writes `OUT.zst` (as it's stored) and `OUT.pack` (as a layer has it), and says what's in each.
//! To look at what a deployment's functions answered by hand.

use forkrail_common::codecache::{MAX_LIVE_BYTES, merge, read, unzipped, write, zipped};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (out, given) = args.split_first().ok_or("OUT IN...")?;
    let packs = given.iter().map(|file| Ok(unzipped(&std::fs::read(file)?, 64 << 20)?)).collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;
    let mut modules = Default::default();
    for (file, pack) in given.iter().zip(&packs) {
        let these = read(pack)?;
        println!("  {file}: {} modules, {} KB", these.len(), pack.len() >> 10);
        modules = merge(modules, these);
    }
    let all = modules.len();
    let (pack, kept) = write(&modules, MAX_LIVE_BYTES);
    let sent = zipped(&pack)?;
    println!("  {out}: {kept} of {all} modules, {} KB, {} KB sent", pack.len() >> 10, sent.len() >> 10);
    std::fs::write(format!("{out}.zst"), sent)?;
    std::fs::write(format!("{out}.pack"), pack)?;
    Ok(())
}
