//! Recording slots. The app has to be open: nothing here starts a process or a login item.
//!
//! Times are unix seconds. A slot is stored already padded (30 s early, 2 min late) so the
//! scheduler just compares `now` with `start` and `end`.

use serde::{Deserialize, Serialize};

/// Start this many seconds before the listing.
pub const EARLY_SECS: i64 = 30;
/// Keep recording this many seconds after the listing.
pub const LATE_SECS: i64 = 120;
const WEEK: i64 = 7 * 24 * 3600;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecState {
    #[default]
    Scheduled,
    Recording,
    Done,
    /// The app was closed through the window, or the window passed with no tuner free.
    Missed,
    Failed,
}

/// One scheduled or finished recording.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recording {
    pub id: u64,
    pub guide_number: String,
    pub title: String,
    /// Padded start, unix seconds.
    pub start: i64,
    /// Padded end, unix seconds.
    pub end: i64,
    pub weekly: bool,
    pub state: RecState,
    pub path: Option<String>,
    pub error: Option<String>,
    /// The station's name when it was scheduled (the title is the program's).
    #[serde(default)]
    pub channel_name: String,
    /// Length of the saved file, from its keyframe index. `None` until indexed.
    #[serde(default)]
    pub duration_secs: Option<u64>,
    /// Size of the saved file, bytes.
    #[serde(default)]
    pub size_bytes: Option<u64>,
    /// Where playback last stopped, seconds into the file. Zero: start, or watched.
    #[serde(default)]
    pub resume_secs: u64,
    /// Played to (nearly) the end at least once.
    #[serde(default)]
    pub watched: bool,
}

impl Recording {
    pub fn is_open(&self) -> bool {
        matches!(self.state, RecState::Scheduled | RecState::Recording)
    }
}

/// Apply the early/late pad. `start` is never left in the past: a show already on air
/// starts now. The end stays at least a minute after the start.
pub fn pad_window(start: i64, end: i64, now: i64) -> (i64, i64) {
    let start = (start - EARLY_SECS).max(now);
    let end = (end + LATE_SECS).max(start + 60);
    (start, end)
}

/// Same channel and the windows overlap. Finished slots don't count.
pub fn overlaps(slots: &[Recording], guide_number: &str, start: i64, end: i64) -> bool {
    slots
        .iter()
        .any(|s| s.is_open() && s.guide_number == guide_number && s.start < end && start < s.end)
}

/// Slots whose window passed while we weren't recording them.
pub fn mark_missed(slots: &mut [Recording], now: i64) {
    for s in slots {
        if s.state == RecState::Scheduled && now >= s.end {
            s.state = RecState::Missed;
            s.error = Some("The app wasn't open for this recording.".into());
        } else if s.state == RecState::Recording && now >= s.end + 30 {
            // A little slack so a tick at the exact end can still finish it cleanly.
            s.state = RecState::Missed;
            s.error = Some("The app was closed before this recording finished.".into());
        }
    }
}

/// Scheduled slots that should start now.
pub fn due(slots: &[Recording], now: i64) -> Vec<&Recording> {
    slots
        .iter()
        .filter(|s| s.state == RecState::Scheduled && now >= s.start && now < s.end)
        .collect()
}

/// A recording that's sharing the channel the user is already watching doesn't need
/// another tuner. Anything else does, and it never takes the tuner out from under
/// that watch.
pub fn can_start(tuner_count: u32, watching: bool, same_channel: bool, dedicated: u32) -> bool {
    if tuner_count == 0 {
        return false;
    }
    if same_channel && watching {
        return true;
    }
    let used = u32::from(watching) + dedicated;
    used < tuner_count
}

