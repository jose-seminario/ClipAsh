mod buffer;
mod clock;
mod config;
mod muxer;

use clock::MasterClock;
use config::Config;
use windows::core::Result;

fn main() -> Result<()> {
    let clock = MasterClock::new()?;
    let ticks = clock.now_ticks()?;
    let now = clock.qpc_to_hns(ticks);
    let now_direct = clock.now_hns()?;
    let delta = now_direct.delta_hns(now);

    let cfg = Config::default();
    let est = cfg.estimated_ram_bytes(1920, 1080);

    println!(
        "Clipash stub initialized — QPF: {} Hz, now: {} hns (delta: {} hns), 1080p est: {} MiB",
        clock.frequency(),
        now.as_hns(),
        delta,
        est.active_bytes / (1024 * 1024)
    );
    Ok(())
}
