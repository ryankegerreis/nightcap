//! Pure, downward-only fade interpolation.

use std::time::Duration;

use crate::settings::FadeSettings;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FadePlan {
    pub start_offset: Duration,
    pub length: Duration,
}

impl FadePlan {
    pub fn new(total: Duration, settings: &FadeSettings) -> Self {
        let before = Duration::from_secs(u64::from(settings.start_before_min) * 60);
        let over = Duration::from_secs(u64::from(settings.over_min) * 60).min(before);
        let length = if total < before {
            total.mul_f64(over.as_secs_f64() / before.as_secs_f64())
        } else {
            over
        };
        Self {
            start_offset: total.saturating_sub(before),
            length,
        }
    }

    /// Whether the fade has reached its target level by `elapsed`.
    pub fn finished(&self, elapsed: Duration) -> bool {
        elapsed
            .checked_sub(self.start_offset)
            .is_some_and(|into| into >= self.length)
    }

    pub fn level_at(&self, elapsed: Duration, from: f32, to: f32) -> f32 {
        let from = from.clamp(0.0, 1.0);
        let to = to.clamp(0.0, 1.0);
        if from <= to || elapsed < self.start_offset {
            return from;
        }
        let progress = if self.length.is_zero() {
            1.0
        } else {
            (elapsed.saturating_sub(self.start_offset).as_secs_f64() / self.length.as_secs_f64())
                .min(1.0) as f32
        };
        from + (to - from) * progress
    }
}

/// One level's progress through a fade: the original level a restore returns to,
/// the level the fade started from, and the last level it applied.
#[derive(Default)]
pub(crate) struct FadeTrack {
    original: Option<f32>,
    from: Option<f32>,
    last: Option<f32>,
}

impl FadeTrack {
    /// Whether the fade has its starting level yet.
    pub(crate) fn started(&self) -> bool {
        self.from.is_some()
    }

    /// The level a restore returns to, while one is still owed.
    pub(crate) fn original(&self) -> Option<f32> {
        self.original
    }

    /// The level the fade applied most recently.
    pub(crate) fn last(&self) -> Option<f32> {
        self.last
    }

    /// Starts the fade at a captured level, which becomes the original unless a
    /// kept original from an unfinished restore is already held.
    pub(crate) fn begin(&mut self, level: f32) {
        self.original.get_or_insert(level);
        self.from = Some(level);
        self.last = Some(level);
    }

    /// Starts the fade without capturing a level to restore.
    pub(crate) fn begin_uncaptured(&mut self, from: f32) {
        self.from = Some(from);
    }

    pub(crate) fn applied(&mut self, level: f32) {
        self.last = Some(level);
    }

    /// The original is restored, gone, or abandoned: nothing is left to restore.
    pub(crate) fn clear_original(&mut self) {
        self.original = None;
    }

    /// A kept original means its restore failed, possibly for only some displays.
    /// The next fade starts from that original rather than the last faded level.
    pub(crate) fn end(&mut self, keep_original: bool) {
        *self = Self {
            original: self.original.filter(|_| keep_original),
            ..Self::default()
        };
    }

    pub(crate) fn level(&self, plan: FadePlan, elapsed: Duration, target: u8) -> f32 {
        let from = self.from.unwrap_or(1.0);
        plan.level_at(elapsed, from, f32::from(target) / 100.0)
            .min(self.last.unwrap_or(from))
    }
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    pub(crate) fn at(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    pub(crate) fn plan(seconds: u64) -> FadePlan {
        FadePlan {
            start_offset: Duration::ZERO,
            length: at(seconds),
        }
    }

    pub(crate) fn close(actual: f32, expected: f32) {
        assert!((actual - expected).abs() < 0.0001, "{actual} != {expected}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minutes(value: u64) -> Duration {
        Duration::from_secs(value * 60)
    }
    fn settings(before: u32, over: u32) -> FadeSettings {
        FadeSettings {
            enabled: true,
            start_before_min: before,
            over_min: over,
            target_percent: 10,
        }
    }
    fn close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 0.00001,
            "{actual} != {expected}"
        );
    }

