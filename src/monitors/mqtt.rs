//! `mqtt` monitor: does an MQTT broker accept a connection, and optionally
//! does a message arrive on a topic (SPEC.md §4.13)? A small MQTT 3.1.1
//! client: `CONNECT` (with an optional login), `SUBSCRIBE` with QoS 0,
//! `DISCONNECT`. Plain TCP or TLS (the hand-driven rustls of §4.4, so the
//! deadline is checked before every read and write). Packets are parsed by
//! [`take_packet`] (fuzz target `mqtt`); a message is only searched for
//! `expect`, never shown.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use rustls::ClientConnection;
use serde::Deserialize;

use super::tcp::connect_error;
use super::{Check, CheckResult, Context, Status, contains_bytes, is_valid_host, resolve, tls};
use crate::clock;
use crate::config::FileProblems;
use crate::config::duration::Dur;
use crate::config::secret::{self, Secret, is_world_readable};

/// Largest packet kinomi reads (a retained message can be big, e.g. an
/// image; such a topic is not one to check).
pub const MAX_PACKET: usize = 64 * 1024;
const MAX_TOPIC_BYTES: usize = 256;
const MAX_EXPECT_BYTES: usize = 256;
const MAX_USERNAME_BYTES: usize = 256;
/// Grace for the final `DISCONNECT` after a wait that used up the
/// timeout.
const DISCONNECT_GRACE: Duration = Duration::from_millis(200);

const CONNECT: u8 = 1;
const CONNACK: u8 = 2;
const PUBLISH: u8 = 3;
const SUBSCRIBE: u8 = 8;
const SUBACK: u8 = 9;
const DISCONNECT: u8 = 14;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MqttFile {
    host: String,
    port: Option<u16>,
    tls: Option<bool>,
    tls_verify: Option<bool>,
    tls_expiry_warn: Option<Dur>,
    tls_expiry_fail: Option<Dur>,
    username: Option<String>,
    password: Option<String>,
    password_file: Option<PathBuf>,
    topic: Option<String>,
    expect: Option<String>,
}

pub struct MqttCheck {
    host: String,
    port: u16,
    tls: Option<Tls>,
    login: Option<(String, Secret)>,
    topic: Option<String>,
    expect: Option<Vec<u8>>,
    timeout: Duration,
}

struct Tls {
    verify: bool,
    warn: Duration,
    fail: Duration,
}

pub fn build(
    file: MqttFile,
    timeout: Duration,
    ctx: &Context,
    p: &mut FileProblems,
) -> Option<MqttCheck> {
    if !is_valid_host(&file.host) {
        p.error(format!(
            "mqtt.host '{}' is not a host name or IP address",
            file.host
        ));
    }
    if file.port == Some(0) {
        p.error("mqtt.port must be between 1 and 65535");
    }
    let use_tls = file.tls.unwrap_or(false);
    let tls = if use_tls {
        let verify = file.tls_verify.unwrap_or(true);
        if !verify {
            p.warning("mqtt.tls_verify = false: certificate errors are ignored");
        }
        Some(Tls {
            verify,
            warn: file.tls_expiry_warn.unwrap_or(Dur::secs(14 * 86400)).0,
            fail: file.tls_expiry_fail.unwrap_or(Dur::secs(0)).0,
        })
    } else {
        if file.tls_verify.is_some()
            || file.tls_expiry_warn.is_some()
            || file.tls_expiry_fail.is_some()
        {
            p.error("mqtt.tls_* options need tls = true");
        }
        None
    };
    let mut warnings = Vec::new();
    let password_file = file
        .password_file
        .map(|f| crate::config::resolve_path(ctx.config_dir, &f));
    let password = secret::resolve(
        "mqtt.password",
        file.password.as_deref(),
        password_file.as_deref(),
        &mut warnings,
    )
    .unwrap_or_else(|e| {
        p.error(e);
        None
    });
    if file.password.is_some() && is_world_readable(ctx.file_meta) {
        warnings.push(
            "contains mqtt.password but is readable by all users (chmod o-r, or use password_file)"
                .into(),
        );
    }
    for w in warnings {
        p.warning(w);
    }
    let login = match (file.username, password) {
        (Some(user), Some(password)) => {
            if user.is_empty() || user.len() > MAX_USERNAME_BYTES || user.contains('\0') {
                p.error(format!(
                    "mqtt.username must be 1 to {MAX_USERNAME_BYTES} bytes, without NUL"
                ));
            }
            if password.expose().len() > 65535 {
                p.error("mqtt.password is too long");
            }
            if tls.is_none() && !is_loopback(&file.host) {
                p.warning(
                    "mqtt: the password is sent unencrypted (tls = false); fine in a trusted LAN",
                );
            }
            Some((user, password))
        }
        (None, None) => None,
        _ => {
            p.error("mqtt.username and a password must be given together");
            None
        }
    };
    if let Some(topic) = &file.topic {
        if topic.is_empty() || topic.len() > MAX_TOPIC_BYTES || topic.contains('\0') {
            p.error(format!(
                "mqtt.topic must be 1 to {MAX_TOPIC_BYTES} bytes, without NUL"
            ));
        } else if !is_topic_filter(topic) {
            p.error(
                "mqtt.topic: + and # must stand alone between slashes, # only at the end \
                 (e.g. home/+/state, home/#)",
            );
        }
    }
    if let Some(expect) = &file.expect {
        if file.topic.is_none() {
            p.error("mqtt.expect needs mqtt.topic");
        }
        if expect.is_empty() || expect.len() > MAX_EXPECT_BYTES {
            p.error(format!("mqtt.expect must be 1 to {MAX_EXPECT_BYTES} bytes"));
        }
    }
    Some(MqttCheck {
        port: file.port.unwrap_or(if use_tls { 8883 } else { 1883 }),
        host: file.host,
        tls,
        login,
        topic: file.topic,
        expect: file.expect.map(String::into_bytes),
        timeout,
    })
}

