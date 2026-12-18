//! `uptime-kinomi run`: the long-running service, and `rebuild-state`.

use crate::health::Health;
use std::collections::HashMap;
use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::clock::{self, JumpDetector};
use crate::config::Config;
use crate::config::incidents::Incident;
use crate::config::maintenance::Maintenance;
use crate::gap::{self, LastRun};
use crate::history::History;
use crate::monitors::tag::{Member, Summary, summarize};
use crate::monitors::{CheckResult, Kind, Monitor};
use crate::notifiers::{self, Job, Message, Notifier};
use crate::render::{self, MonitorView, Renderer, SelfStatus, Snapshot};
use crate::scheduler::{Event, Scheduler};
use crate::server::{self, auth::Auth, push::PushRegistry};
use crate::state::{MonitorState, State};
use crate::storage::log::LogWriter;
use crate::storage::{replay, statefile};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Pages are re-rendered at least this often even if nothing changed, so
/// "last updated" and durations stay current.
const RENDER_AT_LEAST_EVERY: Duration = Duration::from_secs(600);
/// How long queued notifications may take at shutdown (systemd waits
/// 90 s by default).
const NOTIFY_DRAIN: Duration = Duration::from_secs(20);

/// A clock this far off the NTP server is reported on stderr.
const CLOCK_WARN_MS: i64 = 10_000;

/// A WARN notification is sent at most this often per monitor.
const WARN_EVERY: i64 = 86400;

/// Everything the event loop owns.
struct Service {
    monitors: Arc<Vec<Monitor>>,
    states: Vec<MonitorState>,
    histories: HashMap<String, History>,
    log: LogWriter,
    data_dir: PathBuf,
    tz: jiff::tz::TimeZone,
    notifiers: Arc<Vec<Notifier>>,
    notify_tx: Option<Sender<Job>>,
    notify: Vec<NotifyState>,
    /// Push monitors: when the monitor fails if no push arrives.
    push_deadline: Vec<Option<Instant>>,
    /// Push monitors whose deadline still comes from the state file (until
    /// the first push or missed deadline): recomputed after a clock jump.
    push_restored: Vec<Option<RestoredPush>>,
    /// Per monitor: notifiers whose `down` message was not delivered before
    /// the restart (the monitor is still DOWN). Sent with the first result
    /// after the start, if it is still DOWN; for push monitors at once.
    down_unsent: Vec<Vec<String>>,
    started: Instant,
    maintenance: Arc<Vec<Maintenance>>,
    /// The server's Basic Auth, for `event=AUTH_FAIL` (SPEC.md §9.3).
    auth: Option<Arc<Auth>>,
    /// Last successful log flush (Unix seconds), for the self status.
    last_flush: Option<i64>,
    /// Tag monitors: their members (empty for other monitors).
    tag_members: Vec<Vec<usize>>,
    /// Tag monitors: the summary logged last, and when it is logged again
    /// even if unchanged.
    tag_logged: Vec<Option<Summary>>,
    tag_next: Vec<Option<Instant>>,
    /// `[gaps]`: reporting when kinomi was not running (SPEC.md §10.7).
    gaps: Option<GapWatch>,
}

struct GapWatch {
    alert_after: Duration,
    notifications: Vec<String>,
    /// "kinomi on <host name>"
    name: String,
    /// The end of the previous run, until the gap since then is measured.
    last: Option<LastRun>,
    /// Waiting for the answer of `[time] ntp_server`.
    wait_ntp: bool,
}

/// What the first deadline of a push monitor after a start is based on.
#[derive(Debug, Clone, Copy)]
struct RestoredPush {
    /// Last push or check before the start (Unix seconds).
    last: Option<i64>,
    /// That was a missed push (`no push received`).
    missed: bool,
}

#[derive(Debug, Default)]
struct NotifyState {
    down_since: Option<i64>,
    last_down_notice: Option<i64>,
    last_warn_notice: Option<i64>,
}

pub fn run(mut config: Config) -> Result<(), String> {
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
        signal_hook::flag::register(signal, stop.clone())
            .map_err(|e| format!("cannot handle signals: {e}"))?;
    }
    if crate::paths::running_as_root() {
        eprintln!("warning: running as root is not needed; use a dedicated user (SPEC.md §10.6)");
    }
    wait_for_plausible_clock(&stop);
    if stop.load(Ordering::Relaxed) {
        return Ok(());
    }

    let g = &config.global;
    let flush_interval = g.storage.flush_interval.0;
    let state_interval = g.storage.state_interval.0;
    let (workers, max_queue) = (g.scheduler.workers as usize, g.scheduler.max_queue as usize);
    let log_dir = g.storage.log_dir.clone();
    // Before this run writes anything (and before old files are removed).
    let last_run = g.gaps.as_ref().and_then(|_| gap::last_run(&log_dir));
    let ntp_server = g.time.ntp_server.clone();
    let gaps = g.gaps.as_ref().map(|gaps| GapWatch {
        alert_after: gaps.alert_after,
        notifications: gaps.notifications.clone(),
        name: format!("kinomi on {}", gap::hostname()),
        last: last_run,
        wait_ntp: ntp_server.is_some(),
    });
    let data_dir = g.storage.data_dir.clone();
    let config_dir = config.dir.clone();
    let render_interval = g.pages.render_interval.0;
    let pages = Arc::new(std::mem::take(&mut config.pages));
    let tz = timezone(&config.global.pages.timezone);
    let css = Renderer::css(config.global.pages.custom_css.as_deref())?;
    let (auto_refresh_s, recent_checks) = (
        config.global.pages.auto_refresh.0.as_secs(),
        config.global.pages.recent_checks as usize,
    );
    let output_dir = config.global.pages.output_dir.clone();
    let kept: Vec<&Path> = config
        .monitors
        .iter()
        .filter_map(|m| m.check.output_file())
        .collect();
    crate::monitors::command::remove_stale_outputs(&output_dir, &kept);
    let base_url = config.global.server.base_url.clone();
    let metrics = config.global.server.enabled && config.global.server.metrics;
    let heartbeat = config
        .global
        .heartbeat
        .as_ref()
        .map(|h| (h.url.clone(), h.interval.0));
    let notifier_list = Arc::new(std::mem::take(&mut config.notifiers));
    let maintenance = Arc::new(std::mem::take(&mut config.maintenance));
    let incidents: Arc<Vec<Incident>> = Arc::new(std::mem::take(&mut config.incidents));
    let (tx, rx) = mpsc::channel();
    let health = Arc::new(Health::default());
    let mut server_options = server_options(&config, &pages)?;
    if let Some(options) = server_options.as_mut() {
        options.health = Some(health.clone());
        if config
            .monitors
            .iter()
            .any(|m| m.enabled && m.kind == Kind::Push)
        {
            options.push = Some(PushRegistry::new(&config.monitors, tx.clone()));
        }
    }
    let mut service = Service::open(
        config,
        tz.clone(),
        notifier_list.clone(),
        maintenance.clone(),
    )?;
    service.auth = server_options.as_ref().and_then(|o| o.auth.clone());
    service.gaps = gaps;
    let mut notifier_thread = None;
    if !notifier_list.is_empty() {
        let (job_tx, job_rx) = mpsc::channel();
        notifier_thread = notifiers::spawn(notifier_list, job_rx, tx.clone());
        service.notify_tx = Some(job_tx);
        service.send_unsent_down_of_push_monitors(clock::unix_seconds(SystemTime::now()));
    }
    let enabled = service
        .monitors
        .iter()
        .filter(|m| m.enabled)
        .count()
        .to_string();
    service.log.record(
        SystemTime::now(),
        &[
            ("event", "START"),
            ("version", VERSION),
            ("monitors", &enabled),
        ],
    );
    // So a rebuild from the log knows which monitors were disabled (the
    // `paused` key of the state file, SPEC.md §4.6).
    for m in service.monitors.iter().filter(|m| !m.enabled) {
        service.log.record(
            SystemTime::now(),
            &[("event", "DISABLED"), ("monitor", m.id.as_str())],
        );
    }
    service.flush();
    eprintln!("uptime-kinomi {VERSION}: {enabled} monitors");
    eprintln!("  config: {}", config_dir.display());
    eprintln!("  data:   {}", data_dir.display());
    eprintln!("  log:    {}", log_dir.display());
    eprintln!("  pages:  {}", output_dir.display());

    let published: render::Published = Arc::default();
    let render_ms = Arc::new(AtomicU64::new(0));
    let (snapshot_tx, snapshot_rx) = mpsc::channel();
    let renderer = Renderer {
        pages,
        monitors: service.monitors.clone(),
        tz,
        auto_refresh_s,
        recent_checks,
        css,
        output_dir: output_dir.clone(),
        incidents,
        maintenance,
        base_url,
        metrics,
    };
    render::spawn(renderer, snapshot_rx, published.clone(), render_ms.clone());
    if let Some(options) = server_options {
        let listen = options.listen;
        server::start(options, published)?;
        eprintln!("  server: http://{listen}/");
    }
    // After the server: a heartbeat to this kinomi's own push URL (or to a
    // second instance on the same machine) must not fail at every start.
    if let Some((url, interval)) = heartbeat {
        crate::heartbeat::spawn(url, interval, tx.clone());
    }
    if let Some(server) = ntp_server {
        spawn_clock_check(server, tx.clone());
    }

    let scheduler = Scheduler::start(
        service.monitors.clone(),
        workers,
        max_queue,
        tx,
        health.clone(),
    );
    let started = clock::unix_seconds(SystemTime::now());
    let mut next_render = Instant::now();
    let mut last_render: Option<(Vec<MonitorView>, Instant)> = None;
    let mut jumps = JumpDetector::new(SystemTime::now(), Instant::now());
    let mut next_flush = Instant::now() + flush_interval;
    let mut next_state_save = Instant::now() + state_interval;

    while !stop.load(Ordering::Relaxed) {
        health.event_loop_alive();
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(event) => service.handle(event),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let now = Instant::now();
        service.check_push_deadlines(now);
        service.update_tags(now, SystemTime::now());
        service.send_due_reminders(clock::unix_seconds(SystemTime::now()));
        if now >= next_flush {
            if let Some(jump) = jumps.check(SystemTime::now(), now) {
                service.log.record(
                    SystemTime::now(),
                    &[("event", "CLOCK_JUMP"), ("delta_s", &jump.to_string())],
                );
                service.correct_push_deadlines();
            }
            service.flush();
            service.check_gap(false);
            next_flush = now + flush_interval;
        }
        if now >= next_state_save {
            service.save_states();
            next_state_save = now + state_interval;
        }
        // Render when the checks are idle, but never more than one interval late.
        if now >= next_render
            && (scheduler.queue_len() == 0 || now >= next_render + render_interval)
        {
            let mut snap = service.snapshot();
            let unchanged = last_render.as_ref().is_some_and(|(views, at)| {
                *views == snap.monitors && now.duration_since(*at) < RENDER_AT_LEAST_EVERY
            });
            if !unchanged {
                snap.status = SelfStatus {
                    started,
                    queue_len: scheduler.queue_len(),
                    workers: workers as u32,
                    skipped_24h: snap.monitors.iter().map(|v| v.skipped_24h).sum(),
                    last_render_ms: render_ms.load(Ordering::Relaxed),
                    avg_check_ms_24h: service.avg_check_ms_24h(snap.now),
                    last_flush: service.last_flush,
                };
                last_render = Some((snap.monitors.clone(), now));
                let _ = snapshot_tx.send(snap);
            }
            next_render = now + render_interval;
        }
    }

    scheduler.stop();
    while let Ok(event) = rx.try_recv() {
        service.handle(event);
    }
    // Queued notifications still go out (one attempt each), for a while: a
    // monitor that is DOWN after the restart does not notify again.
    notifiers::STOPPING.store(true, Ordering::Relaxed);
    service.notify_tx = None;
    if let Some(thread) = notifier_thread {
        let until = Instant::now() + NOTIFY_DRAIN;
        while !thread.is_finished() && Instant::now() < until {
            if let Ok(event) = rx.recv_timeout(Duration::from_millis(100)) {
                service.handle(event);
            }
        }
    }
    // Programs of command monitors and notifiers run in their own process
    // groups and would outlive kinomi without a service manager.
    crate::program::kill_running();
    while let Ok(event) = rx.try_recv() {
        service.handle(event);
    }
    service.record_auth_failures();
    service.log.record(SystemTime::now(), &[("event", "STOP")]);
    service.save_states();
    eprintln!("uptime-kinomi stopped");
    Ok(())
}

