//! macOS discovery, its tolerances and opt-in hardware QA through the shared
//! lifecycle scenario in `nightcap::testing`. Run alone; end actions are only recorded.
#![cfg(target_os = "macos")]

use anyhow::{Context, Result, ensure};
use nightcap::{
    platform,
    testing::{Levels, Lifecycle, Tolerance, Tolerances, lifecycle_scenario},
};

/// Native brightness and volume both read back within 0.003. Without CoreAudio,
/// volume goes through AppleScript, which writes whole percentages.
const TOLERANCES: Tolerances = Tolerances {
    brightness: Tolerance::continuous(0.003),
    volume: Tolerance {
        reading: 0.003,
        step: 0.01,
    },
};

#[test]
#[ignore = "changes real macOS brightness and volume; run alone; never requests sleep or shutdown"]
fn native_fades_pause_extend_cancel_wake_and_quit() -> Result<()> {
    let levels = Levels::observe(&mut platform::backends())?;
    // Brightness is `None` when no display is controllable and dimming falls back
    // to the overlay.
    let volume = levels.volume.context("requires software output volume")?;
    ensure!(
        levels.brightness.is_none_or(|level| level > 0.01) && volume > 0.01,
        "requires nonzero starting levels to observe a fade"
    );
    lifecycle_scenario(
        platform::backends,
        Lifecycle {
            tolerances: TOLERANCES,
            // A display found controllable must take every fade: a native write
            // that fails and hands dimming to the overlay fails the run.
            brightness_may_fall_back: false,
        },
    )
}
