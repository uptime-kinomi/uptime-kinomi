//! `http` monitor: HTTP(S) status code, keyword and response time
//! (SPEC.md §4.3).
//!
//! Redirects are followed by hand so that every hop is checked (http(s)
//! only, never from https to http). The body is read up to
//! `max_body_bytes` and only searched for the keyword or given to the JSON
//! check (`json.rs`); nothing received is kept or reported.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use serde::Deserialize;

use super::json::{self, Expect, Segment};
use super::{Check, CheckResult, Context, Status, contains_bytes, tls};
use crate::clock;
use crate::config::duration::Dur;
use crate::config::secret::{self, is_world_readable};
use crate::config::{FileProblems, resolve_path};

const DEFAULT_MAX_BODY: u64 = 64 * 1024;
const MAX_BODY: u64 = 1024 * 1024;
const MAX_REDIRECTS: u32 = 10;

/// A successful certificate check is reused this long (one extra TLS
/// handshake per check would be expensive on a Pi 1).
const CERT_CACHE: Duration = Duration::from_secs(6 * 3600);
/// A failed certificate check is retried after this time.
const CERT_RETRY: Duration = Duration::from_secs(600);
/// Less time than this left after the request: the handshake waits.
const MIN_CERT_BUDGET: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
enum Method {
    #[default]
    Get,
    Head,
}