/// `uptime-kinomi rebuild-state`: regenerate all state files from the log.
pub fn rebuild_state(config: &Config) -> Result<(), String> {
    let g = &config.global;
    let mut histories = new_histories(config);
    let lines = replay::replay(&g.storage.log_dir, &mut histories).map_err(|e| {
        format!(
            "cannot read the log in {}: {e}",
            g.storage.log_dir.display()
        )
    })?;
    create_private_dir(&g.storage.data_dir)?;
    for (id, history) in &histories {
        statefile::save(&g.storage.data_dir, id, history)
            .map_err(|e| format!("cannot write the state of {id}: {e}"))?;
    }
    say!(
        "rebuilt {} state files from {lines} log lines in {}",
        histories.len(),
        g.storage.log_dir.display()
    );
    Ok(())
}

/// Options for the built-in server, or `None` if it is disabled.
fn server_options(
    config: &Config,
    pages: &[crate::config::pages::Page],
) -> Result<Option<server::Options>, String> {
    let s = &config.global.server;
    if !s.enabled {
        return Ok(None);
    }
    let auth = s
        .htpasswd_file
        .as_deref()
        .map(Auth::load)
        .transpose()?
        .map(Arc::new);
    let default_page = config
        .global
        .pages
        .default_page
        .as_deref()
        .and_then(|id| pages.iter().find(|p| p.id == id))
        .or_else(|| pages.iter().find(|p| p.public))
        .map(|p| {
            if p.public {
                format!("/{}/", p.id)
            } else {
                format!("/private/{}/", p.id)
            }
        });
    Ok(Some(server::Options {
        listen: s.listen,
        hostnames: s.hostnames.iter().map(|h| h.to_ascii_lowercase()).collect(),
        default_page,
        auth,
        push: None,
        health: None,
        outputs: config
            .monitors
            .iter()
            .filter_map(|m| {
                let file = m.check.output_file()?;
                Some((format!("/private/_output/{}.txt", m.id), file.to_path_buf()))
            })
            .collect(),
    }))
}

fn timezone(name: &str) -> jiff::tz::TimeZone {
    if name == "UTC" {
        return jiff::tz::TimeZone::UTC;
    }
    jiff::tz::TimeZone::get(name).unwrap_or_else(|_| {
        eprintln!("warning: time zone '{name}' not found; using UTC");
        jiff::tz::TimeZone::UTC
    })
}

fn new_histories(config: &Config) -> HashMap<String, History> {
    let recent = config.global.pages.recent_checks as usize;
    let days = i64::try_from(config.global.storage.history_retention.0.as_secs() / 86400)
        .unwrap_or(i64::MAX);
    config
        .monitors
        .iter()
        .map(|m| (m.id.clone(), History::new(recent, days)))
        .collect()
}

fn create_private_dir(dir: &Path) -> Result<(), String> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))
}

