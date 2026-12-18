//! Notifications: one file per notifier type (SPEC.md §5).
//!
//! A notifier file has the common keys at the top level and one table named
//! after its type (`[ntfy]`, `[telegram]`, ...). To add a type: create
//! `<type>.rs` with a `<Type>File` config struct and an implementation of
//! [`Target`], then add it to [`Type`], [`NotifierFile`] and [`build_target`].
//!
//! Messages are written by kinomi only: the monitor's name (from the
//! configuration) and kinomi's own check summary, never data received from a
//! monitored target.

pub mod command;
pub mod gotify;
pub mod matrix;
pub mod ntfy;
pub mod signal;
pub mod smtp;
pub mod telegram;
pub mod webhook;

use std::collections::VecDeque;
use std::fs::Metadata;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, SystemTime};

use serde::Deserialize;

use crate::clock;
use crate::config::FileProblems;
use crate::config::secret::{self, Secret, is_world_readable};
use crate::encoding::json_string;
use crate::render::html::human_duration;
use crate::scheduler::Event;

/// Attempts per message, and the pause before each retry.
const RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(5), Duration::from_secs(30)];
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Down,
    Up,
    Warn,
    Reminder,
    /// kinomi was not running (SPEC.md §10.7).
    Gap,
}

impl Kind {
    pub const ALL: [Kind; 5] = [Kind::Down, Kind::Up, Kind::Warn, Kind::Reminder, Kind::Gap];

    pub fn name(self) -> &'static str {
        match self {
            Kind::Down => "down",
            Kind::Up => "up",
            Kind::Warn => "warn",
            Kind::Reminder => "reminder",
            Kind::Gap => "gap",
        }
    }
}

/// One notification, independent of the channel it is sent through.
#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub kind: Kind,
    pub monitor_id: String,
    pub monitor_name: String,
    /// kinomi's summary of the check, e.g. "HTTP 503".
    pub detail: String,
    pub time: i64,
    /// Formatted in the configured time zone.
    pub local_time: String,
    /// For `Up`: how long it was down. For `Reminder`: how long it is down.
    /// For `Gap`: how long kinomi was not running.
    pub down_for: Option<i64>,
}

impl Message {
    pub fn title(&self) -> String {
        let what = match self.kind {
            Kind::Down => "is DOWN",
            Kind::Up => "is UP again",
            Kind::Warn => "has a warning",
            Kind::Reminder => "is still DOWN",
            Kind::Gap => "was not running",
        };
        format!("{} {what}", self.monitor_name)
    }

    /// One line, e.g. `DOWN: My blog (HTTP 503) at 2026-10-22 16:03 CEST`.
    pub fn text(&self) -> String {
        if self.kind == Kind::Gap {
            // e.g. `GAP: kinomi on pi was not running for 2 h 28 min (power
            // loss or crash) until 2026-12-04 05:40 CET`
            return format!(
                "GAP: {} was not running for {} ({}) until {}",
                self.monitor_name,
                crate::gap::duration(self.down_for.unwrap_or(0)),
                self.detail,
                self.local_time
            );
        }
        let label = match self.kind {
            Kind::Down => "DOWN",
            Kind::Up => "UP",
            Kind::Warn => "WARN",
            Kind::Reminder => "STILL DOWN",
            Kind::Gap => "GAP",
        };
        let duration = match (self.kind, self.down_for) {
            (Kind::Up, Some(d)) => format!(" after {} down", human_duration(d)),
            (Kind::Reminder, Some(d)) => format!(" for {}", human_duration(d)),
            _ => String::new(),
        };
        format!(
            "{label}: {} ({}){duration} at {}",
            self.monitor_name, self.detail, self.local_time
        )
    }

    pub fn utc_time(&self) -> String {
        clock::format_rfc3339(clock::from_unix(self.time))
    }
}

/// One notifier type.
pub trait Target: Send + Sync {
    /// Send one message. Errors are coarse classes, never remote content.
    fn send(&self, agent: &ureq::Agent, message: &Message) -> Result<(), Failure>;
}

/// Why a message was not (completely) sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub msg: String,
    /// Another attempt may help. Not after a partial or unconfirmed
    /// delivery (the recipients who got it would get it again), nor after
    /// an HTTP client error that stays the same (SPEC.md §5.1).
    pub retry: bool,
}

