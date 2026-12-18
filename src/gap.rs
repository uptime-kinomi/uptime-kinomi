//! Gap detection (SPEC.md §10.7): was kinomi not running (Pi off, power
//! loss, crash, stopped) for longer than `[gaps] alert_after`?
//!
//! The gap starts at the last log entry of the previous run and ends at
//! this start. The end is only measured once the clock can be trusted:
//! a Pi without a real-time clock starts with the time it saved before it
//! went off (fake-hwclock) until NTP has synchronized it.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::Duration;

use crate::clock;

/// Without an NTP answer, the system clock is trusted once the system has
/// been running this long (its NTP client has synchronized it by then).
pub const SETTLE: Duration = Duration::from_secs(15 * 60);

/// Written by systemd-timesyncd at its first synchronization after boot
/// (in /run, so gone after a reboot).
const TIMESYNC_FLAG: &str = "/run/systemd/timesync/synchronized";

/// The end of the previous run, from the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LastRun {
    /// Unix seconds of the last log entry.
    pub time: i64,
    /// The entry is `event=STOP`: kinomi was stopped, it did not crash or
    /// lose power.
    pub stopped: bool,
}

/// The last entry of the newest log file in `log_dir` that has one. Read
/// before this run writes anything.
pub fn last_run(log_dir: &Path) -> Option<LastRun> {
    let mut days: Vec<(i64, std::path::PathBuf)> = fs::read_dir(log_dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let day = clock::parse_date(name.to_str()?.strip_suffix(".log")?)?;
            Some((day, e.path()))
        })
        .collect();
    days.sort_unstable_by_key(|(day, _)| std::cmp::Reverse(*day));
    days.iter().find_map(|(_, path)| last_entry(path))
}

/// The last readable line of a log file, from its last 8 KiB (a line cut
/// off by a power cut is skipped).
fn last_entry(path: &Path) -> Option<LastRun> {
    const TAIL: u64 = 8192;
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(TAIL))).ok()?;
    let mut tail = Vec::new();
    file.take(TAIL).read_to_end(&mut tail).ok()?;
    let text = String::from_utf8_lossy(&tail);
    text.lines().rev().find_map(parse_entry)
}

/// `2026-12-04T03:12:00Z event=STOP` and the like (SPEC.md §7.1).
pub fn parse_entry(line: &str) -> Option<LastRun> {
    let mut fields = line.split(' ');
    let time = clock::parse_rfc3339(fields.next()?)?;
    Some(LastRun {
        time,
        stopped: fields.any(|f| f == "event=STOP"),
    })
}

/// Whether the system clock can be trusted without an NTP server:
/// systemd-timesyncd has synchronized it since the boot, or the system has
/// been running for [`SETTLE`].
pub fn system_clock_trusted() -> bool {
    Path::new(TIMESYNC_FLAG).exists() || uptime().is_some_and(|u| u >= SETTLE)
}

/// Time since the boot, from /proc/uptime.
fn uptime() -> Option<Duration> {
    let text = fs::read_to_string("/proc/uptime").ok()?;
    let seconds: f64 = text.split_whitespace().next()?.parse().ok()?;
    seconds
        .is_finite()
        .then(|| Duration::from_secs_f64(seconds.max(0.0)))
}

/// The machine's name for notifications, e.g. "kinomi on raspberrypi".
pub fn hostname() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty() && h.len() <= 64 && !h.chars().any(char::is_control))
        .unwrap_or_else(|| "this system".into())
}

/// The length of a gap, more exact than the pages' durations: `45 s`,
/// `14 min`, `2 h 28 min`, `3 d 4 h`.
pub fn duration(secs: i64) -> String {
    let secs = secs.max(0);
    let (d, h, m) = (secs / 86400, secs % 86400 / 3600, secs % 3600 / 60);
    match secs {
        0..=119 => format!("{secs} s"),
        120..=3599 => format!("{m} min"),
        3600..=86_399 if m == 0 => format!("{h} h"),
        3600..=86_399 => format!("{h} h {m} min"),
        _ if h == 0 => format!("{d} d"),
        _ => format!("{d} d {h} h"),
    }
}

