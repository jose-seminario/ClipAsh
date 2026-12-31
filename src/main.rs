mod clock;

use clock::MasterClock;
use windows::core::Result;

fn main() -> Result<()> {
    let clock = MasterClock::new()?;
    let ticks = clock.now_ticks()?;
    let now = clock.qpc_to_hns(ticks);
    let now_direct = clock.now_hns()?;
    let delta = now_direct.delta_hns(now);

    println!(
        "Clipash stub initialized — QPF: {} Hz, now: {} hns (delta: {} hns)",
        clock.frequency(),
        now.as_hns(),
        delta
    );
    Ok(())
}
