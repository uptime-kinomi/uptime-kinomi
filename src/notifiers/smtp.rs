//! `smtp`: notifications by e-mail through a mail server (SPEC.md §5.3).
//!
//! A small SMTP client (RFC 5321) for submission: STARTTLS (port 587) or
//! TLS from the first byte (port 465), `AUTH PLAIN` or `AUTH LOGIN`, one
//! plain-text message. TLS is the hand-driven rustls of the monitors
//! (`monitors/tls.rs`), so every read and write has the deadline. Errors
//! are kinomi's own classes (`SMTP 535 after AUTH`), never the server's
//! text.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use rustls::ClientConnection;
use serde::Deserialize;

use super::{Context, Failure, Message, Target};
use crate::clock;
use crate::config::FileProblems;
use crate::config::secret::Secret;
use crate::encoding::base64;
use crate::monitors::{is_valid_host, resolve, tls};

/// For the whole conversation: mail servers may greet slowly on purpose.
const TIMEOUT: Duration = Duration::from_secs(30);
/// A reply line (RFC 5321 allows 512 bytes; extensions may need more).
const MAX_LINE: usize = 2048;
/// Lines of one reply (EHLO lists the extensions, one per line).
const MAX_LINES: usize = 64;
const MAX_RECIPIENTS: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TlsMode {
    /// Plain connection, then `STARTTLS` (submission, port 587).
    Starttls,
    /// TLS from the first byte (port 465).
    Implicit,
    /// No encryption, e.g. a relay on the same machine.
    None,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SmtpFile {
    host: String,
    port: Option<u16>,
    tls: Option<TlsMode>,
    tls_verify: Option<bool>,
    username: Option<String>,
    password: Option<String>,
    password_file: Option<PathBuf>,
    from: String,
    to: Vec<String>,
}

pub struct Smtp {
    host: String,
    port: u16,
    tls: TlsMode,
    tls_verify: bool,
    login: Option<(String, Secret)>,
    from: String,
    to: Vec<String>,
    /// The name kinomi gives in `EHLO`.
    helo: String,
}

/// `local@domain`, ASCII, nothing that would need quoting in a header or
/// an SMTP command.
fn is_address(address: &str) -> bool {
    let Some((local, domain)) = address.rsplit_once('@') else {
        return false;
    };
    address.len() <= 254
        && !local.is_empty()
        && local.len() <= 64
        && local
            .bytes()
            .all(|b| b.is_ascii_graphic() && !b"<>()[]\\,;:\"@".contains(&b))
        && is_valid_host(domain)
}

pub fn build(file: SmtpFile, ctx: &Context, p: &mut FileProblems) -> Option<Smtp> {
    let host = file.host.trim().to_ascii_lowercase();
    if !is_valid_host(&host) {
        p.error("smtp.host must be a host name or IP address");
    }
    let tls = file.tls.unwrap_or(TlsMode::Starttls);
    let port = file.port.unwrap_or(match tls {
        TlsMode::Starttls => 587,
        TlsMode::Implicit => 465,
        TlsMode::None => 25,
    });
    if port == 0 {
        p.error("smtp.port must be between 1 and 65535");
    }
    let tls_verify = file.tls_verify.unwrap_or(true);
    if !tls_verify {
        p.warning(
            "smtp.tls_verify = false: anyone in between can read the messages and the password",
        );
    }
    let password = ctx.secret(
        "smtp.password",
        file.password.as_deref(),
        file.password_file.as_deref(),
        p,
    );
    let login = match (file.username, password) {
        (Some(user), Some(password)) => {
            if user.is_empty() || user.len() > 254 || user.chars().any(char::is_control) {
                p.error("smtp.username must be 1 to 254 characters without control characters");
            }
            if password.expose().is_empty() || password.expose().chars().any(char::is_control) {
                p.error("smtp.password must not be empty or contain control characters");
            }
            Some((user, password))
        }
        (None, None) => None,
        _ => {
            p.error("smtp.username and smtp.password (or password_file) go together");
            None
        }
    };
    if tls == TlsMode::None {
        if login.is_some() {
            p.error("smtp: a password is never sent without TLS (tls = \"none\")");
        }
        let local = host == "localhost"
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        if !local {
            p.warning("smtp.tls = \"none\": the messages travel unencrypted");
        }
    }
    if !is_address(&file.from) {
        p.error("smtp.from must be an e-mail address like kinomi@example.org");
    }
    if file.to.is_empty() || file.to.len() > MAX_RECIPIENTS {
        p.error(format!("smtp.to must have 1 to {MAX_RECIPIENTS} addresses"));
    }
    if let Some(bad) = file.to.iter().find(|a| !is_address(a)) {
        p.error(format!(
            "smtp.to: '{bad}' is not an e-mail address like admin@example.org"
        ));
    }
    Some(Smtp {
        host,
        port,
        tls,
        tls_verify,
        login,
        from: file.from,
        to: file.to,
        helo: helo_name(),
    })
}

/// The name kinomi gives in `EHLO`: the host name, if it is a valid one.
pub fn helo_name() -> String {
    let name = crate::gap::hostname();
    if is_valid_host(&name) {
        name
    } else {
        "localhost".into()
    }
}

impl Target for Smtp {
    fn send(&self, _agent: &ureq::Agent, m: &Message) -> Result<(), Failure> {
        let deadline = Instant::now() + TIMEOUT;
        let id = message_id(&self.from);
        let mail = mail(
            m,
            &self.from,
            &self.to,
            clock::unix_seconds(SystemTime::now()),
            &id,
        );
        self.deliver(&mail, deadline).map_err(|e| Failure {
            retry: !matches!(e, Error::Partial { .. } | Error::Unconfirmed(_)),
            msg: e.to_string(),
        })
    }
}

impl Smtp {
    fn deliver(&self, mail: &str, deadline: Instant) -> Result<(), Error> {
        let left = || deadline.saturating_duration_since(Instant::now());
        let addrs = resolve(&self.host, self.port, left()).map_err(Error::Io)?;
        let mut sock = None;
        let mut last = "connection failed";
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, left().max(Duration::from_millis(1))) {
                Ok(s) => {
                    sock = Some(s);
                    break;
                }
                Err(e) => last = crate::monitors::tcp::connect_error(&e),
            }
        }
        let sock = sock.ok_or(Error::Io(last))?;
        let mut s = Session {
            sock,
            tls: None,
            buf: Vec::new(),
            deadline,
        };
        if self.tls == TlsMode::Implicit {
            s.start_tls(&self.host, self.tls_verify)?;
        }
        s.expect(220, Step::Greeting)?;
        let mut ext = s.ehlo(&self.helo)?;
        if self.tls == TlsMode::Starttls {
            // Never on without TLS: a server (or someone in between) that
            // hides STARTTLS does not get the password.
            if !ext.starttls {
                return Err(Error::NoStarttls);
            }
            s.command(b"STARTTLS\r\n", 220, Step::Starttls)?;
            s.start_tls(&self.host, self.tls_verify)?;
            ext = s.ehlo(&self.helo)?;
        }
        if let Some((user, password)) = &self.login {
            let password = password.expose();
            if ext.plain {
                let token = base64(format!("\0{user}\0{password}").as_bytes());
                s.command(
                    format!("AUTH PLAIN {token}\r\n").as_bytes(),
                    235,
                    Step::Auth,
                )?;
            } else if ext.login {
                s.command(b"AUTH LOGIN\r\n", 334, Step::Auth)?;
                s.command(
                    format!("{}\r\n", base64(user.as_bytes())).as_bytes(),
                    334,
                    Step::Auth,
                )?;
                s.command(
                    format!("{}\r\n", base64(password.as_bytes())).as_bytes(),
                    235,
                    Step::Auth,
                )?;
            } else {
                return Err(Error::NoAuth);
            }
        }
        s.command(
            format!("MAIL FROM:<{}>\r\n", self.from).as_bytes(),
            250,
            Step::MailFrom,
        )?;
        // A rejected address (a typo) must not keep the others from
        // getting the message (RFC 5321 §3.3).
        let mut rejected = None;
        for to in &self.to {
            s.write(format!("RCPT TO:<{to}>\r\n").as_bytes())?;
            let reply = s.reply()?;
            if reply != 250 && reply != 251 {
                rejected.get_or_insert((reply, 0)).1 += 1;
            }
        }
        if let Some((code, count)) = rejected {
            if count == self.to.len() {
                return Err(Error::Reply(code, Step::RcptTo));
            }
        }
        s.command(b"DATA\r\n", 354, Step::Data)?;
        s.write(dot_stuff(mail).as_bytes())?;
        // From the final dot on, a lost answer is not a failed delivery:
        // the server may have accepted the message.
        s.write(b".\r\n")?;
        match s.expect(250, Step::Data) {
            Ok(()) => {}
            Err(Error::Io(msg)) => return Err(Error::Unconfirmed(msg)),
            Err(e) => return Err(e),
        }
        // Delivered; the goodbye does not matter.
        let _ = s.write(b"QUIT\r\n");
        match rejected {
            Some((code, count)) => Err(Error::Partial {
                code,
                rejected: count,
                total: self.to.len(),
            }),
            None => Ok(()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Greeting,
    Ehlo,
    Starttls,
    Auth,
    MailFrom,
    RcptTo,
    Data,
}

impl Step {
    fn name(self) -> &'static str {
        match self {
            Step::Greeting => "greeting",
            Step::Ehlo => "EHLO",
            Step::Starttls => "STARTTLS",
            Step::Auth => "AUTH",
            Step::MailFrom => "MAIL FROM",
            Step::RcptTo => "RCPT TO",
            Step::Data => "DATA",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Error {
    /// Connection, TLS and timeout classes.
    Io(&'static str),
    /// An unexpected reply code.
    Reply(u16, Step),
    Invalid,
    NoStarttls,
    NoAuth,
    /// Delivered, but `rejected` of `total` recipients were refused.
    Partial {
        code: u16,
        rejected: usize,
        total: usize,
    },
    /// The message was sent, but no answer to its end arrived: it may
    /// have been delivered, so it is not sent again.
    Unconfirmed(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(msg) => f.write_str(msg),
            Error::Reply(code, step) => write!(f, "SMTP {code} after {}", step.name()),
            Error::Invalid => f.write_str("SMTP: invalid reply"),
            Error::NoStarttls => f.write_str("SMTP: server offers no STARTTLS"),
            Error::NoAuth => f.write_str("SMTP: server offers no AUTH PLAIN or LOGIN"),
            Error::Partial {
                code,
                rejected,
                total,
            } => write!(
                f,
                "SMTP {code} after RCPT TO for {rejected} of {total} recipients (sent to the others)"
            ),
            Error::Unconfirmed(msg) => {
                write!(
                    f,
                    "SMTP: {msg} after the message (maybe sent; not sent again)"
                )
            }
        }
    }
}

/// What the server announced in its EHLO reply.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Extensions {
    pub starttls: bool,
    pub plain: bool,
    pub login: bool,
}

/// The extensions in the lines of an EHLO reply after the first (which
/// greets). `AUTH=PLAIN` is the old form of `AUTH PLAIN`.
pub fn extensions(lines: &[Vec<u8>]) -> Extensions {
    let mut ext = Extensions::default();
    for line in lines.iter().skip(1) {
        let text = String::from_utf8_lossy(line).to_ascii_uppercase();
        let mut words = text.split([' ', '=']);
        match words.next() {
            Some("STARTTLS") => ext.starttls = true,
            Some("AUTH") => {
                for mechanism in words {
                    ext.plain |= mechanism == "PLAIN";
                    ext.login |= mechanism == "LOGIN";
                }
            }
            _ => {}
        }
    }
    ext
}

/// A complete reply of the server.
#[derive(Debug, PartialEq, Eq)]
pub struct Reply {
    pub code: u16,
    /// The text of each line, without code and line end.
    pub lines: Vec<Vec<u8>>,
    /// Bytes of the buffer it took.
    pub used: usize,
}

/// Not an SMTP reply.
#[derive(Debug, PartialEq, Eq)]
pub struct InvalidReply;

/// One complete reply at the start of `buf`; `Ok(None)`: more data needed.
/// Every line is `NNN-text` (more follow) or `NNN text` / `NNN` (last),
/// with the same code, 200-599 (RFC 5321 §4.2).
pub fn take_reply(buf: &[u8]) -> Result<Option<Reply>, InvalidReply> {
    let mut pos = 0;
    let mut code = None;
    let mut lines = Vec::new();
    loop {
        let rest = &buf[pos..];
        let Some(end) = rest.iter().position(|&b| b == b'\n') else {
            return if rest.len() > MAX_LINE {
                Err(InvalidReply)
            } else {
                Ok(None)
            };
        };
        if end > MAX_LINE || lines.len() == MAX_LINES {
            return Err(InvalidReply);
        }
        let line = rest[..end].strip_suffix(b"\r").unwrap_or(&rest[..end]);
        pos += end + 1;
        let digits = line.get(..3).ok_or(InvalidReply)?;
        if !digits.iter().all(u8::is_ascii_digit) {
            return Err(InvalidReply);
        }
        let n = u16::from(digits[0] - b'0') * 100
            + u16::from(digits[1] - b'0') * 10
            + u16::from(digits[2] - b'0');
        if !(200..=599).contains(&n) || code.is_some_and(|c| c != n) {
            return Err(InvalidReply);
        }
        code = Some(n);
        let (last, text) = match line.get(3) {
            None => (true, &line[3..]),
            Some(b' ') => (true, &line[4..]),
            Some(b'-') => (false, &line[4..]),
            Some(_) => return Err(InvalidReply),
        };
        lines.push(text.to_vec());
        if last {
            return Ok(Some(Reply {
                code: n,
                lines,
                used: pos,
            }));
        }
    }
}

struct Session {
    sock: TcpStream,
    tls: Option<Box<ClientConnection>>,
    /// Received, not yet parsed.
    buf: Vec<u8>,
    deadline: Instant,
}

impl Session {
    fn left(&self) -> Result<Duration, Error> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err(Error::Io("timeout"))
        } else {
            Ok(left)
        }
    }

    fn start_tls(&mut self, host: &str, verify: bool) -> Result<(), Error> {
        // Anything the server sent before the handshake was not protected.
        if !self.buf.is_empty() {
            return Err(Error::Invalid);
        }
        let conn = tls::handshake(&self.sock, host, verify, self.left()?).map_err(Error::Io)?;
        self.tls = Some(Box::new(conn));
        Ok(())
    }

    fn write(&mut self, data: &[u8]) -> Result<(), Error> {
        let left = self.left()?;
        match &mut self.tls {
            Some(conn) => tls::write(conn, &self.sock, self.deadline, data).map_err(Error::Io),
            None => {
                self.sock
                    .set_write_timeout(Some(left))
                    .map_err(|_| Error::Io("connection failed"))?;
                (&self.sock)
                    .write_all(data)
                    .map_err(|e| Error::Io(io_class(&e)))
            }
        }
    }

    /// The next reply; its code and lines.
    fn read_reply(&mut self) -> Result<(u16, Vec<Vec<u8>>), Error> {
        // Parse again only when a line end arrived: a server sending one
        // byte at a time must not cost a parse of the whole buffer each.
        let mut complete = self.buf.contains(&b'\n');
        loop {
            if complete || self.buf.len() > MAX_LINE {
                if let Some(reply) = take_reply(&self.buf).map_err(|_| Error::Invalid)? {
                    self.buf.drain(..reply.used);
                    return Ok((reply.code, reply.lines));
                }
            }
            let mut chunk = [0u8; 1024];
            let left = self.left()?;
            let n = match &mut self.tls {
                Some(conn) => tls::read(conn, &self.sock, self.deadline, &mut chunk),
                None => {
                    self.sock
                        .set_read_timeout(Some(left))
                        .map_err(|_| Error::Io("connection failed"))?;
                    (&self.sock).read(&mut chunk)
                }
            }
            .map_err(|e| Error::Io(io_class(&e)))?;
            if n == 0 {
                return Err(Error::Io("connection closed"));
            }
            complete = chunk[..n].contains(&b'\n');
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }

    fn reply(&mut self) -> Result<u16, Error> {
        self.read_reply().map(|(code, _)| code)
    }

    fn expect(&mut self, code: u16, step: Step) -> Result<(), Error> {
        match self.reply()? {
            c if c == code => Ok(()),
            c => Err(Error::Reply(c, step)),
        }
    }

    fn command(&mut self, line: &[u8], code: u16, step: Step) -> Result<(), Error> {
        self.write(line)?;
        self.expect(code, step)
    }

    fn ehlo(&mut self, helo: &str) -> Result<Extensions, Error> {
        self.write(format!("EHLO {helo}\r\n").as_bytes())?;
        match self.read_reply()? {
            (250, lines) => Ok(extensions(&lines)),
            (code, _) => Err(Error::Reply(code, Step::Ehlo)),
        }
    }
}

fn io_class(e: &std::io::Error) -> &'static str {
    match e.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => "timeout",
        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe => "connection closed",
        _ => "connection failed",
    }
}