impl From<String> for Failure {
    fn from(msg: String) -> Self {
        Failure { msg, retry: true }
    }
}

impl From<&str> for Failure {
    fn from(msg: &str) -> Self {
        Failure::from(msg.to_string())
    }
}

pub struct Notifier {
    pub id: String,
    pub kind: Type,
    pub events: Vec<Kind>,
    pub target: Box<dyn Target>,
}

impl std::fmt::Debug for Notifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Notifier")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Type {
    Webhook,
    Ntfy,
    Gotify,
    Telegram,
    Smtp,
    Command,
    Matrix,
    Signal,
}

impl Type {
    pub fn name(self) -> &'static str {
        match self {
            Type::Webhook => "webhook",
            Type::Ntfy => "ntfy",
            Type::Gotify => "gotify",
            Type::Telegram => "telegram",
            Type::Smtp => "smtp",
            Type::Command => "command",
            Type::Matrix => "matrix",
            Type::Signal => "signal",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NotifierFile {
    config_version: u32,
    #[serde(rename = "type")]
    kind: Type,
    events: Option<Vec<Kind>>,
    webhook: Option<webhook::WebhookFile>,
    ntfy: Option<ntfy::NtfyFile>,
    gotify: Option<gotify::GotifyFile>,
    telegram: Option<telegram::TelegramFile>,
    smtp: Option<smtp::SmtpFile>,
    command: Option<command::CommandFile>,
    matrix: Option<matrix::MatrixFile>,
    signal: Option<signal::SignalFile>,
}

/// Context for building a notifier from its file.
pub struct Context<'a> {
    pub config_dir: &'a Path,
    pub file_meta: &'a Metadata,
    /// `[commands]` of kinomi.toml, if it was read.
    pub commands: Option<&'a crate::config::global::Commands>,
}

impl Context<'_> {
    /// Resolve an inline or `*_file` secret, with permission warnings.
    pub fn secret(
        &self,
        key: &str,
        inline: Option<&str>,
        file: Option<&Path>,
        p: &mut FileProblems,
    ) -> Option<Secret> {
        let mut warnings = Vec::new();
        let file = file.map(|f| crate::config::resolve_path(self.config_dir, f));
        let secret =
            secret::resolve(key, inline, file.as_deref(), &mut warnings).unwrap_or_else(|e| {
                p.error(e);
                None
            });
        if inline.is_some() && is_world_readable(self.file_meta) {
            warnings.push(format!(
                "contains {key} but is readable by all users (chmod o-r, or use {key}_file)"
            ));
        }
        for w in warnings {
            p.warning(w);
        }
        secret
    }
}

pub fn parse(id: &str, text: &str, ctx: &Context, p: &mut FileProblems) -> Option<Notifier> {
    let raw: NotifierFile = match toml::from_str(text) {
        Ok(raw) => raw,
        Err(e) => {
            p.error(crate::config::toml_error(text, &e));
            return None;
        }
    };
    if raw.config_version != 1 {
        p.error(format!(
            "config_version must be 1, found {}",
            raw.config_version
        ));
    }
    let events = raw.events.clone().unwrap_or_else(|| Kind::ALL.to_vec());
    if events.is_empty() {
        p.error("events must not be empty (remove the key to get all events)");
    }
    let tables = [
        (Type::Webhook, raw.webhook.is_some()),
        (Type::Ntfy, raw.ntfy.is_some()),
        (Type::Gotify, raw.gotify.is_some()),
        (Type::Telegram, raw.telegram.is_some()),
        (Type::Smtp, raw.smtp.is_some()),
        (Type::Command, raw.command.is_some()),
        (Type::Matrix, raw.matrix.is_some()),
        (Type::Signal, raw.signal.is_some()),
    ];
    for (kind, present) in tables {
        if present && kind != raw.kind {
            p.error(format!(
                "[{}] table does not match type = \"{}\"",
                kind.name(),
                raw.kind.name()
            ));
        }
    }
    let kind = raw.kind;
    let target = build_target(raw, ctx, p)?;
    if p.has_errors() {
        return None;
    }
    Some(Notifier {
        id: id.to_string(),
        kind,
        events,
        target,
    })
}

