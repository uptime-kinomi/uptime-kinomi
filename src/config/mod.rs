//! Loading and validating the configuration directory (SPEC.md §3).
//!
//! All problems are collected (not just the first), so `check-config` can
//! report everything at once.

pub mod duration;
pub mod global;
pub mod incidents;
pub mod maintenance;
pub mod pages;
pub mod secret;

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use crate::monitors::{self, Kind, Monitor};
use crate::notifiers::{self, Notifier};
use crate::paths;
use global::Global;
use incidents::Incident;
use maintenance::Maintenance;
use pages::Page;

/// Largest accepted config file (SPEC.md §3.2).
const MAX_CONFIG_BYTES: u64 = 64 * 1024;

#[derive(Debug)]
pub struct Config {
    pub dir: PathBuf,
    pub global: Global,
    pub monitors: Vec<Monitor>,
    pub pages: Vec<Page>,
    pub notifiers: Vec<Notifier>,
    pub incidents: Vec<Incident>,
    pub maintenance: Vec<Maintenance>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug)]
pub struct Problem {
    pub file: PathBuf,
    pub severity: Severity,
    pub message: String,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        };
        write!(f, "{label}: {}: {}", self.file.display(), self.message)
    }
}

#[derive(Default)]
pub struct Problems(Vec<Problem>);

impl fmt::Debug for Problems {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for p in &self.0 {
            writeln!(f, "{p}")?;
        }
        Ok(())
    }
}

impl Problems {
    pub fn error(&mut self, file: &Path, message: impl Into<String>) {
        self.push(file, Severity::Error, message.into());
    }

    pub fn warning(&mut self, file: &Path, message: impl Into<String>) {
        self.push(file, Severity::Warning, message.into());
    }

    fn push(&mut self, file: &Path, severity: Severity, message: String) {
        self.0.push(Problem {
            file: file.to_path_buf(),
            severity,
            message,
        });
    }

    pub fn for_file(&mut self, file: &Path) -> FileProblems<'_> {
        FileProblems {
            problems: self,
            file: file.to_path_buf(),
            errors: 0,
        }
    }

    pub fn has_errors(&self) -> bool {
        self.0.iter().any(|p| p.severity == Severity::Error)
    }

    pub fn all(&self) -> impl Iterator<Item = &Problem> {
        self.0.iter()
    }

    #[cfg(test)]
    pub fn warnings(&self) -> impl Iterator<Item = &Problem> {
        self.0.iter().filter(|p| p.severity == Severity::Warning)
    }
}

/// Problems of a single file.
pub struct FileProblems<'a> {
    problems: &'a mut Problems,
    file: PathBuf,
    errors: usize,
}

impl FileProblems<'_> {
    pub fn error(&mut self, message: impl Into<String>) {
        self.errors += 1;
        self.problems.error(&self.file, message);
    }

    pub fn warning(&mut self, message: impl Into<String>) {
        self.problems.warning(&self.file, message);
    }

    /// Errors reported for this file so far.
    pub fn has_errors(&self) -> bool {
        self.errors > 0
    }
}

/// Object IDs: file names without `.toml` (SPEC.md §3.2).
pub fn is_valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

/// Relative paths in config files are relative to the config directory.
pub fn resolve_path(config_dir: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        config_dir.join(path)
    }
}

