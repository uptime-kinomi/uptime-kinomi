//! What a status page shows about a monitor (SPEC.md §8.2), kept in memory
//! and persisted in state files (§7.2): current state, the heartbeat bar,
//! and hourly/daily totals for uptime percentages.
//!
//! All times are Unix seconds (UTC).

use std::collections::{BTreeMap, VecDeque};

use crate::state::{LogResult, State};

/// State changes kept per monitor (SPEC.md §8.7).
const MAX_CHANGES: usize = 100;

/// Hourly buckets are kept for this long (enough for "last 24 h").
const HOURLY_KEEP_HOURS: i64 = 48;

/// One entry of the heartbeat bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Beat {
    Up,
    Warn,
    /// Failed with retries left (PENDING).
    Fail,
    Down,
    Skipped,
    Maint,
}

impl Beat {
    pub fn name(self) -> &'static str {
        match self {
            Beat::Up => "UP",
            Beat::Warn => "WARN",
            Beat::Fail => "FAIL",
            Beat::Down => "DOWN",
            Beat::Skipped => "SKIPPED",
            Beat::Maint => "MAINT",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "UP" => Beat::Up,
            "WARN" => Beat::Warn,
            "FAIL" => Beat::Fail,
            "DOWN" => Beat::Down,
            "SKIPPED" => Beat::Skipped,
            "MAINT" => Beat::Maint,
            _ => return None,
        })
    }

    fn from_result(result: LogResult) -> Self {
        match result {
            LogResult::Up => Beat::Up,
            LogResult::Warn => Beat::Warn,
            LogResult::Fail => Beat::Fail,
            LogResult::Down => Beat::Down,
            LogResult::Maint => Beat::Maint,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BeatRecord {
    pub time: i64,
    pub beat: Beat,
    pub latency_ms: Option<u32>,
}

/// Counts for one hour or one day. UP, WARN and PENDING count as up
/// (SPEC.md §4.2), DOWN as down; skipped checks are excluded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bucket {
    pub up: u32,
    pub down: u32,
    pub skipped: u32,
    pub maint: u32,
    pub latency_sum_ms: u64,
    /// Checks with a measured latency.
    pub timed: u32,
}

impl Bucket {
    pub fn add(&mut self, other: &Bucket) {
        self.up += other.up;
        self.down += other.down;
        self.skipped += other.skipped;
        self.maint += other.maint;
        self.latency_sum_ms += other.latency_sum_ms;
        self.timed += other.timed;
    }

    pub fn avg_ms(&self) -> Option<u32> {
        (self.timed > 0)
            .then(|| u32::try_from(self.latency_sum_ms / u64::from(self.timed)).unwrap_or(u32::MAX))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct History {
    pub state: State,
    pub state_since: Option<i64>,
    pub last_check: Option<i64>,
    pub last_msg: String,
    /// Time and message of the last failed check (FAIL or DOWN).
    pub last_error: Option<(i64, String)>,
    pub cert_expires: Option<i64>,
    /// Time of the last event included (log replay continues after it).
    pub covered_until: Option<i64>,
    /// How many events of the second `covered_until` are included. Log
    /// times have second precision, so replay needs this to tell the events
    /// of that second apart (SPEC.md §7.2).
    pub covered_events: u32,
    pub recent: VecDeque<BeatRecord>,
    pub hourly: BTreeMap<i64, Bucket>,
    pub daily: BTreeMap<i64, Bucket>,
    /// The last state changes (time, new state), for the feed.
    pub changes: VecDeque<(i64, State)>,
    /// The monitor was disabled (`enabled = false`) when the state was
    /// saved: its `last_check` says nothing about pushes since then.
    pub paused: bool,
    /// While DOWN: the notifiers that delivered the `down` message.
    /// `None`: not DOWN, or not known (state files before 1.6).
    pub down_delivered: Option<Vec<String>>,
    recent_max: usize,
    history_days: i64,
}

impl History {
    pub fn new(recent_max: usize, history_days: i64) -> Self {
        History {
            state: State::Unknown,
            state_since: None,
            last_check: None,
            last_msg: String::new(),
            last_error: None,
            cert_expires: None,
            covered_until: None,
            covered_events: 0,
            down_delivered: None,
            recent: VecDeque::new(),
            hourly: BTreeMap::new(),
            daily: BTreeMap::new(),
            changes: VecDeque::new(),
            paused: false,
            recent_max: recent_max.max(1),
            history_days,
        }
    }

    /// Keep the last `MAX_CHANGES` state changes.
    pub fn trim_changes(&mut self) {
        while self.changes.len() > MAX_CHANGES {
            self.changes.pop_front();
        }
    }

    pub fn record_check(
        &mut self,
        time: i64,
        result: LogResult,
        latency_ms: Option<u32>,
        msg: &str,
        cert_expires: Option<i64>,
    ) {
        // A result inside a maintenance window is counted and shown in the
        // bar, but leaves the state alone: MAINTENANCE is derived from the
        // windows when a page is built, so a restart during a window still
        // knows the state from before it (SPEC.md §14.2).
        let state = match result {
            LogResult::Up => State::Up,
            LogResult::Warn => State::Warn,
            LogResult::Fail => State::Pending,
            LogResult::Down => State::Down,
            LogResult::Maint => self.state,
        };
        if state != self.state {
            // A new DOWN: no notifier has delivered its message yet.
            self.down_delivered = (state == State::Down).then(Vec::new);
            self.state = state;
            self.state_since = Some(time);
            self.changes.push_back((time, state));
            self.trim_changes();
        }
        self.last_check = Some(time);
        self.last_msg = msg.to_string();
        if matches!(result, LogResult::Fail | LogResult::Down) {
            self.last_error = Some((time, msg.to_string()));
        }
        if cert_expires.is_some() {
            self.cert_expires = cert_expires;
        }
        let mut bucket = Bucket::default();
        match result {
            LogResult::Down => bucket.down = 1,
            LogResult::Maint => bucket.maint = 1,
            _ => bucket.up = 1,
        }
        // The response time of failed checks (timeouts, refused
        // connections) says nothing about the service.
        if let Some(ms) = latency_ms.filter(|_| matches!(result, LogResult::Up | LogResult::Warn)) {
            bucket.latency_sum_ms = u64::from(ms);
            bucket.timed = 1;
        }
        self.add(time, &bucket);
        self.push_beat(BeatRecord {
            time,
            beat: Beat::from_result(result),
            latency_ms,
        });
    }

    pub fn record_skip(&mut self, time: i64, count: u32) {
        let bucket = Bucket {
            skipped: count,
            ..Bucket::default()
        };
        self.add(time, &bucket);
        self.push_beat(BeatRecord {
            time,
            beat: Beat::Skipped,
            latency_ms: None,
        });
    }

    fn add(&mut self, time: i64, bucket: &Bucket) {
        // The last event processed, not the latest time: after a clock
        // that was far ahead for a while is right again, the events from
        // then on must still be replayed after a restart.
        match self.covered_until {
            Some(c) if time == c => self.covered_events = self.covered_events.saturating_add(1),
            _ => {
                self.covered_until = Some(time);
                self.covered_events = 1;
            }
        }
        self.hourly
            .entry(time.div_euclid(3600))
            .or_default()
            .add(bucket);
        self.daily
            .entry(time.div_euclid(86400))
            .or_default()
            .add(bucket);
        self.prune(time);
    }

    /// `notifier` delivered the `down` message of the current DOWN state
    /// (live, or a `NOTIFY` line of the log at `time`).
    pub fn record_down_delivered(&mut self, time: i64, notifier: &str) {
        if self.state != State::Down || self.state_since.is_some_and(|s| time < s) {
            return;
        }
        if let Some(delivered) = &mut self.down_delivered {
            if !delivered.iter().any(|n| n == notifier) {
                delivered.push(notifier.to_string());
            }
        }
    }

    fn push_beat(&mut self, beat: BeatRecord) {
        self.recent.push_back(beat);
        while self.recent.len() > self.recent_max {
            self.recent.pop_front();
        }
    }

    /// Drop buckets that are too old relative to `now`, but never more
    /// than leaves the number the history keeps: one result with a clock
    /// far ahead (a bad real-time clock, a wrong NTP answer) must not wipe
    /// the history.
    pub fn prune(&mut self, now: i64) {
        fn trim(buckets: &mut BTreeMap<i64, Bucket>, oldest: i64, keep: i64) {
            let keep = usize::try_from(keep).unwrap_or(usize::MAX);
            while buckets.len() > keep
                && buckets.first_key_value().is_some_and(|(k, _)| *k < oldest)
            {
                buckets.pop_first();
            }
        }
        trim(
            &mut self.hourly,
            now.div_euclid(3600) - HOURLY_KEEP_HOURS,
            HOURLY_KEEP_HOURS,
        );
        trim(
            &mut self.daily,
            now.div_euclid(86400) - self.history_days,
            self.history_days,
        );
    }

    /// Totals over the last `hours` hours, including the current one (not
    /// results from a clock that was ahead).
    pub fn last_hours(&self, now: i64, hours: i64) -> Bucket {
        let current = now.div_euclid(3600);
        sum(self.hourly.range(current - hours + 1..=current))
    }

    /// Totals over the last `days` days, including today.
    pub fn last_days(&self, now: i64, days: i64) -> Bucket {
        let today = now.div_euclid(86400);
        sum(self.daily.range(today - days + 1..=today))
    }

    /// Restore a parsed state file (see storage::statefile).
    pub fn restore(
        &mut self,
        state: State,
        state_since: Option<i64>,
        last_check: Option<i64>,
        last_msg: String,
        cert_expires: Option<i64>,
        covered_until: Option<i64>,
    ) {
        self.state = state;
        self.state_since = state_since;
        self.last_check = last_check;
        self.last_msg = last_msg;
        self.cert_expires = cert_expires;
        self.covered_until = covered_until;
    }

    /// FAIL results in a row at the end of the heartbeat bar (skipped and
    /// maintenance entries do not interrupt the row).
    pub fn trailing_failures(&self) -> u32 {
        let n = self
            .recent
            .iter()
            .rev()
            .filter(|b| !matches!(b.beat, Beat::Skipped | Beat::Maint))
            .take_while(|b| b.beat == Beat::Fail)
            .count();
        u32::try_from(n).unwrap_or(u32::MAX)
    }

    pub fn recent_max(&self) -> usize {
        self.recent_max
    }
}

fn sum<'a>(buckets: impl Iterator<Item = (&'a i64, &'a Bucket)>) -> Bucket {
    let mut total = Bucket::default();
    for (_, b) in buckets {
        total.add(b);
    }
    total
}

/// Uptime in percent (`None` if nothing was measured).
pub fn uptime_percent(bucket: &Bucket) -> Option<f64> {
    let total = bucket.up + bucket.down;
    (total > 0).then(|| f64::from(bucket.up) * 100.0 / f64::from(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: i64 = 1_792_678_991; // 2026-10-22T14:23:11Z

    #[test]
    fn records_and_states() {
        let mut h = History::new(3, 400);
        h.record_check(T, LogResult::Up, Some(100), "HTTP 200", None);
        h.record_check(T + 60, LogResult::Fail, Some(5000), "timeout", None);
        h.record_check(T + 120, LogResult::Down, None, "timeout", None);
        h.record_skip(T + 180, 2);
        assert_eq!(h.state, State::Down);
        assert_eq!(h.state_since, Some(T + 120));
        assert_eq!(h.last_msg, "timeout");
        assert_eq!(h.covered_until, Some(T + 180));
        // The bar keeps the last 3 entries.
        let beats: Vec<_> = h.recent.iter().map(|b| b.beat).collect();
        assert_eq!(beats, [Beat::Fail, Beat::Down, Beat::Skipped]);

        let day = h.last_hours(T + 180, 24);
        // Only the successful check counts for the response time.
        assert_eq!((day.up, day.down, day.skipped, day.timed), (2, 1, 2, 1));
        assert_eq!(day.avg_ms(), Some(100));
        // PENDING counts as up.
        assert_eq!(uptime_percent(&day).map(|p| p.round()), Some(67.0));
    }

    #[test]
    fn windows_and_pruning() {
        let mut h = History::new(50, 30);
        h.record_check(T - 40 * 86400, LogResult::Down, None, "x", None);
        h.record_check(T - 25 * 3600, LogResult::Down, None, "x", None);
        h.record_check(T - 3600, LogResult::Up, None, "x", None);
        h.record_check(T, LogResult::Up, None, "x", None);
        // 40 days ago is beyond the 30 day history: not counted, and
        // dropped once the history has 30 days of its own.
        assert_eq!(h.last_days(T, 30).down, 1);
        for day in 1..=30 {
            h.record_check(T + day * 86400, LogResult::Up, None, "x", None);
        }
        // Today and the 30 days before it, as before.
        assert_eq!(h.daily.len(), 31);
        assert!(
            h.daily
                .keys()
                .all(|d| *d > (T - 40 * 86400).div_euclid(86400))
        );
        // 25 h ago is outside the last 24 h.
        assert_eq!(h.last_hours(T, 24).down, 0);
        assert_eq!(h.last_hours(T, 24).up, 2);
    }

    #[test]
    fn a_clock_far_ahead_does_not_wipe_the_history() {
        let mut h = History::new(50, 400);
        for day in 0..300 {
            h.record_check(T - day * 86400, LogResult::Up, None, "x", None);
        }
        // One result two years ahead, then the clock is right again.
        h.record_check(T + 730 * 86400, LogResult::Down, None, "x", None);
        assert_eq!(h.daily.len(), 301);
        h.record_check(T + 60, LogResult::Up, None, "x", None);
        // The windows ignore the result from the future ...
        assert_eq!(h.last_days(T + 60, 30).down, 0);
        assert_eq!(h.last_days(T + 60, 30).up, 31);
        // ... and replay continues after the last result processed.
        assert_eq!(h.covered_until, Some(T + 60));
    }

    #[test]
    fn trailing_failures_skip_skips_and_maintenance() {
        let mut h = History::new(10, 30);
        h.record_check(T, LogResult::Up, Some(5), "ok", None);
        h.record_check(T + 60, LogResult::Fail, None, "timeout", None);
        h.record_skip(T + 120, 1);
        h.record_check(T + 180, LogResult::Maint, None, "timeout", None);
        h.record_check(T + 240, LogResult::Fail, None, "timeout", None);
        assert_eq!(h.trailing_failures(), 2);
        h.record_check(T + 300, LogResult::Up, Some(5), "ok", None);
        assert_eq!(h.trailing_failures(), 0);
    }

    #[test]
    fn maintenance_results_keep_the_state() {
        // DOWN before a window stays DOWN through MAINT results, so a restart
        // during the window does not start over (no second DOWN notice).
        let mut h = History::new(10, 30);
        h.record_check(T, LogResult::Down, None, "timeout", None);
        h.record_check(T + 60, LogResult::Maint, Some(12), "HTTP 200", None);
        h.record_check(T + 120, LogResult::Maint, None, "timeout", None);
        assert_eq!(h.state, State::Down);
        assert_eq!(h.state_since, Some(T));
        assert_eq!(h.changes.len(), 1);
        assert_eq!(h.last_check, Some(T + 120));
        assert_eq!(h.last_hours(T + 120, 1).maint, 2);
        assert_eq!(h.recent.back().map(|b| b.beat), Some(Beat::Maint));
    }

    #[test]
    fn cert_expiry_is_kept_until_replaced() {
        let mut h = History::new(5, 30);
        h.record_check(T, LogResult::Up, None, "HTTP 200", Some(T + 86400));
        h.record_check(T + 60, LogResult::Up, None, "HTTP 200", None);
        assert_eq!(h.cert_expires, Some(T + 86400));
    }

    #[test]
    fn empty_uptime() {
        assert_eq!(uptime_percent(&Bucket::default()), None);
        assert_eq!(Bucket::default().avg_ms(), None);
    }
}
