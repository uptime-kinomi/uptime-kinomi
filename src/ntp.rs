//! SNTP client (RFC 4330): how far the system clock is off. Used for the
//! `[time] ntp_server` once after the start, before a gap is measured
//! (SPEC.md §10.1, §10.7), and by `ntp` monitors (§4.11).
//!
//! The request carries a random nonce instead of the client's time in its
//! transmit timestamp (RFC 9109's data minimization); a reply is only
//! accepted if it echoes the nonce, so it cannot be forged without seeing
//! the request.

use std::net::UdpSocket;
use std::time::{Duration, Instant, SystemTime};

use crate::monitors::resolve;

pub const PORT: u16 = 123;
const PACKET: usize = 48;
/// Seconds from 1900-01-01 (NTP era 0) to 1970-01-01.
const NTP_TO_UNIX: i64 = 2_208_988_800;
const ERA: i64 = 1 << 32;

/// The request: version 4, mode 3 (client), `nonce` as transmit timestamp.
pub fn request(nonce: &[u8; 8]) -> [u8; PACKET] {
    let mut packet = [0u8; PACKET];
    packet[0] = (4 << 3) | 3;
    packet[40..48].copy_from_slice(nonce);
    packet
}

/// A valid reply: the server's receive and transmit time (Unix
/// microseconds) and its stratum (1: it has a reference clock).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reply {
    pub receive: i64,
    pub transmit: i64,
    pub stratum: u8,
}

/// Why a reply was not taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejected {
    /// Not a server reply to this request (or not NTP): wait for another.
    Ignored,
    /// The server answered, but its clock is not synchronized (leap
    /// indicator 3, stratum 16).
    Unsynchronized,
    /// Stratum 0: a "kiss-o'-death" (rate limit, access denied).
    KissOfDeath,
    /// An answer to this request, but without its times.
    Invalid,
}

/// A reply to `nonce`. `now` (Unix seconds) picks the NTP era (after 2036).
pub fn parse_reply(packet: &[u8], nonce: &[u8; 8], now: i64) -> Result<Reply, Rejected> {
    if packet.len() < PACKET {
        return Err(Rejected::Ignored);
    }
    let leap = packet[0] >> 6;
    let version = (packet[0] >> 3) & 7;
    let mode = packet[0] & 7;
    let stratum = packet[1];
    if !(3..=4).contains(&version) || mode != 4 || packet[24..32] != nonce[..] {
        return Err(Rejected::Ignored);
    }
    if stratum == 0 {
        return Err(Rejected::KissOfDeath);
    }
    if leap == 3 || stratum > 15 {
        return Err(Rejected::Unsynchronized);
    }
    let receive = timestamp(&packet[32..40], now).ok_or(Rejected::Invalid)?;
    let transmit = timestamp(&packet[40..48], now).ok_or(Rejected::Invalid)?;
    Ok(Reply {
        receive,
        transmit,
        stratum,
    })
}

/// The result of one exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Answer {
    /// How far the system clock is behind the server (negative: ahead).
    pub offset_ms: i64,
    /// Round trip, without the server's processing time.
    pub delay_ms: i64,
    pub stratum: u8,
}

/// An NTP timestamp (32 bits seconds since 1900, 32 bits fraction) in Unix
/// microseconds, in the era closest to `now`. Zero means "not set".
/// Microseconds, not milliseconds: a server in the LAN answers within a
/// millisecond, and rounding each time to milliseconds could make its
/// processing time longer than the round trip.
fn timestamp(bytes: &[u8], now: i64) -> Option<i64> {
    let seconds = i64::from(u32::from_be_bytes(bytes[0..4].try_into().ok()?));
    let fraction = i64::from(u32::from_be_bytes(bytes[4..8].try_into().ok()?));
    if seconds == 0 && fraction == 0 {
        return None;
    }
    let unix = seconds - NTP_TO_UNIX;
    let era = (now - unix + ERA / 2).div_euclid(ERA);
    // Checked: `now` comes from the system clock (or the fuzzer) and may
    // be far from any NTP era.
    era.checked_mul(ERA)?
        .checked_add(unix)?
        .checked_mul(1_000_000)?
        .checked_add((fraction * 1_000_000 + ERA / 2) / ERA)
}

/// How far the system clock is behind the server (in the unit of the
/// times; negative: ahead), from the four times of one exchange (RFC
/// 4330): client send `t1`, server receive `t2`, server send `t3`, client
/// receive `t4`.
pub fn offset(t1: i64, t2: i64, t3: i64, t4: i64) -> i64 {
    ((t2 - t1) + (t3 - t4)) / 2
}

fn unix_us(t: SystemTime) -> i64 {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_micros()).unwrap_or(i64::MAX),
        Err(e) => -i64::try_from(e.duration().as_micros()).unwrap_or(i64::MAX),
    }
}

