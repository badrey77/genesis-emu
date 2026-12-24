//! Frame pacing and playback speed. Independent of the window system: time is
//! always passed in.

use std::time::{Duration, Instant};

/// Frames of play between rewind snapshots.
pub(crate) const SNAPSHOT_INTERVAL: u32 = 3;

/// Percent.
pub(crate) const SPEEDS: [u32; 4] = [25, 50, 100, 200];
const NORMAL: usize = 2;

/// Ticks this late are made up; beyond it the schedule restarts from now.
const MAX_LATE_TICKS: u32 = 3;

/// Schedules ticks against an accumulating deadline, so that waking up a little
/// late does not slow the average rate.
#[derive(Default)]
pub(crate) struct Pacer {
    next: Option<Instant>,
}

impl Pacer {
    /// Number of ticks due at `now`. A `period` shorter than the last one takes
    /// effect at once.
    pub(crate) fn ticks_due(&mut self, now: Instant, period: Duration) -> u32 {
        let next = self.next.unwrap_or(now).min(now + period);
        let Some(late) = now.checked_duration_since(next) else {
            self.next = Some(next);
            return 0;
        };
        if late > period * MAX_LATE_TICKS {
            self.next = Some(now + period);
            return 1;
        }
        let ticks = 1 + (late.as_nanos() / period.as_nanos().max(1)) as u32;
        self.next = Some(next + period * ticks);
        ticks
    }

    /// When the next tick is due.
    pub(crate) fn deadline(&self) -> Option<Instant> { self.next }
}

/// What one tick should do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Run { frames: u32 },
    Paused,
    /// Go back one snapshot.
    Rewind,
}

pub(crate) struct Speed {
    step: usize,
    paused: bool,
    /// Frames per tick while fast-forwarding.
    fast_forward_frames: u32,
    pub(crate) fast_forward: bool,
    pub(crate) rewinding: bool,
}

impl Speed {
    pub(crate) fn new(fast_forward_frames: u32) -> Self {
        Speed {
            step: NORMAL,
            paused: false,
            fast_forward_frames,
            fast_forward: false,
            rewinding: false,
        }
    }

    pub(crate) fn slower(&mut self) { self.step = self.step.saturating_sub(1); }
    pub(crate) fn faster(&mut self) { self.step = (self.step + 1).min(SPEEDS.len() - 1); }
    pub(crate) fn toggle_pause(&mut self) { self.paused = !self.paused; }
    pub(crate) fn paused(&self) -> bool { self.paused }

    /// The speed chosen, in percent.
    pub(crate) fn percent(&self) -> u32 { SPEEDS[self.step] }
    /// Choose one of `SPEEDS`.
    pub(crate) fn set_percent(&mut self, percent: u32) {
        if let Some(step) = SPEEDS.iter().position(|&s| s == percent) { self.step = step; }
    }

    /// Rewinding wins over pause, and pause over fast-forward.
    pub(crate) fn action(&self) -> Action {
        if self.rewinding {
            Action::Rewind
        } else if self.paused {
            Action::Paused
        } else if self.fast_forward {
            Action::Run { frames: self.fast_forward_frames }
        } else {
            Action::Run { frames: (SPEEDS[self.step] / 100).max(1) }
        }
    }

    /// Time between ticks. Slow motion stretches it; faster speeds run several
    /// frames per tick instead, so the display still gets one picture per tick.
    pub(crate) fn tick_period(&self, frame: Duration) -> Duration {
        match self.action() {
            Action::Rewind => frame * SNAPSHOT_INTERVAL,
            Action::Run { .. } if !self.fast_forward && SPEEDS[self.step] < 100 => {
                frame * (100 / SPEEDS[self.step])
            }
            _ => frame,
        }
    }

    pub(crate) fn audio_enabled(&self) -> bool {
        self.action() == Action::Run { frames: 1 } && self.step == NORMAL
    }

    /// Text for the window title; `None` at normal speed.
    pub(crate) fn label(&self) -> Option<String> {
        match self.action() {
            Action::Rewind => Some("Rewind".into()),
            Action::Paused => Some("Paused".into()),
            Action::Run { .. } if self.fast_forward => Some("Fast-forward".into()),
            Action::Run { .. } if self.step == NORMAL => None,
            Action::Run { .. } => Some(format!("{}%", SPEEDS[self.step])),
        }
    }
}