/// A gap: kinomi did not run from `from` until `until` (Unix seconds).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gap {
    pub from: i64,
    pub until: i64,
    /// `stopped`, `power loss or crash` or `system paused`.
    pub reason: &'static str,
}

impl Gap {
    pub fn seconds(&self) -> i64 {
        self.until - self.from
    }
}

/// The gap between the previous run and this start. `now_ms` is the
/// trusted current time (Unix milliseconds), `running` how long this run
/// has been going (monotonic clock).
pub fn measure(last: LastRun, now_ms: i64, running: Duration) -> Option<Gap> {
    let running_ms = i64::try_from(running.as_millis()).unwrap_or(i64::MAX);
    let until = now_ms.saturating_sub(running_ms).div_euclid(1000);
    (until > last.time).then_some(Gap {
        from: last.time,
        until,
        reason: if last.stopped {
            "stopped"
        } else {
            "power loss or crash"
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TestDir;

    #[test]
    fn last_entry_of_the_newest_log() {
        let dir = TestDir::new("gap");
        assert_eq!(last_run(dir.path()), None);
        dir.write(
            "2026-12-02.log",
            "2026-12-02T23:59:00Z monitor=a result=UP msg=\"ok\"\n",
        );
        // The newest file is empty (created, never written): the one before.
        dir.write("2026-12-03.log", "");
        dir.write("notes.txt", "2026-12-09T00:00:00Z event=STOP\n");
        assert_eq!(
            last_run(dir.path()),
            Some(LastRun {
                time: clock::parse_rfc3339("2026-12-02T23:59:00Z").unwrap(),
                stopped: false
            })
        );
        // A clean stop; only the end of the file is read, so a long line
        // before it does not matter.
        let long = "x".repeat(10_000);
        dir.write(
            "2026-12-04.log",
            &format!(
                "2026-12-04T01:00:00Z event=START version=1.4.0 monitors=1\n\
                 2026-12-04T02:00:00Z monitor=a result=UP msg=\"{long}\"\n\
                 2026-12-04T03:12:00Z event=STOP\n\n"
            ),
        );
        assert_eq!(
            last_run(dir.path()),
            Some(LastRun {
                time: clock::parse_rfc3339("2026-12-04T03:12:00Z").unwrap(),
                stopped: true
            })
        );
        // A last line cut off by a power cut: the line before counts.
        dir.write(
            "2026-12-05.log",
            "2026-12-05T08:00:00Z monitor=a result=UP msg=\"ok\"\n2026-12-05T08:0",
        );
        assert_eq!(
            last_run(dir.path()),
            Some(LastRun {
                time: clock::parse_rfc3339("2026-12-05T08:00:00Z").unwrap(),
                stopped: false
            })
        );
        assert_eq!(parse_entry("garbage"), None);
        assert_eq!(
            parse_entry("2026-12-04T03:12:00Z monitor=a msg=\"event=STOP\""),
            Some(LastRun {
                time: clock::parse_rfc3339("2026-12-04T03:12:00Z").unwrap(),
                stopped: false
            })
        );
    }

    #[test]
    fn measuring() {
        let last = LastRun {
            time: 1_000_000,
            stopped: false,
        };
        // Started 2 h 28 min after the last entry, measured 10 min later.
        let now_ms = (1_000_000 + 8880 + 600) * 1000;
        let gap = measure(last, now_ms, Duration::from_secs(600)).unwrap();
        assert_eq!(gap.seconds(), 8880);
        assert_eq!(gap.reason, "power loss or crash");
        // A clock behind the last entry: no gap.
        assert_eq!(measure(last, 999_000 * 1000, Duration::ZERO), None);
        assert!(!hostname().is_empty());
        for (secs, text) in [
            (45, "45 s"),
            (130, "2 min"),
            (3600, "1 h"),
            (8880, "2 h 28 min"),
            (10_799, "2 h 59 min"),
            (86_400 * 3 + 4 * 3600 + 59, "3 d 4 h"),
            (86_400 * 2, "2 d"),
        ] {
            assert_eq!(duration(secs), text);
        }
    }
}