impl Service {
    /// Open the log, load state files and replay what they do not cover.
    fn open(
        config: Config,
        tz: jiff::tz::TimeZone,
        notifiers: Arc<Vec<Notifier>>,
        maintenance: Arc<Vec<Maintenance>>,
    ) -> Result<Self, String> {
        let storage = &config.global.storage;
        let retention_days =
            i64::try_from(storage.log_retention.0.as_secs() / 86400).unwrap_or(i64::MAX);
        let log = LogWriter::open(&storage.log_dir, retention_days).map_err(|e| {
            format!(
                "cannot open log directory {}: {e}",
                storage.log_dir.display()
            )
        })?;
        create_private_dir(&storage.data_dir)?;

        let mut histories = new_histories(&config);
        for (id, history) in histories.iter_mut() {
            if let Some(warning) = statefile::load(&storage.data_dir, id, history) {
                eprintln!("warning: {warning}");
            }
        }
        if let Err(e) = replay::replay(&storage.log_dir, &mut histories) {
            eprintln!("warning: cannot replay the log: {e}");
        }
        // Pushes to a disabled monitor are not recorded: after it is enabled
        // again, its last check says nothing about the client.
        let push_restored: Vec<Option<RestoredPush>> = config
            .monitors
            .iter()
            .map(|m| {
                let h = histories.get_mut(&m.id)?;
                let was_paused = std::mem::replace(&mut h.paused, !m.enabled);
                (m.enabled && m.kind == Kind::Push).then(|| RestoredPush {
                    last: if was_paused { None } else { h.last_check },
                    missed: h.last_msg == NO_PUSH,
                })
            })
            .collect();
        let data_dir = storage.data_dir.clone();
        let monitors = Arc::new(config.monitors);
        let states = monitors
            .iter()
            .map(|m| {
                let h = &histories[&m.id];
                MonitorState::restore(m.retries, h.state, h.trailing_failures())
            })
            .collect();
        let now = clock::unix_seconds(SystemTime::now());
        // A monitor that was already DOWN before the restart gets no new
        // DOWN notification, and its reminders keep their schedule.
        let notify = monitors
            .iter()
            .map(|m| {
                let h = &histories[&m.id];
                if h.state == State::Down {
                    let resend = i64::try_from(m.resend_interval.as_secs()).unwrap_or(i64::MAX);
                    NotifyState {
                        down_since: h.state_since,
                        last_down_notice: Some(last_reminder_slot(h.state_since, now, resend)),
                        last_warn_notice: None,
                    }
                } else {
                    NotifyState::default()
                }
            })
            .collect();
        let down_unsent = monitors
            .iter()
            .map(|m| {
                let h = &histories[&m.id];
                match (&h.down_delivered, m.enabled && h.state == State::Down) {
                    (Some(delivered), true) => m
                        .notifications
                        .iter()
                        .filter(|id| !delivered.contains(id))
                        .filter(|id| {
                            notifiers
                                .iter()
                                .any(|n| &n.id == *id && n.events.contains(&notifiers::Kind::Down))
                        })
                        .cloned()
                        .collect(),
                    _ => Vec::new(),
                }
            })
            .collect();
        let tag_members: Vec<Vec<usize>> = (0..monitors.len())
            .map(|i| crate::monitors::tag::members(&monitors, i))
            .collect();
        let started = Instant::now();
        let push_deadline = monitors
            .iter()
            .zip(&push_restored)
            .map(|(m, r)| r.map(|r| started + first_push_wait(now, r, m.interval, m.grace)))
            .collect();
        Ok(Service {
            monitors,
            states,
            histories,
            log,
            data_dir,
            tz,
            notifiers,
            notify_tx: None,
            notify,
            push_deadline,
            push_restored,
            down_unsent,
            started,
            maintenance,
            auth: None,
            last_flush: None,
            gaps: None,
            tag_logged: vec![None; tag_members.len()],
            tag_next: vec![None; tag_members.len()],
            tag_members,
        })
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Done {
                monitor,
                result,
                time,
            } => self.process(monitor, &result, time),
            Event::Push {
                monitor,
                down,
                time,
            } => {
                let m = &self.monitors[monitor];
                self.push_deadline[monitor] = Some(Instant::now() + m.interval + m.grace);
                self.push_restored[monitor] = None;
                if down {
                    self.process(monitor, &CheckResult::fail(None, "push: status=down"), time);
                } else {
                    // A push is a report from the client, not a check: it
                    // counts also inside a maintenance window (SPEC.md §14.2).
                    let result = CheckResult {
                        status: crate::monitors::Status::Up,
                        latency: None,
                        msg: "push".into(),
                        cert_expires: None,
                    };
                    self.apply(monitor, &result, time);
                }
            }
            Event::Notified {
                monitor_id,
                notifier,
                kind,
                error,
                time,
            } => {
                if kind == notifiers::Kind::Down && error.is_none() {
                    if let Some(h) = self.histories.get_mut(&monitor_id) {
                        h.record_down_delivered(clock::unix_seconds(time), &notifier);
                    }
                }
                let ok = if error.is_some() { "false" } else { "true" };
                let mut fields = vec![("event", "NOTIFY")];
                // Not for a gap message: it is about kinomi, not a monitor.
                if !monitor_id.is_empty() {
                    fields.push(("monitor", monitor_id.as_str()));
                }
                fields.extend([
                    ("notifier", notifier.as_str()),
                    ("kind", kind.name()),
                    ("ok", ok),
                ]);
                if let Some(e) = &error {
                    fields.push(("msg", e.as_str()));
                    eprintln!("error: notification {notifier} for {monitor_id} failed: {e}");
                }
                self.log.record(time, &fields);
            }
            Event::Heartbeat { error, time } => {
                let mut fields = vec![
                    ("event", "HEARTBEAT"),
                    ("ok", if error.is_some() { "false" } else { "true" }),
                ];
                if let Some(e) = &error {
                    fields.push(("msg", e.as_str()));
                    eprintln!("warning: heartbeat failed: {e}");
                }
                self.log.record(time, &fields);
            }
            Event::Skipped {
                monitor,
                count,
                paused,
                time,
            } => {
                let id = self.monitors[monitor].id.as_str();
                let count_text = count.to_string();
                let msg = if paused { "paused" } else { "queue full" };
                let fields = [
                    ("monitor", id),
                    ("result", "SKIPPED"),
                    ("count", count_text.as_str()),
                    ("msg", msg),
                ];
                self.log.record(time, &fields);
                if let Some(h) = self.histories.get_mut(id) {
                    h.record_skip(clock::unix_seconds(time), count);
                }
            }
            Event::Paused { seconds, time } => {
                let duration = seconds.to_string();
                self.log
                    .record(time, &[("event", "PAUSED"), ("duration_s", &duration)]);
                eprintln!(
                    "warning: uptime-kinomi did not run for {seconds} s (system paused or frozen)"
                );
                let until = clock::unix_seconds(time);
                let seconds = i64::try_from(seconds).unwrap_or(i64::MAX);
                self.report_gap(gap::Gap {
                    from: until.saturating_sub(seconds),
                    until,
                    reason: "system paused",
                });
            }
            Event::ClockChecked {
                server,
                result,
                time,
            } => {
                let mut fields = vec![("event", "CLOCK_CHECK"), ("server", server.as_str())];
                let offset_text = result.map(|ms| ms.to_string());
                match &offset_text {
                    Ok(ms) => fields.extend([("ok", "true"), ("offset_ms", ms.as_str())]),
                    Err(e) => fields.extend([("ok", "false"), ("msg", *e)]),
                }
                self.log.record(time, &fields);
                match result {
                    Ok(ms) if ms.abs() > CLOCK_WARN_MS => eprintln!(
                        "warning: the system clock is {:.1} s {} than {server}",
                        ms.abs() as f64 / 1000.0,
                        if ms > 0 { "behind" } else { "ahead" }
                    ),
                    Ok(_) => {}
                    Err(e) => eprintln!("warning: cannot check the clock with {server}: {e}"),
                }
                if let Some(g) = self.gaps.as_mut() {
                    g.wait_ntp = false;
                }
                // Without an answer, the system clock decides (check_gap).
                if let Ok(ms) = result {
                    self.measure_gap(ms);
                } else {
                    self.check_gap(true);
                }
            }
        }
    }

    /// Apply a check (or push) result: state, log, history, notifications.
    fn process(&mut self, monitor: usize, result: &CheckResult, time: SystemTime) {
        let t = clock::unix_seconds(time);
        if self.in_maintenance(monitor, t) {
            self.process_maintenance(monitor, result, time);
        } else {
            self.apply(monitor, result, time);
        }
    }

    /// Apply a result outside of maintenance: state, log, history,
    /// notifications.
    fn apply(&mut self, monitor: usize, result: &CheckResult, time: SystemTime) {
        let m = &self.monitors[monitor];
        let before = self.states[monitor].state;
        let (logged, previous) = self.states[monitor].apply(result.status);
        let after = self.states[monitor].state;
        let latency = result
            .latency
            .map(|l| u32::try_from(l.as_millis()).unwrap_or(u32::MAX));
        let latency_text = latency.map(|l| l.to_string());
        let mut fields = vec![("monitor", m.id.as_str()), ("result", logged.name())];
        if let Some(latency) = &latency_text {
            fields.push(("latency_ms", latency));
        }
        let cert_expires = result
            .cert_expires
            .map(|t| clock::format_date(clock::from_unix(t)));
        if let Some(date) = &cert_expires {
            fields.push(("cert_expires", date));
        }
        fields.push(("msg", &result.msg));
        self.log.record(time, &fields);
        let t = clock::unix_seconds(time);
        if let Some(h) = self.histories.get_mut(&m.id) {
            h.record_check(t, logged, latency, &result.msg, result.cert_expires);
        }
        if let Some(previous) = previous {
            // Also visible in the journal.
            eprintln!(
                "{} ({}): {} -> {} ({})",
                m.name,
                m.id,
                previous.name(),
                after.name(),
                result.msg
            );
        }
        self.notify(monitor, before, after, &result.msg, t);
        // The first result after a restart: a `down` that did not reach
        // everyone before is sent now, if the monitor is still DOWN.
        let unsent = std::mem::take(&mut self.down_unsent[monitor]);
        if !unsent.is_empty() && after == State::Down && before == State::Down {
            self.send_unsent_down(monitor, &unsent);
        }
    }

    /// Push monitors are not checked after a start: their unsent `down`
    /// goes out at once (outside maintenance).
    fn send_unsent_down_of_push_monitors(&mut self, t: i64) {
        for monitor in 0..self.monitors.len() {
            if self.monitors[monitor].kind != Kind::Push || self.in_maintenance(monitor, t) {
                continue;
            }
            let unsent = std::mem::take(&mut self.down_unsent[monitor]);
            if !unsent.is_empty() {
                self.send_unsent_down(monitor, &unsent);
            }
        }
    }

    /// The `down` message of the current DOWN state, as it was (time and
    /// reason of the change), to the notifiers `ids`.
    fn send_unsent_down(&mut self, monitor: usize, ids: &[String]) {
        let m = &self.monitors[monitor];
        let Some(h) = self.histories.get(&m.id) else {
            return;
        };
        let since = h
            .state_since
            .unwrap_or_else(|| clock::unix_seconds(SystemTime::now()));
        let detail = h
            .last_error
            .as_ref()
            .map_or(h.last_msg.as_str(), |(_, msg)| msg.as_str());
        let message = Arc::new(Message {
            kind: notifiers::Kind::Down,
            monitor_id: m.id.clone(),
            monitor_name: m.name.clone(),
            detail: detail.to_string(),
            time: since,
            local_time: render::html::format_time(&self.tz, since, "%Y-%m-%d %H:%M %Z"),
            down_for: None,
        });
        self.send(&message, ids);
    }

    fn in_maintenance(&self, monitor: usize, t: i64) -> bool {
        self.maintenance_start(monitor, t).is_some()
    }

    /// Start of the earliest maintenance window `monitor` is in at `t`.
    /// A tag monitor is also in maintenance while every member with a
    /// result is (SPEC.md §4.10), since the earliest of their windows.
    fn maintenance_start(&self, monitor: usize, t: i64) -> Option<i64> {
        let own = self.window_start(monitor, t);
        if own.is_some() || self.tag_members[monitor].is_empty() {
            return own;
        }
        let starts: Option<Vec<i64>> = self.tag_members[monitor]
            .iter()
            .filter(|&&j| self.states[j].state != State::Unknown)
            .map(|&j| self.window_start(j, t))
            .collect();
        starts?.into_iter().min()
    }

    /// Start of the earliest of `monitor`'s own maintenance windows at `t`.
    fn window_start(&self, monitor: usize, t: i64) -> Option<i64> {
        self.maintenance
            .iter()
            .filter(|w| w.monitors.contains(&monitor))
            .filter_map(|w| w.current(&self.tz, t))
            .min()
    }

    /// Inside a maintenance window: log and count the result as MAINT, but
    /// leave the state machine and notifications alone (SPEC.md §14.2).
    fn process_maintenance(&mut self, monitor: usize, result: &CheckResult, time: SystemTime) {
        let m = &self.monitors[monitor];
        let latency = result
            .latency
            .map(|l| u32::try_from(l.as_millis()).unwrap_or(u32::MAX));
        let latency_text = latency.map(|l| l.to_string());
        let mut fields = vec![("monitor", m.id.as_str()), ("result", "MAINT")];
        if let Some(latency) = &latency_text {
            fields.push(("latency_ms", latency));
        }
        // The log is the source of truth: also for what a MAINT check found.
        let cert_expires = result
            .cert_expires
            .map(|t| clock::format_date(clock::from_unix(t)));
        if let Some(date) = &cert_expires {
            fields.push(("cert_expires", date));
        }
        fields.push(("msg", &result.msg));
        self.log.record(time, &fields);
        if let Some(h) = self.histories.get_mut(&m.id) {
            let t = clock::unix_seconds(time);
            h.record_check(
                t,
                crate::state::LogResult::Maint,
                latency,
                &result.msg,
                result.cert_expires,
            );
        }
    }

    /// Decide whether a state change is worth a notification (SPEC.md §5.1)
    /// and queue it for the monitor's notifiers.
    fn notify(&mut self, monitor: usize, before: State, after: State, detail: &str, t: i64) {
        let m = &self.monitors[monitor];
        let ns = &mut self.notify[monitor];
        let resend = i64::try_from(m.resend_interval.as_secs()).unwrap_or(i64::MAX);
        let events = notify_events(ns, before, after, t, resend);
        for (kind, down_for) in events {
            let message = Arc::new(Message {
                kind,
                monitor_id: m.id.clone(),
                monitor_name: m.name.clone(),
                detail: detail.to_string(),
                time: t,
                local_time: render::html::format_time(&self.tz, t, "%Y-%m-%d %H:%M %Z"),
                down_for,
            });
            self.send(&message, &m.notifications);
        }
    }

    /// Tag monitors: log the summary of their members at once when its
    /// state changes, else every `interval` (SPEC.md §4.10). After a
    /// start, wait for a result of every member, at most one interval.
    fn update_tags(&mut self, now: Instant, time: SystemTime) {
        let t = clock::unix_seconds(time);
        for i in 0..self.monitors.len() {
            if self.tag_members[i].is_empty() {
                continue;
            }
            let members: Vec<Member> = self.tag_members[i]
                .iter()
                .map(|&j| Member {
                    name: &self.monitors[j].name,
                    state: self.states[j].state,
                    maintenance: self.window_start(j, t).is_some(),
                })
                .collect();
            let settling = now < self.started + self.monitors[i].interval
                && members.iter().any(|m| m.state == State::Unknown);
            let summary = summarize(&members);
            let due = self.tag_next[i].is_none_or(|next| now >= next);
            // Outside maintenance, against the state itself: results inside
            // a window (its own, or all members') leave it alone, so it may
            // differ from the summary logged last.
            let changed = match &summary {
                Summary::Result(status, _) if !self.in_maintenance(i, t) => {
                    self.states[i].state
                        != match status {
                            crate::monitors::Status::Up => State::Up,
                            crate::monitors::Status::Warn => State::Warn,
                            crate::monitors::Status::Fail => State::Down,
                        }
                }
                _ => self.tag_logged[i]
                    .as_ref()
                    .is_none_or(|last| !last.same_state(&summary)),
            };
            if summary == Summary::Unknown || settling || !(changed || due) {
                continue;
            }
            self.tag_next[i] = Some(now + self.monitors[i].interval);
            let result = |status, msg: &str| CheckResult {
                status,
                latency: None,
                msg: msg.to_string(),
                cert_expires: None,
            };
            match &summary {
                Summary::Result(status, msg) => self.process(i, &result(*status, msg), time),
                // In maintenance by its members (maintenance_start): MAINT.
                Summary::Maintenance => self.process(
                    i,
                    &result(crate::monitors::Status::Up, "all in maintenance"),
                    time,
                ),
                Summary::Unknown => {}
            }
            self.tag_logged[i] = Some(summary);
        }
    }

    /// Measure the gap since the previous run once the system clock can be
    /// trusted (SPEC.md §10.7). `waited`: the NTP server gave no answer.
    fn check_gap(&mut self, waited: bool) {
        let Some(g) = self.gaps.as_ref() else {
            return;
        };
        if g.last.is_none() || g.wait_ntp {
            return;
        }
        if waited || gap::system_clock_trusted() || self.started.elapsed() >= gap::SETTLE {
            self.measure_gap(0);
        }
    }

    /// `offset_ms`: how far the system clock is behind the true time.
    fn measure_gap(&mut self, offset_ms: i64) {
        let Some(last) = self.gaps.as_mut().and_then(|g| g.last.take()) else {
            return;
        };
        let now_ms = clock::unix_seconds(SystemTime::now())
            .saturating_mul(1000)
            .saturating_add(offset_ms);
        if let Some(gap) = gap::measure(last, now_ms, self.started.elapsed()) {
            self.report_gap(gap);
        }
    }

    /// Log and notify a gap that is at least `alert_after` long.
    fn report_gap(&mut self, gap: gap::Gap) {
        let Some(g) = self.gaps.as_ref() else {
            return;
        };
        let seconds = gap.seconds();
        if u64::try_from(seconds).map_or(true, |s| s < g.alert_after.as_secs()) {
            return;
        }
        let from = clock::format_rfc3339(clock::from_unix(gap.from));
        let until = clock::format_rfc3339(clock::from_unix(gap.until));
        let duration = seconds.to_string();
        self.log.record(
            SystemTime::now(),
            &[
                ("event", "GAP"),
                ("from", from.as_str()),
                ("until", until.as_str()),
                ("duration_s", duration.as_str()),
                ("msg", gap.reason),
            ],
        );
        eprintln!(
            "warning: uptime-kinomi was not running for {} ({}), from {from} until {until}",
            gap::duration(seconds),
            gap.reason
        );
        let message = Arc::new(Message {
            kind: notifiers::Kind::Gap,
            monitor_id: String::new(),
            monitor_name: g.name.clone(),
            detail: gap.reason.to_string(),
            time: gap.until,
            local_time: render::html::format_time(&self.tz, gap.until, "%Y-%m-%d %H:%M %Z"),
            down_for: Some(seconds),
        });
        let ids = g.notifications.clone();
        self.send(&message, &ids);
    }

    /// Queue `message` for the notifiers `ids` that take its kind.
    fn send(&self, message: &Arc<Message>, ids: &[String]) {
        let Some(jobs) = &self.notify_tx else {
            return;
        };
        for id in ids {
            let Some(index) = self.notifiers.iter().position(|n| &n.id == id) else {
                continue;
            };
            if self.notifiers[index].events.contains(&message.kind) {
                let _ = jobs.send(Job {
                    notifier: index,
                    message: message.clone(),
                });
            }
        }
    }

    /// Fail push monitors whose push is overdue; again every interval.
    fn check_push_deadlines(&mut self, now: Instant) {
        for i in 0..self.monitors.len() {
            if self.push_deadline[i].is_some_and(|d| now >= d) {
                self.push_deadline[i] = Some(now + self.monitors[i].interval);
                self.push_restored[i] = None;
                let result = CheckResult::fail(None, NO_PUSH);
                self.process(i, &result, SystemTime::now());
            }
        }
    }

    /// The first push deadlines were computed with the wall clock at the
    /// start. If it was wrong then (e.g. fake-hwclock before NTP), compute
    /// them again with the corrected clock.
    fn correct_push_deadlines(&mut self) {
        let elapsed = i64::try_from(self.started.elapsed().as_secs()).unwrap_or(i64::MAX);
        let start = clock::unix_seconds(SystemTime::now()).saturating_sub(elapsed);
        for (i, m) in self.monitors.iter().enumerate() {
            if let Some(r) = self.push_restored[i] {
                self.push_deadline[i] =
                    Some(self.started + first_push_wait(start, r, m.interval, m.grace));
            }
        }
    }

    /// Reminders are due by time, not only when a result comes in: a push
    /// monitor has one result per `interval`, which may be longer than
    /// `resend_interval`.
    fn send_due_reminders(&mut self, t: i64) {
        for i in 0..self.monitors.len() {
            let m = &self.monitors[i];
            if !m.enabled || self.states[i].state != State::Down || self.in_maintenance(i, t) {
                continue;
            }
            let detail = self
                .histories
                .get(&m.id)
                .map(|h| h.last_msg.clone())
                .unwrap_or_default();
            self.notify(i, State::Down, State::Down, &detail, t);
        }
    }

    /// Page data for the renderer (the self status is filled in by the caller).
    fn snapshot(&self) -> Snapshot {
        let now = clock::unix_seconds(SystemTime::now());
        let empty = History::new(1, 1);
        let monitors = self
            .monitors
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let h = self.histories.get(&m.id).unwrap_or(&empty);
                let mut view = MonitorView::new(h, now, self.maintenance_start(i, now));
                if !m.enabled {
                    // Shown as PAUSED: since when is not known.
                    view.since = None;
                }
                view
            })
            .collect();
        Snapshot {
            now,
            monitors,
            status: SelfStatus {
                started: now,
                queue_len: 0,
                workers: 0,
                skipped_24h: 0,
                last_render_ms: 0,
                avg_check_ms_24h: None,
                last_flush: None,
            },
        }
    }

    fn flush(&mut self) {
        self.record_auth_failures();
        match self.log.flush(SystemTime::now()) {
            Ok(()) => self.last_flush = Some(clock::unix_seconds(SystemTime::now())),
            Err(e) => eprintln!("error: cannot write the check log: {e}"),
        }
    }

    /// `event=AUTH_FAIL` with the failed logins since the last call.
    fn record_auth_failures(&mut self) {
        if let Some((failed, throttled)) = self
            .auth
            .as_ref()
            .map(|a| a.take_failures())
            .filter(|&(f, t)| f > 0 || t > 0)
        {
            self.log.record(
                SystemTime::now(),
                &[
                    ("event", "AUTH_FAIL"),
                    ("count", &failed.to_string()),
                    ("throttled", &throttled.to_string()),
                ],
            );
        }
    }

    /// Average response time of all successful checks of the last 24 h.
    fn avg_check_ms_24h(&self, now: i64) -> Option<u32> {
        let mut total = crate::history::Bucket::default();
        for h in self.histories.values() {
            total.add(&h.last_hours(now, 24));
        }
        total.avg_ms()
    }

    /// Flush the log first: a state file must never cover events the log
    /// does not have.
    fn save_states(&mut self) {
        self.flush();
        for (id, history) in &self.histories {
            if let Err(e) = statefile::save(&self.data_dir, id, history) {
                eprintln!("error: cannot write the state of {id}: {e}");
            }
        }
    }
}