/// `runtime` is the user's runtime directory for the default page
/// directory ([`paths::user_runtime_dir`]); tests pass `None`.
pub fn load(dir: &Path, env: paths::EnvFn, runtime: Option<&Path>) -> (Option<Config>, Problems) {
    let mut problems = Problems::default();
    let global_file = dir.join("kinomi.toml");
    let global = match read_config_file(&global_file) {
        Ok((text, meta)) => {
            let g = global::parse(&text, &global_file, dir, env, runtime, &mut problems);
            if let Some(g) = &g {
                check_global_secrets(g, &meta, &global_file, &mut problems);
                check_state_outside_config(g, dir, &global_file, &mut problems);
            }
            g
        }
        Err(e) => {
            problems.error(&global_file, e);
            None
        }
    };

    let notifiers: Vec<String> = list_toml_files(&dir.join("notifications"), &mut problems)
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    if let Some(g) = &global {
        for n in &g.defaults.notifications {
            if !notifiers.contains(n) {
                problems.error(
                    &global_file,
                    format!("defaults.notifications: '{n}' does not exist (expected notifications/{n}.toml)"),
                );
            }
        }
    }

    // Without a usable kinomi.toml, the other files are still checked (with
    // the built-in defaults), so check-config reports everything at once.
    let fallback_defaults = global::Defaults {
        interval: duration::Dur::secs(60),
        timeout: duration::Dur::secs(10),
        retries: 1,
        notifications: Vec::new(),
    };
    let defaults = global.as_ref().map_or(&fallback_defaults, |g| &g.defaults);
    let mut monitor_list = Vec::new();
    {
        for (id, path) in list_toml_files(&dir.join("monitors"), &mut problems) {
            let (text, meta) = match read_config_file(&path) {
                Ok(read) => read,
                Err(e) => {
                    problems.error(&path, e);
                    continue;
                }
            };
            let ctx = monitors::Context {
                config_dir: dir,
                defaults,
                notifiers: &notifiers,
                file_meta: &meta,
                commands: global.as_ref().map(|g| &g.commands),
                output_dir: global.as_ref().map(|g| g.pages.output_dir.as_path()),
            };
            if let Some(m) = monitors::parse(&id, &text, &ctx, &mut problems.for_file(&path)) {
                monitor_list.push(m);
            }
        }
        if monitor_list.is_empty() && !problems.has_errors() {
            problems.warning(&dir.join("monitors"), "no monitors configured");
        }
        check_push(
            global.as_ref(),
            &monitor_list,
            &dir.join("monitors"),
            &mut problems,
        );
        check_tags(&monitor_list, &dir.join("monitors"), &mut problems);
    }

    let mut notifier_list = Vec::new();
    for (id, path) in list_toml_files(&dir.join("notifications"), &mut problems) {
        match read_config_file(&path) {
            Ok((text, meta)) => {
                let ctx = notifiers::Context {
                    config_dir: dir,
                    file_meta: &meta,
                    commands: global.as_ref().map(|g| &g.commands),
                };
                let mut p = problems.for_file(&path);
                if let Some(n) = notifiers::parse(&id, &text, &ctx, &mut p) {
                    notifier_list.push(n);
                }
            }
            Err(e) => problems.error(&path, e),
        }
    }

    if let Some(gaps) = global.as_ref().and_then(|g| g.gaps.as_ref()) {
        check_gaps(
            gaps,
            &notifier_list,
            &notifiers,
            &global_file,
            &mut problems,
        );
    }

    let mut page_list = Vec::new();
    {
        for (id, path) in list_toml_files(&dir.join("pages"), &mut problems) {
            match read_config_file(&path) {
                Ok((text, _)) => {
                    let mut p = problems.for_file(&path);
                    if let Some(page) = pages::parse(&id, &text, &monitor_list, &mut p) {
                        page_list.push(page);
                    }
                }
                Err(e) => problems.error(&path, e),
            }
        }
    }
    if let Some(g) = &global {
        check_pages(
            g,
            &page_list,
            &global_file,
            &dir.join("pages"),
            &mut problems,
        );
    }

    let mut incident_list = Vec::new();
    for (id, path) in list_toml_files(&dir.join("incidents"), &mut problems) {
        match read_config_file(&path) {
            Ok((text, _)) => {
                if let Some(i) =
                    incidents::parse(&id, &text, &page_list, &mut problems.for_file(&path))
                {
                    incident_list.push(i);
                }
            }
            Err(e) => problems.error(&path, e),
        }
    }
    let mut maintenance_list = Vec::new();
    for (id, path) in list_toml_files(&dir.join("maintenance"), &mut problems) {
        match read_config_file(&path) {
            Ok((text, _)) => {
                let mut p = problems.for_file(&path);
                if let Some(m) = maintenance::parse(&id, &text, &monitor_list, &mut p) {
                    maintenance_list.push(m);
                }
            }
            Err(e) => problems.error(&path, e),
        }
    }

    let config = match global {
        Some(global) if !problems.has_errors() => Some(Config {
            dir: dir.to_path_buf(),
            global,
            monitors: monitor_list,
            pages: page_list,
            notifiers: notifier_list,
            incidents: incident_list,
            maintenance: maintenance_list,
        }),
        _ => None,
    };
    (config, problems)
}