/// `200` or `"200-299"`.
#[derive(Deserialize)]
#[serde(untagged)]
enum StatusSpec {
    Code(u16),
    Range(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpFile {
    url: String,
    #[serde(default)]
    method: Method,
    expected_status: Option<Vec<StatusSpec>>,
    keyword: Option<String>,
    #[serde(default)]
    invert_keyword: bool,
    max_body_bytes: Option<u64>,
    #[serde(default)]
    max_redirects: u32,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    basic_auth_user: Option<String>,
    basic_auth_password: Option<String>,
    basic_auth_password_file: Option<PathBuf>,
    tls_verify: Option<bool>,
    tls_expiry_warn: Option<Dur>,
    tls_expiry_fail: Option<Dur>,
    slow_warn: Option<Dur>,
    json_path: Option<String>,
    json_max_age: Option<Dur>,
    json_equals: Option<toml::Value>,
    json_min: Option<toml::Value>,
    json_max: Option<toml::Value>,
}

/// The JSON check of the body (SPEC.md §4.3, "JSON checks").
struct JsonCheck {
    path: Vec<Segment>,
    expect: Expect,
}

pub struct HttpCheck {
    url: String,
    method: Method,
    expected: Vec<(u16, u16)>,
    keyword: Option<Vec<u8>>,
    invert_keyword: bool,
    max_body: u64,
    max_redirects: u32,
    headers: Vec<(String, String)>,
    authorization: Option<String>,
    slow_warn: Option<Duration>,
    json: Option<JsonCheck>,
    cert: Option<CertCheck>,
    agent: ureq::Agent,
    /// For the whole check, all redirect hops together.
    timeout: Duration,
}

/// Certificate expiry check of the configured https URL's host.
struct CertCheck {
    host: String,
    port: u16,
    verify: bool,
    warn: Duration,
    fail: Duration,
    timeout: Duration,
    /// (checked at, notAfter or error)
    cache: Mutex<Option<(Instant, Result<i64, &'static str>)>>,
}

pub fn build(
    file: HttpFile,
    timeout: Duration,
    ctx: &Context,
    p: &mut FileProblems,
) -> Option<HttpCheck> {
    let is_https = file.url.starts_with("https://");
    if !(is_https || file.url.starts_with("http://")) {
        p.error("http.url must start with http:// or https://");
    } else if file.url.len() > 2048 || ureq::http::Uri::try_from(file.url.as_str()).is_err() {
        p.error("http.url is not a valid URL");
    } else if origin(&file.url).contains('@') {
        // It would be shown on private pages, and is a secret in the file.
        p.error("http.url must not contain a user name or password (use basic_auth_user)");
    }

    let expected = match &file.expected_status {
        None => vec![(200, 299)],
        Some(list) if list.is_empty() => {
            p.error("http.expected_status must not be empty");
            vec![]
        }
        Some(list) => list
            .iter()
            .filter_map(|spec| {
                let range = parse_status(spec);
                if range.is_none() {
                    p.error("http.expected_status entries must be codes 100-599 or ranges like \"200-299\"");
                }
                range
            })
            .collect(),
    };

    if let Some(k) = &file.keyword {
        if k.is_empty() || k.len() > 256 {
            p.error("http.keyword must be 1 to 256 bytes");
        }
        if file.method == Method::Head {
            p.error("http.keyword needs method = \"GET\" (HEAD responses have no body)");
        }
    } else if file.invert_keyword {
        p.error("http.invert_keyword needs http.keyword");
    }

    let json = build_json(&file, p);

    let max_body = file.max_body_bytes.unwrap_or(DEFAULT_MAX_BODY);
    if max_body == 0 || max_body > MAX_BODY {
        p.error(format!(
            "http.max_body_bytes must be between 1 and {MAX_BODY}"
        ));
    }
    if file.max_redirects > MAX_REDIRECTS {
        p.error(format!(
            "http.max_redirects must be at most {MAX_REDIRECTS}"
        ));
    }

    let mut headers = Vec::new();
    for (name, value) in &file.headers {
        if !is_header_name(name) || !is_header_value(value) {
            p.error(format!("http.headers: invalid header '{name}'"));
        } else if name.eq_ignore_ascii_case("authorization") && file.basic_auth_user.is_some() {
            p.error("http.headers: Authorization conflicts with basic_auth_user");
        } else {
            headers.push((name.clone(), value.clone()));
        }
    }

    let mut warnings = Vec::new();
    // Headers often carry credentials (Authorization, API keys).
    let secret_header = |name: &str| {
        let name = name.to_ascii_lowercase();
        ["auth", "cookie", "key", "token", "secret"]
            .iter()
            .any(|word| name.contains(word))
    };
    if is_world_readable(ctx.file_meta) && headers.iter().any(|(name, _)| secret_header(name)) {
        warnings.push(
            "contains credentials in http.headers but is readable by all users (chmod o-r)".into(),
        );
    }
    let password_file = file
        .basic_auth_password_file
        .map(|f| resolve_path(ctx.config_dir, &f));
    let password = secret::resolve(
        "http.basic_auth_password",
        file.basic_auth_password.as_deref(),
        password_file.as_deref(),
        &mut warnings,
    )
    .unwrap_or_else(|e| {
        p.error(e);
        None
    });
    if file.basic_auth_password.is_some() && is_world_readable(ctx.file_meta) {
        warnings.push("contains http.basic_auth_password but is readable by all users (chmod o-r, or use basic_auth_password_file)".into());
    }
    for w in warnings {
        p.warning(w);
    }
    let authorization = match (&file.basic_auth_user, &password) {
        (Some(user), Some(pw)) => {
            if user.contains(':') || !is_header_value(user) {
                p.error("http.basic_auth_user must not contain ':' or control characters");
            }
            Some(format!(
                "Basic {}",
                crate::encoding::base64(format!("{user}:{}", pw.expose()).as_bytes())
            ))
        }
        (None, None) => None,
        _ => {
            p.error("http.basic_auth_user and a password must be given together");
            None
        }
    };

    let tls_verify = file.tls_verify.unwrap_or(true);
    let tls_expiry_warn = file.tls_expiry_warn.unwrap_or(Dur::secs(14 * 86400)).0;
    let tls_expiry_fail = file.tls_expiry_fail.unwrap_or(Dur::secs(0)).0;
    if !is_https
        && (file.tls_expiry_warn.is_some()
            || file.tls_expiry_fail.is_some()
            || file.tls_verify.is_some())
    {
        p.error("http.tls_* options need an https:// URL");
    }
    if !tls_verify {
        p.warning("http.tls_verify = false: certificate errors are ignored");
    }
    let cert = if is_https && !(tls_expiry_warn.is_zero() && tls_expiry_fail.is_zero()) {
        match host_port(&file.url) {
            Some((host, port)) => Some(CertCheck {
                host,
                port,
                verify: tls_verify,
                warn: tls_expiry_warn,
                fail: tls_expiry_fail,
                timeout,
                cache: Mutex::new(None),
            }),
            None => {
                p.error("http.url: cannot determine host and port for the certificate check");
                None
            }
        }
    } else {
        None
    };
    let slow_warn = file.slow_warn.filter(|d| !d.is_zero()).map(|d| d.0);
    if slow_warn.is_some_and(|s| s >= timeout) {
        p.error("http.slow_warn must be less than timeout");
    }

    let agent = ureq::Agent::config_builder()
        // Redirects are handled in check() so every hop can be validated.
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .user_agent(format!("uptime-kinomi/{}", env!("CARGO_PKG_VERSION")))
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .disable_verification(!tls_verify)
                .build(),
        )
        .build()
        .new_agent();

    Some(HttpCheck {
        url: file.url,
        method: file.method,
        expected,
        keyword: file.keyword.map(String::into_bytes),
        invert_keyword: file.invert_keyword,
        max_body,
        max_redirects: file.max_redirects,
        headers,
        authorization,
        slow_warn,
        json,
        cert,
        agent,
        timeout,
    })
}

fn build_json(file: &HttpFile, p: &mut FileProblems) -> Option<JsonCheck> {
    let range = file.json_min.is_some() || file.json_max.is_some();
    let checks = [
        file.json_max_age.is_some(),
        file.json_equals.is_some(),
        range,
    ]
    .iter()
    .filter(|&&c| c)
    .count();
    let Some(path_text) = &file.json_path else {
        if checks > 0 {
            p.error("http.json_max_age, json_equals, json_min and json_max need http.json_path");
        }
        return None;
    };
    if checks != 1 {
        p.error("http.json_path needs exactly one check: json_max_age, json_equals, or json_min/json_max");
    }
    if file.keyword.is_some() {
        p.error("http.keyword and http.json_path cannot be used together");
    }
    if file.method == Method::Head {
        p.error("http.json_path needs method = \"GET\" (HEAD responses have no body)");
    }
    let path = json::parse_path(path_text).map_err(|e| p.error(e)).ok();

    let expect = if let Some(max) = file.json_max_age {
        if max.0 < Duration::from_secs(60) {
            p.error("http.json_max_age must be at least 1m");
        }
        Expect::MaxAge(max.0)
    } else if let Some(value) = &file.json_equals {
        match value {
            toml::Value::String(s) if !s.is_empty() && s.len() <= 256 => Expect::Str(s.clone()),
            toml::Value::Integer(i) => Expect::Int(*i),
            toml::Value::Boolean(b) => Expect::Bool(*b),
            _ => {
                p.error(
                    "http.json_equals must be a string of 1 to 256 bytes, an integer or true/false",
                );
                Expect::Bool(true)
            }
        }
    } else {
        let mut number = |key: &str, value: &Option<toml::Value>| match value {
            None => None,
            Some(toml::Value::Integer(i)) => Some(*i as f64),
            Some(toml::Value::Float(f)) if f.is_finite() => Some(*f),
            Some(_) => {
                p.error(format!("http.{key} must be a number"));
                None
            }
        };
        let min = number("json_min", &file.json_min);
        let max = number("json_max", &file.json_max);
        if let (Some(lo), Some(hi)) = (min, max) {
            if lo > hi {
                p.error("http.json_min must not be greater than http.json_max");
            }
        }
        Expect::Range { min, max }
    };
    Some(JsonCheck {
        path: path?,
        expect,
    })
}

impl Check for HttpCheck {
    fn check(&self) -> CheckResult {
        let start = Instant::now();
        let result = self.http_check();
        match &self.cert {
            // The certificate handshake only gets what is left of `timeout`,
            // so the whole check stays within it.
            Some(cert) if result.status != Status::Fail => {
                cert.apply(result, cert.timeout.saturating_sub(start.elapsed()))
            }
            _ => result,
        }
    }

    fn target(&self) -> String {
        self.url.clone()
    }
}

impl CertCheck {
    /// The certificate's expiry, from the cache or a new handshake within
    /// `budget`. `None`: not known and no time left to look now.
    fn not_after(&self, budget: Duration) -> Option<Result<i64, &'static str>> {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((checked, result)) = *cache {
            let max_age = if result.is_ok() {
                CERT_CACHE
            } else {
                CERT_RETRY
            };
            // Too little time left: keep the last result, try next time.
            if checked.elapsed() < max_age || budget < MIN_CERT_BUDGET {
                return Some(result);
            }
        }
        if budget < MIN_CERT_BUDGET {
            return None;
        }
        let result = tls::not_after(&self.host, self.port, self.verify, budget);
        *cache = Some((Instant::now(), result));
        Some(result)
    }