/// A random `Message-ID` in the sender's domain.
fn message_id(from: &str) -> String {
    let mut random = [0u8; 12];
    let _ = aws_lc_rs::rand::SecureRandom::fill(&aws_lc_rs::rand::SystemRandom::new(), &mut random);
    let domain = from.rsplit_once('@').map_or("localhost", |(_, d)| d);
    let hex: String = random.iter().map(|b| format!("{b:02x}")).collect();
    format!("<{hex}@{domain}>")
}

/// The message (RFC 5322): headers, and the text base64-encoded, so no
/// line is too long and no server needs 8BITMIME. Lines end in CRLF.
pub fn mail(m: &Message, from: &str, to: &[String], now: i64, id: &str) -> String {
    let date = jiff::Timestamp::from_second(now)
        .map(|t| t.strftime("%a, %d %b %Y %H:%M:%S +0000").to_string())
        .unwrap_or_default();
    let body = format!("{}\r\n", m.text());
    let encoded = base64(body.as_bytes());
    let mut out = String::with_capacity(512 + encoded.len() * 2);
    out.push_str(&format!("Date: {date}\r\n"));
    out.push_str(&format!("From: uptime-kinomi <{from}>\r\n"));
    // One address per line: 20 long ones would exceed 998 characters.
    out.push_str(&format!("To: {}\r\n", to.join(",\r\n ")));
    out.push_str(&format!("Subject: {}\r\n", subject(&m.title())));
    out.push_str(&format!("Message-ID: {id}\r\n"));
    out.push_str("MIME-Version: 1.0\r\n");
    out.push_str("Content-Type: text/plain; charset=utf-8\r\n");
    out.push_str("Content-Transfer-Encoding: base64\r\n");
    // No out-of-office replies to a notification (RFC 3834).
    out.push_str("Auto-Submitted: auto-generated\r\n\r\n");
    for chunk in encoded.as_bytes().chunks(76) {
        out.push_str(&String::from_utf8_lossy(chunk));
        out.push_str("\r\n");
    }
    out
}