/// Ask the `[time] ntp_server` how far the system clock is off, until it
/// answers or [`gap::SETTLE`] has passed (the network may come up late
/// after a boot), and report it to the event loop.
fn spawn_clock_check(server: String, events: Sender<Event>) {
    let _ = std::thread::Builder::new()
        .name("ntp".into())
        .spawn(move || {
            let start = Instant::now();
            loop {
                let result = crate::ntp::query(&server, Duration::from_secs(5));
                if result.is_ok() || start.elapsed() >= gap::SETTLE {
                    let _ = events.send(Event::ClockChecked {
                        server,
                        result,
                        time: SystemTime::now(),
                    });
                    return;
                }
                std::thread::sleep(Duration::from_secs(30));
            }
        });
}

/// SBCs without a real-time clock start with a wrong time until NTP has
/// synced. Timestamps from that time would be wrong, so wait (SPEC.md §10.1).
fn wait_for_plausible_clock(stop: &AtomicBool) {
    let mut warned = false;
    while !clock::is_plausible(SystemTime::now()) && !stop.load(Ordering::Relaxed) {
        if !warned {
            eprintln!(
                "warning: the system clock ({}) is not set yet; waiting for NTP before checking",
                clock::format_rfc3339(SystemTime::now())
            );
            warned = true;
        }
        thread::sleep(Duration::from_secs(5));
    }
}