/// The notifier of the file's type, from its table.
fn build_target(raw: NotifierFile, ctx: &Context, p: &mut FileProblems) -> Option<Box<dyn Target>> {
    let kind = raw.kind;
    fn boxed<T: Target + 'static>(t: Option<T>) -> Option<Box<dyn Target>> {
        t.map(|t| Box::new(t) as Box<dyn Target>)
    }
    let missing = |p: &mut FileProblems| {
        p.error(format!("type = \"{0}\" needs a [{0}] table", kind.name()));
        None
    };
    match kind {
        Type::Webhook => match raw.webhook {
            Some(f) => boxed(webhook::build(f, ctx, p)),
            None => missing(p),
        },
        Type::Ntfy => match raw.ntfy {
            Some(f) => boxed(ntfy::build(f, ctx, p)),
            None => missing(p),
        },
        Type::Gotify => match raw.gotify {
            Some(f) => boxed(gotify::build(f, ctx, p)),
            None => missing(p),
        },
        Type::Telegram => match raw.telegram {
            Some(f) => boxed(telegram::build(f, ctx, p)),
            None => missing(p),
        },
        Type::Smtp => match raw.smtp {
            Some(f) => boxed(smtp::build(f, ctx, p)),
            None => missing(p),
        },
        Type::Command => match raw.command {
            Some(f) => boxed(command::build(f, ctx, p)),
            None => missing(p),
        },
        Type::Matrix => match raw.matrix {
            Some(f) => boxed(matrix::build(f, ctx, p)),
            None => missing(p),
        },
        Type::Signal => match raw.signal {
            Some(f) => boxed(signal::build(f, ctx, p)),
            None => missing(p),
        },
    }
}

/// `http://` or `https://` URL without credentials, for notifier endpoints.
pub fn check_url(key: &str, url: &str, p: &mut FileProblems) {
    let scheme_ok = url.starts_with("https://") || url.starts_with("http://");
    let after_scheme = url.split_once("://").map_or("", |(_, rest)| rest);
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    if !scheme_ok
        || authority.is_empty()
        || authority.contains('@')
        || url.len() > 2048
        || ureq::http::Uri::try_from(url).is_err()
    {
        p.error(format!(
            "{key} must be an http:// or https:// URL without user name or password"
        ));
    }
}

/// Checks for a token sent in a header to `url`: printable ASCII only (a
/// line break would make every request fail), and a warning if it travels
/// unencrypted to another machine.
pub fn check_token(key: &str, token: &str, url: &str, p: &mut FileProblems) {
    if !token.bytes().all(|b| b.is_ascii_graphic()) {
        p.error(format!(
            "{key} must not contain spaces, line breaks or other control characters"
        ));
    }
    if let Some(rest) = url.strip_prefix("http://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let host = match authority.strip_prefix('[') {
            Some(v6) => v6.split(']').next().unwrap_or_default(),
            None => authority.split(':').next().unwrap_or_default(),
        };
        let loopback = host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        if !loopback {
            p.warning(format!(
                "{key} is sent unencrypted (http://); fine in a trusted LAN, else use https://"
            ));
        }
    }
}

/// Minimal JSON object writer: `json(&[("key", Json::Str("v")), ...])`.
pub enum Json<'a> {
    Str(&'a str),
    StrList(&'a [&'a str]),
    Num(i64),
    Bool(bool),
}

pub fn json(fields: &[(&str, Json)]) -> String {
    let mut out = String::from("{");
    for (i, (key, value)) in fields.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&json_string(key));
        out.push(':');
        match value {
            Json::Str(s) => out.push_str(&json_string(s)),
            Json::StrList(items) => {
                out.push('[');
                let quoted: Vec<String> = items.iter().map(|i| json_string(i)).collect();
                out.push_str(&quoted.join(","));
                out.push(']');
            }
            Json::Num(n) => out.push_str(&n.to_string()),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        }
    }
    out.push('}');
    out
}

