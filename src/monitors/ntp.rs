//! `ntp` monitor: does a time server answer, and how far is this
//! system's clock from it (SPEC.md §4.11)? One SNTP request per check,
//! with the client of `[time] ntp_server` (`src/ntp.rs`).

use std::time::Duration;

use serde::Deserialize;

use super::{Check, CheckResult, Status, is_valid_host};
use crate::config::FileProblems;
use crate::config::duration::Dur;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NtpFile {
    host: String,
    offset_warn: Option<Dur>,
    offset_fail: Option<Dur>,
}

pub struct NtpCheck {
    host: String,
    port: u16,
    warn: Duration,
    fail: Duration,
    timeout: Duration,
}

pub fn build(file: NtpFile, timeout: Duration, p: &mut FileProblems) -> Option<NtpCheck> {
    if !is_valid_host(&file.host) {
        p.error(format!(
            "ntp.host '{}' is not a host name or IP address",
            file.host
        ));
        return None;
    }
    Some(NtpCheck {
        host: file.host,
        port: crate::ntp::PORT,
        warn: file.offset_warn.unwrap_or(Dur::secs(1)).0,
        fail: file.offset_fail.unwrap_or(Dur::secs(0)).0,
        timeout,
    })
}

impl Check for NtpCheck {
    fn check(&self) -> CheckResult {
        let start = std::time::Instant::now();
        match crate::ntp::exchange(&self.host, self.port, self.timeout) {
            Ok(answer) => {
                let delay = Duration::from_millis(u64::try_from(answer.delay_ms).unwrap_or(0));
                let (status, msg) = rate(answer.stratum, answer.offset_ms, self.warn, self.fail);
                CheckResult {
                    status,
                    latency: Some(delay),
                    msg,
                    cert_expires: None,
                }
            }
            Err(msg) => CheckResult::fail(Some(start.elapsed()), msg),
        }
    }

    fn target(&self) -> String {
        self.host.clone()
    }
}

/// `+3 ms`, `-1.2 s`: how far this system's clock is behind the server
/// (negative: ahead).
pub fn offset_text(ms: i64) -> String {
    let sign = if ms < 0 { '-' } else { '+' };
    let abs = ms.unsigned_abs();
    if abs < 1000 {
        format!("{sign}{abs} ms")
    } else {
        format!("{sign}{}.{} s", abs / 1000, abs % 1000 / 100)
    }
}

/// The result for an answer: WARN beyond `warn`, failure beyond `fail`
/// ("0s": off).
pub fn rate(stratum: u8, offset_ms: i64, warn: Duration, fail: Duration) -> (Status, String) {
    let text = format!("stratum {stratum}, offset {}", offset_text(offset_ms));
    let beyond = |limit: Duration| {
        !limit.is_zero() && u128::from(offset_ms.unsigned_abs()) > limit.as_millis()
    };
    if beyond(fail) {
        (Status::Fail, format!("{text}, clock off"))
    } else if beyond(warn) {
        (Status::Warn, format!("{text}, clock off"))
    } else {
        (Status::Up, text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Problems;
    use std::net::UdpSocket;

    #[test]
    fn offsets_are_rated() {
        let s = Duration::from_secs;
        assert_eq!(
            rate(2, 3, s(1), s(0)),
            (Status::Up, "stratum 2, offset +3 ms".into())
        );
        assert_eq!(
            rate(1, -1250, s(1), s(0)),
            (Status::Warn, "stratum 1, offset -1.2 s, clock off".into())
        );
        assert_eq!(
            rate(3, 5_000, s(1), s(2)),
            (Status::Fail, "stratum 3, offset +5.0 s, clock off".into())
        );
        // Off: any offset is fine.
        assert_eq!(rate(2, 99_000, s(0), s(0)).0, Status::Up);
        assert_eq!(offset_text(1000), "+1.0 s");
        assert_eq!(offset_text(-999), "-999 ms");
    }

    #[test]
    fn checks_a_server() {
        // A server that answers like a real one, 5 s ahead (whole seconds:
        // the offset is between 4 and 5 s, clearly beyond offset_fail).
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            let (_, from) = server.recv_from(&mut buf).unwrap();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap();
            let secs = (now.as_secs() + 5 + 2_208_988_800) as u32;
            let mut reply = [0u8; 48];
            reply[0] = (4 << 3) | 4;
            reply[1] = 2;
            reply[24..32].copy_from_slice(&buf[40..48]);
            for at in [32, 40] {
                reply[at..at + 4].copy_from_slice(&secs.to_be_bytes());
            }
            server.send_to(&reply, from).unwrap();
        });
        let mut problems = Problems::default();
        let file: NtpFile = toml::from_str("host = \"127.0.0.1\"\noffset_fail = \"1s\"").unwrap();
        let mut check = build(
            file,
            Duration::from_secs(2),
            &mut problems.for_file(std::path::Path::new("m.toml")),
        )
        .unwrap();
        check.port = port;
        let result = check.check();
        assert_eq!(result.status, Status::Fail, "{}", result.msg);
        assert!(
            result.msg.starts_with("stratum 2, offset +"),
            "{}",
            result.msg
        );
        assert!(result.msg.ends_with(" s, clock off"), "{}", result.msg);
        // Nobody answers.
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        check.port = silent.local_addr().unwrap().port();
        check.timeout = Duration::from_millis(300);
        assert_eq!(check.check().msg, "timeout");
    }
}