    /// Turn a successful HTTP result into WARN or FAIL if the certificate
    /// expires soon.
    fn apply(&self, result: CheckResult, budget: Duration) -> CheckResult {
        let now = clock::unix_seconds(SystemTime::now());
        match self.not_after(budget) {
            Some(not_after) => tls::rate_expiry(result, not_after, now, self.warn, self.fail),
            None => result,
        }
    }
}

/// Host and port of an `https://` URL (default port 443).
fn host_port(url: &str) -> Option<(String, u16)> {
    let rest = url.strip_prefix("https://")?;
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    if authority.contains('@') {
        return None;
    }
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (host, after) = v6.split_once(']')?;
        (host, after.strip_prefix(':'))
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    let port = match port {
        Some(p) => p.parse().ok().filter(|&p| p != 0)?,
        None => 443,
    };
    (!host.is_empty()).then(|| (host.to_string(), port))
}

impl HttpCheck {
    fn http_check(&self) -> CheckResult {
        let start = Instant::now();
        let mut url = self.url.clone();
        let mut hops = 0;
        loop {
            // Credentials and custom headers only go to the configured
            // origin, never to a redirect target elsewhere.
            let same_origin = origin(&url).eq_ignore_ascii_case(origin(&self.url));
            let left = self.timeout.saturating_sub(start.elapsed());
            if left.is_zero() {
                return CheckResult::fail(Some(start.elapsed()), "timeout");
            }
            let mut response = match self.request(&url, same_origin, left) {
                Ok(r) => r,
                Err(e) => return CheckResult::fail(Some(start.elapsed()), error_message(&e)),
            };
            let status = response.status().as_u16();

            // Only real redirects: a 304 (with an If-None-Match header) or
            // a 300 is a result like any other status.
            let redirect = matches!(status, 301 | 302 | 303 | 307 | 308);
            if redirect && hops < self.max_redirects {
                let Some(location) = response
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                else {
                    return CheckResult::fail(
                        Some(start.elapsed()),
                        format!("HTTP {status} without Location"),
                    );
                };
                match next_url(&url, location) {
                    Ok(next) => url = next,
                    Err(msg) => return CheckResult::fail(Some(start.elapsed()), msg),
                }
                hops += 1;
                continue;
            }

            if !self
                .expected
                .iter()
                .any(|(lo, hi)| (*lo..=*hi).contains(&status))
            {
                return CheckResult::fail(Some(start.elapsed()), format!("HTTP {status}"));
            }

            if let Some(check) = &self.json {
                // Reserved up front: growing by doubling could need twice the limit.
                let mut body = Vec::with_capacity(usize::try_from(self.max_body + 1).unwrap_or(0));
                // One byte more than allowed tells a body that is too long.
                let read = response
                    .body_mut()
                    .as_reader()
                    .take(self.max_body + 1)
                    .read_to_end(&mut body);
                let elapsed = Some(start.elapsed());
                if read.is_err() {
                    return CheckResult::fail(elapsed, format!("HTTP {status}, body read failed"));
                }
                if body.len() as u64 > self.max_body {
                    return CheckResult::fail(elapsed, "json: body too large");
                }
                let now = clock::unix_seconds(SystemTime::now());
                if let Err(msg) = json::evaluate(&body, &check.path, &check.expect, now) {
                    return CheckResult::fail(elapsed, msg);
                }
                let latency = start.elapsed();
                if self.slow_warn.is_some_and(|slow| latency > slow) {
                    return CheckResult::warn(
                        latency,
                        format!("HTTP {status}, json ok, slow response"),
                    );
                }
                return CheckResult::up(latency, format!("HTTP {status}, json ok"));
            }

            if let Some(keyword) = &self.keyword {
                let mut body = Vec::with_capacity(usize::try_from(self.max_body).unwrap_or(0));
                let read = response
                    .body_mut()
                    .as_reader()
                    .take(self.max_body)
                    .read_to_end(&mut body);
                if read.is_err() {
                    return CheckResult::fail(
                        Some(start.elapsed()),
                        format!("HTTP {status}, body read failed"),
                    );
                }
                let found = contains_bytes(&body, keyword);
                if found == self.invert_keyword {
                    let what = if self.invert_keyword {
                        "keyword present"
                    } else {
                        "keyword missing"
                    };
                    return CheckResult::fail(
                        Some(start.elapsed()),
                        format!("HTTP {status}, {what}"),
                    );
                }
            }

            let latency = start.elapsed();
            if self.slow_warn.is_some_and(|slow| latency > slow) {
                return CheckResult::warn(latency, format!("HTTP {status}, slow response"));
            }
            return CheckResult::up(latency, format!("HTTP {status}"));
        }
    }