/// Microseconds to milliseconds, rounded to the nearest.
fn us_to_ms(us: i64) -> i64 {
    if us >= 0 {
        (us + 500) / 1000
    } else {
        (us - 500) / 1000
    }
}

/// Ask `server` once, within `timeout`: the offset of the system clock in
/// milliseconds, or kinomi's own error class.
pub fn query(server: &str, timeout: Duration) -> Result<i64, &'static str> {
    exchange(server, PORT, timeout).map(|a| a.offset_ms)
}

/// One request to `server` (port `port`), within `timeout`.
pub fn exchange(server: &str, port: u16, timeout: Duration) -> Result<Answer, &'static str> {
    let start = Instant::now();
    let addr = *resolve(server, port, timeout)?
        .first()
        .ok_or("host not found")?;
    let bind = if addr.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let socket = UdpSocket::bind(bind).map_err(|_| "network unreachable")?;
    socket.connect(addr).map_err(|_| "network unreachable")?;
    let mut nonce = [0u8; 8];
    aws_lc_rs::rand::SecureRandom::fill(&aws_lc_rs::rand::SystemRandom::new(), &mut nonce)
        .map_err(|_| "no random numbers")?;
    let t1 = unix_us(SystemTime::now());
    socket
        .send(&request(&nonce))
        .map_err(|_| "network unreachable")?;
    // Read until a valid reply or the deadline; a connected socket only
    // gets datagrams from the server, but those may still be stale.
    let mut buf = [0u8; 512];
    loop {
        let left = timeout.saturating_sub(start.elapsed());
        if left.is_zero() {
            return Err("timeout");
        }
        socket.set_read_timeout(Some(left)).map_err(|_| "timeout")?;
        // A closed port answers with ICMP "port unreachable", which a
        // connected socket reports right away.
        let n = socket.recv(&mut buf).map_err(|e| match e.kind() {
            std::io::ErrorKind::ConnectionRefused => "connection refused",
            std::io::ErrorKind::HostUnreachable => "host unreachable",
            std::io::ErrorKind::NetworkUnreachable => "network unreachable",
            _ => "timeout",
        })?;
        let t4 = unix_us(SystemTime::now());
        let reply = match parse_reply(&buf[..n], &nonce, t4.div_euclid(1_000_000)) {
            Ok(reply) => reply,
            Err(Rejected::Ignored) => continue,
            Err(Rejected::Unsynchronized) => return Err("server not synchronized"),
            Err(Rejected::KissOfDeath) => return Err("server refused (kiss-o'-death)"),
            Err(Rejected::Invalid) => return Err("invalid reply"),
        };
        let (t2, t3) = (reply.receive, reply.transmit);
        // A reply that took longer than the request was out is bogus. A
        // little below zero is clock granularity (the server's times are
        // rounded too), not a bogus answer.
        let delay = (t4 - t1) - (t3 - t2);
        if delay < -1000 || delay > i64::try_from(timeout.as_micros()).unwrap_or(i64::MAX) {
            return Err("invalid reply");
        }
        return Ok(Answer {
            offset_ms: us_to_ms(offset(t1, t2, t3, t4)),
            delay_ms: delay.max(0) / 1000,
            stratum: reply.stratum,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-04T12:00:00Z
    const NOW: i64 = 1_796_385_600;

    fn ntp(unix_ms: i64) -> [u8; 8] {
        let seconds = (unix_ms.div_euclid(1000) + NTP_TO_UNIX).rem_euclid(ERA) as u32;
        let fraction = (unix_ms.rem_euclid(1000) * ERA / 1000) as u32;
        let mut out = [0u8; 8];
        out[..4].copy_from_slice(&seconds.to_be_bytes());
        out[4..].copy_from_slice(&fraction.to_be_bytes());
        out
    }

    fn reply(nonce: &[u8; 8], receive: i64, transmit: i64) -> Vec<u8> {
        let mut p = vec![0u8; PACKET];
        p[0] = (4 << 3) | 4;
        p[1] = 2;
        p[24..32].copy_from_slice(nonce);
        p[32..40].copy_from_slice(&ntp(receive));
        p[40..48].copy_from_slice(&ntp(transmit));
        p
    }

    #[test]
    fn replies() {
        let nonce = [1, 2, 3, 4, 5, 6, 7, 8];
        let t = NOW * 1000 + 250;
        let good = reply(&nonce, t, t + 5);
        let t = t * 1000; // parsed in microseconds
        let ok = |receive, transmit| {
            Ok(Reply {
                receive,
                transmit,
                stratum: 2,
            })
        };
        assert_eq!(parse_reply(&good, &nonce, NOW), ok(t, t + 5000));
        // After 2036 (NTP era 1), with the clock telling the era.
        let later = 2_200_000_000_i64 * 1000;
        assert_eq!(
            parse_reply(&reply(&nonce, later, later), &nonce, 2_200_000_000),
            ok(later * 1000, later * 1000)
        );
        let bad = |change: &dyn Fn(&mut Vec<u8>)| {
            let mut p = good.clone();
            change(&mut p);
            parse_reply(&p, &nonce, NOW)
        };
        let ignored = Err(Rejected::Ignored);
        assert_eq!(bad(&|p| p.truncate(47)), ignored);
        assert_eq!(bad(&|p| p[24] ^= 1), ignored, "other nonce");
        assert_eq!(bad(&|p| p[0] = (4 << 3) | 3), ignored, "not a server reply");
        assert_eq!(
            bad(&|p| p[40..48].fill(0)),
            Err(Rejected::Invalid),
            "no transmit time"
        );
        // Answers of a server that cannot help.
        assert_eq!(bad(&|p| p[0] |= 3 << 6), Err(Rejected::Unsynchronized));
        assert_eq!(bad(&|p| p[1] = 16), Err(Rejected::Unsynchronized));
        assert_eq!(bad(&|p| p[1] = 0), Err(Rejected::KissOfDeath));
        // ... but only if they answer this request.
        assert_eq!(
            bad(&|p| {
                p[1] = 0;
                p[24] ^= 1
            }),
            ignored
        );
        // Version 3 servers are fine; longer packets (extensions) too.
        assert!(bad(&|p| p[0] = (3 << 3) | 4).is_ok());
        assert!(bad(&|p| p.extend_from_slice(&[0; 20])).is_ok());
    }

    #[test]
    fn offsets() {
        // The clock is 10 s behind: the server says 10 s later each time.
        assert_eq!(offset(1000, 11_050, 11_060, 1110), 10_000);
        assert_eq!(offset(11_000, 1050, 1060, 11_110), -10_000);
        assert_eq!(
            (us_to_ms(1499), us_to_ms(1500), us_to_ms(-1500)),
            (1, 2, -2)
        );
        let request = request(&[9; 8]);
        assert_eq!(request[0], 0x23);
        assert_eq!(&request[40..], &[9; 8]);
        assert!(request[1..40].iter().all(|&b| b == 0));
    }

    #[test]
    fn a_fast_server_is_not_invalid() {
        // A server in the LAN: it answers within the same millisecond, and
        // its own times straddle a millisecond boundary (receive .490,
        // send .510). Rounding every time to milliseconds made such a
        // round trip negative.
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            let (_, from) = server.recv_from(&mut buf).unwrap();
            let nonce: [u8; 8] = buf[40..48].try_into().unwrap();
            let now = unix_us(SystemTime::now());
            let base = now - now.rem_euclid(1000);
            let mut p = reply(&nonce, 0, 0);
            p[32..40].copy_from_slice(&ntp_us(base + 490));
            p[40..48].copy_from_slice(&ntp_us(base + 510));
            server.send_to(&p, from).unwrap();
        });
        let answer = exchange("127.0.0.1", addr.port(), Duration::from_secs(2)).unwrap();
        assert!(answer.offset_ms.abs() < 100, "{answer:?}");
    }

    fn ntp_us(unix_us: i64) -> [u8; 8] {
        let seconds = (unix_us.div_euclid(1_000_000) + NTP_TO_UNIX).rem_euclid(ERA) as u32;
        let fraction = (unix_us.rem_euclid(1_000_000) * ERA / 1_000_000) as u32;
        let mut out = [0u8; 8];
        out[..4].copy_from_slice(&seconds.to_be_bytes());
        out[4..].copy_from_slice(&fraction.to_be_bytes());
        out
    }

    #[test]
    fn queries_a_server() {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            let (n, from) = server.recv_from(&mut buf).unwrap();
            assert_eq!(n, PACKET);
            let nonce: [u8; 8] = buf[40..48].try_into().unwrap();
            // Wrong nonce first (ignored), then the real reply, 1 h ahead.
            let now = unix_us(SystemTime::now()) / 1000 + 3_600_000;
            server.send_to(&reply(&[0; 8], now, now), from).unwrap();
            server.send_to(&reply(&nonce, now, now), from).unwrap();
        });
        let answer = exchange("127.0.0.1", addr.port(), Duration::from_secs(2)).unwrap();
        let offset = answer.offset_ms;
        assert!((3_599_000..=3_601_000).contains(&offset), "{offset}");
        assert_eq!(answer.stratum, 2);
        assert!((0..1000).contains(&answer.delay_ms));
        // Nobody answers: a timeout, within the time given.
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        let start = Instant::now();
        let port = silent.local_addr().unwrap().port();
        assert_eq!(
            exchange("127.0.0.1", port, Duration::from_millis(300)).map(|a| a.offset_ms),
            Err("timeout")
        );
        assert!(start.elapsed() < Duration::from_secs(2));
        // A closed port: the kernel says so at once.
        let closed = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        assert_eq!(
            exchange("127.0.0.1", port, Duration::from_secs(2)).map(|a| a.offset_ms),
            Err("connection refused")
        );
    }
}