fn is_loopback(host: &str) -> bool {
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

impl Check for MqttCheck {
    fn check(&self) -> CheckResult {
        let start = Instant::now();
        match self.session(start) {
            Ok((result, not_after)) => match (&self.tls, not_after) {
                (Some(tls), Some(not_after)) if result.status != Status::Fail => {
                    let now = clock::unix_seconds(SystemTime::now());
                    tls::rate_expiry(result, not_after, now, tls.warn, tls.fail)
                }
                _ => result,
            },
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

type NotAfter = Option<Result<i64, &'static str>>;

impl MqttCheck {
    fn session(&self, start: Instant) -> Result<(CheckResult, NotAfter), &'static str> {
        let deadline = start + self.timeout;
        let remaining = || deadline.saturating_duration_since(Instant::now());
        let mut last_error = None;
        let mut sock = None;
        for addr in resolve(&self.host, self.port, remaining())? {
            if remaining().is_zero() {
                break;
            }
            match TcpStream::connect_timeout(&addr, remaining()) {
                Ok(s) => {
                    sock = Some(s);
                    break;
                }
                Err(e) => last_error = Some(e),
            }
        }
        let sock = sock.ok_or_else(|| last_error.as_ref().map_or("timeout", connect_error))?;
        let mut session = Session {
            sock,
            tls: None,
            buf: Vec::new(),
            deadline,
        };
        let mut not_after = None;
        if let Some(tls) = &self.tls {
            let conn = tls::handshake(&session.sock, &self.host, tls.verify, remaining())?;
            not_after = Some(tls::leaf_not_after(&conn));
            session.tls = Some(Box::new(conn));
        }
        session.write(&connect_packet(
            &client_id(),
            keep_alive(self.timeout),
            self.login.as_ref().map(|(u, p)| (u.as_str(), p.expose())),
        ))?;
        let connack = session.packet_starting_with(CONNACK << 4)?;
        if connack.kind != CONNACK || connack.body.len() != 2 {
            return Err("invalid reply");
        }
        match connack.body[1] {
            0 => {}
            1 => return Err("MQTT: protocol version refused"),
            2 => return Err("MQTT: client ID refused"),
            3 => return Err("MQTT: server unavailable"),
            4 => return Err("MQTT: bad user name or password"),
            5 => return Err("MQTT: not authorized"),
            _ => return Err("invalid reply"),
        }
        // The latency is that of the login: waiting for a message on a
        // quiet topic is not the broker being slow.
        let latency = start.elapsed();
        let Some(topic) = &self.topic else {
            let _ = session.write(&[DISCONNECT << 4, 0]);
            let msg = if self.tls.is_some() {
                "TLS ok, connected"
            } else {
                "connected"
            };
            return Ok((CheckResult::up(latency, msg), not_after));
        };
        session.write(&subscribe_packet(topic))?;
        let mut unexpected = false;
        let result = loop {
            let packet = match session.packet() {
                Ok(packet) => packet,
                Err("timeout") if unexpected => break Err("unexpected message"),
                Err("timeout") => break Err("no message"),
                Err(e) => break Err(e),
            };
            match packet.kind {
                SUBACK => {
                    if packet.body.get(2..) != Some(&[0][..]) {
                        break Err("MQTT: subscription refused");
                    }
                }
                PUBLISH => {
                    let Some(payload) = publish_payload(packet.flags, &packet.body) else {
                        break Err("invalid reply");
                    };
                    match &self.expect {
                        None => break Ok("message received"),
                        Some(expect) if contains_bytes(payload, expect) => break Ok("message ok"),
                        Some(_) => unexpected = true,
                    }
                }
                // Anything else (PINGRESP) is not for us.
                _ => {}
            }
        };
        // After a wait that used up the timeout, the goodbye still gets a
        // moment, so the broker does not log a lost connection.
        session.deadline = session.deadline.max(Instant::now() + DISCONNECT_GRACE);
        let _ = session.write(&[DISCONNECT << 4, 0]);
        result.map(|msg| (CheckResult::up(latency, msg), not_after))
    }
}

/// `kinomi` and 8 random hex digits (only characters every broker must
/// accept): two checks never take over each other's session.
fn client_id() -> String {
    let mut random = [0u8; 4];
    let _ = aws_lc_rs::rand::SecureRandom::fill(&aws_lc_rs::rand::SystemRandom::new(), &mut random);
    let hex: String = random.iter().map(|b| format!("{b:02x}")).collect();
    format!("kinomi{hex}")
}

/// A valid MQTT topic filter: `+` and `#` only as whole levels, `#` only
/// as the last one.
fn is_topic_filter(topic: &str) -> bool {
    let levels: Vec<&str> = topic.split('/').collect();
    levels.iter().enumerate().all(|(i, level)| {
        if level.contains('#') {
            *level == "#" && i == levels.len() - 1
        } else {
            !level.contains('+') || *level == "+"
        }
    })
}

/// Seconds of keep-alive: the broker may drop a client after 1.5 times
/// this without a packet, so it must outlast the whole check.
fn keep_alive(timeout: Duration) -> u16 {
    u16::try_from(timeout.as_secs().saturating_add(30))
        .unwrap_or(u16::MAX)
        .max(60)
}

/// A packet with fixed header `first` and `body`.
fn packet(first: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![first];
    let mut len = body.len();
    loop {
        let mut byte = (len % 128) as u8;
        len /= 128;
        if len > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if len == 0 {
            break;
        }
    }
    out.extend_from_slice(body);
    out
}

fn string(out: &mut Vec<u8>, s: &[u8]) {
    let len = u16::try_from(s.len()).unwrap_or(u16::MAX);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&s[..usize::from(len)]);
}

/// `CONNECT` for MQTT 3.1.1 with a clean session.
pub fn connect_packet(client_id: &str, keep_alive: u16, login: Option<(&str, &str)>) -> Vec<u8> {
    let mut body = Vec::new();
    string(&mut body, b"MQTT");
    body.push(4); // protocol level 3.1.1
    let flags = match login {
        Some(_) => 0xc2, // user name, password, clean session
        None => 0x02,
    };
    body.push(flags);
    body.extend_from_slice(&keep_alive.to_be_bytes());
    string(&mut body, client_id.as_bytes());
    if let Some((user, password)) = login {
        string(&mut body, user.as_bytes());
        string(&mut body, password.as_bytes());
    }
    packet(CONNECT << 4, &body)
}

/// `SUBSCRIBE` to `topic` with QoS 0, packet ID 1.
pub fn subscribe_packet(topic: &str) -> Vec<u8> {
    let mut body = vec![0, 1];
    string(&mut body, topic.as_bytes());
    body.push(0);
    packet((SUBSCRIBE << 4) | 0x02, &body)
}

/// A packet received from the broker.
#[derive(Debug, PartialEq, Eq)]
pub struct Packet {
    pub kind: u8,
    pub flags: u8,
    pub body: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Invalid {
    /// Not MQTT (a remaining length longer than 4 bytes).
    Malformed,
    /// Larger than [`MAX_PACKET`].
    TooLarge,
}

/// The first complete packet in `buf` and the number of bytes it used;
/// `Ok(None)`: more bytes are needed.
pub fn take_packet(buf: &[u8]) -> Result<Option<(Packet, usize)>, Invalid> {
    let Some(&first) = buf.first() else {
        return Ok(None);
    };
    let mut len: usize = 0;
    let mut pos = 1;
    loop {
        if pos > 4 {
            return Err(Invalid::Malformed);
        }
        let Some(&byte) = buf.get(pos) else {
            return Ok(None);
        };
        len |= usize::from(byte & 0x7f) << (7 * (pos - 1));
        pos += 1;
        if byte & 0x80 == 0 {
            break;
        }
    }
    if len > MAX_PACKET {
        return Err(Invalid::TooLarge);
    }
    let Some(body) = buf.get(pos..pos + len) else {
        return Ok(None);
    };
    Ok(Some((
        Packet {
            kind: first >> 4,
            flags: first & 0x0f,
            body: body.to_vec(),
        },
        pos + len,
    )))
}

/// The payload of a `PUBLISH` body (topic and, for QoS 1 and 2, the
/// packet ID skipped); `None` if the body is too short.
pub fn publish_payload(flags: u8, body: &[u8]) -> Option<&[u8]> {
    let topic_len = usize::from(u16::from_be_bytes([*body.first()?, *body.get(1)?]));
    let mut pos = 2 + topic_len;
    if (flags >> 1) & 3 != 0 {
        pos += 2;
    }
    body.get(pos..)
}

struct Session {
    sock: TcpStream,
    tls: Option<Box<ClientConnection>>,
    buf: Vec<u8>,
    deadline: Instant,
}

impl Session {
    fn left(&self) -> Result<Duration, &'static str> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err("timeout")
        } else {
            Ok(left)
        }
    }

    fn write(&mut self, data: &[u8]) -> Result<(), &'static str> {
        let left = self.left()?;
        match &mut self.tls {
            Some(conn) => tls::write(conn, &self.sock, self.deadline, data),
            None => {
                self.sock
                    .set_write_timeout(Some(left))
                    .map_err(|_| "connection failed")?;
                (&self.sock).write_all(data).map_err(|e| io_class(&e))
            }
        }
    }

    fn packet(&mut self) -> Result<Packet, &'static str> {
        self.packet_starting_with(0)
    }

    /// The next packet; with `first` other than 0, a first byte other than
    /// it fails at once (another protocol on the port), without waiting
    /// for a length that may never arrive.
    fn packet_starting_with(&mut self, first: u8) -> Result<Packet, &'static str> {
        loop {
            if first != 0 && self.buf.first().is_some_and(|b| *b != first) {
                return Err("invalid reply");
            }
            match take_packet(&self.buf) {
                Ok(Some((packet, used))) => {
                    self.buf.drain(..used);
                    return Ok(packet);
                }
                Ok(None) => {}
                Err(Invalid::Malformed) => return Err("invalid reply"),
                Err(Invalid::TooLarge) => return Err("message too large (over 64 KiB)"),
            }
            let mut chunk = [0u8; 4096];
            let left = self.left()?;
            let n = match &mut self.tls {
                Some(conn) => tls::read(conn, &self.sock, self.deadline, &mut chunk),
                None => {
                    self.sock
                        .set_read_timeout(Some(left))
                        .map_err(|_| "connection failed")?;
                    (&self.sock).read(&mut chunk)
                }
            }
            .map_err(|e| io_class(&e))?;
            if n == 0 {
                return Err("connection closed");
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }
}