/// The result message of a missed push.
const NO_PUSH: &str = "no push received";

/// How long after a start (at `now`) a push monitor waits before it fails
/// (SPEC.md §4.6): as if kinomi had kept running, i.e. `interval + grace`
/// after the last push, `interval` after the last missed push, so restarts
/// do not postpone it; but at least `grace`, for a push that was sent while
/// kinomi was down. `interval + grace` from the start if the monitor has no
/// result yet or was disabled.
fn first_push_wait(now: i64, r: RestoredPush, interval: Duration, grace: Duration) -> Duration {
    let Some(last) = r.last else {
        return interval + grace;
    };
    let due = if r.missed { interval } else { interval + grace };
    let since = Duration::from_secs(u64::try_from(now.saturating_sub(last)).unwrap_or(0));
    due.saturating_sub(since).max(grace)
}

/// Reminders come every `resend` seconds after the monitor went DOWN at
/// `since`, also across restarts (else frequent restarts would postpone
/// them forever). The last slot before `now` counts as sent: one that was
/// due while kinomi was not running is not sent late.
fn last_reminder_slot(since: Option<i64>, now: i64, resend: i64) -> i64 {
    match since {
        Some(since) if resend > 0 && since <= now => since + (now - since) / resend * resend,
        _ => now,
    }
}

