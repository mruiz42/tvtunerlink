//! The tune state machine, kept pure (no GUI, no threads; time is passed in) so every
//! transition and retry timer is tested.
//!
//! `Idle → Tuning → Starting (the tuner said 200, waiting for a picture) → Playing`.
//! Anything can fail; some failures retry by themselves:
//!
//! | Problem | Retry |
//! |---|---|
//! | all tuners busy / that tuner in use | every 10 s while shown (each try costs nothing: 805 comes at once) |
//! | the tuner is scanning (803) | every 5 s, until the scan ends |
//! | can't reach the tuner | after 2, 4, 8 s, then by hand |
//! | stream lost (EOF, or 5 s without data while playing) | after 1, 2, 4 s, then by hand |
//! | no signal, copy-protected, unknown channel, other errors | by hand only (a no-signal try holds a tuner ~10 s) |

use std::time::{Duration, Instant};

use device::TuneError;

/// After this long in `Tuning`, say we're still waiting for a signal (a no-signal answer
/// takes the tuner about 10 s).
pub const STILL_TUNING: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    Tune(TuneError),
    /// The stream opened but couldn't be played (unsupported codec, broken stream).
    Player(String),
}

impl Problem {
    pub fn kind(&self) -> &'static str {
        match self {
            Problem::Tune(e) => e.kind(),
            Problem::Player(_) => "unplayable",
        }
    }
}