fn io_class(e: &io::Error) -> &'static str {
    match e.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => "timeout",
        io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe => "connection closed",
        _ => "connection failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Problems;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    /// A broker that answers `CONNECT` with return code `code` and then
    /// sends `after_subscribe` once it got a `SUBSCRIBE`. Sends the
    /// packets it received to the channel.
    fn broker(code: u8, after_subscribe: Vec<Vec<u8>>) -> (u16, mpsc::Receiver<Packet>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                while let Ok(Some((packet, used))) = take_packet(&buf) {
                    buf.drain(..used);
                    match packet.kind {
                        CONNECT => sock.write_all(&[CONNACK << 4, 2, 0, code]).unwrap(),
                        SUBSCRIBE => {
                            for p in &after_subscribe {
                                sock.write_all(p).unwrap();
                            }
                        }
                        _ => {}
                    }
                    let _ = tx.send(packet);
                }
                match sock.read(&mut chunk) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
        });
        (port, rx)
    }

    fn check(port: u16, topic: Option<&str>, expect: Option<&str>) -> MqttCheck {
        MqttCheck {
            host: "127.0.0.1".into(),
            port,
            tls: None,
            login: None,
            topic: topic.map(String::from),
            expect: expect.map(|e| e.as_bytes().to_vec()),
            timeout: Duration::from_millis(800),
        }
    }

    fn publish(topic: &str, payload: &[u8], retain: bool) -> Vec<u8> {
        let mut body = Vec::new();
        string(&mut body, topic.as_bytes());
        body.extend_from_slice(payload);
        packet((PUBLISH << 4) | u8::from(retain), &body)
    }

    const SUBACK_OK: [u8; 5] = [SUBACK << 4, 3, 0, 1, 0];

    #[test]
    fn connects() {
        let (port, rx) = broker(0, vec![]);
        let mut c = check(port, None, None);
        c.login = Some(("kinomi".into(), Secret::for_tests("pw")));
        let result = c.check();
        assert_eq!(
            (result.status, result.msg.as_str()),
            (Status::Up, "connected")
        );
        let connect = rx.recv().unwrap();
        assert_eq!(connect.kind, CONNECT);
        assert_eq!(&connect.body[..7], b"\0\x04MQTT\x04");
        assert_eq!(connect.body[7], 0xc2);
        assert!(connect.body.ends_with(b"\0\x06kinomi\0\x02pw"));
        assert_eq!(rx.recv().unwrap().kind, DISCONNECT);
    }

    #[test]
    fn refused_logins() {
        for (code, msg) in [
            (4, "MQTT: bad user name or password"),
            (5, "MQTT: not authorized"),
            (9, "invalid reply"),
        ] {
            let (port, _) = broker(code, vec![]);
            assert_eq!(check(port, None, None).check().msg, msg);
        }
    }

    #[test]
    fn topics() {
        let retained = publish("zigbee2mqtt/bridge/state", b"{\"state\":\"online\"}", true);
        let (port, rx) = broker(0, vec![SUBACK_OK.to_vec(), retained.clone()]);
        let result = check(port, Some("zigbee2mqtt/bridge/state"), Some("online")).check();
        assert_eq!(
            (result.status, result.msg.as_str()),
            (Status::Up, "message ok")
        );
        rx.recv().unwrap();
        let subscribe = rx.recv().unwrap();
        assert_eq!((subscribe.kind, subscribe.flags), (SUBSCRIBE, 2));
        assert_eq!(subscribe.body, b"\0\x01\0\x18zigbee2mqtt/bridge/state\0");

        let (port, _) = broker(0, vec![SUBACK_OK.to_vec(), retained.clone()]);
        assert_eq!(check(port, Some("t"), None).check().msg, "message received");
        // A message without the expected bytes; it is never shown.
        let (port, _) = broker(0, vec![SUBACK_OK.to_vec(), retained]);
        let result = check(port, Some("t"), Some("<offline>")).check();
        assert_eq!(
            (result.status, result.msg.as_str()),
            (Status::Fail, "unexpected message")
        );
        // Nothing published.
        let (port, _) = broker(0, vec![SUBACK_OK.to_vec()]);
        assert_eq!(check(port, Some("t"), None).check().msg, "no message");
        // Refused subscription.
        let (port, _) = broker(0, vec![vec![SUBACK << 4, 3, 0, 1, 0x80]]);
        assert_eq!(
            check(port, Some("t"), None).check().msg,
            "MQTT: subscription refused"
        );
        // QoS 1 publish: the packet ID is skipped.
        let mut body = Vec::new();
        string(&mut body, b"t");
        body.extend_from_slice(&[0, 7]);
        body.extend_from_slice(b"ok");
        assert_eq!(publish_payload(0x02, &body), Some(&b"ok"[..]));
    }

    #[test]
    fn topic_filters_and_session_details() {
        for ok in [
            "a",
            "a/b",
            "home/+/state",
            "home/#",
            "#",
            "+",
            "+/+/x",
            "$SYS/broker/version",
        ] {
            assert!(is_topic_filter(ok), "{ok}");
        }
        for bad in ["a/#/b", "a#", "a+", "home/+x/state", "##"] {
            assert!(!is_topic_filter(bad), "{bad}");
        }
        assert_eq!(keep_alive(Duration::from_secs(10)), 60);
        assert_eq!(keep_alive(Duration::from_secs(120)), 150);
        assert_eq!(keep_alive(Duration::from_secs(1_000_000)), u16::MAX);
        let id = client_id();
        assert!(id.len() == 14 && id.starts_with("kinomi"), "{id}");
        assert!(id.bytes().all(|b| b.is_ascii_alphanumeric()), "{id}");
    }

    #[test]
    fn latency_is_that_of_the_login() {
        // The message comes late; the latency stays that of CONNACK.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut chunk = [0u8; 1024];
            let _ = sock.read(&mut chunk);
            sock.write_all(&[CONNACK << 4, 2, 0, 0]).unwrap();
            let _ = sock.read(&mut chunk);
            sock.write_all(&SUBACK_OK).unwrap();
            thread::sleep(Duration::from_millis(400));
            sock.write_all(&publish("t", b"x", false)).unwrap();
            let _ = sock.read(&mut chunk);
        });
        let result = check(port, Some("t"), None).check();
        assert_eq!(result.msg, "message received");
        assert!(result.latency.unwrap() < Duration::from_millis(300));
    }

    #[test]
    fn parser() {
        assert_eq!(take_packet(&[]), Ok(None));
        assert_eq!(take_packet(&[0x20]), Ok(None));
        assert_eq!(take_packet(&[0x20, 2, 0]), Ok(None));
        assert_eq!(
            take_packet(&[0x20, 2, 0, 0, 0xd0]),
            Ok(Some((
                Packet {
                    kind: 2,
                    flags: 0,
                    body: vec![0, 0]
                },
                4
            )))
        );
        assert_eq!(
            take_packet(&[0x30, 0xff, 0xff, 0xff, 0xff, 1]),
            Err(Invalid::Malformed)
        );
        assert_eq!(
            take_packet(&[0x30, 0x81, 0x80, 0x04]),
            Err(Invalid::TooLarge)
        );
        // Lengths over 127 round-trip.
        let big = packet(0x30, &[7u8; 300]);
        assert_eq!(&big[..3], &[0x30, 0xac, 0x02]);
        let (p, used) = take_packet(&big).unwrap().unwrap();
        assert_eq!((p.body.len(), used), (300, 303));
        assert_eq!(publish_payload(0, &[0]), None);
        assert_eq!(publish_payload(0, &[0, 5, b'a']), None);
    }

    #[test]
    fn closed_port_and_garbage() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        assert_eq!(check(port, None, None).check().msg, "connection refused");
        // An HTTP server is not a broker.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = sock.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
            thread::sleep(Duration::from_millis(300));
        });
        assert_eq!(check(port, None, None).check().msg, "invalid reply");
    }

    #[test]
    fn config() {
        let errors = |table: &str| {
            let mut problems = Problems::default();
            let file: MqttFile = toml::from_str(table).unwrap();
            let meta = std::fs::metadata("/").unwrap();
            let defaults = crate::config::global::Defaults {
                interval: Dur::secs(60),
                timeout: Dur::secs(10),
                retries: 1,
                notifications: vec![],
            };
            let ctx = Context {
                config_dir: std::path::Path::new("/nonexistent"),
                defaults: &defaults,
                notifiers: &[],
                file_meta: &meta,
                commands: None,
                output_dir: None,
            };
            let check = build(
                file,
                Duration::from_secs(1),
                &ctx,
                &mut problems.for_file(std::path::Path::new("m.toml")),
            );
            (
                check,
                problems.all().map(|p| p.to_string()).collect::<Vec<_>>(),
            )
        };
        let (check, problems) = errors("host = \"broker\"");
        assert_eq!(check.unwrap().port, 1883);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(errors("host = \"b\"\ntls = true").0.unwrap().port, 8883);
        let (_, problems) = errors("host = \"192.168.1.5\"\nusername = \"u\"\npassword = \"p\"");
        assert!(
            problems.iter().any(|p| p.contains("sent unencrypted")),
            "{problems:?}"
        );
        let (_, problems) = errors("host = \"localhost\"\nusername = \"u\"\npassword = \"p\"");
        assert!(!problems.iter().any(|p| p.contains("sent unencrypted")));
        for (table, error) in [
            ("host = \"b\"\nusername = \"u\"", "given together"),
            ("host = \"b\"\nexpect = \"x\"", "needs mqtt.topic"),
            ("host = \"b\"\ntopic = \"\"", "1 to 256 bytes"),
            ("host = \"b\"\ntls_verify = false", "need tls = true"),
            ("host = \"b\"\nport = 0", "between 1 and 65535"),
        ] {
            let (_, problems) = errors(table);
            assert!(
                problems.iter().any(|p| p.contains(error)),
                "{table}: {problems:?}"
            );
        }
    }
}
