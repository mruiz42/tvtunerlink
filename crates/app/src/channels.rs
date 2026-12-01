//! The channel list as the window shows it: the lineup, filtered by the search box and
//! the favorites toggle. Channel up/down step through the list *as shown* (like the
//! official app's slice guide), and typed numbers (`7`, `7.1`) resolve to a channel.
//! Pure logic, no GUI, fully tested.

use std::time::{Duration, Instant};

use device::Channel;

#[derive(Default)]
pub struct ChannelList {
    all: Vec<Channel>,
    search: String,
    favorites_only: bool,
    /// Indices into `all` of the channels shown, in lineup order.
    visible: Vec<usize>,
}

impl ChannelList {
    pub fn new(lineup: Vec<Channel>) -> Self {
        let mut l = Self {
            all: lineup,
            ..Self::default()
        };
        l.refilter();
        l
    }

    /// Replace the lineup (a reload), keeping the search and filter.
    pub fn set_lineup(&mut self, lineup: Vec<Channel>) {
        self.all = lineup;
        self.refilter();
    }

    pub fn len_all(&self) -> usize {
        self.all.len()
    }

    pub fn search(&self) -> &str {
        &self.search
    }

    pub fn set_search(&mut self, s: &str) {
        if s != self.search {
            self.search = s.to_string();
            self.refilter();
        }
    }

    pub fn favorites_only(&self) -> bool {
        self.favorites_only
    }

    pub fn set_favorites_only(&mut self, on: bool) {
        self.favorites_only = on;
        self.refilter();
    }

    fn refilter(&mut self) {
        let q = self.search.trim().to_lowercase();
        self.visible = self
            .all
            .iter()
            .enumerate()
            .filter(|(_, c)| !self.favorites_only || c.is_favorite())
            .filter(|(_, c)| {
                q.is_empty()
                    || c.guide_number.to_lowercase().starts_with(&q)
                    || c.guide_name.to_lowercase().contains(&q)
            })
            .map(|(i, _)| i)
            .collect();
    }

    /// The channels shown, in order.
    pub fn visible(&self) -> impl ExactSizeIterator<Item = &Channel> {
        self.visible.iter().map(|&i| &self.all[i])
    }

    pub fn visible_len(&self) -> usize {
        self.visible.len()
    }

    /// Any channel of the lineup by its number (shown or not).
    pub fn get(&self, number: &str) -> Option<&Channel> {
        self.all.iter().find(|c| c.guide_number == number)
    }

    /// Set a channel's favorite flag locally (optimistic, or a revert).
    pub fn set_favorite(&mut self, number: &str, on: bool) {
        if let Some(c) = self.all.iter_mut().find(|c| c.guide_number == number) {
            c.set_favorite(on);
        }
        if self.favorites_only {
            self.refilter();
        }
    }

    /// The channel `delta` steps from `current` in the list as shown, wrapping around.
    /// From a channel not in the list (or none), the first (down) or last (up) one.
    pub fn step(&self, current: Option<&str>, delta: i32) -> Option<&Channel> {
        let n = self.visible.len() as i64;
        if n == 0 {
            return None;
        }
        let pos = current.and_then(|cur| {
            self.visible
                .iter()
                .position(|&i| self.all[i].guide_number == cur)
        });
        let next = match pos {
            Some(p) => (p as i64 + i64::from(delta)).rem_euclid(n),
            None if delta >= 0 => 0,
            None => n - 1,
        };
        Some(&self.all[self.visible[next as usize]])
    }

    /// Resolve a typed number: exact (`7.1`), else the first subchannel of a major (`7`
    /// → `7.1`). Looks at the whole lineup, not just what's shown.
    pub fn resolve_number(&self, typed: &str) -> Option<&Channel> {
        let t = typed.trim_end_matches('.');
        if t.is_empty() {
            return None;
        }
        self.all.iter().find(|c| c.guide_number == t).or_else(|| {
            (!t.contains('.')).then(|| {
                self.all
                    .iter()
                    .find(|c| c.guide_number.split('.').next() == Some(t))
            })?
        })
    }
}

/// Digits typed on the keyboard (`7`, `.`, `1`), shown on screen until Enter, a pause,
/// or Esc. Like a TV remote.
#[derive(Default)]
pub struct NumberEntry {
    text: String,
    last: Option<Instant>,
}

/// Typed digits are dropped after this long without a key.
pub const ENTRY_TIMEOUT: Duration = Duration::from_secs(3);

impl NumberEntry {
    /// Add a digit or `.`; returns false for anything else.
    pub fn push(&mut self, c: char, now: Instant) -> bool {
        self.expire(now);
        let ok =
            c.is_ascii_digit() || (c == '.' && !self.text.is_empty() && !self.text.contains('.'));
        if ok && self.text.len() < 8 {
            self.text.push(c);
            self.last = Some(now);
        }
        ok
    }

