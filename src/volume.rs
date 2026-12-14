//! Volume fading: captures the output's original level, fades it, and restores it.
//!
//! Volume has no fallback the way screen dimming has the overlay. A failed read or
//! write stops the volume fade and reports volume as unsupported until the next
//! timer, while an original that was captured is still restored.

use std::time::Duration;

use anyhow::Result;

use crate::{
    fade::{FadePlan, FadeTrack, valid_level},
    platform::{Disconnected, Volume},
};

pub(crate) struct VolumeFade {
    backend: Option<Box<dyn Volume>>,
    /// Lasts until the next timer, which tries the volume again.
    failed: bool,
    track: FadeTrack,
    percent: Option<f32>,
    /// The fade has written a level since it began, so its final level must be
    /// written once even if that whole percent was already written.
    final_write_owed: bool,
}

impl VolumeFade {
    pub(crate) fn new(backend: Option<Box<dyn Volume>>) -> Self {
        Self {
            backend,
            failed: false,
            track: FadeTrack::default(),
            percent: None,
            final_write_owed: false,
        }
    }

    /// Whether volume can fade: there is a backend and it has not failed this timer.
    pub(crate) fn supported(&self) -> bool {
        self.backend.is_some() && !self.failed
    }

    /// `0.0..=100.0`. `None` until a level applies.
    pub(crate) fn percent(&self) -> Option<f32> {
        self.percent
    }

    /// A new timer gives a volume that failed another chance.
    pub(crate) fn begin_timer(&mut self) {
        self.failed = false;
    }

    /// Moves the volume to the fade's level at `elapsed`, capturing the original
    /// level first when the fade begins. Does nothing once volume has failed.
    pub(crate) fn fade(&mut self, plan: FadePlan, elapsed: Duration, target: u8) -> Result<()> {
        if self.failed {
            return Ok(());
        }
        self.capture()?;
        if !self.track.started() {
            return Ok(());
        }
        let level = self.track.level(plan, elapsed, target);
        let changed = self.track.last() != Some(level);
        // The final level reaches the device once, even when a command-line
        // backend already wrote its whole percent or an earlier tick computed the
        // same level: the default output may have changed since, and no later
        // step would correct it.
        let final_write = plan.finished(elapsed) && (changed || self.final_write_owed);
        if (changed || final_write)
            && let Some(backend) = self.backend.as_mut()
        {
            let written = if final_write {
                backend.restore(level)
            } else {
                backend.set(level)
            };
            if let Err(error) = written {
                self.failed = true;
                return Err(error.context("setting volume"));
            }
            self.final_write_owed = !final_write;
        }
        self.track.applied(level);
        self.percent = Some(level * 100.0);
        Ok(())
    }

    /// Reads the original level when a fade begins. A kept original from an
    /// unfinished restore is used instead of reading the output again.
    fn capture(&mut self) -> Result<()> {
        if self.track.started() {
            return Ok(());
        }
        let original = match self.track.original() {
            Some(level) => Some(Ok(level)),
            None => self
                .backend
                .as_mut()
                .map(|backend| backend.get().and_then(valid_level)),
        };
        match original {
            Some(Ok(level)) => {
                self.track.begin(level);
                self.percent = Some(level * 100.0);
                self.final_write_owed = false;
                Ok(())
            }
            failed => {
                self.failed = true;
                match failed {
                    Some(Err(error)) => Err(error.context("reading volume")),
                    _ => Ok(()),
                }
            }
        }
    }

    /// Returns the output to its original level.
    pub(crate) fn restore(&mut self) -> Result<()> {
        let Some(level) = self.track.original() else {
            return Ok(());
        };
        let Some(backend) = self.backend.as_mut() else {
            return Ok(());
        };
        match backend.restore(level) {
            Ok(()) => {
                self.track.clear_original();
                self.percent = Some(level * 100.0);
                Ok(())
            }
            Err(error) => {
                // The next fade captures the new output instead of the missing one.
                if error.is::<Disconnected>() {
                    self.track.clear_original();
                }
                Err(error.context("restoring volume"))
            }
        }
    }

    pub(crate) fn restore_pending(&self) -> bool {
        self.track.original().is_some()
    }

