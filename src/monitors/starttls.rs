//! STARTTLS for `tcp` monitors (SPEC.md §4.4): the plain-text part of
//! SMTP, IMAP and POP3 up to the point where the TLS handshake starts.
//!
//! Every read has the check's deadline, every line and reply a size limit.
//! The server's text is only compared, never reported: messages are
//! kinomi's own (`STARTTLS not offered`).

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Instant;

use serde::Deserialize;

use crate::notifiers::smtp::{extensions, take_reply};

/// A line of IMAP or POP3 (SMTP replies: see `take_reply`).
const MAX_LINE: usize = 2048;
/// Untagged IMAP lines before the answer to `STARTTLS`.
const MAX_LINES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Smtp,
    Imap,
    Pop3,
}

impl Protocol {
    /// Ends the session politely after the handshake (best effort).
    pub fn goodbye(self) -> &'static [u8] {
        match self {
            Protocol::Smtp | Protocol::Pop3 => b"QUIT\r\n",
            Protocol::Imap => b"a2 LOGOUT\r\n",
        }
    }
}

struct Plain<'a> {
    sock: &'a TcpStream,
    /// Received, not yet used.
    buf: Vec<u8>,
    deadline: Instant,
}

impl Plain<'_> {
    fn fill(&mut self) -> Result<(), &'static str> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("timeout");
        }
        self.sock
            .set_read_timeout(Some(left))
            .map_err(|_| "connection failed")?;
        let mut chunk = [0u8; 1024];
        match (&mut &*self.sock).read(&mut chunk) {
            Ok(0) => Err("connection closed"),
            Ok(n) => {
                self.buf.extend_from_slice(&chunk[..n]);
                Ok(())
            }
            Err(e) if super::tcp::is_timeout(&e) => Err("timeout"),
            Err(_) => Err("connection closed"),
        }
    }

    fn send(&self, data: &[u8]) -> Result<(), &'static str> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("timeout");
        }
        self.sock
            .set_write_timeout(Some(left))
            .map_err(|_| "connection failed")?;
        (&mut &*self.sock)
            .write_all(data)
            .map_err(|_| "connection closed")
    }

    /// One line without its line end.
    fn line(&mut self) -> Result<Vec<u8>, &'static str> {
        loop {
            if let Some(end) = self.buf.iter().position(|&b| b == b'\n') {
                if end > MAX_LINE {
                    return Err("invalid reply");
                }
                let mut line: Vec<u8> = self.buf.drain(..=end).collect();
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Ok(line);
            }
            if self.buf.len() > MAX_LINE {
                return Err("invalid reply");
            }
            self.fill()?;
        }
    }

    /// One SMTP reply: its code, and its first line as the server sent it.
    fn smtp_reply(&mut self) -> Result<(u16, Vec<Vec<u8>>), &'static str> {
        loop {
            if let Some(reply) = take_reply(&self.buf).map_err(|_| "invalid reply")? {
                self.buf.drain(..reply.used);
                return Ok((reply.code, reply.lines));
            }
            self.fill()?;
        }
    }
}

