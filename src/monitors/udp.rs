//! `udp` monitor: send one datagram and wait for a reply (SPEC.md §4.12).
//! The reply is never parsed or shown: it only counts that one came, and
//! optionally whether it contains the expected bytes.

use std::io;
use std::net::UdpSocket;
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::tcp::connect_error;
use super::{Check, CheckResult, contains_bytes, is_valid_host, resolve};
use crate::config::FileProblems;

const MAX_SEND_BYTES: usize = 1024;
const MAX_EXPECT_BYTES: usize = 256;
/// The part of a reply that is searched for `expect`.
const MAX_REPLY_BYTES: usize = 4096;
/// Without a reply, the request is sent again after these pauses.
const RESEND_AFTER: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(2)];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UdpFile {
    host: String,
    port: u16,
    send: Option<String>,
    send_hex: Option<String>,
    expect: Option<String>,
    expect_hex: Option<String>,
}

pub struct UdpCheck {
    host: String,
    port: u16,
    request: Vec<u8>,
    expect: Option<Vec<u8>>,
    timeout: Duration,
}

pub fn build(file: UdpFile, timeout: Duration, p: &mut FileProblems) -> Option<UdpCheck> {
    if !is_valid_host(&file.host) {
        p.error(format!(
            "udp.host '{}' is not a host name or IP address",
            file.host
        ));
    }
    if file.port == 0 {
        p.error("udp.port must be between 1 and 65535");
    }
    let given = file.send.is_some() || file.send_hex.is_some();
    let request = bytes("send", file.send, file.send_hex, MAX_SEND_BYTES, p);
    if !given {
        p.error("udp needs send or send_hex: the request to send");
    }
    let expect = bytes("expect", file.expect, file.expect_hex, MAX_EXPECT_BYTES, p);
    Some(UdpCheck {
        host: file.host,
        port: file.port,
        request: request.unwrap_or_default(),
        expect,
        timeout,
    })
}

/// The bytes of `key` (text) or `key_hex`, at most one of them, 1 to
/// `max` bytes.
fn bytes(
    key: &str,
    text: Option<String>,
    hex: Option<String>,
    max: usize,
    p: &mut FileProblems,
) -> Option<Vec<u8>> {
    let value = match (text, hex) {
        (None, None) => return None,
        (Some(_), Some(_)) => {
            p.error(format!("udp.{key} and udp.{key}_hex exclude each other"));
            return None;
        }
        (Some(text), None) => text.into_bytes(),
        (None, Some(hex)) => match parse_hex(&hex) {
            Some(bytes) => bytes,
            None => {
                p.error(format!(
                    "udp.{key}_hex must be pairs of hex digits, optionally separated by spaces"
                ));
                return None;
            }
        },
    };
    if value.is_empty() || value.len() > max {
        p.error(format!("udp.{key} must be 1 to {max} bytes"));
    }
    Some(value)
}

/// `"0a 1B ff"` or `"0a1bff"`: pairs of hex digits; spaces only between
/// pairs.
pub fn parse_hex(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for group in text.split_ascii_whitespace() {
        if group.len() % 2 != 0 {
            return None;
        }
        for pair in group.as_bytes().chunks(2) {
            // Only hex digits: from_str_radix would also take a sign.
            if !pair.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            let digits = std::str::from_utf8(pair).ok()?;
            out.push(u8::from_str_radix(digits, 16).ok()?);
        }
    }
    Some(out)
}

impl Check for UdpCheck {
    fn check(&self) -> CheckResult {
        let start = Instant::now();
        match self.exchange(start) {
            Ok((latency, msg)) => CheckResult::up(latency, msg),
            Err(msg) => CheckResult::fail(Some(start.elapsed()), msg),
        }
    }

