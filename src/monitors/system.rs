//! `system` monitor: the machine kinomi runs on (SPEC.md §4.14). One
//! value per monitor: free disk space, available memory, temperature or
//! load, read from the kernel (`statvfs`, `/proc`, `/sys`), without an
//! external program.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::{Check, CheckResult, Status};
use crate::config::FileProblems;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum What {
    Disk,
    Memory,
    Temperature,
    Load,
}

/// A threshold as written: `"10%"`, `"2GB"` (disk, memory) or a number
/// (temperature in °C, load per CPU).
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum Value {
    Number(f64),
    Text(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemFile {
    check: What,
    path: Option<PathBuf>,
    zone: Option<u32>,
    warn: Option<Value>,
    fail: Option<Value>,
}

/// When a value is bad; 0 is off.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Limit {
    /// Free below this share (0-100).
    Percent(f64),
    /// Free below this many bytes.
    Bytes(u64),
    /// Above this number.
    Above(f64),
}

pub struct SystemCheck {
    what: What,
    path: PathBuf,
    zone: u32,
    warn: Limit,
    fail: Limit,
    timeout: Duration,
    /// A disk read is still running (stuck on a dead network mount): no
    /// second thread is started for it.
    busy: Arc<AtomicBool>,
}

pub fn build(file: SystemFile, timeout: Duration, p: &mut FileProblems) -> Option<SystemCheck> {
    let (default_warn, default_fail) = match file.check {
        What::Disk => (Limit::Percent(20.0), Limit::Percent(10.0)),
        What::Memory => (Limit::Percent(10.0), Limit::Percent(5.0)),
        What::Temperature => (Limit::Above(70.0), Limit::Above(80.0)),
        What::Load => (Limit::Above(2.0), Limit::Above(0.0)),
    };
    let limit = |key: &str, value: Option<Value>, default: Limit, p: &mut FileProblems| {
        let Some(value) = value else {
            return default;
        };
        match parse_limit(file.check, &value) {
            Some(limit) => limit,
            None => {
                p.error(format!("system.{key}: {}", expected(file.check)));
                default
            }
        }
    };
    let warn = limit("warn", file.warn, default_warn, p);
    let fail = limit("fail", file.fail, default_fail, p);
    if file.path.is_some() && file.check != What::Disk {
        p.error("system.path is only for check = \"disk\"");
    }
    if file.zone.is_some() && file.check != What::Temperature {
        p.error("system.zone is only for check = \"temperature\"");
    }
    let path = file.path.unwrap_or_else(|| PathBuf::from("/"));
    if file.check == What::Disk && !path.is_absolute() {
        p.error("system.path must be absolute");
    }
    let zone = file.zone.unwrap_or(0);
    if file.check == What::Temperature && read_temperature(zone).is_err() {
        p.warning(format!(
            "system: no temperature sensor {} on this machine",
            zone_file(zone)
        ));
    }
    Some(SystemCheck {
        what: file.check,
        path,
        zone,
        warn,
        fail,
        timeout,
        busy: Arc::new(AtomicBool::new(false)),
    })
}

fn expected(what: What) -> &'static str {
    match what {
        What::Disk | What::Memory => {
            "free space below which to warn or fail: \"10%\", \"500MB\" or \"2GB\" (\"0%\": off)"
        }
        What::Temperature => "a temperature in °C, e.g. 70 (0: off)",
        What::Load => "a load per CPU, e.g. 2.0 (0: off)",
    }
}

fn parse_limit(what: What, value: &Value) -> Option<Limit> {
    match (what, value) {
        (What::Disk | What::Memory, Value::Text(text)) => {
            let text = text.trim();
            if let Some(n) = text.strip_suffix('%') {
                let n: f64 = n.trim().parse().ok()?;
                return (0.0..=100.0).contains(&n).then_some(Limit::Percent(n));
            }
            let (number, unit) = text.split_at(text.find(|c: char| c.is_ascii_alphabetic())?);
            let factor: u64 = match unit {
                "MB" => 1_000_000,
                "GB" => 1_000_000_000,
                "TB" => 1_000_000_000_000,
                _ => return None,
            };
            let n: f64 = number.trim().parse().ok()?;
            (n >= 0.0 && n.is_finite()).then_some(Limit::Bytes((n * factor as f64) as u64))
        }
        (What::Temperature, Value::Number(n)) if (0.0..=150.0).contains(n) => {
            Some(Limit::Above(*n))
        }
        (What::Load, Value::Number(n)) if (0.0..=1000.0).contains(n) => Some(Limit::Above(*n)),
        _ => None,
    }
}