fn starts_with_ignore_case(line: &[u8], prefix: &[u8]) -> bool {
    line.len() >= prefix.len() && line[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// The plain-text part of `protocol` on a connected socket, until the
/// server is ready for the TLS handshake. Returns the first line of the
/// greeting (for `expected_banner`).
pub fn negotiate(
    sock: &TcpStream,
    protocol: Protocol,
    helo: &str,
    deadline: Instant,
) -> Result<Vec<u8>, &'static str> {
    let mut s = Plain {
        sock,
        buf: Vec::new(),
        deadline,
    };
    let greeting = match protocol {
        Protocol::Smtp => {
            let (code, lines) = s.smtp_reply()?;
            if code != 220 {
                return Err("unexpected greeting");
            }
            let mut first = format!("{code} ").into_bytes();
            first.extend_from_slice(lines.first().map_or(&[][..], |l| &l[..]));
            s.send(format!("EHLO {helo}\r\n").as_bytes())?;
            let (code, lines) = s.smtp_reply()?;
            if code != 250 {
                return Err("EHLO refused");
            }
            if !extensions(&lines).starttls {
                return Err("STARTTLS not offered");
            }
            s.send(b"STARTTLS\r\n")?;
            if s.smtp_reply()?.0 != 220 {
                return Err("STARTTLS refused");
            }
            first
        }
        Protocol::Imap => {
            let first = s.line()?;
            if !starts_with_ignore_case(&first, b"* OK") {
                return Err("unexpected greeting");
            }
            s.send(b"a1 STARTTLS\r\n")?;
            let mut answer = None;
            for _ in 0..MAX_LINES {
                let line = s.line()?;
                if starts_with_ignore_case(&line, b"a1 ") {
                    answer = Some(line);
                    break;
                }
                if !line.starts_with(b"* ") {
                    return Err("invalid reply");
                }
            }
            match answer {
                Some(line) if starts_with_ignore_case(&line, b"a1 OK") => first,
                Some(_) => return Err("STARTTLS refused"),
                None => return Err("invalid reply"),
            }
        }
        Protocol::Pop3 => {
            let first = s.line()?;
            if !first.starts_with(b"+OK") {
                return Err("unexpected greeting");
            }
            s.send(b"STLS\r\n")?;
            let answer = s.line()?;
            if answer.starts_with(b"-ERR") {
                return Err("STARTTLS refused");
            }
            if !answer.starts_with(b"+OK") {
                return Err("invalid reply");
            }
            first
        }
    };
    // Anything sent before the handshake would be taken as protected
    // later: plain-text injection (CVE-2011-0411 and relatives).
    if !s.buf.is_empty() {
        return Err("invalid reply");
    }
    Ok(greeting)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    /// A server that sends `greeting`, then answers each line it gets with
    /// the next of `replies`.
    fn server(greeting: &'static str, replies: Vec<&'static str>) -> TcpStream {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(greeting.as_bytes()).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            for reply in replies {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let _ = stream.write_all(reply.as_bytes());
            }
            thread::sleep(Duration::from_millis(300));
        });
        TcpStream::connect(addr).unwrap()
    }

    fn run(
        protocol: Protocol,
        greeting: &'static str,
        replies: Vec<&'static str>,
    ) -> Result<String, &'static str> {
        let sock = server(greeting, replies);
        let deadline = Instant::now() + Duration::from_secs(2);
        negotiate(&sock, protocol, "pi", deadline).map(|g| String::from_utf8(g).unwrap())
    }

    #[test]
    fn smtp() {
        let ehlo = "250-mail\r\n250-PIPELINING\r\n250 STARTTLS\r\n";
        assert_eq!(
            run(
                Protocol::Smtp,
                "220-mail ESMTP\r\n220 welcome\r\n",
                vec![ehlo, "220 go ahead\r\n"]
            ),
            Ok("220 mail ESMTP".into())
        );
        assert_eq!(
            run(Protocol::Smtp, "220 mail\r\n", vec!["250 mail\r\n"]),
            Err("STARTTLS not offered")
        );
        assert_eq!(
            run(
                Protocol::Smtp,
                "220 mail\r\n",
                vec![ehlo, "454 TLS not available\r\n"]
            ),
            Err("STARTTLS refused")
        );
        assert_eq!(
            run(Protocol::Smtp, "554 go away\r\n", vec![]),
            Err("unexpected greeting")
        );
        assert_eq!(
            run(Protocol::Smtp, "220 mail\r\n", vec!["502 what\r\n"]),
            Err("EHLO refused")
        );
        // Plain text after the "go ahead" would be injected into TLS.
        assert_eq!(
            run(
                Protocol::Smtp,
                "220 mail\r\n",
                vec![ehlo, "220 go ahead\r\n250 injected\r\n"]
            ),
            Err("invalid reply")
        );
    }

    #[test]
    fn imap_and_pop3() {
        assert_eq!(
            run(
                Protocol::Imap,
                "* OK [CAPABILITY IMAP4rev1 STARTTLS] ready\r\n",
                vec!["* NOTE something\r\na1 OK Begin TLS negotiation now\r\n"]
            ),
            Ok("* OK [CAPABILITY IMAP4rev1 STARTTLS] ready".into())
        );
        assert_eq!(
            run(
                Protocol::Imap,
                "* OK ready\r\n",
                vec!["a1 BAD unknown command\r\n"]
            ),
            Err("STARTTLS refused")
        );
        assert_eq!(
            run(Protocol::Imap, "* BYE busy\r\n", vec![]),
            Err("unexpected greeting")
        );
        assert_eq!(
            run(
                Protocol::Pop3,
                "+OK POP3 ready\r\n",
                vec!["+OK Begin TLS\r\n"]
            ),
            Ok("+OK POP3 ready".into())
        );
        assert_eq!(
            run(Protocol::Pop3, "+OK ready\r\n", vec!["-ERR no\r\n"]),
            Err("STARTTLS refused")
        );
        // A server that says nothing: the deadline.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let sock = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let deadline = Instant::now() + Duration::from_millis(200);
        assert_eq!(
            negotiate(&sock, Protocol::Pop3, "pi", deadline),
            Err("timeout")
        );
        drop(listener);
    }
}