    fn target(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

impl UdpCheck {
    /// Send the request (again without a reply, see [`RESEND_AFTER`]) and
    /// rate the first reply: the time since the last send and the message.
    fn exchange(&self, start: Instant) -> Result<(Duration, &'static str), &'static str> {
        let deadline = start + self.timeout;
        let addr = *resolve(&self.host, self.port, self.timeout)?
            .first()
            .ok_or("host not found")?;
        let bind = if addr.is_ipv6() {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        };
        let socket = UdpSocket::bind(bind).map_err(|_| "network unreachable")?;
        // Connected: the kernel only passes on datagrams from the target,
        // and reports an ICMP "port unreachable" as ECONNREFUSED.
        socket.connect(addr).map_err(|e| connect_error(&e))?;
        let mut resends = RESEND_AFTER.iter();
        let mut sent = Instant::now();
        socket.send(&self.request).map_err(|e| connect_error(&e))?;
        let mut next_send = resends.next().map(|d| sent + *d);
        let mut buf = vec![0u8; MAX_REPLY_BYTES];
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err("timeout");
            }
            if next_send.is_some_and(|at| now >= at) {
                sent = now;
                socket.send(&self.request).map_err(|e| connect_error(&e))?;
                next_send = resends.next().map(|d| sent + *d);
                continue;
            }
            let until = next_send.map_or(deadline, |at| at.min(deadline));
            let wait = until.saturating_duration_since(now);
            if wait.is_zero() {
                continue;
            }
            socket.set_read_timeout(Some(wait)).map_err(|_| "timeout")?;
            match socket.recv(&mut buf) {
                Ok(n) => {
                    let latency = sent.elapsed();
                    return match &self.expect {
                        None => Ok((latency, "reply received")),
                        Some(expect) if contains_bytes(&buf[..n], expect) => {
                            Ok((latency, "reply ok"))
                        }
                        Some(_) => Err("unexpected reply"),
                    };
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(connect_error(&e)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Problems;
    use crate::monitors::Status;
    use std::thread;

    fn check(port: u16, send: &[u8], expect: Option<&[u8]>, timeout_ms: u64) -> CheckResult {
        UdpCheck {
            host: "127.0.0.1".into(),
            port,
            request: send.to_vec(),
            expect: expect.map(<[u8]>::to_vec),
            timeout: Duration::from_millis(timeout_ms),
        }
        .check()
    }

    /// A server that ignores the first `ignore` requests and answers the
    /// next one with `reply`.
    fn server(ignore: usize, reply: &'static [u8]) -> (u16, thread::JoinHandle<Vec<Vec<u8>>>) {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let mut got = Vec::new();
            let mut buf = [0u8; 2048];
            for _ in 0..=ignore {
                let (n, from) = socket.recv_from(&mut buf).unwrap();
                got.push(buf[..n].to_vec());
                if got.len() > ignore {
                    socket.send_to(reply, from).unwrap();
                }
            }
            got
        });
        (port, handle)
    }

    #[test]
    fn replies() {
        let (port, handle) = server(0, b"\x01\x01 pong");
        let result = check(port, b"ping", None, 2000);
        assert_eq!(
            (result.status, result.msg.as_str()),
            (Status::Up, "reply received")
        );
        assert_eq!(handle.join().unwrap(), vec![b"ping".to_vec()]);

        let (port, _) = server(0, b"\x01\x01 pong");
        let result = check(port, b"ping", Some(b"pong"), 2000);
        assert_eq!(
            (result.status, result.msg.as_str()),
            (Status::Up, "reply ok")
        );

        // The reply is only searched, never shown.
        let (port, _) = server(0, b"<script>");
        let result = check(port, b"ping", Some(b"pong"), 2000);
        assert_eq!(
            (result.status, result.msg.as_str()),
            (Status::Fail, "unexpected reply")
        );
    }

    #[test]
    fn lost_requests_are_sent_again() {
        let (port, handle) = server(1, b"pong");
        let start = Instant::now();
        let result = check(port, b"ping", Some(b"pong"), 3000);
        assert_eq!(result.msg, "reply ok");
        assert!(start.elapsed() >= RESEND_AFTER[0]);
        // The latency is that of the answered request.
        assert!(result.latency.unwrap() < Duration::from_millis(500));
        assert_eq!(handle.join().unwrap().len(), 2);
    }

    #[test]
    fn no_reply() {
        // Closed port: ICMP port unreachable.
        let closed = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        assert_eq!(check(port, b"x", None, 2000).msg, "connection refused");
        // Open, but silent.
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        let start = Instant::now();
        assert_eq!(check(port, b"x", None, 300).msg, "timeout");
        assert!(start.elapsed() < Duration::from_millis(800));
    }

    #[test]
    fn hex() {
        assert_eq!(parse_hex("00 01 ff"), Some(vec![0, 1, 255]));
        assert_eq!(
            parse_hex("2112a442 AB"),
            Some(vec![0x21, 0x12, 0xa4, 0x42, 0xab])
        );
        assert_eq!(parse_hex(""), Some(vec![]));
        assert_eq!(parse_hex("0 01"), None);
        assert_eq!(parse_hex("0g"), None);
        assert_eq!(parse_hex("0x01"), None);
        assert_eq!(parse_hex("+f +a"), None);
        assert_eq!(parse_hex("é0"), None);
    }

    #[test]
    fn config() {
        let errors = |table: &str| {
            let mut problems = Problems::default();
            let file: UdpFile = toml::from_str(table).unwrap();
            build(
                file,
                Duration::from_secs(1),
                &mut problems.for_file(std::path::Path::new("m.toml")),
            );
            problems.all().map(|p| p.to_string()).collect::<Vec<_>>()
        };
        assert!(errors("host = \"a\"\nport = 1\nsend_hex = \"00\"\nexpect = \"x\"").is_empty());
        for (table, error) in [
            ("host = \"a\"\nport = 1", "needs send or send_hex"),
            ("host = \"a b\"\nport = 1", "needs send or send_hex"),
            (
                "host = \"a\"\nport = 0\nsend = \"x\"",
                "between 1 and 65535",
            ),
            ("host = \"a b\"\nport = 1\nsend = \"x\"", "not a host name"),
            ("host = \"a\"\nport = 1\nsend = \"\"", "1 to 1024 bytes"),
            (
                "host = \"a\"\nport = 1\nsend = \"x\"\nsend_hex = \"00\"",
                "exclude each other",
            ),
            (
                "host = \"a\"\nport = 1\nsend_hex = \"0\"",
                "pairs of hex digits",
            ),
            (
                "host = \"a\"\nport = 1\nsend = \"x\"\nexpect_hex = \"\"",
                "1 to 256 bytes",
            ),
        ] {
            let found = errors(table);
            assert!(
                found.iter().any(|e| e.contains(error)),
                "{table}: {found:?}"
            );
        }
    }
}