    /// One request (one redirect hop), within `left` of the check's timeout.
    fn request(
        &self,
        url: &str,
        same_origin: bool,
        left: Duration,
    ) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
        let mut request = match self.method {
            Method::Get => self.agent.get(url),
            Method::Head => self.agent.head(url),
        }
        // Never ask for compressed bodies (no decompression bombs).
        .header("Accept-Encoding", "identity");
        if same_origin {
            for (name, value) in &self.headers {
                request = request.header(name, value);
            }
            if let Some(auth) = &self.authorization {
                request = request.header("Authorization", auth);
            }
        }
        request.config().timeout_global(Some(left)).build().call()
    }
}

fn parse_status(spec: &StatusSpec) -> Option<(u16, u16)> {
    let valid = |c: u16| (100..=599).contains(&c);
    let (lo, hi) = match spec {
        StatusSpec::Code(c) => (*c, *c),
        StatusSpec::Range(r) => {
            let (lo, hi) = r.split_once('-')?;
            (lo.trim().parse().ok()?, hi.trim().parse().ok()?)
        }
    };
    (valid(lo) && valid(hi) && lo <= hi).then_some((lo, hi))
}

/// Resolve a redirect target and enforce the scheme rules.
pub(crate) fn next_url(current: &str, location: &str) -> Result<String, String> {
    // RFC 3986 §5.2: resolve the reference against the current URL.
    let lower = location.get(..8).unwrap_or(location).to_ascii_lowercase();
    let next = if lower.starts_with("https://") || lower.starts_with("http://") {
        // Schemes are case-insensitive; the rest is kept as sent.
        let (scheme, rest) = location.split_once("://").unwrap_or(("https", location));
        let (authority, path) = split_authority(rest);
        format!(
            "{}://{authority}{}",
            scheme.to_ascii_lowercase(),
            remove_dot_segments(path)
        )
    } else if let Some(rest) = location.strip_prefix("//") {
        let (authority, path) = split_authority(rest);
        format!(
            "{}://{authority}{}",
            scheme(current),
            remove_dot_segments(path)
        )
    } else if location.starts_with('/') {
        format!("{}{}", origin(current), remove_dot_segments(location))
    } else if has_scheme(location) {
        return Err("redirect to unsupported scheme".into());
    } else {
        let without_fragment = current.split('#').next().unwrap_or(current);
        let without_query = without_fragment.split('?').next().unwrap_or(current);
        if location.is_empty() || location.starts_with('#') {
            // The same resource (a fragment is never sent).
            without_fragment.to_string()
        } else if location.starts_with('?') {
            format!("{without_query}{location}")
        } else {
            // Relative path: merge with the directory of the current path.
            let origin = origin(current);
            let path = &without_query[origin.len()..];
            let dir = path.rfind('/').map_or("/", |i| &path[..=i]);
            format!(
                "{origin}{}",
                remove_dot_segments(&format!("{dir}{location}"))
            )
        }
    };
    if current.starts_with("https://") && next.starts_with("http://") {
        return Err("redirect from https to http".into());
    }
    if next.len() > 2048 || ureq::http::Uri::try_from(next.as_str()).is_err() {
        return Err("invalid redirect target".into());
    }
    Ok(next)
}

/// `authority` and the rest (`/path?query#fragment`, maybe empty) of what
/// follows `scheme://`.
fn split_authority(rest: &str) -> (&str, &str) {
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    rest.split_at(end)
}