/// After a weekly recording finishes, the next week is a new slot (the file of this
/// one stays put).
pub fn next_week(done: &Recording, new_id: u64) -> Option<Recording> {
    if !done.weekly || done.state != RecState::Done {
        return None;
    }
    Some(Recording {
        id: new_id,
        guide_number: done.guide_number.clone(),
        title: done.title.clone(),
        start: done.start + WEEK,
        end: done.end + WEEK,
        weekly: true,
        state: RecState::Scheduled,
        channel_name: done.channel_name.clone(),
        ..Recording::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(id: u64, ch: &str, start: i64, end: i64, state: RecState) -> Recording {
        Recording {
            id,
            guide_number: ch.into(),
            title: "Show".into(),
            start,
            end,
            weekly: false,
            state,
            ..Recording::default()
        }
    }

    #[test]
    fn padding_starts_early_and_never_in_the_past() {
        assert_eq!(pad_window(1_000, 2_000, 0), (970, 2_120));
        // Already on air: start now, still end two minutes late.
        assert_eq!(pad_window(1_000, 2_000, 1_500), (1_500, 2_120));
    }

    #[test]
    fn missed_when_the_window_passed_unrecorded() {
        let mut slots = vec![
            slot(1, "7.1", 0, 100, RecState::Scheduled),
            slot(2, "7.1", 0, 100, RecState::Recording),
            slot(3, "9.1", 50, 200, RecState::Scheduled),
        ];
        mark_missed(&mut slots, 100);
        assert_eq!(slots[0].state, RecState::Missed);
        // Still inside the slack: a clean finish can happen on this tick.
        assert_eq!(slots[1].state, RecState::Recording);
        assert_eq!(slots[2].state, RecState::Scheduled);
        mark_missed(&mut slots, 140);
        assert_eq!(slots[1].state, RecState::Missed);
    }

    #[test]
    fn due_only_inside_the_window() {
        let slots = vec![
            slot(1, "7.1", 100, 200, RecState::Scheduled),
            slot(2, "9.1", 100, 200, RecState::Recording),
            slot(3, "5.1", 300, 400, RecState::Scheduled),
        ];
        let ids: Vec<u64> = due(&slots, 150).iter().map(|s| s.id).collect();
        assert_eq!(ids, [1]);
    }

    #[test]
    fn the_watched_channel_shares_its_tuner() {
        assert!(can_start(1, true, true, 0));
        // The other channel would have to kick the user off. It waits.
        assert!(!can_start(1, true, false, 0));
        assert!(can_start(2, true, false, 0));
        assert!(!can_start(2, true, false, 1));
        assert!(can_start(1, false, false, 0));
    }

    #[test]
    fn overlap_is_per_channel_and_ignores_finished_slots() {
        let slots = vec![
            slot(1, "7.1", 100, 200, RecState::Scheduled),
            slot(2, "7.1", 100, 200, RecState::Done),
            slot(3, "9.1", 100, 200, RecState::Scheduled),
        ];
        assert!(overlaps(&slots, "7.1", 150, 250));
        assert!(!overlaps(&slots, "7.1", 200, 300));
        assert!(!overlaps(&slots, "9.1", 0, 50));
        assert!(overlaps(&slots, "9.1", 150, 160));
    }

    #[test]
    fn a_weekly_recording_rolls_forward_when_it_finishes() {
        let mut done = slot(1, "7.1", 100, 200, RecState::Done);
        done.weekly = true;
        let next = next_week(&done, 2).unwrap();
        assert_eq!(next.id, 2);
        assert_eq!(next.start, 100 + WEEK);
        assert_eq!(next.state, RecState::Scheduled);
        assert!(next.path.is_none());
        done.weekly = false;
        assert!(next_week(&done, 3).is_none());
    }

    #[test]
    fn a_schedule_from_before_the_new_fields_still_loads() {
        let old = r#"[{"id":3,"guide_number":"7.1","title":"News","start":10,"end":20,
            "weekly":false,"state":"done","path":"/r/3.ts","error":null}]"#;
        let slots: Vec<Recording> = serde_json::from_str(old).unwrap();
        assert_eq!(slots[0].title, "News");
        assert_eq!(slots[0].duration_secs, None);
        assert_eq!(slots[0].resume_secs, 0);
        assert!(!slots[0].watched);
    }
}