/// A TOML syntax or type error as `line 5, column 9: <message>`, without
/// the excerpt of the file that toml's own message shows: that line may
/// hold a password or token (e.g. a misspelt `tokn = "..."`).
pub fn toml_error(text: &str, e: &toml::de::Error) -> String {
    let message = e.message().trim_end();
    match e.span() {
        Some(span) => {
            let before = &text.as_bytes()[..span.start.min(text.len())];
            let line = before.iter().filter(|b| **b == b'\n').count() + 1;
            let column = before.iter().rev().take_while(|b| **b != b'\n').count() + 1;
            format!("line {line}, column {column}: {message}")
        }
        None => message.to_string(),
    }
}

/// Data, logs and pages inside the configuration directory get lost when
/// the configuration is deployed by replacing the directory (Ansible roles)
/// and end up in Git with it.
fn check_state_outside_config(g: &Global, dir: &Path, file: &Path, problems: &mut Problems) {
    let config = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    for (key, path) in [
        ("storage.data_dir", &g.storage.data_dir),
        ("storage.log_dir", &g.storage.log_dir),
        ("pages.output_dir", &g.pages.output_dir),
    ] {
        // The directory may not exist yet: compare its existing ancestor.
        let resolved = path
            .ancestors()
            .find_map(|a| {
                fs::canonicalize(a)
                    .ok()
                    .map(|c| c.join(path.strip_prefix(a).unwrap_or(Path::new(""))))
            })
            .unwrap_or_else(|| path.clone());
        if resolved.starts_with(&config) {
            problems.warning(
                file,
                format!(
                    "{key} {} is inside the configuration directory; it would be deleted when \
                     the configuration is deployed by replacing the directory (e.g. by the \
                     Ansible roles). Use a directory outside it",
                    path.display()
                ),
            );
        }
    }
}

/// Files with secrets that are not `*_file` secrets: the heartbeat URL
/// (usually another kinomi's push token) and the htpasswd file.
fn check_global_secrets(g: &Global, meta: &fs::Metadata, file: &Path, problems: &mut Problems) {
    if g.heartbeat.is_some() && secret::is_world_readable(meta) {
        problems.warning(
            file,
            "contains heartbeat.url (often a push token) but is readable by all users (chmod o-r)",
        );
    }
    if let Some(htpasswd) = &g.server.htpasswd_file {
        if fs::metadata(htpasswd).is_ok_and(|m| secret::is_world_readable(&m)) {
            problems.warning(htpasswd, "is readable by all users (chmod o-r)");
        }
    }
}

/// Push tokens must be unique, and pushes need the built-in server.
fn check_push(
    g: Option<&Global>,
    monitors: &[Monitor],
    monitors_dir: &Path,
    problems: &mut Problems,
) {
    let push: Vec<&Monitor> = monitors.iter().filter(|m| m.kind == Kind::Push).collect();
    for (i, a) in push.iter().enumerate() {
        for b in &push[i + 1..] {
            if a.push_token == b.push_token {
                problems.error(
                    &monitors_dir.join(format!("{}.toml", b.id)),
                    format!(
                        "push token is the same as in {}.toml; every push monitor needs its own",
                        a.id
                    ),
                );
            }
        }
    }
    // Needs kinomi.toml; the duplicate check above does not.
    if !push.is_empty() && g.is_some_and(|g| !g.server.enabled) {
        problems.warning(
            monitors_dir,
            "push monitors need the built-in server (server.enabled = true), or they will always be DOWN",
        );
    }
    // With server.enabled = false, the proxy serves private/ (mode B).
    let keeps_output = monitors.iter().any(|m| m.check.output_file().is_some());
    if keeps_output && g.is_some_and(|g| g.server.enabled && g.server.htpasswd_file.is_none()) {
        problems.warning(
            monitors_dir,
            "keep_output: the output is written, but only offered for download with server.htpasswd_file",
        );
    }
}