/// RFC 3986 §5.2.4 on the path of `path_and_more` (query and fragment are
/// kept as they are): `/a/b/../c/./d` is `/a/c/d`.
fn remove_dot_segments(path_and_more: &str) -> String {
    let end = path_and_more
        .find(['?', '#'])
        .unwrap_or(path_and_more.len());
    let (path, more) = path_and_more.split_at(end);
    let mut out: Vec<&str> = Vec::new();
    let segments: Vec<&str> = path.split('/').collect();
    for (i, segment) in segments.iter().enumerate() {
        let last = i == segments.len() - 1;
        match *segment {
            "." => {
                if last {
                    out.push("");
                }
            }
            ".." => {
                if out.len() > 1 {
                    out.pop();
                }
                if last {
                    out.push("");
                }
            }
            s => out.push(s),
        }
    }
    let mut path = out.join("/");
    if !path.starts_with('/') && !path.is_empty() {
        path.insert(0, '/');
    }
    format!("{path}{more}")
}

/// `scheme:` prefix as in RFC 3986 (`javascript:`, `ftp://`, ...).
fn has_scheme(location: &str) -> bool {
    match location.split_once(':') {
        Some((scheme, _)) => {
            scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                && scheme
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
        }
        None => false,
    }
}

fn scheme(url: &str) -> &str {
    url.split_once("://").map_or("https", |(s, _)| s)
}

/// `scheme://authority` of an absolute URL.
fn origin(url: &str) -> &str {
    let after_scheme = url.find("://").map_or(0, |i| i + 3);
    let end = url[after_scheme..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |i| after_scheme + i);
    &url[..end]
}

/// Coarse error classes. Some error types (e.g. certificate name mismatch)
/// carry data from the remote side, which must not be reflected.
pub fn error_message(e: &ureq::Error) -> String {
    match e {
        ureq::Error::Timeout(_) => "timeout".into(),
        ureq::Error::HostNotFound => "host not found".into(),
        // TLS errors during the handshake arrive wrapped in an I/O error.
        ureq::Error::Io(io) => match io
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<rustls::Error>())
        {
            Some(tls) => tls::message(tls).into(),
            None => super::tcp::connect_error(io).into(),
        },
        ureq::Error::ConnectionFailed => "connection failed".into(),
        ureq::Error::Rustls(tls) => tls::message(tls).into(),
        ureq::Error::Tls(_) => "TLS handshake failed".into(),
        ureq::Error::Protocol(_) | ureq::Error::BadUri(_) | ureq::Error::Http(_) => {
            "invalid HTTP response".into()
        }
        _ => "request failed".into(),
    }
}

fn is_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

