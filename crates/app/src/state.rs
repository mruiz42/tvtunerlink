//! The tune state machine, kept pure (no GUI, no threads) so every transition is tested.
//!
//! `Idle → Tuning → Starting (the tuner said 200, waiting for a picture) → Playing`, and
//! from anywhere to `Failed`.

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Idle,
    /// Waiting for the tuner's answer.
    Tuning,
    /// The tuner answered; waiting for the first picture.
    Starting,
    Playing,
    Failed(Problem),
}

#[derive(Debug, Clone)]
pub struct TuneState {
    phase: Phase,
    since: Instant,
}

/// What happened, fed into [`TuneState::on`].
#[derive(Debug, Clone)]
pub enum Input {
    Tune,
    Stop,
    /// The tuner answered 200.
    Answered,
    Refused(TuneError),
    FirstFrame,
    Unplayable(String),
}

impl TuneState {
    pub fn new(now: Instant) -> Self {
        Self {
            phase: Phase::Idle,
            since: now,
        }
    }

    pub fn phase(&self) -> &Phase {
        &self.phase
    }

    /// When the current phase began.
    pub fn since(&self) -> Instant {
        self.since
    }

    fn go(&mut self, p: Phase, now: Instant) {
        self.phase = p;
        self.since = now;
    }

    pub fn on(&mut self, input: Input, now: Instant) {
        match input {
            Input::Tune => self.go(Phase::Tuning, now),
            Input::Stop => self.go(Phase::Idle, now),
            Input::Answered if self.phase == Phase::Tuning => self.go(Phase::Starting, now),
            Input::Refused(e) if matches!(self.phase, Phase::Tuning) => {
                self.go(Phase::Failed(Problem::Tune(e)), now)
            }
            Input::FirstFrame if matches!(self.phase, Phase::Starting) => {
                self.go(Phase::Playing, now)
            }
            Input::Unplayable(e) if !matches!(self.phase, Phase::Idle) => {
                self.go(Phase::Failed(Problem::Player(e)), now)
            }
            // Late news from a stream already replaced or stopped: ignore.
            _ => {}
        }
    }

    /// The machine-readable state (screenshot JSON, logs).
    pub fn name(&self, now: Instant) -> &'static str {
        match &self.phase {
            Phase::Idle => "list",
            Phase::Tuning if now.saturating_duration_since(self.since) >= STILL_TUNING => {
                "still_tuning"
            }
            Phase::Tuning => "tuning",
            Phase::Starting => "starting",
            Phase::Playing => "playing",
            Phase::Failed(p) => p.kind(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tune_to_playing() {
        let t = Instant::now();
        let mut s = TuneState::new(t);
        assert_eq!(s.name(t), "list");
        s.on(Input::Tune, t);
        assert_eq!(s.name(t + Duration::from_secs(1)), "tuning");
        assert_eq!(s.name(t + STILL_TUNING), "still_tuning");
        s.on(Input::Answered, t);
        s.on(Input::FirstFrame, t);
        assert_eq!(s.phase(), &Phase::Playing);
        s.on(Input::Stop, t);
        assert_eq!(s.phase(), &Phase::Idle);
    }

    #[test]
    fn refusals_and_stale_events() {
        let t = Instant::now();
        let mut s = TuneState::new(t);
        s.on(Input::Tune, t);
        s.on(Input::Refused(TuneError::NoSignal), t);
        assert_eq!(s.name(t), "no_signal");
        // A first frame from an old stream doesn't revive a failure.
        s.on(Input::FirstFrame, t);
        assert_eq!(s.name(t), "no_signal");
        s.on(Input::Stop, t);
        s.on(Input::Unplayable("x".into()), t);
        assert_eq!(s.phase(), &Phase::Idle);
    }
}
