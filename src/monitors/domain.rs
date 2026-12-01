//! `domain` monitors: when the registration of a domain expires, from the
//! registry's RDAP service (SPEC.md §4.9).
//!
//! RDAP (RFC 9083) answers in JSON. Only kinomi's own summary of the answer
//! is reported (the date, a status class), never text from it.

use std::io::Read;
use std::time::{Duration, Instant, SystemTime};

use serde::Deserialize;

use super::http::error_message;
use super::json::{self, Found};
use super::{Check, CheckResult, Status, is_valid_host};
use crate::clock;
use crate::config::FileProblems;
use crate::config::duration::Dur;

/// Without `interval` in the monitor file (`[defaults]` does not apply):
/// registration dates change rarely, and registries limit queries.
pub const DEFAULT_INTERVAL: Dur = Dur::secs(12 * 3600);
pub const MIN_INTERVAL: Dur = Dur::secs(3600);

/// RDAP answers are a few KiB; some list many contacts and notices.
const MAX_BODY: u64 = 256 * 1024;
const MAX_REDIRECTS: u32 = 3;
/// Entries of `events` and `status` that are looked at.
const MAX_ENTRIES: usize = 32;

/// Top-level domain -> RDAP base URL, from IANA's bootstrap file
/// (`contrib/release/update-rdap.py` regenerates it before a release).
const SERVERS: &str = include_str!("../../assets/rdap-servers.txt");