/// When to try again after `problem`, the `attempt`-th time in a row (1-based), or never.
pub fn retry_after(problem: &Problem, attempt: u32) -> Option<Duration> {
    let backoff = |base_ms: u64, max: u32| {
        (attempt <= max).then(|| Duration::from_millis(base_ms << (attempt - 1).min(8)))
    };
    match problem {
        Problem::Tune(TuneError::AllTunersBusy | TuneError::TunerInUse) => {
            Some(Duration::from_secs(10))
        }
        Problem::Tune(TuneError::DeviceBusy) => Some(Duration::from_secs(5)),
        Problem::Tune(TuneError::Unreachable(_)) => backoff(2000, 3),
        Problem::Tune(TuneError::StreamLost) => backoff(1000, 3),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Idle,
    /// Waiting for the tuner's answer.
    Tuning,
    /// The tuner answered; waiting for the first picture.
    Starting,
    Playing,
    /// Stopped by a problem; `retry_at` when it retries by itself.
    Failed {
        problem: Problem,
        retry_at: Option<Instant>,
    },
}

#[derive(Debug, Clone)]
pub struct TuneState {
    phase: Phase,
    since: Instant,
    /// Failed tries in a row (0 after a picture, or a new channel).
    attempt: u32,
}

/// What happened, fed into [`TuneState::on`].
#[derive(Debug, Clone)]
pub enum Input {
    /// The user picked a channel (resets the retry count).
    Tune,
    /// The machine's own retry (see [`TuneState::due`]).
    Retry,
    Stop,
    /// The tuner answered 200.
    Answered,
    Refused(TuneError),
    FirstFrame,
    /// The stream ended or stalled after it had started.
    Lost,
    Unplayable(String),
}

impl TuneState {
    pub fn new(now: Instant) -> Self {
        Self {
            phase: Phase::Idle,
            since: now,
            attempt: 0,
        }
    }

    pub fn phase(&self) -> &Phase {
        &self.phase
    }

    /// When the current phase began.
    pub fn since(&self) -> Instant {
        self.since
    }

    /// Failed tries in a row.
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    fn go(&mut self, p: Phase, now: Instant) {
        self.phase = p;
        self.since = now;
    }

    fn fail(&mut self, problem: Problem, now: Instant) {
        self.attempt += 1;
        let retry_at = retry_after(&problem, self.attempt).map(|d| now + d);
        self.go(Phase::Failed { problem, retry_at }, now);
    }

    pub fn on(&mut self, input: Input, now: Instant) {
        let live = matches!(self.phase, Phase::Tuning | Phase::Starting | Phase::Playing);
        match input {
            Input::Tune => {
                self.attempt = 0;
                self.go(Phase::Tuning, now);
            }
            Input::Retry => self.go(Phase::Tuning, now),
            Input::Stop => {
                self.attempt = 0;
                self.go(Phase::Idle, now);
            }
            Input::Answered if self.phase == Phase::Tuning => self.go(Phase::Starting, now),
            Input::Refused(e) if self.phase == Phase::Tuning => self.fail(Problem::Tune(e), now),
            Input::FirstFrame if self.phase == Phase::Starting => {
                self.attempt = 0;
                self.go(Phase::Playing, now);
            }
            Input::Lost if live => self.fail(Problem::Tune(TuneError::StreamLost), now),
            Input::Unplayable(e) if live => self.fail(Problem::Player(e), now),
            // Late news from a stream already replaced or stopped: ignore.
            _ => {}
        }
    }

    /// True when a retry is due now (the caller then re-tunes and feeds `Input::Retry`).
    pub fn due(&self, now: Instant) -> bool {
        matches!(self.phase, Phase::Failed { retry_at: Some(t), .. } if now >= t)
    }

    /// Seconds left before the automatic retry, rounded up (for "retrying in 7 s").
    pub fn retry_in(&self, now: Instant) -> Option<u64> {
        match self.phase {
            Phase::Failed {
                retry_at: Some(t), ..
            } => Some(
                t.saturating_duration_since(now)
                    .as_secs_f64()
                    .ceil()
                    .max(1.0) as u64,
            ),
            _ => None,
        }
    }

    /// The machine-readable state (screenshot JSON, logs).
    pub fn name(&self, now: Instant) -> &'static str {
        match &self.phase {
            Phase::Idle => "list",
            // A retry that hasn't brought a picture back yet.
            Phase::Tuning | Phase::Starting if self.attempt > 0 => "retrying",
            Phase::Tuning if now.saturating_duration_since(self.since) >= STILL_TUNING => {
                "still_tuning"
            }
            Phase::Tuning => "tuning",
            Phase::Starting => "starting",
            Phase::Playing => "playing",
            Phase::Failed { problem, .. } => problem.kind(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn tune_to_playing() {
        let t = Instant::now();
        let mut s = TuneState::new(t);
        assert_eq!(s.name(t), "list");
        s.on(Input::Tune, t);
        assert_eq!(s.name(t + ms(1000)), "tuning");
        assert_eq!(s.name(t + STILL_TUNING), "still_tuning");
        s.on(Input::Answered, t);
        assert_eq!(s.name(t), "starting");
        s.on(Input::FirstFrame, t);
        assert_eq!(s.phase(), &Phase::Playing);
        s.on(Input::Stop, t);
        assert_eq!(s.phase(), &Phase::Idle);
    }

    #[test]
    fn retry_policy_table() {
        use TuneError::*;
        let p = |e| Problem::Tune(e);
        assert_eq!(retry_after(&p(AllTunersBusy), 7), Some(ms(10_000)));
        assert_eq!(retry_after(&p(TunerInUse), 1), Some(ms(10_000)));
        assert_eq!(retry_after(&p(DeviceBusy), 3), Some(ms(5000)));
        let unreachable = p(Unreachable("x".into()));
        let waits: Vec<_> = (1..=4).map(|a| retry_after(&unreachable, a)).collect();
        assert_eq!(
            waits,
            [Some(ms(2000)), Some(ms(4000)), Some(ms(8000)), None]
        );
        let lost: Vec<_> = (1..=4).map(|a| retry_after(&p(StreamLost), a)).collect();
        assert_eq!(lost, [Some(ms(1000)), Some(ms(2000)), Some(ms(4000)), None]);
        for manual in [NoSignal, ContentProtected, UnknownChannel, NoResponse] {
            assert_eq!(retry_after(&p(manual), 1), None);
        }
        assert_eq!(retry_after(&Problem::Player("x".into()), 1), None);
    }

    #[test]
    fn busy_retries_every_10_s_with_a_countdown() {
        let t = Instant::now();
        let mut s = TuneState::new(t);
        s.on(Input::Tune, t);
        s.on(Input::Refused(TuneError::AllTunersBusy), t);
        assert_eq!(s.name(t), "all_tuners_busy");
        assert_eq!(s.retry_in(t + ms(2500)), Some(8));
        assert!(!s.due(t + ms(9999)));
        assert!(s.due(t + ms(10_000)));
        s.on(Input::Retry, t + ms(10_000));
        assert_eq!(s.name(t + ms(10_000)), "retrying");
        // Still busy: again in 10 s.
        s.on(Input::Refused(TuneError::AllTunersBusy), t + ms(10_010));
        assert!(s.due(t + ms(20_010)));
        // A tuner came free.
        s.on(Input::Retry, t + ms(20_010));
        s.on(Input::Answered, t + ms(20_020));
        s.on(Input::FirstFrame, t + ms(20_500));
        assert_eq!(s.name(t + ms(20_500)), "playing");
        assert_eq!(s.attempt(), 0);
    }

    #[test]
    fn a_lost_stream_retries_three_times_then_waits() {
        let t = Instant::now();
        let mut s = TuneState::new(t);
        s.on(Input::Tune, t);
        s.on(Input::Answered, t);
        s.on(Input::FirstFrame, t);
        let mut now = t;
        for wait in [1000, 2000, 4000] {
            s.on(Input::Lost, now);
            assert_eq!(s.name(now), "stream_lost");
            assert!(!s.due(now + ms(wait - 1)));
            now += ms(wait);
            assert!(s.due(now));
            s.on(Input::Retry, now);
            assert_eq!(s.name(now), "retrying");
            s.on(Input::Answered, now);
            // Lost again before a picture: the count keeps growing.
        }
        s.on(Input::Lost, now);
        assert_eq!(s.retry_in(now), None);
        assert!(!s.due(now + ms(60_000)));
        // A picture between losses resets the count.
        let mut s2 = TuneState::new(t);
        s2.on(Input::Tune, t);
        s2.on(Input::Answered, t);
        s2.on(Input::FirstFrame, t);
        s2.on(Input::Lost, t);
        s2.on(Input::Retry, t + ms(1000));
        s2.on(Input::Answered, t + ms(1000));
        s2.on(Input::FirstFrame, t + ms(1100));
        s2.on(Input::Lost, t + ms(5000));
        assert_eq!(s2.retry_in(t + ms(5000)), Some(1));
    }

    #[test]
    fn manual_problems_and_stale_events() {
        let t = Instant::now();
        let mut s = TuneState::new(t);
        s.on(Input::Tune, t);
        s.on(Input::Refused(TuneError::NoSignal), t);
        assert_eq!(s.name(t), "no_signal");
        assert!(!s.due(t + ms(3_600_000)));
        // A first frame from an old stream doesn't revive a failure.
        s.on(Input::FirstFrame, t);
        assert_eq!(s.name(t), "no_signal");
        // A new channel starts clean.
        s.on(Input::Tune, t);
        assert_eq!(s.name(t), "tuning");
        s.on(Input::Stop, t);
        s.on(Input::Unplayable("x".into()), t);
        s.on(Input::Lost, t);
        assert_eq!(s.phase(), &Phase::Idle);
        s.on(Input::Tune, t);
        s.on(Input::Answered, t);
        s.on(Input::Unplayable("no MPEG-4 decoder".into()), t);
        assert_eq!(s.name(t), "unplayable");
    }
}