/// `[gaps] notifications` must exist and take `gap` messages (SPEC.md §10.7).
fn check_gaps(
    gaps: &global::Gaps,
    parsed: &[notifiers::Notifier],
    ids: &[String],
    global_file: &Path,
    problems: &mut Problems,
) {
    for n in &gaps.notifications {
        if !ids.contains(n) {
            problems.error(
                global_file,
                format!(
                    "gaps.notifications: '{n}' does not exist (expected notifications/{n}.toml)"
                ),
            );
        }
    }
    let delivers = parsed
        .iter()
        .any(|n| gaps.notifications.contains(&n.id) && n.events.contains(&notifiers::Kind::Gap));
    if !delivers && !problems.has_errors() {
        problems.warning(
            global_file,
            "gaps: no notifier gets gap messages (gaps.notifications, and \"gap\" in their events); gaps are only logged",
        );
    }
}

/// A tag monitor without members would stay UNKNOWN.
fn check_tags(monitors: &[Monitor], monitors_dir: &Path, problems: &mut Problems) {
    for (i, m) in monitors.iter().enumerate() {
        if let Some(tag) = m.summary_tag.as_ref().filter(|_| m.enabled) {
            if monitors::tag::members(monitors, i).is_empty() {
                problems.warning(
                    &monitors_dir.join(format!("{}.toml", m.id)),
                    format!("no enabled monitor has tag '{tag}': this tag monitor stays UNKNOWN"),
                );
            }
        }
    }
}

/// Checks across pages and the global configuration.
fn check_pages(
    g: &Global,
    pages: &[Page],
    global_file: &Path,
    pages_dir: &Path,
    problems: &mut Problems,
) {
    if pages.is_empty() && !problems.has_errors() {
        problems.warning(
            pages_dir,
            "no pages configured: no status pages will be generated",
        );
    }
    if let Some(default) = &g.pages.default_page {
        if !pages.iter().any(|p| &p.id == default) {
            problems.error(
                global_file,
                format!(
                    "pages.default_page '{default}' does not exist (expected pages/{default}.toml)"
                ),
            );
        }
    }
    if g.server.enabled && g.server.metrics && g.server.htpasswd_file.is_none() {
        problems.error(
            global_file,
            "server.metrics needs server.htpasswd_file (/metrics is behind Basic Auth)",
        );
    }
    let private = pages.iter().filter(|p| !p.public).count();
    if private > 0 && g.server.enabled && g.server.htpasswd_file.is_none() {
        problems.error(
            global_file,
            "private pages need server.htpasswd_file (or server.enabled = false if your proxy does the authentication)",
        );
    }
    if private > 0 && g.server.enabled && !g.server.listen.ip().is_loopback() {
        problems.warning(
            global_file,
            "private pages on a non-loopback address: without a TLS proxy, passwords travel unencrypted",
        );
    }
}

fn read_config_file(path: &Path) -> Result<(String, fs::Metadata), String> {
    let meta = fs::metadata(path).map_err(|e| format!("cannot read: {e}"))?;
    if !meta.is_file() {
        return Err("not a regular file".into());
    }
    if meta.len() > MAX_CONFIG_BYTES {
        return Err(format!("larger than {MAX_CONFIG_BYTES} bytes"));
    }
    let text = fs::read_to_string(path).map_err(|e| format!("cannot read: {e}"))?;
    Ok((text, meta))
}