    #[test]
    fn normal_fade_starts_then_interpolates_and_holds() {
        let plan = FadePlan::new(minutes(45), &settings(20, 15));
        assert_eq!(plan.start_offset, minutes(25));
        assert_eq!(plan.length, minutes(15));
        close(plan.level_at(minutes(24), 0.8, 0.2), 0.8);
        close(plan.level_at(minutes(25), 0.8, 0.2), 0.8);
        close(plan.level_at(Duration::from_secs(1950), 0.8, 0.2), 0.5);
        close(plan.level_at(minutes(40), 0.8, 0.2), 0.2);
        close(plan.level_at(minutes(60), 0.8, 0.2), 0.2);
    }

    #[test]
    fn finished_at_the_end_of_the_fade_and_never_overflows() {
        let plan = FadePlan::new(minutes(45), &settings(20, 15));
        assert!(!plan.finished(minutes(39)));
        assert!(plan.finished(minutes(40)));
        let instant = FadePlan {
            start_offset: minutes(5),
            length: Duration::ZERO,
        };
        assert!(!instant.finished(minutes(4)));
        assert!(instant.finished(minutes(5)));
        let endless = FadePlan {
            start_offset: Duration::MAX,
            length: Duration::MAX,
        };
        assert!(!endless.finished(Duration::MAX));
    }

    #[test]
    fn short_timer_scales_fade_and_preserves_hold_proportion() {
        let plan = FadePlan::new(minutes(10), &settings(20, 15));
        assert_eq!(plan.start_offset, Duration::ZERO);
        assert_eq!(plan.length, Duration::from_secs(450));
        close(plan.level_at(Duration::from_secs(225), 1.0, 0.0), 0.5);
        close(plan.level_at(minutes(9), 1.0, 0.0), 0.0);
    }

    #[test]
    fn over_is_clamped_to_lead_time_before_scaling() {
        let plan = FadePlan::new(minutes(45), &settings(20, 30));
        assert_eq!(plan.length, minutes(20));
        let short = FadePlan::new(minutes(10), &settings(20, 30));
        assert_eq!(short.length, minutes(10));
    }

    #[test]
    fn zero_length_jumps_at_start_and_zero_lead_jumps_at_end() {
        let plan = FadePlan::new(minutes(45), &settings(20, 0));
        close(plan.level_at(minutes(24), 1.0, 0.2), 1.0);
        close(plan.level_at(minutes(25), 1.0, 0.2), 0.2);
        let end = FadePlan::new(minutes(45), &settings(0, 15));
        assert_eq!(end.length, Duration::ZERO);
        close(end.level_at(minutes(44), 1.0, 0.2), 1.0);
        close(end.level_at(minutes(45), 1.0, 0.2), 0.2);
        let zero = FadePlan::new(Duration::ZERO, &settings(20, 15));
        assert_eq!(zero.length, Duration::ZERO);
        close(zero.level_at(Duration::ZERO, 1.0, 0.2), 0.2);
    }

    #[test]
    fn never_raises_and_clamps_levels() {
        let plan = FadePlan::new(minutes(10), &settings(20, 15));
        for elapsed in [0, 60, 300, 600] {
            close(plan.level_at(Duration::from_secs(elapsed), 0.1, 0.8), 0.1);
            close(plan.level_at(Duration::from_secs(elapsed), 0.4, 0.4), 0.4);
        }
        close(plan.level_at(minutes(10), 1.5, -0.5), 0.0);
    }

    #[test]
    fn a_track_keeps_its_first_original_and_never_raises_past_its_last_level() {
        let plan = FadePlan::new(minutes(10), &settings(20, 15));
        let mut track = FadeTrack::default();
        assert!(!track.started());
        track.begin(0.8);
        assert!(track.started());
        assert_eq!(track.original(), Some(0.8));
        close(track.level(plan, Duration::from_secs(225), 0), 0.4);
        track.applied(0.3);
        close(track.level(plan, Duration::from_secs(225), 0), 0.3);

        // A failed restore keeps the original for the next fade, which starts there.
        track.end(true);
        assert!(!track.started());
        assert_eq!(track.last(), None);
        track.begin(0.5);
        assert_eq!(track.original(), Some(0.8));
        track.end(false);
        assert_eq!(track.original(), None);
    }

    #[test]
    fn an_uncaptured_track_fades_without_an_original() {
        let plan = FadePlan::new(minutes(10), &settings(20, 15));
        let mut track = FadeTrack::default();
        track.begin_uncaptured(0.6);
        assert!(track.started());
        assert_eq!(track.original(), None);
        assert_eq!(track.last(), None);
        close(track.level(plan, Duration::ZERO, 0), 0.6);
        track.end(true);
        assert!(!track.started());
    }
}