impl Check for SystemCheck {
    fn check(&self) -> CheckResult {
        let start = Instant::now();
        let reading = match self.what {
            // statvfs can hang on a dead network mount: never longer than
            // the timeout (the thread then ends whenever the call does).
            What::Disk => {
                let path = self.path.clone();
                bounded(&self.busy, self.timeout, move || read_disk(&path))
            }
            What::Memory => read_memory(),
            What::Temperature => read_temperature(self.zone),
            What::Load => read_load(),
        };
        let elapsed = start.elapsed();
        let reading = match reading {
            Ok(reading) => reading,
            Err(msg) => return CheckResult::fail(Some(elapsed), msg),
        };
        let (status, msg) = rate(self.what, &reading, &self.path, self.warn, self.fail);
        CheckResult {
            status,
            latency: Some(elapsed),
            msg,
            cert_expires: None,
        }
    }

    fn target(&self) -> String {
        match self.what {
            What::Disk => format!("disk {}", self.path.display()),
            What::Memory => "memory".into(),
            What::Temperature => zone_file(self.zone),
            What::Load => "load".into(),
        }
    }
}

/// What was read.
#[derive(Debug, PartialEq)]
pub enum Reading {
    /// Free (available to kinomi's user) and total bytes.
    Space { free: u64, total: u64 },
    /// °C.
    Celsius(f64),
    /// 5-minute load average and number of CPUs.
    Load { load: f64, cpus: usize },
}

/// `read` in a thread, waiting at most `timeout`. While an earlier read
/// is still stuck (`busy`), fail at once instead of starting another
/// thread: a dead mount would otherwise cost one thread per check.
fn bounded(
    busy: &Arc<AtomicBool>,
    timeout: Duration,
    read: impl FnOnce() -> Result<Reading, &'static str> + Send + 'static,
) -> Result<Reading, &'static str> {
    if busy.swap(true, Ordering::AcqRel) {
        return Err("timeout");
    }
    let (tx, rx) = mpsc::channel();
    let done = busy.clone();
    let spawned = thread::Builder::new()
        .name("system".into())
        .stack_size(64 * 1024)
        .spawn(move || {
            let reading = read();
            done.store(false, Ordering::Release);
            let _ = tx.send(reading);
        });
    if spawned.is_err() {
        busy.store(false, Ordering::Release);
        return Err("cannot read");
    }
    rx.recv_timeout(timeout).unwrap_or(Err("timeout"))
}

fn read_disk(path: &std::path::Path) -> Result<Reading, &'static str> {
    let stat = rustix::fs::statvfs(path).map_err(|e| match e {
        rustix::io::Errno::NOENT => "path not found",
        rustix::io::Errno::ACCESS => "permission denied",
        _ => "cannot read",
    })?;
    Ok(Reading::Space {
        free: stat.f_bavail.saturating_mul(stat.f_frsize),
        total: stat.f_blocks.saturating_mul(stat.f_frsize),
    })
}

fn read_memory() -> Result<Reading, &'static str> {
    let text = std::fs::read_to_string("/proc/meminfo").map_err(|_| "cannot read")?;
    meminfo(&text).ok_or("cannot read")
}

/// `MemAvailable` and `MemTotal` of `/proc/meminfo`.
pub fn meminfo(text: &str) -> Option<Reading> {
    let field = |name: &str| -> Option<u64> {
        let line = text.lines().find(|l| l.starts_with(name))?;
        let kb = line[name.len()..].trim().strip_suffix("kB")?.trim();
        kb.parse::<u64>().ok()?.checked_mul(1024)
    };
    Some(Reading::Space {
        free: field("MemAvailable:")?,
        total: field("MemTotal:")?,
    })
}

fn zone_file(zone: u32) -> String {
    format!("/sys/class/thermal/thermal_zone{zone}/temp")
}

fn read_temperature(zone: u32) -> Result<Reading, &'static str> {
    let text = std::fs::read_to_string(zone_file(zone)).map_err(|_| "no temperature sensor")?;
    let milli: i64 = text.trim().parse().map_err(|_| "cannot read")?;
    Ok(Reading::Celsius(milli as f64 / 1000.0))
}

fn read_load() -> Result<Reading, &'static str> {
    let text = std::fs::read_to_string("/proc/loadavg").map_err(|_| "cannot read")?;
    let load: f64 = text
        .split_whitespace()
        .nth(1)
        .and_then(|l| l.parse().ok())
        .ok_or("cannot read")?;
    let cpus = thread::available_parallelism().map_or(1, usize::from);
    Ok(Reading::Load { load, cpus })
}