/// The subject as it is if it is printable ASCII, else as RFC 2047
/// encoded words (each at most 75 characters, whole UTF-8 characters).
fn subject(title: &str) -> String {
    let title: String = title.chars().filter(|c| !c.is_control()).collect();
    if title.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        return title;
    }
    // Lines with encoded words are at most 76 characters (RFC 2047 §2):
    // 45 bytes are 60 characters of base64, plus 12 of the frame and the
    // space of a continuation line; the first line also has "Subject: ",
    // so 39 bytes (52 + 12 + 9) there.
    let mut words = Vec::new();
    let mut part = String::new();
    for c in title.chars() {
        let limit = if words.is_empty() { 39 } else { 45 };
        if part.len() + c.len_utf8() > limit {
            words.push(std::mem::take(&mut part));
        }
        part.push(c);
    }
    words.push(part);
    words
        .iter()
        .map(|w| format!("=?UTF-8?B?{}?=", base64(w.as_bytes())))
        .collect::<Vec<_>>()
        .join("\r\n ")
}

/// A line starting with `.` gets another one (RFC 5321 §4.5.2).
fn dot_stuff(mail: &str) -> String {
    let mut out = String::with_capacity(mail.len() + 16);
    for line in mail.split_inclusive("\r\n") {
        if line.starts_with('.') {
            out.push('.');
        }
        out.push_str(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Problems;
    use crate::encoding::base64_decode;
    use crate::notifiers::Kind;
    use crate::testutil::TestDir;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    fn message() -> Message {
        Message {
            kind: Kind::Down,
            monitor_id: "blog".into(),
            monitor_name: "Mein Blög".into(),
            detail: "HTTP 503".into(),
            time: 1_792_678_991,
            local_time: "2026-10-22 16:03 CEST".into(),
            down_for: None,
        }
    }

    #[test]
    fn replies() {
        assert_eq!(
            take_reply(b"220 mail.example.org ESMTP\r\n"),
            Ok(Some(Reply {
                code: 220,
                lines: vec![b"mail.example.org ESMTP".to_vec()],
                used: 28
            }))
        );
        let ehlo =
            b"250-mail.example.org\r\n250-STARTTLS\r\n250-AUTH LOGIN PLAIN\r\n250 8BITMIME\r\nrest";
        let reply = take_reply(ehlo).unwrap().unwrap();
        assert_eq!((reply.code, reply.used), (250, ehlo.len() - 4));
        assert_eq!(
            extensions(&reply.lines),
            Extensions {
                starttls: true,
                plain: true,
                login: true
            }
        );
        // The first line greets; "AUTH=LOGIN" is the old form.
        let reply = take_reply(b"250-STARTTLS\r\n250 AUTH=LOGIN\r\n")
            .unwrap()
            .unwrap();
        assert_eq!(
            extensions(&reply.lines),
            Extensions {
                starttls: false,
                plain: false,
                login: true
            }
        );
        assert_eq!(take_reply(b"250"), Ok(None));
        assert_eq!(take_reply(b"250-a\r\n"), Ok(None));
        assert_eq!(
            take_reply(b"235\n").map(|r| r.map(|r| r.code)),
            Ok(Some(235))
        );
        for bad in [
            &b"250-a\r\n251 b\r\n"[..],
            b"ab0 x\r\n",
            b"199 x\r\n",
            b"600 x\r\n",
            b"25\r\n",
            b"250x\r\n",
        ] {
            assert_eq!(
                take_reply(bad),
                Err(InvalidReply),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
        assert_eq!(take_reply(&vec![b'5'; MAX_LINE + 1]), Err(InvalidReply));
        let many = b"250-x\r\n".repeat(MAX_LINES + 1);
        assert_eq!(take_reply(&many), Err(InvalidReply));
    }

    #[test]
    fn the_message() {
        let to = vec!["a@example.org".to_string(), "b@example.org".to_string()];
        let text = mail(
            &message(),
            "kinomi@example.org",
            &to,
            1_796_385_600,
            "<1@example.org>",
        );
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("Date: Fri, 04 Dec 2026 12:00:00 +0000\r\nFrom: uptime-kinomi <kinomi@example.org>\r\nTo: a@example.org,\r\n b@example.org\r\nSubject: =?UTF-8?B?"));
        assert!(head.contains("\r\nAuto-Submitted: auto-generated"));
        assert!(text.lines().all(|l| l.len() <= 78));
        let decoded = base64_decode(&body.replace("\r\n", "")).unwrap();
        assert_eq!(
            String::from_utf8(decoded).unwrap(),
            "DOWN: Mein Blög (HTTP 503) at 2026-10-22 16:03 CEST\r\n"
        );
        assert_eq!(subject("Blog is DOWN"), "Blog is DOWN");
        // A long non-ASCII name and 20 long addresses: no header line over
        // 76 characters for the subject, none over 998 at all.
        let mut long = message();
        long.monitor_name = "Überwachung des Webshops für Kunden in Österreich".into();
        let to: Vec<String> = (0..20)
            .map(|i| format!("{}{i}@example.org", "x".repeat(60)))
            .collect();
        let text = mail(
            &long,
            "kinomi@example.org",
            &to,
            1_796_385_600,
            "<1@example.org>",
        );
        let head = text.split_once("\r\n\r\n").unwrap().0;
        assert!(head.lines().all(|l| l.len() <= 998));
        let subject_lines: Vec<&str> = head
            .split("\r\n")
            .skip_while(|l| !l.starts_with("Subject:"))
            .take_while(|l| l.starts_with("Subject:") || l.starts_with(' '))
            .collect();
        assert!(
            subject_lines.len() > 1 && subject_lines.iter().all(|l| l.len() <= 76),
            "{subject_lines:?}"
        );
        // Long non-ASCII subjects: several words, each at most 75 characters.
        let long = subject(&"ö".repeat(60));
        assert!(long.split("\r\n ").all(|w| w.len() <= 75), "{long}");
        assert_eq!(long.matches("=?UTF-8?B?").count(), 3);
        assert_eq!(dot_stuff("a\r\n.b\r\n..\r\n"), "a\r\n..b\r\n...\r\n");
        assert_ne!(message_id("x@example.org"), message_id("x@example.org"));
        assert!(message_id("x@example.org").ends_with("@example.org>"));
    }

    fn build_text(table: &str) -> (Option<Smtp>, String) {
        let dir = TestDir::new("smtp");
        let file = dir.write("n.toml", table);
        let meta = std::fs::metadata(&file).unwrap();
        let ctx = Context {
            config_dir: dir.path(),
            file_meta: &meta,
            commands: None,
        };
        let parsed: SmtpFile = match toml::from_str(table) {
            Ok(p) => p,
            Err(e) => return (None, e.to_string()),
        };
        let mut problems = Problems::default();
        let smtp = build(parsed, &ctx, &mut problems.for_file(&file));
        let all = format!("{problems:?}");
        ((!problems.has_errors()).then_some(smtp).flatten(), all)
    }

    #[test]
    fn configuration() {
        let base =
            "host = \"smtp.example.org\"\nfrom = \"k@example.org\"\nto = [\"a@example.org\"]\n";
        let (s, _) = build_text(base);
        let s = s.unwrap();
        assert_eq!(
            (s.port, s.tls, s.login.is_none()),
            (587, TlsMode::Starttls, true)
        );
        let (s, _) = build_text(&format!(
            "{base}tls = \"implicit\"\nusername = \"k\"\npassword = \"pw\"\n"
        ));
        assert_eq!(s.unwrap().port, 465);
        let (s, problems) = build_text(&format!("{base}tls = \"none\"\nhost2 = 1\n"));
        assert!(s.is_none() && problems.contains("host2"));
        for (extra, expected) in [
            ("username = \"k\"\n", "go together"),
            ("password = \"pw\"\n", "go together"),
            (
                "tls = \"none\"\nusername = \"k\"\npassword = \"pw\"\n",
                "never sent without TLS",
            ),
            ("tls = \"ssl\"\n", "unknown variant"),
        ] {
            let (s, problems) = build_text(&format!("{base}{extra}"));
            assert!(
                s.is_none() && problems.contains(expected),
                "{extra}: {problems}"
            );
        }
        for (table, expected) in [
            (
                "host = \"a b\"\nfrom = \"k@example.org\"\nto = [\"a@example.org\"]\n",
                "smtp.host",
            ),
            (
                "host = \"h\"\nfrom = \"k\"\nto = [\"a@example.org\"]\n",
                "smtp.from",
            ),
            (
                "host = \"h\"\nfrom = \"k@example.org\"\nto = []\n",
                "1 to 20",
            ),
            (
                "host = \"h\"\nfrom = \"k@example.org\"\nto = [\"a@b.org>\\r\\nBcc: x@y.org\"]\n",
                "not an e-mail",
            ),
        ] {
            let (s, problems) = build_text(table);
            assert!(
                s.is_none() && problems.contains(expected),
                "{table}: {problems}"
            );
        }
        let (s, problems) = build_text(&format!("{base}tls = \"none\"\n"));
        assert!(
            s.is_some() && problems.contains("unencrypted"),
            "{problems}"
        );
        // A local relay, delivering to local users.
        let local = "host = \"127.0.0.1\"\nport = 25\ntls = \"none\"\nfrom = \"kinomi@localhost\"\nto = [\"root@localhost\"]\n";
        let (s, problems) = build_text(local);
        assert!(
            s.is_some() && !problems.contains("unencrypted"),
            "{problems}"
        );
    }

    /// A scripted mail server: answers `EHLO` with `ehlo.0` (with TLS:
    /// `ehlo.1`), every other command with the next reply (then `500`),
    /// switches to TLS after `STARTTLS` (with `starttls`), and reports
    /// every line it received.
    fn server(
        greeting: &'static str,
        ehlo: (&'static str, &'static str),
        replies: Vec<&'static str>,
        starttls: bool,
    ) -> (u16, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut plain = Some(stream);
            // One reader for the whole TLS part: it may read ahead.
            type Tls = BufReader<rustls::StreamOwned<rustls::ServerConnection, TcpStream>>;
            let mut secure: Option<Tls> = None;
            let mut replies = replies.into_iter();
            let send = |plain: &mut Option<TcpStream>, secure: &mut Option<Tls>, text: &str| {
                match secure {
                    Some(s) => {
                        let _ = s.get_mut().write_all(text.as_bytes());
                        let _ = s.get_mut().flush();
                    }
                    None => {
                        let _ = plain.as_mut().unwrap().write_all(text.as_bytes());
                    }
                }
            };
            send(&mut plain, &mut secure, greeting);
            let mut in_data = false;
            loop {
                let mut line = String::new();
                let read = match &mut secure {
                    Some(s) => s.read_line(&mut line),
                    None => {
                        let mut reader =
                            BufReader::new(plain.as_ref().unwrap().try_clone().unwrap());
                        // One byte at a time, so nothing of a TLS handshake
                        // is buffered here.
                        let mut byte = [0u8; 1];
                        loop {
                            match reader.get_mut().read(&mut byte) {
                                Ok(1) => {
                                    line.push(byte[0] as char);
                                    if byte[0] == b'\n' {
                                        break Ok(line.len());
                                    }
                                }
                                _ => break Ok(0),
                            }
                        }
                    }
                };
                if read.unwrap_or(0) == 0 {
                    return;
                }
                let _ = tx.send(line.clone());
                if in_data {
                    if line == ".\r\n" {
                        in_data = false;
                        send(
                            &mut plain,
                            &mut secure,
                            replies.next().unwrap_or("500 unexpected\r\n"),
                        );
                    }
                    continue;
                }
                let reply = match (line.starts_with("EHLO"), secure.is_some()) {
                    (true, false) => ehlo.0,
                    (true, true) => ehlo.1,
                    (false, _) => replies.next().unwrap_or("500 unexpected\r\n"),
                };
                send(&mut plain, &mut secure, reply);
                if line.starts_with("DATA") && reply.starts_with("354") {
                    in_data = true;
                }
                if line == "STARTTLS\r\n" && starttls {
                    let conn = rustls::ServerConnection::new(tls::testing::server_config(
                        tls::testing::GENERALIZED_CERT,
                    ))
                    .unwrap();
                    secure = Some(BufReader::new(rustls::StreamOwned::new(
                        conn,
                        plain.take().unwrap(),
                    )));
                }
                if line == "QUIT\r\n" {
                    return;
                }
            }
        });
        (port, rx)
    }

    fn smtp(port: u16, tls: TlsMode, login: bool) -> Smtp {
        Smtp {
            host: "localhost".into(),
            port,
            tls,
            tls_verify: false,
            login: login.then(|| ("k@example.org".to_string(), Secret::for_tests("pw"))),
            from: "k@example.org".into(),
            to: vec!["a@example.org".into(), "b@example.org".into()],
            helo: "pi".into(),
        }
    }

    #[test]
    fn no_answer_after_the_message_is_not_retried() {
        // A server that takes the whole message and then goes silent: it
        // may have queued it, so it must not be sent twice.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut out = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            out.write_all(b"220 mail\r\n").unwrap();
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let reply: &[u8] = match line.as_str() {
                    l if l.starts_with("EHLO") => b"250 mail\r\n",
                    l if l.starts_with("DATA") => b"354 go\r\n",
                    ".\r\n" => return, // closes without an answer
                    l if l.starts_with("MAIL") || l.starts_with("RCPT") => b"250 ok\r\n",
                    _ => b"",
                };
                out.write_all(reply).unwrap();
                line.clear();
            }
        });
        let mut s = smtp(port, TlsMode::None, false);
        s.to.truncate(1);
        let failure = s
            .send(&crate::notifiers::tests::agent(), &message())
            .unwrap_err();
        assert_eq!(
            failure,
            Failure {
                msg: "SMTP: connection closed after the message (maybe sent; not sent again)"
                    .into(),
                retry: false,
            }
        );
    }

    #[test]
    fn delivers_with_starttls_and_auth_plain() {
        let (port, lines) = server(
            "220 mail ESMTP\r\n",
            // Only the extensions after STARTTLS count (before, someone in
            // between may have changed them).
            (
                "250-mail\r\n250-STARTTLS\r\n250 AUTH LOGIN\r\n",
                "250-mail\r\n250 AUTH PLAIN LOGIN\r\n",
            ),
            vec![
                "220 go ahead\r\n",
                "235 ok\r\n",
                "250 ok\r\n",
                "250 ok\r\n",
                "251 ok\r\n",
                "354 go\r\n",
                "250 queued\r\n",
            ],
            true,
        );
        let sent =
            smtp(port, TlsMode::Starttls, true).send(&crate::notifiers::tests::agent(), &message());
        assert_eq!(sent, Ok(()));
        // Until the server thread ends (after QUIT, or when the client closed).
        let all: Vec<String> = lines.iter().collect();
        let commands: Vec<&str> = all
            .iter()
            .map(|l| l.split(' ').next().unwrap_or("").trim_end())
            .collect();
        assert_eq!(&commands[..5], ["EHLO", "STARTTLS", "EHLO", "AUTH", "MAIL"]);
        assert_eq!(
            all[3],
            format!("AUTH PLAIN {}\r\n", base64(b"\0k@example.org\0pw"))
        );
        assert!(all.contains(&"RCPT TO:<b@example.org>\r\n".to_string()));
        assert!(all.iter().any(|l| l.starts_with("Subject: =?UTF-8?B?")));
        assert_eq!(all.last().unwrap(), "QUIT\r\n");
    }

    #[test]
    fn refuses_without_starttls_and_reports_codes() {
        // No STARTTLS offered: nothing is sent, in particular no password.
        let (port, lines) = server(
            "220 mail\r\n",
            ("250-mail\r\n250 AUTH PLAIN\r\n", ""),
            vec![],
            false,
        );
        let sent =
            smtp(port, TlsMode::Starttls, true).send(&crate::notifiers::tests::agent(), &message());
        assert_eq!(sent, Err("SMTP: server offers no STARTTLS".into()));
        // Until the server thread ends (after QUIT, or when the client closed).
        let all: Vec<String> = lines.iter().collect();
        assert!(all.iter().all(|l| !l.starts_with("AUTH")), "{all:?}");

        // Without TLS (a local relay): every recipient refused.
        let (port, _) = server(
            "220 mail\r\n",
            ("250 mail\r\n", ""),
            vec!["250 ok\r\n", "550 no such user\r\n", "550 no such user\r\n"],
            false,
        );
        let sent =
            smtp(port, TlsMode::None, false).send(&crate::notifiers::tests::agent(), &message());
        assert_eq!(sent, Err("SMTP 550 after RCPT TO".into()));

        // One refused: the other still gets it, and it is not sent again.
        let (port, lines) = server(
            "220 mail\r\n",
            ("250 mail\r\n", ""),
            vec![
                "250 ok\r\n",
                "550 no such user\r\n",
                "250 ok\r\n",
                "354 go\r\n",
                "250 queued\r\n",
            ],
            false,
        );
        let sent =
            smtp(port, TlsMode::None, false).send(&crate::notifiers::tests::agent(), &message());
        assert_eq!(
            sent,
            Err(Failure {
                msg: "SMTP 550 after RCPT TO for 1 of 2 recipients (sent to the others)".into(),
                retry: false
            })
        );
        let all: Vec<String> = lines.iter().collect();
        assert!(all.contains(&".\r\n".to_string()), "delivered: {all:?}");

        let (port, _) = server("554 go away\r\n", ("250 mail\r\n", ""), vec![], false);
        let sent =
            smtp(port, TlsMode::None, false).send(&crate::notifiers::tests::agent(), &message());
        assert_eq!(sent, Err("SMTP 554 after greeting".into()));
    }

    #[test]
    fn auth_login_and_implicit_tls() {
        // AUTH LOGIN when PLAIN is not offered.
        let (port, lines) = server(
            "220 mail\r\n",
            (
                "250-mail\r\n250-STARTTLS\r\n250 AUTH LOGIN\r\n",
                "250-mail\r\n250 AUTH LOGIN\r\n",
            ),
            vec![
                "220 go\r\n",
                "334 VXNlcm5hbWU6\r\n",
                "334 UGFzc3dvcmQ6\r\n",
                "535 wrong\r\n",
            ],
            true,
        );
        let sent =
            smtp(port, TlsMode::Starttls, true).send(&crate::notifiers::tests::agent(), &message());
        assert_eq!(sent, Err("SMTP 535 after AUTH".into()));
        // Until the server thread ends (after QUIT, or when the client closed).
        let all: Vec<String> = lines.iter().collect();
        assert!(all.contains(&format!("{}\r\n", base64(b"pw"))), "{all:?}");

        // Port 465: TLS from the first byte; the test server's greeting is
        // not an SMTP reply, which the client must notice.
        let port = tls::testing::server(tls::testing::GENERALIZED_CERT, b"hello\r\n", 1);
        let sent = smtp(port, TlsMode::Implicit, false)
            .send(&crate::notifiers::tests::agent(), &message());
        assert_eq!(sent, Err("SMTP: invalid reply".into()));

        // Plain text after the "go ahead" would be taken as protected.
        let (port, _) = server(
            "220 mail\r\n",
            ("250-mail\r\n250 STARTTLS\r\n", ""),
            vec!["220 go ahead\r\n250 injected\r\n"],
            true,
        );
        let sent =
            smtp(port, TlsMode::Starttls, true).send(&crate::notifiers::tests::agent(), &message());
        assert_eq!(sent, Err("SMTP: invalid reply".into()));

        // The certificate is verified (the test server's is self-signed).
        let (port, _) = server(
            "220 mail\r\n",
            ("250-mail\r\n250 STARTTLS\r\n", ""),
            vec!["220 go ahead\r\n"],
            true,
        );
        let mut verifying = smtp(port, TlsMode::Starttls, false);
        verifying.tls_verify = true;
        let sent = verifying.send(&crate::notifiers::tests::agent(), &message());
        assert_eq!(sent, Err("TLS certificate from unknown issuer".into()));

        // Nobody listening.
        let closed = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let sent =
            smtp(closed, TlsMode::None, false).send(&crate::notifiers::tests::agent(), &message());
        assert_eq!(sent, Err("connection refused".into()));
    }
}