/// The notifications a state change is worth (SPEC.md §5.1), updating
/// `ns`. `resend`: reminder interval in seconds, 0 = none.
fn notify_events(
    ns: &mut NotifyState,
    before: State,
    after: State,
    t: i64,
    resend: i64,
) -> Vec<(notifiers::Kind, Option<i64>)> {
    let event = if after == State::Down && before != State::Down {
        ns.down_since = Some(t);
        ns.last_down_notice = Some(t);
        Some((notifiers::Kind::Down, None))
    } else if before == State::Down && after != State::Down {
        let down_for = ns.down_since.map(|s| t - s);
        ns.down_since = None;
        Some((notifiers::Kind::Up, down_for))
    } else if after == State::Down
        && resend > 0
        && ns.last_down_notice.is_some_and(|l| t - l >= resend)
    {
        ns.last_down_notice = Some(t);
        Some((notifiers::Kind::Reminder, ns.down_since.map(|s| t - s)))
    } else if after == State::Warn
        && before != State::Warn
        && ns.last_warn_notice.is_none_or(|w| t - w >= WARN_EVERY)
    {
        ns.last_warn_notice = Some(t);
        Some((notifiers::Kind::Warn, None))
    } else {
        None
    };
    let mut events: Vec<(notifiers::Kind, Option<i64>)> = event.into_iter().collect();
    // Back from DOWN straight into WARN (e.g. up again, but the
    // certificate expires soon): the warning is news too.
    if before == State::Down
        && after == State::Warn
        && ns.last_warn_notice.is_none_or(|w| t - w >= WARN_EVERY)
    {
        ns.last_warn_notice = Some(t);
        events.push((notifiers::Kind::Warn, None));
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notifiers::Kind;
    use crate::testutil::TestDir;

    #[test]
    fn first_push_wait_counts_from_the_last_push() {
        let h = |n: u64| Duration::from_secs(n * 3600);
        let (day, grace) = (h(24), h(2));
        let now = 1_000_000_000;
        let wait = |last: Option<i64>, missed| {
            first_push_wait(now, RestoredPush { last, missed }, day, grace)
        };
        // Never pushed, or disabled before: interval + grace from the start.
        assert_eq!(wait(None, false), day + grace);
        // Pushed 10 h before the restart: 16 h left, restarts do not reset it.
        assert_eq!(wait(Some(now - 36_000), false), h(16));
        // Overdue (last push 2 days ago): fail after grace.
        assert_eq!(wait(Some(now - 2 * 86_400), false), grace);
        // Less than grace left: still grace.
        assert_eq!(wait(Some(now - 25 * 3600), false), grace);
        // Clock went back: never longer than interval + grace.
        assert_eq!(wait(Some(now + 3600), false), day + grace);
        // Missed 10 h before the restart: the next failure 14 h later, as
        // without the restart (interval, no grace).
        assert_eq!(wait(Some(now - 36_000), true), h(14));
    }

    fn kinds(events: &[(Kind, Option<i64>)]) -> Vec<Kind> {
        events.iter().map(|(k, _)| *k).collect()
    }

    #[test]
    fn reminders_keep_their_schedule_across_restarts() {
        let day = 86_400;
        // DOWN since day 0, reminders every 2 days, restarted on day 3:
        // the next reminder on day 4, not on day 5.
        assert_eq!(last_reminder_slot(Some(0), 3 * day, 2 * day), 2 * day);
        assert_eq!(last_reminder_slot(Some(0), 3 * day + 1, 2 * day), 2 * day);
        // On day 1: day 2.
        assert_eq!(last_reminder_slot(Some(0), day, 2 * day), 0);
        // No reminders, no DOWN time, clock before it: from now.
        assert_eq!(last_reminder_slot(Some(0), day, 0), day);
        assert_eq!(last_reminder_slot(None, day, 3600), day);
        assert_eq!(last_reminder_slot(Some(2 * day), day, 3600), day);
    }

    #[test]
    fn notification_events() {
        let mut ns = NotifyState::default();
        let t = 1_000_000;
        assert_eq!(
            kinds(&notify_events(&mut ns, State::Up, State::Down, t, 0)),
            [Kind::Down]
        );
        // No reminders without resend_interval, one per interval with it.
        assert!(notify_events(&mut ns, State::Down, State::Down, t + 600, 0).is_empty());
        assert_eq!(
            kinds(&notify_events(
                &mut ns,
                State::Down,
                State::Down,
                t + 600,
                300
            )),
            [Kind::Reminder]
        );
        // Back from DOWN straight into WARN: up, and the warning.
        let events = notify_events(&mut ns, State::Down, State::Warn, t + 900, 0);
        assert_eq!(kinds(&events), [Kind::Up, Kind::Warn]);
        assert_eq!(events[0].1, Some(900), "down for 15 min");
        // The warning at most once per 24 h.
        notify_events(&mut ns, State::Warn, State::Down, t + 1000, 0);
        assert_eq!(
            kinds(&notify_events(
                &mut ns,
                State::Down,
                State::Warn,
                t + 1100,
                0
            )),
            [Kind::Up]
        );
    }

    const TOKEN: &str = "abcdefghijklmnopqrstuvwxyz012345";

    /// A service with one push monitor `b` (and `extra` in its file).
    fn push_service(dir: &TestDir, extra: &str) -> Service {
        dir.write(
            "kinomi.toml",
            &format!(
                "config_version = 1\n[storage]\ndata_dir = \"{}/data\"\n\
                 [pages]\ntimezone = \"UTC\"\n",
                dir.path().display()
            ),
        );
        dir.write(
            "monitors/b.toml",
            &format!(
                "config_version = 1\nname = \"Backup\"\ntype = \"push\"\ninterval = \"1d\"\n\
                 retries = 0\n{extra}\n[push]\ngrace = \"2h\"\ntoken = \"{TOKEN}\"\n"
            ),
        );
        let env = |_: &str| None;
        let (config, problems) = crate::config::load(dir.path(), &env, None);
        let mut config = config.unwrap_or_else(|| panic!("{problems:?}"));
        let maintenance = Arc::new(std::mem::take(&mut config.maintenance));
        Service::open(config, timezone("UTC"), Arc::new(Vec::new()), maintenance).unwrap()
    }

    #[test]
    fn re_enabled_push_monitor_waits_a_full_interval() {
        let dir = TestDir::new("run-push-paused");
        let week_ago = clock::unix_seconds(SystemTime::now()) - 7 * 86_400;
        let mut service = push_service(&dir, "enabled = false");
        assert_eq!(service.push_deadline[0], None);
        let h = service.histories.get_mut("b").unwrap();
        assert!(h.paused);
        (h.last_check, h.last_msg) = (Some(week_ago), "push".into());
        service.save_states();
        drop(service);
        let service = push_service(&dir, "");
        let r = service.push_restored[0].unwrap();
        assert_eq!(r.last, None, "the old push says nothing after a pause");
        assert!(!service.histories["b"].paused);
        let wait = service.push_deadline[0].unwrap() - service.started;
        assert_eq!(wait, Duration::from_secs(26 * 3600));
        // Without the pause, the same old push is overdue: grace.
        let mut service = service;
        service.save_states();
        drop(service);
        let service = push_service(&dir, "");
        assert_eq!(service.push_restored[0].unwrap().last, Some(week_ago));
        let wait = service.push_deadline[0].unwrap() - service.started;
        assert_eq!(wait, Duration::from_secs(2 * 3600));
    }

    #[test]
    fn push_inside_a_maintenance_window_counts() {
        let dir = TestDir::new("run-push-maint");
        let mut service = push_service(&dir, "");
        let now = SystemTime::now();
        service.apply(0, &CheckResult::fail(None, NO_PUSH), now);
        assert_eq!(service.states[0].state, State::Down);
        service.save_states();
        drop(service);
        let start = clock::format_rfc3339(now - Duration::from_secs(3600));
        dir.write(
            "maintenance/w.toml",
            &format!(
                "config_version = 1\ntitle = \"w\"\nmonitors = [\"b\"]\n\
                 schedule = \"once\"\nstart = \"{}\"\nduration = \"2h\"\n",
                start.trim_end_matches('Z')
            ),
        );
        let mut service = push_service(&dir, "");
        let t = clock::unix_seconds(now);
        assert!(service.in_maintenance(0, t));
        assert_eq!(service.states[0].state, State::Down);
        // status=down inside the window: MAINT, the state stays.
        let push = |down| Event::Push {
            monitor: 0,
            down,
            time: now,
        };
        service.handle(push(true));
        assert_eq!(service.states[0].state, State::Down);
        // A push is a report from the client: UP even inside the window.
        service.handle(push(false));
        assert_eq!(service.states[0].state, State::Up);
    }

    #[test]
    fn reminders_are_due_by_time() {
        let dir = TestDir::new("run-reminder");
        let mut service = push_service(&dir, "resend_interval = \"1h\"");
        let now = SystemTime::now();
        let t = clock::unix_seconds(now);
        service.apply(0, &CheckResult::fail(None, NO_PUSH), now);
        assert_eq!(service.notify[0].last_down_notice, Some(t));
        service.send_due_reminders(t + 1800);
        assert_eq!(service.notify[0].last_down_notice, Some(t));
        // No result for a day, but a reminder every hour.
        service.send_due_reminders(t + 3600);
        assert_eq!(service.notify[0].last_down_notice, Some(t + 3600));
    }

    /// Two tcp monitors with tag `shop` (never polled here) and the tag
    /// monitor `t` for them.
    fn tag_service(dir: &TestDir) -> (Service, [usize; 3]) {
        dir.write(
            "kinomi.toml",
            &format!(
                "config_version = 1\n[storage]\ndata_dir = \"{}/data\"\n",
                dir.path().display()
            ),
        );
        for (id, name) in [("a", "Shop"), ("b", "API")] {
            dir.write(
                &format!("monitors/{id}.toml"),
                &format!(
                    "config_version = 1\nname = \"{name}\"\ntype = \"tcp\"\nretries = 0\n\
                     tags = [\"shop\"]\n[tcp]\nhost = \"127.0.0.1\"\nport = 9\n"
                ),
            );
        }
        dir.write(
            "monitors/t.toml",
            "config_version = 1\nname = \"Shop (all)\"\ntype = \"tag\"\ninterval = \"1m\"\n\
             [tag]\ntag = \"shop\"\n",
        );
        let env = |_: &str| None;
        let (config, problems) = crate::config::load(dir.path(), &env, None);
        let mut config = config.unwrap_or_else(|| panic!("{problems:?}"));
        let index = |id: &str| config.monitors.iter().position(|m| m.id == id).unwrap();
        let ids = [index("a"), index("b"), index("t")];
        let maintenance = Arc::new(std::mem::take(&mut config.maintenance));
        let service =
            Service::open(config, timezone("UTC"), Arc::new(Vec::new()), maintenance).unwrap();
        (service, ids)
    }

    #[test]
    fn tag_monitor_sums_up_its_members() {
        let dir = TestDir::new("run-tag");
        let (mut service, [a, b, t]) = tag_service(&dir);
        assert!(!service.monitors[t].is_polled());
        assert_eq!(service.tag_members[t], [a, b]);
        let start = service.started;
        // Nothing known yet: nothing logged.
        service.update_tags(start, SystemTime::now());
        assert_eq!(service.histories["t"].last_check, None);
        let now = SystemTime::now();
        let up = CheckResult::up(Duration::from_millis(5), "ok");
        let refused = CheckResult::fail(None, "connection refused");
        // After the start, it waits for every member (at most an interval).
        service.apply(a, &up, now);
        service.update_tags(start, now);
        assert_eq!(service.histories["t"].last_check, None);
        service.apply(b, &refused, now);
        service.update_tags(start, now);
        // At once, without retries of its own.
        assert_eq!(service.states[t].state, State::Down);
        assert_eq!(service.histories["t"].last_msg, "1 of 2 down: API");
        // The same state: logged again only after its interval, also when
        // the message changes.
        let next = service.tag_next[t];
        service.apply(a, &refused, now);
        service.update_tags(start + Duration::from_secs(30), now);
        assert_eq!(service.tag_next[t], next);
        assert_eq!(service.histories["t"].last_msg, "1 of 2 down: API");
        service.update_tags(start + Duration::from_secs(61), now);
        assert_eq!(service.tag_next[t], Some(start + Duration::from_secs(121)));
        assert_eq!(service.histories["t"].last_msg, "2 of 2 down: Shop, API");
        // A new state: at once.
        service.apply(a, &up, now);
        service.apply(b, &up, now);
        service.update_tags(start + Duration::from_secs(62), now);
        assert_eq!(service.states[t].state, State::Up);
        assert_eq!(service.histories["t"].last_msg, "2 of 2 up");
    }

    #[test]
    fn tag_monitor_stops_waiting_for_members_after_an_interval() {
        let dir = TestDir::new("run-tag-wait");
        let (mut service, [a, _, t]) = tag_service(&dir);
        let start = service.started;
        service.apply(
            a,
            &CheckResult::up(Duration::from_millis(5), "ok"),
            SystemTime::now(),
        );
        service.update_tags(start + Duration::from_secs(59), SystemTime::now());
        assert_eq!(service.histories["t"].last_check, None);
        service.update_tags(start + Duration::from_secs(60), SystemTime::now());
        assert_eq!(service.states[t].state, State::Up);
        assert_eq!(service.histories["t"].last_msg, "1 of 1 up");
    }

    #[test]
    fn tag_monitor_without_members_warns() {
        let dir = TestDir::new("run-tag-empty");
        dir.write("kinomi.toml", "config_version = 1\n");
        dir.write(
            "monitors/t.toml",
            "config_version = 1\nname = \"T\"\ntype = \"tag\"\nretries = 2\n[tag]\ntag = \"none\"\n",
        );
        let env = |_: &str| None;
        let (_, problems) = crate::config::load(dir.path(), &env, None);
        let all = format!("{problems:?}");
        assert!(all.contains("no enabled monitor has tag 'none'"), "{all}");
        assert!(
            all.contains("retries has no effect on tag monitors"),
            "{all}"
        );
    }

    #[test]
    fn tag_monitor_and_maintenance() {
        let dir = TestDir::new("run-tag-maint");
        let now = SystemTime::now();
        let window = |monitors: &str| {
            format!(
                "config_version = 1\ntitle = \"w\"\nmonitors = [{monitors}]\n\
                 schedule = \"once\"\nstart = \"{}\"\nduration = \"2h\"\n",
                clock::format_rfc3339(now - Duration::from_secs(3600)).trim_end_matches('Z')
            )
        };
        let up = CheckResult::up(Duration::from_millis(5), "ok");
        let refused = CheckResult::fail(None, "connection refused");
        let in_window = clock::unix_seconds(now);
        let after = now + Duration::from_secs(2 * 3600);

        // Every member in maintenance: the tag monitor too, whatever it
        // was before.
        dir.write("maintenance/w.toml", &window("\"a\", \"b\""));
        let (mut service, [a, b, t]) = tag_service(&dir);
        let start = service.started;
        // Without results, the members are not counted.
        assert_eq!(service.maintenance_start(t, in_window), None);
        service.apply(a, &refused, now);
        service.apply(b, &up, now);
        let ws = service.maintenance_start(a, in_window);
        assert!(ws.is_some());
        service.update_tags(start, now);
        assert_eq!(service.maintenance_start(t, in_window), ws);
        assert_eq!(service.histories["t"].last_msg, "all in maintenance");
        assert_eq!(service.states[t].state, State::Unknown);
        drop(service);

        // Its own window: results are MAINT, and right after the window the
        // state follows the members at once (not after its interval).
        dir.write("maintenance/w.toml", &window("\"t\""));
        let (mut service, [a, b, t]) = tag_service(&dir);
        let start = service.started;
        service.apply(a, &up, now);
        service.apply(b, &up, now);
        service.update_tags(start, now);
        assert_eq!(service.histories["t"].last_msg, "2 of 2 up");
        assert_eq!(service.states[t].state, State::Unknown, "MAINT leaves it");
        // A member fails inside the window: logged as MAINT.
        service.apply(b, &refused, now);
        service.update_tags(start + Duration::from_secs(1), now);
        assert_eq!(service.histories["t"].last_msg, "1 of 2 down: API");
        assert_eq!(service.states[t].state, State::Unknown);
        // The same summary after the window: DOWN at once.
        service.update_tags(start + Duration::from_secs(2), after);
        assert_eq!(service.states[t].state, State::Down);
        assert_eq!(service.histories["t"].last_msg, "1 of 2 down: API");
    }

    /// A service with `[gaps]` (alert after 15 min, to the webhook `hook`),
    /// whose previous run ended at `last`; notifications go to the returned
    /// receiver.
    #[test]
    fn an_undelivered_down_is_sent_after_a_restart() {
        let dir = TestDir::new("down-unsent");
        dir.write(
            "kinomi.toml",
            &format!(
                "config_version = 1\n[storage]\ndata_dir = \"{}/data\"\n[pages]\ntimezone = \"UTC\"\n",
                dir.path().display()
            ),
        );
        dir.write(
            "monitors/a.toml",
            "config_version = 1\nname = \"A\"\ntype = \"tcp\"\nretries = 0\n\
             notifications = [\"phone\", \"chat\"]\n[tcp]\nhost = \"127.0.0.1\"\nport = 9\n",
        );
        dir.write(
            "monitors/p.toml",
            "config_version = 1\nname = \"P\"\ntype = \"push\"\nnotifications = [\"phone\"]\n\
             [push]\ntoken = \"5DL4Ue-DJIalgFQqYKfgIXQPsr2FHWjl9SDa6AffU7M\"\n",
        );
        for id in ["phone", "chat"] {
            dir.write(
                &format!("notifications/{id}.toml"),
                "config_version = 1\ntype = \"webhook\"\n[webhook]\nurl = \"http://127.0.0.1:9/\"\n",
            );
        }
        // Before the restart: both went DOWN; only the phone got A's down.
        let now = clock::unix_seconds(SystemTime::now());
        let at = |s: i64| clock::format_rfc3339(clock::from_unix(now - s));
        let day = clock::format_date(clock::from_unix(now - 60));
        std::fs::create_dir_all(dir.path().join("data/log")).unwrap();
        std::fs::write(
            dir.path().join(format!("data/log/{day}.log")),
            format!(
                "{} monitor=a result=DOWN msg=\"connection refused\"\n\
                 {} event=NOTIFY monitor=a notifier=phone kind=down ok=true\n\
                 {} event=NOTIFY monitor=a notifier=chat kind=down ok=false msg=timeout\n\
                 {} monitor=p result=DOWN msg=\"no push received\"\n",
                at(60),
                at(59),
                at(59),
                at(50)
            ),
        )
        .unwrap();
        let env = |_: &str| None;
        let (config, problems) = crate::config::load(dir.path(), &env, None);
        let mut config = config.unwrap_or_else(|| panic!("{problems:?}"));
        let maintenance = Arc::new(std::mem::take(&mut config.maintenance));
        let notifiers = Arc::new(std::mem::take(&mut config.notifiers));
        let mut service = Service::open(config, timezone("UTC"), notifiers, maintenance).unwrap();
        let (tx, jobs) = mpsc::channel();
        service.notify_tx = Some(tx);
        let names: Vec<String> = service.notifiers.iter().map(|n| n.id.clone()).collect();
        let job_names = |jobs: &std::sync::mpsc::Receiver<Job>| -> Vec<(String, String, i64)> {
            jobs.try_iter()
                .map(|j| {
                    assert_eq!(j.message.kind, notifiers::Kind::Down);
                    (
                        j.message.monitor_id.clone(),
                        names[j.notifier].clone(),
                        j.message.time,
                    )
                })
                .collect()
        };
        // The push monitor is not checked: its down goes out at once.
        service.send_unsent_down_of_push_monitors(now);
        assert_eq!(job_names(&jobs), [("p".into(), "phone".into(), now - 50)]);
        // A is checked: still DOWN, so the chat gets the down it missed,
        // with the time A went DOWN; and only once.
        let a = service.monitors.iter().position(|m| m.id == "a").unwrap();
        for _ in 0..2 {
            service.handle(Event::Done {
                monitor: a,
                result: CheckResult::fail(None, "connection refused"),
                time: SystemTime::now(),
            });
        }
        assert_eq!(job_names(&jobs), [("a".into(), "chat".into(), now - 60)]);
    }

    fn gap_service(dir: &TestDir, last: LastRun) -> (Service, std::sync::mpsc::Receiver<Job>) {
        dir.write(
            "kinomi.toml",
            &format!(
                "config_version = 1\n[storage]\ndata_dir = \"{}/data\"\n\
                 [pages]\ntimezone = \"UTC\"\n[gaps]\nalert_after = \"15m\"\nnotifications = [\"hook\"]\n",
                dir.path().display()
            ),
        );
        dir.write(
            "monitors/a.toml",
            "config_version = 1\nname = \"A\"\ntype = \"tcp\"\n[tcp]\nhost = \"127.0.0.1\"\nport = 9\n",
        );
        dir.write(
            "notifications/hook.toml",
            "config_version = 1\ntype = \"webhook\"\n[webhook]\nurl = \"http://127.0.0.1:9/\"\n",
        );
        let env = |_: &str| None;
        let (config, problems) = crate::config::load(dir.path(), &env, None);
        let mut config = config.unwrap_or_else(|| panic!("{problems:?}"));
        let maintenance = Arc::new(std::mem::take(&mut config.maintenance));
        let notifiers = Arc::new(std::mem::take(&mut config.notifiers));
        let mut service = Service::open(config, timezone("UTC"), notifiers, maintenance).unwrap();
        let (tx, rx) = mpsc::channel();
        service.notify_tx = Some(tx);
        service.gaps = Some(GapWatch {
            alert_after: Duration::from_secs(900),
            notifications: vec!["hook".into()],
            name: "kinomi on testhost".into(),
            last: Some(last),
            wait_ntp: true,
        });
        (service, rx)
    }

    fn log_text(dir: &TestDir) -> String {
        let mut text = String::new();
        for entry in std::fs::read_dir(dir.path().join("data/log")).unwrap() {
            text.push_str(&std::fs::read_to_string(entry.unwrap().path()).unwrap());
        }
        text
    }

    #[test]
    fn gaps_are_measured_with_the_ntp_offset() {
        let dir = TestDir::new("run-gap");
        let now = clock::unix_seconds(SystemTime::now());
        // The previous run ended 1 h ago; the system clock is 2 h behind,
        // so the gap really was 3 h.
        let last = LastRun {
            time: now - 3600 + 7200,
            stopped: false,
        };
        let (mut service, jobs) = gap_service(&dir, last);
        // Waiting for the NTP server: nothing yet, also not after a flush.
        service.check_gap(false);
        assert!(service.gaps.as_ref().unwrap().last.is_some());
        service.handle(Event::ClockChecked {
            server: "ntp.test".into(),
            result: Ok(4 * 3600 * 1000),
            time: SystemTime::now(),
        });
        let job = jobs.try_recv().unwrap();
        assert_eq!(job.message.kind, notifiers::Kind::Gap);
        assert_eq!(job.message.monitor_id, "");
        // 3 h, give or take the seconds the test takes (slow under QEMU).
        let seconds = job.message.down_for.unwrap();
        assert!(
            (3 * 3600 - 30..=3 * 3600 + 30).contains(&seconds),
            "{seconds}"
        );
        let text = job.message.text();
        let expected = format!(
            "GAP: kinomi on testhost was not running for {} (power loss or crash) until ",
            gap::duration(seconds)
        );
        assert!(text.starts_with(&expected), "{text}");
        // Measured once.
        service.check_gap(true);
        assert!(jobs.try_recv().is_err());
        service.flush();
        let log = log_text(&dir);
        assert!(
            log.contains("event=CLOCK_CHECK server=ntp.test ok=true offset_ms=14400000"),
            "{log}"
        );
        assert!(log.contains("event=GAP from="), "{log}");
        assert!(log.contains("msg=\"power loss or crash\""), "{log}");
    }

    #[test]
    fn short_gaps_and_pauses() {
        let dir = TestDir::new("run-gap-short");
        let now = clock::unix_seconds(SystemTime::now());
        let last = LastRun {
            time: now - 60,
            stopped: true,
        };
        let (mut service, jobs) = gap_service(&dir, last);
        // No answer from the NTP server: the system clock decides.
        service.handle(Event::ClockChecked {
            server: "ntp.test".into(),
            result: Err("timeout"),
            time: SystemTime::now(),
        });
        assert!(service.gaps.as_ref().unwrap().last.is_none(), "measured");
        assert!(jobs.try_recv().is_err(), "1 min is no gap");
        // A pause of the running process counts too.
        service.handle(Event::Paused {
            seconds: 600,
            time: SystemTime::now(),
        });
        assert!(jobs.try_recv().is_err());
        service.handle(Event::Paused {
            seconds: 1200,
            time: SystemTime::now(),
        });
        let job = jobs.try_recv().unwrap();
        assert_eq!(job.message.detail, "system paused");
        assert_eq!(job.message.down_for, Some(1200));
    }
}