/// The result and message for `reading`.
fn rate(
    what: What,
    reading: &Reading,
    path: &std::path::Path,
    warn: Limit,
    fail: Limit,
) -> (Status, String) {
    let (bad, msg): (Box<dyn Fn(Limit) -> bool>, String) = match *reading {
        Reading::Space { free, total } => {
            let percent = if total == 0 {
                0.0
            } else {
                free as f64 * 100.0 / total as f64
            };
            // Rounded down, so 9.6 % below a limit of 10 % never reads
            // "10% free".
            let shown = percent.floor();
            let msg = match what {
                What::Disk => format!(
                    "{}: {shown:.0}% free ({} of {})",
                    path.display(),
                    bytes(free),
                    bytes(total)
                ),
                _ => format!(
                    "{shown:.0}% available ({} of {})",
                    bytes(free),
                    bytes(total)
                ),
            };
            (
                Box::new(move |limit| match limit {
                    Limit::Percent(p) => p > 0.0 && percent < p,
                    Limit::Bytes(b) => b > 0 && free < b,
                    Limit::Above(_) => false,
                }),
                msg,
            )
        }
        Reading::Celsius(c) => (
            Box::new(move |limit| matches!(limit, Limit::Above(a) if a > 0.0 && c > a)),
            format!("{c:.1} °C"),
        ),
        Reading::Load { load, cpus } => {
            let per_cpu = load / cpus.max(1) as f64;
            let s = if cpus == 1 { "" } else { "s" };
            (
                Box::new(move |limit| matches!(limit, Limit::Above(a) if a > 0.0 && per_cpu > a)),
                format!("load {load:.2} ({cpus} CPU{s})"),
            )
        }
    };
    if bad(fail) {
        (Status::Fail, msg)
    } else if bad(warn) {
        (Status::Warn, msg)
    } else {
        (Status::Up, msg)
    }
}