/// EPP status values (RFC 8056) that mean the domain is about to be lost
/// or no longer resolves.
const BAD_STATUS: &[&str] = &[
    "redemption period",
    "pending delete",
    "client hold",
    "server hold",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DomainFile {
    name: String,
    expiry_warn: Option<Dur>,
    expiry_fail: Option<Dur>,
    server: Option<String>,
}

pub struct DomainCheck {
    name: String,
    /// `{server}domain/{name}`
    url: String,
    warn: Duration,
    fail: Duration,
    agent: ureq::Agent,
}

pub fn build(file: DomainFile, timeout: Duration, p: &mut FileProblems) -> Option<DomainCheck> {
    let name = file.name.trim().trim_end_matches('.').to_ascii_lowercase();
    if !is_valid_host(&name) || name.parse::<std::net::IpAddr>().is_ok() || !name.contains('.') {
        p.error(
            "domain.name must be a registered domain like example.org \
             (international names in their xn-- form)",
        );
        return None;
    }
    let server = match file.server {
        Some(server) => {
            let valid = (server.starts_with("https://") || server.starts_with("http://"))
                && server.len() <= 2048
                && ureq::http::Uri::try_from(server.as_str()).is_ok();
            if !valid {
                p.error("domain.server must be an http:// or https:// URL");
                return None;
            }
            if server.ends_with('/') {
                server
            } else {
                format!("{server}/")
            }
        }
        None => match lookup(&name) {
            Some(server) => server.to_string(),
            None => {
                let tld = name.rsplit('.').next().unwrap_or_default();
                p.error(format!(
                    "domain: no RDAP server is known for .{tld} (check the name; some \
                     registries publish none, e.g. .de); set domain.server if it has one"
                ));
                return None;
            }
        },
    };
    let agent = ureq::Agent::config_builder()
        .max_redirects(MAX_REDIRECTS)
        // A redirect must not leave https.
        .https_only(server.starts_with("https://"))
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .user_agent(format!("uptime-kinomi/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent();
    Some(DomainCheck {
        url: format!("{server}domain/{name}"),
        name,
        warn: file.expiry_warn.unwrap_or(Dur::secs(30 * 86400)).0,
        fail: file.expiry_fail.unwrap_or(Dur::secs(7 * 86400)).0,
        agent,
    })
}

/// The RDAP base URL for `name`: the longest matching suffix in the list
/// (entries may have more than one label, RFC 9224).
pub fn lookup(name: &str) -> Option<&'static str> {
    let mut suffix = name;
    loop {
        if let Some(url) = SERVERS
            .lines()
            .filter(|l| !l.starts_with('#'))
            .find_map(|l| l.strip_prefix(suffix)?.strip_prefix(' '))
        {
            return Some(url);
        }
        suffix = suffix.split_once('.')?.1;
    }
}

impl Check for DomainCheck {
    fn check(&self) -> CheckResult {
        let start = Instant::now();
        let response = self
            .agent
            .get(&self.url)
            .header("Accept", "application/rdap+json")
            // Never ask for compressed bodies (no decompression bombs).
            .header("Accept-Encoding", "identity")
            .call();
        let mut response = match response {
            Ok(r) => r,
            Err(e) => {
                let msg = match e {
                    ureq::Error::TooManyRedirects => "RDAP: too many redirects".into(),
                    ureq::Error::RequireHttpsOnly(_) => "RDAP: redirect to http".into(),
                    e => error_message(&e),
                };
                return CheckResult::fail(Some(start.elapsed()), msg);
            }
        };
        match response.status().as_u16() {
            200 => {}
            404 => return CheckResult::fail(Some(start.elapsed()), "domain not found"),
            status => return CheckResult::fail(Some(start.elapsed()), format!("RDAP {status}")),
        }
        let mut body = Vec::new();
        // One byte more than allowed tells an answer that is too long.
        let read = response
            .body_mut()
            .as_reader()
            .take(MAX_BODY + 1)
            .read_to_end(&mut body);
        let latency = start.elapsed();
        if read.is_err() {
            return CheckResult::fail(Some(latency), "RDAP: read failed");
        }
        if body.len() as u64 > MAX_BODY {
            return CheckResult::fail(Some(latency), "RDAP: answer too large");
        }
        let now = clock::unix_seconds(SystemTime::now());
        let (status, msg) = evaluate(&body, now, self.warn, self.fail);
        CheckResult {
            status,
            latency: Some(latency),
            msg,
            cert_expires: None,
        }
    }

    fn target(&self) -> String {
        self.name.clone()
    }
}

/// The result for an RDAP domain answer at `now` (Unix seconds).
pub fn evaluate(body: &[u8], now: i64, warn: Duration, fail: Duration) -> (Status, String) {
    let invalid = || (Status::Fail, "RDAP: invalid answer".to_string());
    let at = |path: &str| match json::parse_path(path) {
        Ok(path) => json::find(body, &path),
        Err(_) => Ok(None),
    };
    let mut expires = None;
    for i in 0..MAX_ENTRIES {
        match at(&format!("events.{i}.eventAction")) {
            Err(_) => return invalid(),
            Ok(None) => break,
            Ok(Some(Found::Str(action))) if action == "expiration" => {
                match at(&format!("events.{i}.eventDate")) {
                    Ok(Some(Found::Str(date))) => expires = json::timestamp(&date),
                    _ => return invalid(),
                }
                if expires.is_none() {
                    return invalid();
                }
                break;
            }
            Ok(Some(_)) => {}
        }
    }
    for i in 0..MAX_ENTRIES {
        match at(&format!("status.{i}")) {
            Err(_) => return invalid(),
            Ok(None) => break,
            Ok(Some(Found::Str(s))) => {
                let s = s.to_ascii_lowercase();
                if let Some(bad) = BAD_STATUS.iter().find(|b| **b == s) {
                    return (Status::Fail, format!("status: {bad}"));
                }
            }
            Ok(Some(_)) => {}
        }
    }
    let Some(expires) = expires else {
        return (Status::Fail, "no expiry date".into());
    };
    let date = clock::format_date(clock::from_unix(expires));
    let left = expires - now;
    if left <= 0 {
        return (Status::Fail, format!("expired {date}"));
    }
    let days = left / 86400;
    let soon = match days {
        0 => format!("expires {date}, within a day"),
        1 => format!("expires {date}, in 1 day"),
        d => format!("expires {date}, in {d} days"),
    };
    let within = |d: Duration| !d.is_zero() && u64::try_from(left).is_ok_and(|l| l <= d.as_secs());
    if within(fail) {
        (Status::Fail, soon)
    } else if within(warn) {
        (Status::Warn, soon)
    } else {
        (Status::Up, format!("expires {date}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Problems;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    const DAY: i64 = 86400;
    /// 2026-11-29T00:00:00Z
    const NOW: i64 = 1_795_910_400;

    fn answer(events: &str, status: &str) -> String {
        format!(
            r#"{{"objectClassName": "domain", "ldhName": "example.org",
                "status": [{status}],
                "events": [{events}],
                "notices": [{{"title": "Terms of Use", "description": ["<b>x</b>"]}}]}}"#
        )
    }

    fn eval(body: &str) -> (Status, String) {
        let month = Duration::from_secs(30 * 86400);
        let week = Duration::from_secs(7 * 86400);
        evaluate(body.as_bytes(), NOW, month, week)
    }

    #[test]
    fn expiry_dates() {
        let registered = r#"{"eventAction": "registration", "eventDate": "2001-03-01T12:00:00Z"}"#;
        let expiry = |t: i64| {
            let date = jiff::Timestamp::from_second(t).unwrap();
            format!(r#"{registered}, {{"eventAction": "expiration", "eventDate": "{date}"}}"#)
        };
        let ok = eval(&answer(&expiry(NOW + 100 * DAY), r#""active""#));
        assert_eq!(ok, (Status::Up, "expires 2027-03-09".into()));
        let warn = eval(&answer(&expiry(NOW + 20 * DAY + 5), ""));
        assert_eq!(
            warn,
            (Status::Warn, "expires 2026-12-19, in 20 days".into())
        );
        let fail = eval(&answer(&expiry(NOW + DAY + 5), ""));
        assert_eq!(fail, (Status::Fail, "expires 2026-11-30, in 1 day".into()));
        let today = eval(&answer(&expiry(NOW + 3600), ""));
        assert_eq!(
            today,
            (Status::Fail, "expires 2026-11-29, within a day".into())
        );
        let gone = eval(&answer(&expiry(NOW - DAY), ""));
        assert_eq!(gone, (Status::Fail, "expired 2026-11-28".into()));
        // Fractions and offsets (RFC 3339) are fine.
        let frac = r#"{"eventAction": "expiration", "eventDate": "2027-03-09T23:30:00.000-01:00"}"#;
        assert_eq!(eval(&answer(frac, "")).1, "expires 2027-03-10");
        // Off: only an expired domain fails.
        let off = evaluate(
            answer(&expiry(NOW + 3600), "").as_bytes(),
            NOW,
            Duration::ZERO,
            Duration::ZERO,
        );
        assert_eq!(off.0, Status::Up);
    }

    #[test]
    fn status_and_broken_answers() {
        let later = r#"{"eventAction": "expiration", "eventDate": "2030-01-01T00:00:00Z"}"#;
        let held = eval(&answer(later, r#""active", "client hold""#));
        assert_eq!(held, (Status::Fail, "status: client hold".into()));
        let deleting = eval(&answer(later, r#""Pending Delete""#));
        assert_eq!(deleting.1, "status: pending delete");
        // Statuses that are not a problem.
        let locked = eval(&answer(later, r#""client transfer prohibited""#));
        assert_eq!(locked.0, Status::Up);
        assert_eq!(
            eval(&answer(
                r#"{"eventAction": "registration", "eventDate": "2001-01-01T00:00:00Z"}"#,
                ""
            )),
            (Status::Fail, "no expiry date".into())
        );
        for broken in [
            "not json",
            "",
            r#"{"events": [{"eventAction": "expiration", "eventDate": "soon"}]}"#,
            r#"{"events": [{"eventAction": "expiration", "eventDate": 1893456000}]}"#,
            r#"{"events": [{"eventAction": "expiration"}]}"#,
            r#"{"events": [{"eventAction": "expiration", "eventDate": "2030-01-01T00:00:00Z"}"#,
        ] {
            assert_eq!(
                eval(broken),
                (Status::Fail, "RDAP: invalid answer".into()),
                "{broken}"
            );
        }
        // Received text is never part of the message.
        assert!(!eval(&answer(later, r#""<script>""#)).1.contains('<'));
    }

    #[test]
    fn servers_from_the_list() {
        assert_eq!(
            lookup("example.com"),
            Some("https://rdap.verisign.com/com/v1/")
        );
        assert_eq!(
            lookup("shop.example.com"),
            Some("https://rdap.verisign.com/com/v1/")
        );
        assert_eq!(lookup("example.de"), None);
        assert_eq!(lookup("com"), Some("https://rdap.verisign.com/com/v1/"));
        // Not a prefix match: "co" is not "com".
        assert_eq!(lookup("example.notatld"), None);
        for line in SERVERS.lines().filter(|l| !l.starts_with('#')) {
            let (tld, url) = line.split_once(' ').unwrap();
            assert!(
                !tld.is_empty() && url.starts_with("https://") && url.ends_with('/'),
                "{line}"
            );
        }
    }

    fn build_text(table: &str) -> Result<DomainCheck, String> {
        let file: DomainFile = toml::from_str(table).map_err(|e| e.to_string())?;
        let mut problems = Problems::default();
        let check = build(
            file,
            Duration::from_secs(2),
            &mut problems.for_file(std::path::Path::new("m.toml")),
        );
        if problems.has_errors() {
            return Err(format!("{problems:?}"));
        }
        check.ok_or_else(|| "no check".into())
    }

    #[test]
    fn configuration() {
        let c = build_text("name = \"Example.ORG.\"").unwrap();
        assert_eq!(
            c.url,
            "https://rdap.publicinterestregistry.org/rdap/domain/example.org"
        );
        assert_eq!(c.target(), "example.org");
        assert_eq!(c.warn, Duration::from_secs(30 * 86400));
        let c = build_text("name = \"example.de\"\nserver = \"https://rdap.example\"").unwrap();
        assert_eq!(c.url, "https://rdap.example/domain/example.de");
        for (table, expected) in [
            ("name = \"example.de\"", "no RDAP server is known for .de"),
            ("name = \"localhost\"", "registered domain"),
            ("name = \"192.0.2.1\"", "registered domain"),
            ("name = \"exa mple.org\"", "registered domain"),
            ("name = \"bücher.de\"", "registered domain"),
            ("name = \"a.org\"\nserver = \"ftp://x/\"", "domain.server"),
            ("name = \"a.org\"\nbogus = 1", "bogus"),
        ] {
            let err = build_text(table).err().unwrap_or_default();
            assert!(err.contains(expected), "{table}: {err}");
        }
    }

    /// A one-shot HTTP server; reports the request line.
    fn server(response: String) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                request.push_str(&line);
                line.clear();
            }
            let _ = tx.send(request);
            let _ = stream.write_all(response.as_bytes());
        });
        (format!("http://{addr}/rdap"), rx)
    }

    fn response(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/rdap+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn queries_the_server() {
        let body = answer(
            r#"{"eventAction": "expiration", "eventDate": "2099-01-01T00:00:00Z"}"#,
            "",
        );
        let (base, request) = server(response("200 OK", &body));
        let check = build_text(&format!("name = \"example.org\"\nserver = \"{base}\"")).unwrap();
        let result = check.check();
        assert_eq!(result.status, Status::Up);
        assert_eq!(result.msg, "expires 2099-01-01");
        assert!(result.latency.is_some());
        let request = request.recv().unwrap();
        assert!(
            request.starts_with("GET /rdap/domain/example.org HTTP/1.1"),
            "{request}"
        );
        assert!(
            request
                .to_ascii_lowercase()
                .contains("accept: application/rdap+json")
        );

        let (base, _) = server(response("404 Not Found", ""));
        let check = build_text(&format!("name = \"example.org\"\nserver = \"{base}\"")).unwrap();
        assert_eq!(check.check().msg, "domain not found");
        let (base, _) = server(response("429 Too Many Requests", ""));
        let check = build_text(&format!("name = \"example.org\"\nserver = \"{base}\"")).unwrap();
        assert_eq!(check.check().msg, "RDAP 429");
        // A server that keeps redirecting.
        let loop_to = |base: &str| {
            response("302 Found", "").replace(
                "\r\n\r\n",
                &format!("\r\nLocation: {base}/domain/example.org\r\n\r\n"),
            )
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let redirect = loop_to(&base);
        thread::spawn(move || {
            for stream in listener.incoming().take(5) {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                    line.clear();
                }
                let _ = stream.write_all(redirect.as_bytes());
            }
        });
        let check = build_text(&format!("name = \"example.org\"\nserver = \"{base}\"")).unwrap();
        assert_eq!(check.check().msg, "RDAP: too many redirects");
    }
}