/// POST a JSON body and map errors to coarse classes.
pub fn post_json(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Result<(), Failure> {
    send_json(agent.post(url), headers, body)
}

/// PUT a JSON body (Matrix), like [`post_json`].
pub fn put_json(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Result<(), Failure> {
    send_json(agent.put(url), headers, body)
}

fn send_json(
    request: ureq::RequestBuilder<ureq::typestate::WithBody>,
    headers: &[(&str, &str)],
    body: &str,
) -> Result<(), Failure> {
    let mut request = request.header("Content-Type", "application/json");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    match request.send(body) {
        // Redirects are not followed, so a 3xx means nothing was delivered.
        Ok(response) if !response.status().is_success() => {
            Err(http_failure(response.status().as_u16()))
        }
        Ok(_) => Ok(()),
        Err(ureq::Error::StatusCode(code)) => Err(http_failure(code)),
        Err(e) => Err(crate::monitors::http::error_message(&e).into()),
    }
}

/// An HTTP error status. A client error (wrong token, unknown room) stays
/// the same on the next attempt; only "timeout" and "too many requests"
/// may pass later.
fn http_failure(code: u16) -> Failure {
    Failure {
        msg: format!("HTTP {code}"),
        retry: !(400..500).contains(&code) || code == 408 || code == 429,
    }
}

/// A queued notification.
pub struct Job {
    pub notifier: usize,
    pub message: Arc<Message>,
}

/// The HTTP client for all notifiers: no redirects (SPEC.md §5.3).
fn new_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(REQUEST_TIMEOUT))
        .max_redirects(0)
        .user_agent(format!("uptime-kinomi/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent()
}

/// Messages waiting per notifier at most; beyond, the oldest reminder (or
/// else the oldest message) is dropped.
const MAX_QUEUED: usize = 500;

/// Why a waiting message was dropped (logged as its result).
const REPLACED: &str = "dropped (a newer reminder is waiting)";
const TOO_MANY: &str = "dropped (too many messages waiting)";

/// The waiting messages of one notifier.
#[derive(Default)]
struct Queue {
    state: Mutex<QueueState>,
    ready: Condvar,
}

#[derive(Default)]
struct QueueState {
    messages: VecDeque<Arc<Message>>,
    closed: bool,
}

impl Queue {
    /// Add `message`; returns what it replaced or pushed out, and why. A
    /// reminder replaces a waiting reminder of the same monitor: only the
    /// newest says something new.
    fn push(&self, message: Arc<Message>) -> Vec<(Arc<Message>, &'static str)> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut dropped = Vec::new();
        if message.kind == Kind::Reminder {
            state.messages.retain(|m| {
                let old = m.kind == Kind::Reminder && m.monitor_id == message.monitor_id;
                if old {
                    dropped.push((m.clone(), REPLACED));
                }
                !old
            });
        }
        if state.messages.len() >= MAX_QUEUED {
            let oldest = state
                .messages
                .iter()
                .position(|m| m.kind == Kind::Reminder)
                .unwrap_or(0);
            if let Some(old) = state.messages.remove(oldest) {
                dropped.push((old, TOO_MANY));
            }
        }
        state.messages.push_back(message);
        self.ready.notify_one();
        dropped
    }

    /// The next message; `None` once the queue is closed and empty.
    fn pop(&self) -> Option<Arc<Message>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(message) = state.messages.pop_front() {
                return Some(message);
            }
            if state.closed {
                return None;
            }
            state = self.ready.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn close(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
        self.ready.notify_all();
    }
}

fn notified(message: &Message, notifier: &str, error: Option<String>) -> Event {
    Event::Notified {
        monitor_id: message.monitor_id.clone(),
        notifier: notifier.to_string(),
        kind: message.kind,
        error,
        time: SystemTime::now(),
    }
}

/// Send queued notifications: every notifier in a thread of its own, so a
/// slow or failing one does not hold up the others, its messages one after
/// the other with retries. Every result is reported to the event loop. The
/// returned thread ends once `jobs` is closed and every notifier has sent
/// what was waiting.
pub fn spawn(
    notifiers: Arc<Vec<Notifier>>,
    jobs: Receiver<Job>,
    events: Sender<Event>,
) -> Option<thread::JoinHandle<()>> {
    let queues: Vec<Arc<Queue>> = notifiers.iter().map(|_| Arc::default()).collect();
    let mut workers = Vec::new();
    for (index, queue) in queues.iter().enumerate() {
        let (notifiers, queue, events) = (notifiers.clone(), queue.clone(), events.clone());
        let spawned = thread::Builder::new()
            .name(format!("notifier-{index}"))
            .spawn(move || deliver(&notifiers[index], &queue, &events));
        match spawned {
            Ok(worker) => workers.push(worker),
            Err(e) => {
                eprintln!("error: cannot start a notifier thread: {e}");
                return None;
            }
        }
    }
    let spawned = thread::Builder::new()
        .name("notifier".into())
        .spawn(move || {
            for job in jobs {
                let Some(queue) = queues.get(job.notifier) else {
                    continue;
                };
                for (old, why) in queue.push(job.message) {
                    let error = Some(why.to_string());
                    let _ = events.send(notified(&old, &notifiers[job.notifier].id, error));
                }
            }
            for queue in &queues {
                queue.close();
            }
            for worker in workers {
                let _ = worker.join();
            }
        });
    match spawned {
        Ok(handle) => Some(handle),
        Err(e) => {
            eprintln!("error: cannot start the notifier thread: {e}");
            None
        }
    }
}

/// The thread of one notifier: its messages one after the other.
fn deliver(notifier: &Notifier, queue: &Queue, events: &Sender<Event>) {
    let agent = new_agent();
    let mut failing = false;
    while let Some(message) = queue.pop() {
        let mut result = notifier.target.send(&agent, &message);
        // A reminder to a notifier that just failed gets one attempt:
        // the next reminder comes anyway.
        let retries = if failing && message.kind == Kind::Reminder {
            &RETRY_DELAYS[..0]
        } else {
            &RETRY_DELAYS[..]
        };
        for delay in retries {
            if result.as_ref().is_ok() || result.as_ref().is_err_and(|f| !f.retry) {
                break;
            }
            // While kinomi stops, every message gets one attempt.
            if !pause_unless_stopping(*delay) {
                break;
            }
            result = notifier.target.send(&agent, &message);
        }
        failing = result.is_err();
        // At the very end nobody may listen any more: the remaining
        // messages are still sent.
        let _ = events.send(notified(
            &message,
            &notifier.id,
            result.err().map(|f| f.msg),
        ));
    }
}

/// Set when kinomi stops: no more pauses between attempts.
pub static STOPPING: AtomicBool = AtomicBool::new(false);

/// Sleep `delay`, unless kinomi starts stopping meanwhile (`false`).
fn pause_unless_stopping(delay: Duration) -> bool {
    let until = std::time::Instant::now() + delay;
    while std::time::Instant::now() < until {
        if STOPPING.load(Ordering::Relaxed) {
            return false;
        }
        thread::sleep(Duration::from_millis(100).min(delay));
    }
    !STOPPING.load(Ordering::Relaxed)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    pub fn message(kind: Kind) -> Message {
        Message {
            kind,
            monitor_id: "blog".into(),
            monitor_name: "My \"blog\"".into(),
            detail: "HTTP 503".into(),
            time: 1_792_678_991,
            local_time: "2026-10-22 16:23 CEST".into(),
            down_for: matches!(kind, Kind::Up | Kind::Reminder).then_some(720),
        }
    }

    /// A request received by [`capture_server`].
    #[derive(Debug)]
    pub struct Captured {
        pub request_line: String,
        pub headers: Vec<String>,
        pub body: String,
    }

    /// An HTTP server answering `status` to one request and sending what it
    /// received to the returned channel.
    pub fn capture_server(status: &'static str) -> (String, mpsc::Receiver<Captured>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming().take(1) {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let mut headers = Vec::new();
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let line = line.trim_end().to_string();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
                        length = v.parse().unwrap();
                    }
                    headers.push(line);
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let _ = stream.write_all(
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .as_bytes(),
                );
                let _ = tx.send(Captured {
                    request_line: request_line.trim_end().to_string(),
                    headers,
                    body: String::from_utf8(body).unwrap(),
                });
            }
        });
        (format!("http://{addr}"), rx)
    }

    /// The same client as in production.
    pub fn agent() -> ureq::Agent {
        new_agent()
    }

    #[test]
    fn texts() {
        assert_eq!(
            message(Kind::Down).text(),
            "DOWN: My \"blog\" (HTTP 503) at 2026-10-22 16:23 CEST"
        );
        assert_eq!(
            message(Kind::Up).text(),
            "UP: My \"blog\" (HTTP 503) after 12 min down at 2026-10-22 16:23 CEST"
        );
        assert_eq!(
            message(Kind::Reminder).text(),
            "STILL DOWN: My \"blog\" (HTTP 503) for 12 min at 2026-10-22 16:23 CEST"
        );
        assert_eq!(message(Kind::Warn).title(), "My \"blog\" has a warning");
    }

    #[test]
    fn tokens() {
        let check = |token: &str, url: &str| {
            let mut problems = crate::config::Problems::default();
            check_token("t", token, url, &mut problems.for_file(Path::new("n.toml")));
            problems.all().map(|p| p.to_string()).collect::<Vec<_>>()
        };
        assert!(check("tk_abc", "https://ntfy.example.org").is_empty());
        assert!(check("tk_abc", "http://127.0.0.1:8080").is_empty());
        assert!(check("tk_abc", "http://localhost/").is_empty());
        assert!(check("tk_abc", "http://[::1]:80").is_empty());
        assert!(check("tk_abc", "http://192.168.1.5")[0].contains("sent unencrypted"));
        assert!(check("tk\r\nX: y", "https://x")[0].contains("control characters"));
    }

    #[test]
    fn queued_messages_are_sent_after_the_queue_closes() {
        // At shutdown the job sender is dropped, and the event loop may no
        // longer listen: every queued message is still sent.
        struct Count(Arc<std::sync::atomic::AtomicUsize>);
        impl Target for Count {
            fn send(&self, _: &ureq::Agent, _: &Message) -> Result<(), Failure> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }
        let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let notifiers = Arc::new(vec![Notifier {
            id: "n".into(),
            kind: Type::Webhook,
            events: Kind::ALL.to_vec(),
            target: Box::new(Count(sent.clone())),
        }]);
        let (job_tx, job_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        drop(event_rx);
        for kind in [Kind::Down, Kind::Up, Kind::Warn] {
            job_tx
                .send(Job {
                    notifier: 0,
                    message: Arc::new(message(kind)),
                })
                .unwrap();
        }
        drop(job_tx);
        let thread = spawn(notifiers, job_rx, event_tx).unwrap();
        thread.join().unwrap();
        assert_eq!(sent.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_slow_notifier_does_not_hold_up_the_others() {
        struct Slow;
        impl Target for Slow {
            fn send(&self, _: &ureq::Agent, _: &Message) -> Result<(), Failure> {
                thread::sleep(Duration::from_secs(3));
                Ok(())
            }
        }
        struct Fast;
        impl Target for Fast {
            fn send(&self, _: &ureq::Agent, _: &Message) -> Result<(), Failure> {
                Ok(())
            }
        }
        let notifier = |id: &str, target: Box<dyn Target>| Notifier {
            id: id.into(),
            kind: Type::Webhook,
            events: Kind::ALL.to_vec(),
            target,
        };
        let notifiers = Arc::new(vec![
            notifier("slow", Box::new(Slow)),
            notifier("fast", Box::new(Fast)),
        ]);
        let (job_tx, job_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let _thread = spawn(notifiers, job_rx, event_tx).unwrap();
        let start = std::time::Instant::now();
        for notifier in [0, 1] {
            job_tx
                .send(Job {
                    notifier,
                    message: Arc::new(message(Kind::Down)),
                })
                .unwrap();
        }
        let first = event_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            matches!(first, Event::Notified { ref notifier, error: None, .. } if notifier == "fast")
        );
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_newer_reminder_replaces_a_waiting_one() {
        let queue = Queue::default();
        let reminder = |monitor: &str, down_for: i64| {
            let mut m = message(Kind::Reminder);
            m.monitor_id = monitor.into();
            m.down_for = Some(down_for);
            Arc::new(m)
        };
        assert!(queue.push(Arc::new(message(Kind::Down))).is_empty());
        assert!(queue.push(reminder("a", 60)).is_empty());
        assert!(queue.push(reminder("b", 60)).is_empty());
        let dropped = queue.push(reminder("a", 120));
        assert_eq!(dropped.len(), 1);
        assert_eq!((dropped[0].0.down_for, dropped[0].1), (Some(60), REPLACED));
        queue.close();
        let left: Vec<(Kind, String, Option<i64>)> = std::iter::from_fn(|| queue.pop())
            .map(|m| (m.kind, m.monitor_id.clone(), m.down_for))
            .collect();
        assert_eq!(
            left,
            [
                (Kind::Down, "blog".into(), None),
                (Kind::Reminder, "b".into(), Some(60)),
                (Kind::Reminder, "a".into(), Some(120)),
            ]
        );
        // Full: the oldest reminder goes first, never a down.
        let full = Queue::default();
        full.push(Arc::new(message(Kind::Down)));
        full.push(reminder("r", 1));
        for i in 0..MAX_QUEUED - 2 {
            full.push(reminder(&format!("m{i}"), 1));
        }
        let out = full.push(Arc::new(message(Kind::Up)));
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].0.monitor_id.as_str(), out[0].1), ("r", TOO_MANY));
        // Without a waiting reminder, the oldest message goes.
        let full = Queue::default();
        for _ in 0..MAX_QUEUED {
            full.push(Arc::new(message(Kind::Down)));
        }
        let out = full.push(Arc::new(message(Kind::Up)));
        assert_eq!((out[0].0.kind, out[0].1), (Kind::Down, TOO_MANY));
    }

    #[test]
    fn client_errors_are_not_retried() {
        assert!(!http_failure(401).retry);
        assert!(!http_failure(404).retry);
        assert!(http_failure(408).retry);
        assert!(http_failure(429).retry);
        assert!(http_failure(503).retry);
        assert!(http_failure(302).retry);
        assert_eq!(http_failure(403).msg, "HTTP 403");
    }

    #[test]
    fn json_escaping() {
        let text = json(&[
            ("a", Json::Str("q\"\\\n\u{1}ü")),
            ("n", Json::Num(-3)),
            ("b", Json::Bool(true)),
        ]);
        assert_eq!(text, r#"{"a":"q\"\\\n\u0001ü","n":-3,"b":true}"#);
    }

    fn parse_text(text: &str) -> (Option<Notifier>, crate::config::Problems) {
        let dir = crate::testutil::TestDir::new("notifier");
        let file = dir.write("n.toml", text);
        let meta = std::fs::metadata(&file).unwrap();
        let ctx = Context {
            config_dir: dir.path(),
            file_meta: &meta,
            commands: None,
        };
        let mut problems = crate::config::Problems::default();
        let n = parse("n", text, &ctx, &mut problems.for_file(&file));
        (n, problems)
    }

    #[test]
    fn common_keys() {
        let (n, problems) = parse_text(
            "config_version = 1\ntype = \"webhook\"\nevents = [\"down\", \"up\"]\n[webhook]\nurl = \"https://example.org/hook\"\n",
        );
        let n = n.unwrap_or_else(|| panic!("{problems:?}"));
        assert_eq!(n.events, [Kind::Down, Kind::Up]);
        for (text, expected) in [
            (
                "config_version = 1\ntype = \"webhook\"\n",
                "needs a [webhook] table",
            ),
            ("config_version = 1\ntype = \"sms\"\n", "sms"),
            (
                "config_version = 1\ntype = \"webhook\"\nevents = []\n[webhook]\nurl = \"https://x/\"\n",
                "events",
            ),
            (
                "config_version = 1\ntype = \"webhook\"\nevents = [\"sometimes\"]\n[webhook]\nurl = \"https://x/\"\n",
                "sometimes",
            ),
            (
                "config_version = 1\ntype = \"webhook\"\n[ntfy]\ntopic = \"x\"\n",
                "[ntfy] table",
            ),
            (
                "config_version = 1\ntype = \"webhook\"\n[webhook]\nurl = \"https://user:pw@x/\"\n",
                "without user name",
            ),
        ] {
            let (n, problems) = parse_text(text);
            let all = format!("{problems:?}");
            assert!(n.is_none(), "accepted: {text}");
            assert!(all.contains(expected), "{text}\n=> {all}");
        }
    }
}