/// `4.1 GB`, `380 MB`, `12 kB`.
fn bytes(n: u64) -> String {
    let n = n as f64;
    if n >= 1e12 {
        format!("{:.1} TB", n / 1e12)
    } else if n >= 1e9 {
        format!("{:.1} GB", n / 1e9)
    } else if n >= 1e6 {
        format!("{:.0} MB", n / 1e6)
    } else {
        format!("{:.0} kB", n / 1e3)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Problems;
    use std::path::Path;

    fn build_text(text: &str) -> (Option<SystemCheck>, Vec<String>) {
        let mut problems = Problems::default();
        let file: SystemFile = toml::from_str(text).unwrap();
        let check = build(
            file,
            Duration::from_secs(1),
            &mut problems.for_file(Path::new("m.toml")),
        );
        (check, problems.all().map(|p| p.to_string()).collect())
    }

    #[test]
    fn limits() {
        let p = |what, v: Value| parse_limit(what, &v);
        let t = |s: &str| Value::Text(s.into());
        assert_eq!(p(What::Disk, t("10%")), Some(Limit::Percent(10.0)));
        assert_eq!(p(What::Disk, t("2GB")), Some(Limit::Bytes(2_000_000_000)));
        assert_eq!(
            p(What::Memory, t("1.5 GB")),
            Some(Limit::Bytes(1_500_000_000))
        );
        assert_eq!(p(What::Memory, t("500MB")), Some(Limit::Bytes(500_000_000)));
        assert_eq!(p(What::Disk, t("0%")), Some(Limit::Percent(0.0)));
        for bad in ["101%", "-1%", "2 GiB", "x", "", "GB", "nan%"] {
            assert_eq!(p(What::Disk, t(bad)), None, "{bad}");
        }
        assert_eq!(p(What::Disk, Value::Number(10.0)), None);
        assert_eq!(
            p(What::Temperature, Value::Number(75.0)),
            Some(Limit::Above(75.0))
        );
        assert_eq!(p(What::Temperature, t("75")), None);
        assert_eq!(p(What::Load, Value::Number(1.5)), Some(Limit::Above(1.5)));
    }

    #[test]
    fn ratings() {
        let root = Path::new("/");
        let space = Reading::Space {
            free: 1_500_000_000,
            total: 16_000_000_000,
        };
        let (status, msg) = rate(
            What::Disk,
            &space,
            root,
            Limit::Percent(20.0),
            Limit::Percent(5.0),
        );
        assert_eq!(status, Status::Warn);
        assert_eq!(msg, "/: 9% free (1.5 GB of 16.0 GB)");
        assert_eq!(
            rate(
                What::Disk,
                &space,
                root,
                Limit::Percent(20.0),
                Limit::Bytes(2_000_000_000)
            )
            .0,
            Status::Fail
        );
        assert_eq!(
            rate(
                What::Disk,
                &space,
                root,
                Limit::Percent(0.0),
                Limit::Percent(0.0)
            )
            .0,
            Status::Up
        );
        let mem = Reading::Space {
            free: 380_000_000,
            total: 1_000_000_000,
        };
        assert_eq!(
            rate(
                What::Memory,
                &mem,
                root,
                Limit::Percent(10.0),
                Limit::Percent(5.0)
            ),
            (Status::Up, "38% available (380 MB of 1.0 GB)".into())
        );
        let hot = Reading::Celsius(81.234);
        assert_eq!(
            rate(
                What::Temperature,
                &hot,
                root,
                Limit::Above(70.0),
                Limit::Above(80.0)
            ),
            (Status::Fail, "81.2 °C".into())
        );
        let load = Reading::Load { load: 9.0, cpus: 4 };
        assert_eq!(
            rate(
                What::Load,
                &load,
                root,
                Limit::Above(2.0),
                Limit::Above(0.0)
            ),
            (Status::Warn, "load 9.00 (4 CPUs)".into())
        );
    }

    #[test]
    fn a_stuck_read_blocks_no_second_thread() {
        let busy = Arc::new(AtomicBool::new(false));
        let (release, wait) = mpsc::channel::<()>();
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = started.clone();
        let short = Duration::from_millis(50);
        let first = bounded(&busy, short, move || {
            count.fetch_add(1, Ordering::SeqCst);
            let _ = wait.recv();
            Err("cannot read")
        });
        assert_eq!(first, Err("timeout"));
        for _ in 0..3 {
            let count = started.clone();
            let again = bounded(&busy, short, move || {
                count.fetch_add(1, Ordering::SeqCst);
                Err("cannot read")
            });
            assert_eq!(again, Err("timeout"));
        }
        assert_eq!(started.load(Ordering::SeqCst), 1);
        // Once the stuck read returns, reads work again.
        release.send(()).unwrap();
        let start = std::time::Instant::now();
        while busy.load(Ordering::Acquire) && start.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(5));
        }
        let ok = bounded(&busy, Duration::from_secs(1), || Ok(Reading::Celsius(1.0)));
        assert_eq!(ok, Ok(Reading::Celsius(1.0)));
    }

    #[test]
    fn percentages_round_down() {
        let mem = Reading::Space {
            free: 96_000_000,
            total: 1_000_000_000,
        };
        let (status, msg) = rate(
            What::Memory,
            &mem,
            Path::new("/"),
            Limit::Percent(10.0),
            Limit::Percent(5.0),
        );
        assert_eq!(
            (status, msg.as_str()),
            (Status::Warn, "9% available (96 MB of 1.0 GB)")
        );
    }

    #[test]
    fn meminfo_fields() {
        let text = "MemTotal:         948304 kB\nMemFree:           43212 kB\nMemAvailable:     512000 kB\n";
        assert_eq!(
            meminfo(text),
            Some(Reading::Space {
                free: 512_000 * 1024,
                total: 948_304 * 1024
            })
        );
        assert_eq!(meminfo("MemTotal: 1 kB\n"), None);
    }

    #[test]
    fn reads_this_machine() {
        let (disk, problems) = build_text("check = \"disk\"\nwarn = \"0%\"\nfail = \"0%\"");
        assert!(problems.is_empty(), "{problems:?}");
        let result = disk.unwrap().check();
        assert_eq!(result.status, Status::Up, "{}", result.msg);
        assert!(result.msg.starts_with("/: "), "{}", result.msg);
        let (memory, _) = build_text("check = \"memory\"\nwarn = \"0%\"\nfail = \"0%\"");
        assert!(memory.unwrap().check().msg.contains("% available ("));
        let (load, _) = build_text("check = \"load\"\nwarn = 0\nfail = 0");
        assert!(load.unwrap().check().msg.starts_with("load "));
        let (missing, _) = build_text("check = \"disk\"\npath = \"/nonexistent/x\"");
        assert_eq!(missing.unwrap().check().msg, "path not found");
    }

    #[test]
    fn config_errors() {
        for (text, error) in [
            ("check = \"disk\"\nwarn = 10", "system.warn: free space"),
            (
                "check = \"temperature\"\nfail = \"80\"",
                "system.fail: a temperature",
            ),
            (
                "check = \"memory\"\npath = \"/\"",
                "only for check = \"disk\"",
            ),
            (
                "check = \"disk\"\nzone = 1",
                "only for check = \"temperature\"",
            ),
            ("check = \"disk\"\npath = \"data\"", "must be absolute"),
            (
                "check = \"temperature\"\nzone = 4242",
                "no temperature sensor",
            ),
        ] {
            let (_, problems) = build_text(text);
            assert!(
                problems.iter().any(|p| p.contains(error)),
                "{text}: {problems:?}"
            );
        }
    }
}