    pub fn backspace(&mut self) -> bool {
        self.last = Some(Instant::now());
        self.text.pop().is_some()
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.last = None;
    }

    fn expire(&mut self, now: Instant) {
        if self
            .last
            .is_some_and(|t| now.saturating_duration_since(t) >= ENTRY_TIMEOUT)
        {
            self.clear();
        }
    }

    /// What's typed so far (empty when nothing, or timed out).
    pub fn text(&mut self, now: Instant) -> &str {
        self.expire(now);
        &self.text
    }

    pub fn is_active(&mut self, now: Instant) -> bool {
        !self.text(now).is_empty()
    }

    /// Take the typed text (Enter).
    pub fn take(&mut self) -> String {
        self.last = None;
        std::mem::take(&mut self.text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(n: &str, name: &str, fav: bool) -> Channel {
        let mut c = Channel {
            guide_number: n.into(),
            guide_name: name.into(),
            ..Default::default()
        };
        c.set_favorite(fav);
        c
    }

    fn lineup() -> ChannelList {
        ChannelList::new(vec![
            ch("2.1", "KCBS-HD", true),
            ch("2.2", "START", false),
            ch("4.1", "KNBC-HD", false),
            ch("7.1", "KABC", true),
            ch("11.1", "KTTV", false),
        ])
    }

    fn shown(l: &ChannelList) -> Vec<&str> {
        l.visible().map(|c| c.guide_number.as_str()).collect()
    }

    #[test]
    fn search_by_number_prefix_or_name() {
        let mut l = lineup();
        l.set_search("hd");
        assert_eq!(shown(&l), ["2.1", "4.1"]);
        l.set_search("1");
        assert_eq!(shown(&l), ["11.1"]);
        l.set_search("2.");
        assert_eq!(shown(&l), ["2.1", "2.2"]);
        l.set_search("  ");
        assert_eq!(l.visible_len(), 5);
    }

    #[test]
    fn favorites_filter_follows_star_changes() {
        let mut l = lineup();
        l.set_favorites_only(true);
        assert_eq!(shown(&l), ["2.1", "7.1"]);
        l.set_favorite("4.1", true);
        assert_eq!(shown(&l), ["2.1", "4.1", "7.1"]);
        l.set_favorite("2.1", false);
        assert_eq!(shown(&l), ["4.1", "7.1"]);
    }

    #[test]
    fn channel_up_down_follows_the_visible_list_and_wraps() {
        let mut l = lineup();
        let num = |c: Option<&Channel>| c.map(|c| c.guide_number.clone());
        assert_eq!(num(l.step(Some("2.2"), 1)).as_deref(), Some("4.1"));
        assert_eq!(num(l.step(Some("2.1"), -1)).as_deref(), Some("11.1"));
        l.set_favorites_only(true);
        assert_eq!(num(l.step(Some("2.1"), 1)).as_deref(), Some("7.1"));
        assert_eq!(num(l.step(Some("7.1"), 1)).as_deref(), Some("2.1"));
        // Playing a channel that the filter hides: start from the ends.
        assert_eq!(num(l.step(Some("4.1"), 1)).as_deref(), Some("2.1"));
        assert_eq!(num(l.step(None, -1)).as_deref(), Some("7.1"));
        l.set_search("zzz");
        assert!(l.step(Some("2.1"), 1).is_none());
    }

    #[test]
    fn typed_numbers_resolve() {
        let l = lineup();
        let num = |t: &str| l.resolve_number(t).map(|c| c.guide_number.clone());
        assert_eq!(num("7.1").as_deref(), Some("7.1"));
        assert_eq!(num("7").as_deref(), Some("7.1"));
        assert_eq!(num("2.").as_deref(), Some("2.1"));
        assert_eq!(num("11").as_deref(), Some("11.1"));
        assert_eq!(num("1"), None);
        assert_eq!(num("7.5"), None);
        assert_eq!(num(""), None);
    }

    #[test]
    fn number_entry_like_a_remote() {
        let t = Instant::now();
        let mut e = NumberEntry::default();
        assert!(!e.push('.', t)); // can't start with a dot
        assert!(e.push('7', t) && e.push('.', t) && e.push('1', t));
        assert!(!e.push('.', t)); // one dot only
        assert!(!e.push('x', t));
        assert_eq!(e.text(t), "7.1");
        assert!(e.backspace());
        assert_eq!(e.take(), "7.");
        assert!(!e.is_active(t));
        e.push('4', t);
        assert!(!e.is_active(t + ENTRY_TIMEOUT));
    }
}