fn is_header_value(value: &str) -> bool {
    value.len() <= 1024
        && value
            .bytes()
            .all(|b| b == b'\t' || (0x20..0x7f).contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Problems;
    use crate::config::global::Defaults;
    use crate::monitors::Status;
    use crate::testutil::TestDir;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    /// Build an HttpCheck from the body of an `[http]` table.
    fn build_text(table: &str) -> Result<HttpCheck, String> {
        let dir = TestDir::new("http");
        let file = dir.write("m.toml", table);
        let meta = std::fs::metadata(&file).unwrap();
        let defaults = Defaults {
            interval: Dur::secs(60),
            timeout: Dur::secs(10),
            retries: 0,
            notifications: vec![],
        };
        let ctx = Context {
            config_dir: dir.path(),
            defaults: &defaults,
            notifiers: &[],
            file_meta: &meta,
            commands: None,
            output_dir: None,
        };
        let parsed: HttpFile = toml::from_str(table).map_err(|e| e.to_string())?;
        let mut problems = Problems::default();
        let check = build(
            parsed,
            Duration::from_secs(2),
            &ctx,
            &mut problems.for_file(&file),
        );
        if problems.has_errors() {
            return Err(format!("{problems:?}"));
        }
        check.ok_or_else(|| "no check".into())
    }

    /// A one-shot HTTP server: answers each request with the next response.
    fn server(responses: Vec<String>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            for (stream, response) in listener.incoming().zip(responses) {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                    line.clear();
                }
                let _ = stream.write_all(response.as_bytes());
            }
        });
        format!("http://{addr}")
    }

    fn response(status: &str, extra_headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n{body}",
            body.len()
        )
    }

    fn run(table: &str) -> CheckResult {
        build_text(table).unwrap().check()
    }

    #[test]
    fn status_codes() {
        let base = server(vec![
            response("200 OK", "", "hi"),
            response("503 Service Unavailable", "", ""),
        ]);
        assert_eq!(run(&format!("url = \"{base}/\"")).status, Status::Up);
        let down = run(&format!("url = \"{base}/\""));
        assert_eq!(down.status, Status::Fail);
        assert_eq!(down.msg, "HTTP 503");
    }

    #[test]
    fn expected_status_ranges() {
        let base = server(vec![response("301 Moved", "Location: /x\r\n", "")]);
        let r = run(&format!(
            "url = \"{base}/\"\nexpected_status = [200, \"300-399\"]"
        ));
        assert_eq!(r.status, Status::Up, "{r:?}");
    }

    #[test]
    fn keywords() {
        let base = server(vec![
            response("200 OK", "", "<h1>Welcome</h1>"),
            response("200 OK", "", "<h1>Maintenance</h1>"),
            response("200 OK", "", "<h1>Error</h1>"),
        ]);
        let url = format!("url = \"{base}/\"");
        assert_eq!(
            run(&format!("{url}\nkeyword = \"Welcome\"")).status,
            Status::Up
        );
        let missing = run(&format!("{url}\nkeyword = \"Welcome\""));
        assert_eq!(missing.msg, "HTTP 200, keyword missing");
        let present = run(&format!(
            "{url}\nkeyword = \"Error\"\ninvert_keyword = true"
        ));
        assert_eq!(present.msg, "HTTP 200, keyword present");
    }

    #[test]
    fn json_checks() {
        let release =
            r#"{"tag_name": "v1.0.0", "published_at": "2026-11-02T13:10:13Z", "draft": false}"#;
        let base = server(vec![
            response("200 OK", "", release),
            response("200 OK", "", release),
            response("200 OK", "", "<html>not json</html>"),
            response("200 OK", "", release),
            response("503 Service Unavailable", "", "{}"),
        ]);
        let url = format!("url = \"{base}/\"");
        let ok = run(&format!(
            "{url}\njson_path = \"draft\"\njson_equals = false"
        ));
        assert_eq!(
            (ok.status, ok.msg.as_str()),
            (Status::Up, "HTTP 200, json ok")
        );
        let differs = run(&format!(
            "{url}\njson_path = \"tag_name\"\njson_equals = \"v2.0.0\""
        ));
        assert_eq!(
            (differs.status, differs.msg.as_str()),
            (Status::Fail, "json: value differs")
        );
        let invalid = run(&format!("{url}\njson_path = \"a\"\njson_equals = 1"));
        assert_eq!(invalid.msg, "json: invalid");
        let missing = run(&format!(
            "{url}\njson_path = \"assets.0.name\"\njson_equals = \"x\""
        ));
        assert_eq!(missing.msg, "json: not found");
        // The status code is checked first.
        let status = run(&format!("{url}\njson_path = \"a\"\njson_equals = 1"));
        assert_eq!(status.msg, "HTTP 503");
    }

    #[test]
    fn json_body_over_the_limit_fails() {
        let body = format!(r#"{{"a": 1, "pad": "{}"}}"#, "x".repeat(100));
        let base = server(vec![
            response("200 OK", "", &body),
            response("200 OK", "", &body),
        ]);
        let table = |limit: usize| {
            format!(
                "url = \"{base}/\"\njson_path = \"a\"\njson_equals = 1\nmax_body_bytes = {limit}"
            )
        };
        assert_eq!(run(&table(50)).msg, "json: body too large");
        assert_eq!(run(&table(body.len())).status, Status::Up);
    }

    #[test]
    fn json_config_errors() {
        let url = "url = \"http://127.0.0.1:1/\"";
        for (table, error) in [
            ("json_path = \"a\"", "exactly one check"),
            ("json_equals = 1", "need http.json_path"),
            (
                "json_path = \"a\"\njson_equals = 1\njson_max = 2",
                "exactly one check",
            ),
            (
                "json_path = \"a\"\njson_equals = 1\nkeyword = \"x\"",
                "cannot be used together",
            ),
            (
                "json_path = \"a\"\njson_equals = 1\nmethod = \"HEAD\"",
                "needs method",
            ),
            ("json_path = \"a[0]\"\njson_equals = 1", "json_path must be"),
            (
                "json_path = \"a\"\njson_equals = 1.5",
                "json_equals must be",
            ),
            (
                "json_path = \"a\"\njson_equals = \"\"",
                "json_equals must be",
            ),
            ("json_path = \"a\"\njson_max_age = \"30s\"", "at least 1m"),
            (
                "json_path = \"a\"\njson_min = \"1\"",
                "json_min must be a number",
            ),
            (
                "json_path = \"a\"\njson_min = nan",
                "json_min must be a number",
            ),
            (
                "json_path = \"a\"\njson_min = 2\njson_max = 1",
                "not be greater",
            ),
        ] {
            let err = build_text(&format!("{url}\n{table}"))
                .err()
                .unwrap_or_default();
            assert!(err.contains(error), "{table}: {err}");
        }
        for table in [
            "json_path = \"published_at\"\njson_max_age = \"80d\"",
            "json_path = \"a.0.b\"\njson_equals = true",
            "json_path = \"load\"\njson_max = 0.8",
            "json_path = \"n\"\njson_min = 1\njson_max = 1",
        ] {
            assert!(build_text(&format!("{url}\n{table}")).is_ok(), "{table}");
        }
    }

    #[test]
    fn keyword_beyond_body_limit_is_not_found() {
        let body = format!("{}Welcome", "x".repeat(100));
        let base = server(vec![response("200 OK", "", &body)]);
        let r = run(&format!(
            "url = \"{base}/\"\nkeyword = \"Welcome\"\nmax_body_bytes = 50"
        ));
        assert_eq!(r.msg, "HTTP 200, keyword missing");
    }

    #[test]
    fn redirects() {
        let target = server(vec![response("200 OK", "", "")]);
        let base = server(vec![
            response("302 Found", &format!("Location: {target}/next\r\n"), ""),
            response("302 Found", "Location: /elsewhere\r\n", ""),
        ]);
        let followed = run(&format!("url = \"{base}/\"\nmax_redirects = 1"));
        assert_eq!(followed.status, Status::Up, "{followed:?}");
        // Not followed by default: 302 is not in 200-299.
        let not_followed = run(&format!("url = \"{base}/\""));
        assert_eq!(not_followed.msg, "HTTP 302");
    }

    /// Like `server`, but also hands out the request heads it received.
    fn recording_server(responses: Vec<String>) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for (stream, response) in listener.incoming().zip(responses) {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                    head.push_str(&line.to_ascii_lowercase());
                    line.clear();
                }
                let _ = tx.send(head);
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (format!("http://{addr}"), rx)
    }

    #[test]
    fn credentials_stay_with_the_origin() {
        // Another port is another origin.
        let (elsewhere, elsewhere_heads) = recording_server(vec![response("200 OK", "", "")]);
        let (base, base_heads) = recording_server(vec![
            response("302 Found", "Location: /same\r\n", ""),
            response("302 Found", &format!("Location: {elsewhere}/x\r\n"), ""),
        ]);
        let r = run(&format!(
            "url = \"{base}/\"\nmax_redirects = 2\nbasic_auth_user = \"u\"\n\
             basic_auth_password = \"secret\"\nheaders = {{ \"X-Api-Key\" = \"k\" }}"
        ));
        assert_eq!(r.status, Status::Up, "{r:?}");
        for _ in 0..2 {
            let head = base_heads.recv().unwrap();
            assert!(head.contains("authorization: basic"), "{head}");
            assert!(head.contains("x-api-key: k"), "{head}");
        }
        let head = elsewhere_heads.recv().unwrap();
        assert!(!head.contains("authorization"), "{head}");
        assert!(!head.contains("x-api-key"), "{head}");
    }

    #[test]
    fn certificate_check_waits_when_no_time_is_left() {
        let cert = CertCheck {
            host: "127.0.0.1".into(),
            port: 1,
            verify: true,
            warn: Duration::from_secs(14 * 86400),
            fail: Duration::ZERO,
            timeout: Duration::from_secs(10),
            cache: Mutex::new(None),
        };
        let up = CheckResult::up(Duration::from_millis(5), "HTTP 200");
        // No time left after the request: no handshake, no false WARN.
        let r = cert.apply(up, Duration::from_millis(200));
        assert_eq!((r.status, r.msg.as_str()), (Status::Up, "HTTP 200"));
        assert!(cert.cache.lock().unwrap().is_none());
    }

    #[test]
    fn timeout_covers_all_redirect_hops() {
        // Each answer takes 1.2 s; the check's timeout is 2 s (build_text).
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            for stream in listener.incoming().take(4) {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                    line.clear();
                }
                thread::sleep(Duration::from_millis(1200));
                let _ =
                    stream.write_all(response("302 Found", "Location: /again\r\n", "").as_bytes());
            }
        });
        let start = Instant::now();
        let r = run(&format!("url = \"http://{addr}/\"\nmax_redirects = 3"));
        assert_eq!(
            (r.status, r.msg.as_str()),
            (Status::Fail, "timeout"),
            "{r:?}"
        );
        assert!(
            start.elapsed() < Duration::from_millis(3000),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn redirect_targets() {
        assert_eq!(
            next_url("https://a.org/x/y", "/z").unwrap(),
            "https://a.org/z"
        );
        assert_eq!(
            next_url("https://a.org/x/y", "z").unwrap(),
            "https://a.org/x/z"
        );
        assert_eq!(next_url("https://a.org", "z").unwrap(), "https://a.org/z");
        assert_eq!(
            next_url("https://a.org/x", "//b.org/q").unwrap(),
            "https://b.org/q"
        );
        assert_eq!(
            next_url("http://a.org/", "https://b.org/").unwrap(),
            "https://b.org/"
        );
        assert!(next_url("https://a.org/", "http://b.org/").is_err());
        assert!(next_url("https://a.org/", "ftp://b.org/").is_err());
        assert!(next_url("https://a.org/", "javascript:alert(1)").is_err());
        assert!(next_url("https://a.org/", "file:/etc/passwd").is_err());
        // Queries and fragments of the current URL are not part of its path.
        let r = |current: &str, location: &str| next_url(current, location).unwrap();
        assert_eq!(r("https://h/a/b", "?page=2"), "https://h/a/b?page=2");
        assert_eq!(r("https://h/login?next=/dash", "home"), "https://h/home");
        assert_eq!(r("https://h/a/b?x=1#top", "#other"), "https://h/a/b?x=1");
        assert_eq!(r("https://h/a/b/c", "../d"), "https://h/a/d");
        assert_eq!(r("https://h/a/b/c", "./d?q=1"), "https://h/a/b/d?q=1");
        assert_eq!(r("https://h/a", "../../x"), "https://h/x");
        assert_eq!(r("https://h/x", "/a/./b/../c"), "https://h/a/c");
        assert_eq!(
            r("https://h/x", "HTTPS://Other.org/p"),
            "https://Other.org/p"
        );
        assert_eq!(r("https://h/x", "https://o.org"), "https://o.org");
        assert_eq!(r("https://h/x", "https://o.org?q"), "https://o.org?q");
        assert!(next_url("https://a.org/", "HTTP://b.org/").is_err());
    }

    #[test]
    fn connection_refused() {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let r = run(&format!("url = \"http://127.0.0.1:{port}/\""));
        assert_eq!(r.status, Status::Fail);
        assert!(
            r.msg.contains("refused") || r.msg.contains("connection"),
            "{r:?}"
        );
    }

    #[test]
    fn timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let _held = listener.accept();
            thread::sleep(Duration::from_secs(5));
        });
        let start = Instant::now();
        let r = run(&format!("url = \"http://{addr}/\""));
        assert_eq!(r.msg, "timeout");
        assert!(start.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn config_errors() {
        for (table, expected) in [
            ("url = \"ftp://x/\"", "http://"),
            ("url = \"https://user:pw@x/\"", "user name or password"),
            ("url = \"https://exa mple.org/\"", "valid URL"),
            (
                "url = \"https://x/\"\nexpected_status = []",
                "expected_status",
            ),
            (
                "url = \"https://x/\"\nexpected_status = [99]",
                "expected_status",
            ),
            (
                "url = \"https://x/\"\nexpected_status = [\"300-200\"]",
                "expected_status",
            ),
            (
                "url = \"https://x/\"\nmethod = \"HEAD\"\nkeyword = \"a\"",
                "HEAD",
            ),
            (
                "url = \"https://x/\"\ninvert_keyword = true",
                "invert_keyword",
            ),
            (
                "url = \"https://x/\"\nmax_body_bytes = 2000000",
                "max_body_bytes",
            ),
            ("url = \"https://x/\"\nmax_redirects = 11", "max_redirects"),
            (
                "url = \"https://x/\"\nheaders = { \"Bad Name\" = \"v\" }",
                "header",
            ),
            (
                "url = \"https://x/\"\nheaders = { \"X-A\" = \"line\\nbreak\" }",
                "header",
            ),
            ("url = \"https://x/\"\nbasic_auth_user = \"u\"", "together"),
            (
                "url = \"https://x/\"\nbasic_auth_user = \"u:x\"\nbasic_auth_password = \"p\"",
                "basic_auth_user",
            ),
            ("url = \"http://x/\"\ntls_expiry_warn = \"7d\"", "https"),
            ("url = \"https://x/\"\nslow_warn = \"5s\"", "slow_warn"),
            ("url = \"https://x/\"\nbogus = 1", "bogus"),
        ] {
            let err = build_text(table)
                .err()
                .unwrap_or_else(|| panic!("accepted: {table}"));
            assert!(err.contains(expected), "{table}\n=> {err}");
        }
    }

    #[test]
    fn certificate_expiry_rating() {
        let day = 86400;
        let now = 1_800_000_000;
        let up = || CheckResult::up(Duration::from_millis(5), "HTTP 200");
        let warn = Duration::from_secs(14 * day as u64);
        let rate = |not_after, fail: u64| {
            tls::rate_expiry(
                up(),
                not_after,
                now,
                warn,
                Duration::from_secs(fail * day as u64),
            )
        };

        let fine = rate(Ok(now + 60 * day), 0);
        assert_eq!((fine.status, fine.msg.as_str()), (Status::Up, "HTTP 200"));
        assert_eq!(fine.cert_expires, Some(now + 60 * day));

        let soon = rate(Ok(now + 10 * day + 5), 0);
        assert_eq!(
            (soon.status, soon.msg.as_str()),
            (Status::Warn, "HTTP 200, certificate expires in 10 days")
        );

        let down = rate(Ok(now + 3 * day), 7);
        assert_eq!(
            (down.status, down.msg.as_str()),
            (Status::Fail, "HTTP 200, certificate expires in 3 days")
        );

        let expired = rate(Ok(now - 1), 0);
        assert_eq!(
            (expired.status, expired.msg.as_str()),
            (Status::Warn, "HTTP 200, certificate expired")
        );

        let failed = rate(Err("timeout"), 0);
        assert_eq!(
            (failed.status, failed.msg.as_str()),
            (Status::Warn, "HTTP 200, certificate check failed")
        );
        assert_eq!(failed.cert_expires, None);
    }

    #[test]
    fn host_and_port() {
        let hp = |u: &str| host_port(u);
        assert_eq!(
            hp("https://example.org/"),
            Some(("example.org".into(), 443))
        );
        assert_eq!(
            hp("https://example.org:8443/x?y"),
            Some(("example.org".into(), 8443))
        );
        assert_eq!(hp("https://example.org"), Some(("example.org".into(), 443)));
        assert_eq!(hp("https://[::1]:8443/"), Some(("::1".into(), 8443)));
        assert_eq!(hp("https://[::1]/"), Some(("::1".into(), 443)));
        assert_eq!(hp("https://user@example.org/"), None);
        assert_eq!(hp("https://example.org:0/"), None);
        assert_eq!(hp("https://example.org:x/"), None);
        assert_eq!(hp("http://example.org/"), None);
    }

    #[test]
    fn basic_auth_header() {
        let check = build_text("url = \"https://x/\"\nbasic_auth_user = \"Aladdin\"\nbasic_auth_password = \"open sesame\"").unwrap();
        assert_eq!(
            check.authorization.as_deref(),
            Some("Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==")
        );
    }
}