/// `(id, path)` of all `*.toml` files in `dir`, sorted. Hidden files and
/// other extensions are ignored; a missing directory is empty.
fn list_toml_files(dir: &Path, problems: &mut Problems) -> Vec<(String, PathBuf)> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            problems.error(dir, format!("cannot read directory: {e}"));
            return Vec::new();
        }
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let Some(id) = name.strip_suffix(".toml") else {
            continue;
        };
        if !is_valid_id(id) {
            problems.error(&path, "file name must match [a-z0-9][a-z0-9_-]{0,63}.toml");
            continue;
        }
        files.push((id.to_string(), path));
    }
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TestDir;
    use std::ffi::OsString;

    fn env(key: &str) -> Option<OsString> {
        (key == "HOME").then(|| OsString::from("/home/u"))
    }

    const TCP: &str = "config_version = 1\ntype = \"tcp\"\nname = \"x\"\n[tcp]\nhost = \"localhost\"\nport = 22\n";

    #[test]
    fn ids() {
        for ok in ["a", "blog", "my-blog_2", "0day", &"a".repeat(64)] {
            assert!(is_valid_id(ok), "{ok}");
        }
        for bad in [
            "",
            "-a",
            "_a",
            "Blog",
            "my blog",
            "a.b",
            "ä",
            &"a".repeat(65),
        ] {
            assert!(!is_valid_id(bad), "{bad}");
        }
    }

    #[test]
    fn full_directory() {
        let dir = TestDir::new("config");
        dir.write(
            "kinomi.toml",
            "config_version = 1\n[server]\nhostnames = [\"localhost\"]\n",
        );
        dir.write("monitors/ssh.toml", TCP);
        dir.write("monitors/web.toml", "config_version = 1\ntype = \"http\"\nname = \"Web\"\n[http]\nurl = \"https://example.org/\"\n");
        dir.write("monitors/.hidden.toml", "garbage");
        dir.write("monitors/notes.txt", "garbage");
        dir.write("monitors/web.toml~", "garbage");
        dir.write(
            "pages/home.toml",
            "config_version = 1\ntitle = \"Home\"\npublic = true\n[[groups]]\nname = \"All\"\nmonitors = [\"*\"]\n",
        );
        let (config, problems) = load(dir.path(), &env, None);
        let config = config.unwrap_or_else(|| panic!("{problems:?}"));
        let ids: Vec<_> = config.monitors.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["ssh", "web"]);
        assert_eq!(problems.all().count(), 0, "{problems:?}");
    }

    #[test]
    fn problems_from_several_files() {
        let dir = TestDir::new("config-bad");
        dir.write(
            "kinomi.toml",
            "config_version = 1\n[defaults]\nnotifications = [\"nope\"]\n",
        );
        dir.write("monitors/ok.toml", TCP);
        dir.write("monitors/bad.toml", "config_version = 1\ntype = \"tcp\"\n");
        dir.write("monitors/Bad Name.toml", TCP);
        dir.write("pages/home.toml", "anything");
        let (config, problems) = load(dir.path(), &env, None);
        assert!(config.is_none());
        let all = format!("{problems:?}");
        assert!(all.contains("defaults.notifications"), "{all}");
        assert!(all.contains("bad.toml"), "{all}");
        assert!(all.contains("file name must match"), "{all}");
        assert!(all.contains("pages/home.toml"), "{all}");
    }

    #[test]
    fn broken_global_file_still_checks_the_rest() {
        let dir = TestDir::new("config-broken-global");
        dir.write("kinomi.toml", "config_version = 1\n[server\n");
        dir.write("monitors/bad.toml", "config_version = 1\ntype = \"tcp\"\n");
        dir.write("pages/home.toml", "anything");
        let push = "config_version = 1\ntype = \"push\"\nname = \"p\"\n[push]\ntoken = \"abcdefghijklmnopqrstuvwxyz0123456789\"\n";
        dir.write("monitors/p1.toml", push);
        dir.write("monitors/p2.toml", push);
        let (config, problems) = load(dir.path(), &env, None);
        assert!(config.is_none());
        let all = format!("{problems:?}");
        assert!(all.contains("kinomi.toml"), "{all}");
        assert!(all.contains("monitors/bad.toml"), "{all}");
        assert!(all.contains("pages/home.toml"), "{all}");
        assert!(all.contains("push token is the same"), "{all}");
    }

    #[test]
    fn readable_secrets_outside_secret_files_warn() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TestDir::new("config-readable");
        let global = dir.write(
            "kinomi.toml",
            "config_version = 1\n[server]\nhtpasswd_file = \"htpasswd\"\n\
             [heartbeat]\nurl = \"https://other.example.org/push/abc\"\n",
        );
        let htpasswd = dir.write(
            "htpasswd",
            "pi:$2y$10$abcdefghijklmnopqrstuuabcdefghijklmnopqrstuvwxyz01234\n",
        );
        dir.write(
            "notifications/hook.toml",
            "config_version = 1\ntype = \"webhook\"\n[webhook]\nurl = \"https://chat.example.org/hooks/secret\"\n",
        );
        let api = dir.write(
            "monitors/api.toml",
            "config_version = 1\ntype = \"http\"\nname = \"API\"\n[http]\n\
             url = \"https://api.example.org/\"\nheaders = { \"X-Api-Key\" = \"k\" }\n",
        );
        for f in [
            &global,
            &htpasswd,
            &api,
            &dir.path().join("notifications/hook.toml"),
        ] {
            fs::set_permissions(f, fs::Permissions::from_mode(0o644)).unwrap();
        }
        let (_, problems) = load(dir.path(), &env, None);
        let warnings: Vec<String> = problems.warnings().map(|w| w.to_string()).collect();
        let has = |text: &str| warnings.iter().any(|w| w.contains(text));
        assert!(has("heartbeat.url"), "{warnings:?}");
        assert!(has("htpasswd: is readable by all users"), "{warnings:?}");
        assert!(has("contains webhook.url"), "{warnings:?}");
        assert!(has("credentials in http.headers"), "{warnings:?}");

        // Private files, and a webhook URL from url_file: no warnings.
        let url = dir.write("secrets/hook.url", "https://chat.example.org/hooks/other\n");
        dir.write(
            "notifications/hook2.toml",
            "config_version = 1\ntype = \"webhook\"\n[webhook]\nurl_file = \"secrets/hook.url\"\n",
        );
        for f in [
            &global,
            &htpasswd,
            &api,
            &url,
            &dir.path().join("notifications/hook.toml"),
            &dir.path().join("notifications/hook2.toml"),
        ] {
            fs::set_permissions(f, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let (config, problems) = load(dir.path(), &env, None);
        assert!(
            !problems
                .warnings()
                .any(|w| w.to_string().contains("readable by all"))
        );
        assert_eq!(config.map(|c| c.notifiers.len()), Some(2), "{problems:?}");
    }

    #[test]
    fn htpasswd_contents_are_checked() {
        for (name, text, ok) in [
            ("none", "# none\n", false),
            ("md5", "pi:$apr1$abc$def\n", false),
            (
                "bcrypt",
                "pi:$2y$10$abcdefghijklmnopqrstuuabcdefghijklmnopqrstuvwxyz01234\n",
                true,
            ),
        ] {
            let dir = TestDir::new(&format!("config-htpasswd-{name}"));
            dir.write(
                "kinomi.toml",
                "config_version = 1\n[server]\nhtpasswd_file = \"htpasswd\"\n",
            );
            dir.write("htpasswd", text);
            dir.write("monitors/m.toml", TCP);
            let (_, problems) = load(dir.path(), &env, None);
            assert_eq!(problems.has_errors(), !ok, "{name}");
        }
    }

    #[test]
    fn state_inside_the_config_directory_warns() {
        let dir = TestDir::new("config-state-inside");
        dir.write(
            "kinomi.toml",
            "config_version = 1\n[storage]\ndata_dir = \"data\"\n",
        );
        dir.write("monitors/m.toml", TCP);
        let (_, problems) = load(dir.path(), &env, None);
        let all: Vec<String> = problems.warnings().map(|w| w.to_string()).collect();
        // data_dir, and log_dir and the page fallback below it.
        assert_eq!(
            all.iter()
                .filter(|w| w.contains("is inside the configuration directory"))
                .count(),
            3,
            "{all:?}"
        );
        let dir = TestDir::new("config-state-outside");
        dir.write("kinomi.toml", "config_version = 1\n");
        dir.write("monitors/m.toml", TCP);
        let (_, problems) = load(dir.path(), &env, None);
        assert!(
            !problems
                .warnings()
                .any(|w| w.to_string().contains("inside the configuration"))
        );
    }

    #[test]
    fn missing_global_file() {
        let dir = TestDir::new("config-missing");
        let (config, problems) = load(dir.path(), &env, None);
        assert!(config.is_none());
        assert!(format!("{problems:?}").contains("kinomi.toml"));
    }

    #[test]
    fn oversized_file() {
        let dir = TestDir::new("config-big");
        dir.write(
            "kinomi.toml",
            &format!("config_version = 1\n#{}\n", "x".repeat(70_000)),
        );
        let (_, problems) = load(dir.path(), &env, None);
        assert!(format!("{problems:?}").contains("larger than"));
    }
}