    /// Stops retrying, so a later fade captures the output again.
    pub(crate) fn abandon_restore(&mut self) {
        self.track.clear_original();
    }

    /// A kept original means its restore has not finished, so the next fade starts
    /// from it. Without one, the output keeps its faded level.
    pub(crate) fn end_fade(&mut self, keep_original: bool) {
        self.track.end(keep_original);
        self.final_write_owed = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{platform::fake_percent_volume, settings::FadeSettings, testing::MockVolume};

    /// Fades from the first second over 100 seconds, down to a level of zero.
    fn plan() -> FadePlan {
        FadePlan::new(
            Duration::from_secs(100),
            &FadeSettings {
                enabled: true,
                start_before_min: 2,
                over_min: 2,
                target_percent: 0,
            },
        )
    }

    fn at(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    fn close(actual: f32, expected: f32) {
        assert!((actual - expected).abs() < 0.0001, "{actual} != {expected}");
    }

    fn output(level: f32) -> (VolumeFade, MockVolume) {
        let volume = MockVolume::new(level);
        (VolumeFade::new(Some(Box::new(volume.clone()))), volume)
    }

    #[test]
    fn fades_from_the_level_captured_when_the_fade_begins_and_restores_it() {
        let (mut fade, volume) = output(0.6);
        // A change made before the fade begins is what gets captured.
        volume.state.lock().unwrap().level = 0.8;
        fade.fade(plan(), at(0), 0).unwrap();
        fade.fade(plan(), at(50), 0).unwrap();
        close(volume.state.lock().unwrap().level, 0.4);
        close(fade.percent().unwrap(), 40.0);
        assert_eq!(volume.state.lock().unwrap().get_calls, 1);
        assert!(fade.restore_pending());

        fade.restore().unwrap();
        close(volume.state.lock().unwrap().level, 0.8);
        close(fade.percent().unwrap(), 80.0);
        assert!(!fade.restore_pending());
        assert!(fade.supported());
    }

    #[test]
    fn a_failed_read_is_not_retried_or_restored() {
        let (mut fade, volume) = output(0.6);
        volume.state.lock().unwrap().fail_get = true;
        let error = fade.fade(plan(), at(10), 0).unwrap_err();
        assert!(format!("{error:#}").starts_with("reading volume: "));
        for seconds in 11..60 {
            fade.fade(plan(), at(seconds), 0).unwrap();
        }
        assert!(!fade.supported());
        assert_eq!(fade.percent(), None);
        assert_eq!(volume.state.lock().unwrap().get_calls, 1);
        assert!(!fade.restore_pending());
        fade.restore().unwrap();
        assert!(volume.state.lock().unwrap().set_calls.is_empty());
    }

    #[test]
    fn a_failed_write_stops_the_fade_until_the_next_timer_and_still_restores() {
        let (mut fade, volume) = output(0.6);
        fade.fade(plan(), at(0), 0).unwrap();
        volume.state.lock().unwrap().fail_set = true;
        let error = fade.fade(plan(), at(50), 0).unwrap_err();
        assert!(format!("{error:#}").starts_with("setting volume: "));
        assert!(!fade.supported());
        let writes = volume.state.lock().unwrap().set_calls.len();
        fade.fade(plan(), at(60), 0).unwrap();
        assert_eq!(volume.state.lock().unwrap().set_calls.len(), writes);

        volume.state.lock().unwrap().fail_set = false;
        fade.restore().unwrap();
        close(volume.state.lock().unwrap().level, 0.6);
        fade.end_fade(true);
        assert!(
            !fade.supported(),
            "the failure stays reported until the next timer"
        );
        fade.begin_timer();
        assert!(fade.supported());
    }

    #[test]
    fn a_disconnected_output_is_not_restored_and_the_next_fade_captures_the_new_one() {
        let (mut fade, volume) = output(0.6);
        fade.fade(plan(), at(50), 0).unwrap();
        volume.state.lock().unwrap().disconnected = true;
        let error = fade.restore().unwrap_err();
        assert!(format!("{error:#}").starts_with("restoring volume: "));
        assert!(!fade.restore_pending());
        fade.end_fade(true);

        // The new default output.
        {
            let mut state = volume.state.lock().unwrap();
            state.disconnected = false;
            state.level = 0.3;
        }
        let gets = volume.state.lock().unwrap().get_calls;
        fade.begin_timer();
        fade.fade(plan(), at(50), 0).unwrap();
        assert_eq!(volume.state.lock().unwrap().get_calls, gets + 1);
        assert!(fade.supported());
        fade.restore().unwrap();
        close(volume.state.lock().unwrap().level, 0.3);
    }

    #[test]
    fn a_failed_restore_keeps_the_original_for_the_next_fade_to_start_from() {
        let (mut fade, volume) = output(0.6);
        fade.fade(plan(), at(50), 0).unwrap();
        volume.state.lock().unwrap().fail_set = true;
        assert!(fade.restore().is_err());
        assert!(fade.restore_pending());
        fade.end_fade(true);

        volume.state.lock().unwrap().fail_set = false;
        let gets = volume.state.lock().unwrap().get_calls;
        fade.begin_timer();
        fade.fade(plan(), at(0), 0).unwrap();
        assert_eq!(volume.state.lock().unwrap().get_calls, gets);
        close(fade.percent().unwrap(), 60.0);
        fade.fade(plan(), at(10), 0).unwrap();
        // The output does not jump back to the previous timer's faded level.
        assert!(volume.state.lock().unwrap().level > 0.5);
        fade.restore().unwrap();
        close(volume.state.lock().unwrap().level, 0.6);
    }

    #[test]
    fn an_abandoned_or_unkept_original_is_captured_again() {
        for abandon in [true, false] {
            let (mut fade, volume) = output(0.6);
            fade.fade(plan(), at(50), 0).unwrap();
            if abandon {
                volume.state.lock().unwrap().fail_set = true;
                assert!(fade.restore().is_err());
                fade.abandon_restore();
                assert!(!fade.restore_pending());
                volume.state.lock().unwrap().fail_set = false;
                fade.end_fade(true);
            } else {
                fade.end_fade(false);
                assert!(!fade.restore_pending());
            }
            let gets = volume.state.lock().unwrap().get_calls;
            fade.fade(plan(), at(50), 0).unwrap();
            assert_eq!(volume.state.lock().unwrap().get_calls, gets + 1);
        }
    }

    #[test]
    fn a_target_above_the_original_never_raises_the_level() {
        let (mut fade, volume) = output(0.6);
        for seconds in [0, 50, 100, 150] {
            fade.fade(plan(), at(seconds), 90).unwrap();
        }
        close(volume.state.lock().unwrap().level, 0.6);
        assert!(volume.state.lock().unwrap().set_calls.is_empty());
    }

    #[test]
    fn without_a_backend_volume_is_unsupported_and_nothing_is_reported() {
        let mut fade = VolumeFade::new(None);
        assert!(!fade.supported());
        fade.fade(plan(), at(50), 0).unwrap();
        assert_eq!(fade.percent(), None);
        assert!(!fade.restore_pending());
        fade.restore().unwrap();
    }

    #[test]
    fn a_default_length_volume_fade_writes_each_whole_percent_once() {
        // Issue #22: without skip, a 10-minute 60%→20% fade at ~250 ms ticks
        // spawned ~2,400 CLI processes for only 41 distinct whole percents.
        let (backend, writes) = fake_percent_volume::volume(0.6);
        let mut fade = VolumeFade::new(Some(Box::new(backend)));
        let settings = FadeSettings {
            enabled: true,
            start_before_min: 20,
            over_min: 10,
            target_percent: 20,
        };
        let plan = FadePlan::new(Duration::from_secs(45 * 60), &settings);
        let mut elapsed = Duration::from_secs(25 * 60);
        let end = Duration::from_secs(35 * 60);
        while elapsed <= end {
            fade.fade(plan, elapsed, 20).unwrap();
            elapsed += Duration::from_millis(250);
        }
        // One write per whole percent, plus the final level written again.
        let calls = writes.percents();
        assert_eq!(calls.len(), 42, "{calls:?}");
        assert_eq!(calls.first().copied(), Some(60));
        assert_eq!(calls[calls.len() - 2..], [20, 20]);
        assert!(
            calls[..calls.len() - 1]
                .windows(2)
                .all(|pair| pair[0] == pair[1] + 1),
            "percents should step down by one: {calls:?}"
        );
    }

    #[test]
    fn the_final_level_is_written_once_when_an_earlier_tick_already_computed_it() {
        // A 10-minute fade from 21% to 20%: the tick just before the deadline
        // already computes the exact final level, so the deadline tick sees no
        // change. The final write must still happen, and only once.
        let (backend, writes) = fake_percent_volume::volume(0.21);
        let mut fade = VolumeFade::new(Some(Box::new(backend)));
        let settings = FadeSettings {
            enabled: true,
            start_before_min: 10,
            over_min: 10,
            target_percent: 20,
        };
        let plan = FadePlan::new(Duration::from_secs(600), &settings);
        fade.fade(plan, at(0), 20).unwrap();
        fade.fade(plan, at(540), 20).unwrap();
        assert_eq!(writes.percents(), [20]);
        writes.move_device(0.8);
        fade.fade(plan, Duration::from_micros(599_999_900), 20)
            .unwrap();
        close(writes.level(), 0.8);
        fade.fade(plan, Duration::from_micros(600_249_900), 20)
            .unwrap();
        close(writes.level(), 0.2);
        fade.fade(plan, at(601), 20).unwrap();
        assert_eq!(writes.percents(), [20, 20]);
    }

    #[test]
    fn a_failed_final_write_stops_the_fade_and_the_original_is_still_restored() {
        let (backend, writes) = fake_percent_volume::volume(0.21);
        let mut fade = VolumeFade::new(Some(Box::new(backend)));
        let settings = FadeSettings {
            enabled: true,
            start_before_min: 10,
            over_min: 10,
            target_percent: 20,
        };
        let plan = FadePlan::new(Duration::from_secs(600), &settings);
        fade.fade(plan, at(0), 20).unwrap();
        fade.fade(plan, at(540), 20).unwrap();
        fade.fade(plan, Duration::from_micros(599_999_900), 20)
            .unwrap();
        writes.fail(true);
        let error = fade
            .fade(plan, Duration::from_micros(600_249_900), 20)
            .unwrap_err();
        assert!(format!("{error:#}").starts_with("setting volume: "));
        writes.fail(false);
        for seconds in [601, 602, 700] {
            fade.fade(plan, at(seconds), 20).unwrap();
        }
        assert_eq!(writes.percents(), [20, 20], "no fade writes after failure");
        assert!(fade.restore_pending());
        fade.restore().unwrap();
        assert_eq!(writes.percents(), [20, 20, 21]);
        close(writes.level(), 0.21);
        assert!(!fade.restore_pending());
    }

    #[test]
    fn the_final_level_reaches_an_output_that_changed_in_the_last_percent() {
        // `wpctl` and `pactl` write to whichever output is the default. If it
        // changes after the fade wrote its target percent, every later step
        // rounds to that percent and is skipped, so the final step must write.
        let (backend, writes) = fake_percent_volume::volume(0.6);
        let mut fade = VolumeFade::new(Some(Box::new(backend)));
        fade.fade(plan(), at(0), 0).unwrap();
        fade.fade(plan(), Duration::from_millis(99_300), 0).unwrap();
        assert_eq!(writes.percents().last().copied(), Some(0));
        writes.move_device(0.8);
        fade.fade(plan(), Duration::from_millis(99_600), 0).unwrap();
        close(writes.level(), 0.8);
        fade.fade(plan(), at(100), 0).unwrap();
        close(writes.level(), 0.0);
    }

    #[test]
    fn restore_writes_the_captured_percent_even_when_the_fade_already_wrote_it() {
        let (backend, writes) = fake_percent_volume::volume(0.6);
        let mut fade = VolumeFade::new(Some(Box::new(backend)));
        // 500 ms into this plan still rounds to 60%, so a restore that went
        // through `set` would skip the original write.
        fade.fade(plan(), Duration::from_millis(500), 0).unwrap();
        assert_eq!(writes.percents(), [60]);
        fade.restore().unwrap();
        assert_eq!(
            writes.percents(),
            [60, 60],
            "restore must write the original even at the same percent"
        );
    }
}