/// Call `run` up to `frames` times, stopping early once `budget` is used up so
/// that a slow machine keeps presenting pictures. Runs at least one frame.
pub(crate) fn run_within(
    frames: u32,
    budget: Duration,
    mut elapsed: impl FnMut() -> Duration,
    mut run: impl FnMut(),
) {
    for i in 0..frames {
        if i > 0 && elapsed() >= budget { return }
        run();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Duration = Duration::from_nanos(16_666_666);
    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn late_wakeups_do_not_drift() {
        let start = Instant::now();
        let (mut pacer, mut now, mut ticks) = (Pacer::default(), start, 0);
        while now < start + Duration::from_secs(60) {
            ticks += pacer.ticks_due(now, FRAME);
            // Always wake 1.7 ms late.
            now = pacer.deadline().unwrap() + MS * 17 / 10;
        }
        assert!((3599..=3601).contains(&ticks), "{ticks}");
    }

    #[test]
    fn nothing_is_due_before_the_deadline() {
        let start = Instant::now();
        let mut pacer = Pacer::default();
        assert_eq!(pacer.ticks_due(start, FRAME), 1);
        assert_eq!(pacer.ticks_due(start + MS * 10, FRAME), 0);
        assert_eq!(pacer.deadline(), Some(start + FRAME));
        assert_eq!(pacer.ticks_due(start + FRAME, FRAME), 1);
    }

    #[test]
    fn short_delay_is_made_up_and_long_stall_is_not() {
        let start = Instant::now();
        let mut pacer = Pacer::default();
        pacer.ticks_due(start, FRAME);
        assert_eq!(pacer.ticks_due(start + FRAME * 3 + MS, FRAME), 3);
        assert_eq!(pacer.deadline(), Some(start + FRAME * 4));
        let later = start + Duration::from_secs(30);
        assert_eq!(pacer.ticks_due(later, FRAME), 1);
        assert_eq!(pacer.deadline(), Some(later + FRAME));
    }

    #[test]
    fn shorter_period_applies_at_once() {
        let start = Instant::now();
        let mut pacer = Pacer::default();
        pacer.ticks_due(start, FRAME * 4);
        assert_eq!(pacer.ticks_due(start + MS, FRAME), 0);
        assert_eq!(pacer.deadline(), Some(start + MS + FRAME));
    }

    /// Emulated frames per second at the current setting.
    fn rate(speed: &Speed) -> u32 {
        let Action::Run { frames } = speed.action() else { return 0 };
        let start = Instant::now();
        let (mut pacer, mut now, mut total) = (Pacer::default(), start, 0);
        while now < start + Duration::from_secs(10) {
            total += frames * pacer.ticks_due(now, speed.tick_period(FRAME));
            now += MS;
        }
        (total + 5) / 10
    }

    #[test]
    fn speeds_run_at_their_rate_and_only_normal_has_sound() {
        let mut s = Speed::new(4);
        assert_eq!((rate(&s), s.audio_enabled(), s.label()), (60, true, None));
        s.faster();
        s.faster();
        assert_eq!((rate(&s), s.audio_enabled(), s.label()), (120, false, Some("200%".into())));
        s.slower();
        s.slower();
        assert_eq!((rate(&s), s.audio_enabled(), s.label()), (30, false, Some("50%".into())));
        s.slower();
        s.slower();
        assert_eq!((rate(&s), s.audio_enabled(), s.label()), (15, false, Some("25%".into())));
        s.fast_forward = true;
        assert_eq!((rate(&s), s.audio_enabled()), (240, false));
        s.fast_forward = false;
        assert_eq!(rate(&s), 15);
    }

    #[test]
    fn rewind_beats_pause_beats_fast_forward() {
        let mut s = Speed::new(4);
        s.fast_forward = true;
        s.toggle_pause();
        assert_eq!((s.action(), s.audio_enabled()), (Action::Paused, false));
        s.rewinding = true;
        assert_eq!((s.action(), s.audio_enabled()), (Action::Rewind, false));
        assert_eq!(s.tick_period(FRAME), FRAME * SNAPSHOT_INTERVAL);
        s.rewinding = false;
        assert_eq!(s.action(), Action::Paused);
    }

    #[test]
    fn batch_stops_when_out_of_time() {
        let count = |frames, cost: u32| {
            let n = std::cell::Cell::new(0);
            run_within(frames, MS * 12, || MS * cost * n.get(), || n.set(n.get() + 1));
            n.get()
        };
        assert_eq!(count(4, 1), 4);
        assert_eq!(count(4, 7), 2);
        assert_eq!(count(4, 50), 1);
        assert_eq!(count(0, 1), 0);
    }
}
