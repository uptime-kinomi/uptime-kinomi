# Changelog

All notable changes to this project are documented in this file.
The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Changed

- Upgrade test: also reads the data written by 1.7.0.

## [1.7.0] - 2026-12-19

Post-quantum security: TLS connections offer the hybrid key exchange
X25519MLKEM768, and releases are signed twice, with Ed25519 and the
post-quantum SLH-DSA; `self-update` requires both from now on. For the
TLS part, AWS-LC replaces ring as the crypto library, kinomi's one C
dependency (SPEC.md §1). Existing configurations work unchanged.

### Security

- Post-quantum TLS: outgoing connections (http monitors, TLS of tcp and
  mqtt monitors, every notifier, self-update) offer the hybrid key
  exchange X25519MLKEM768 first, and fall back to X25519 for servers
  without it. Recorded traffic, e.g. a mail password, cannot be
  decrypted later with a quantum computer.
- For that, the crypto library is AWS-LC (through `aws-lc-rs`) instead of
  ring, which has no ML-KEM. It is kinomi's one C dependency, an explicit
  exception (SPEC.md §1); building from source needs a C compiler.
- Post-quantum release signatures: every release's `SHA256SUMS` is also
  signed with an SLH-DSA key (Minisign 2, `SHA256SUMS.minisig2`), and
  `self-update` installs a release only if both signatures, Ed25519 and
  SLH-DSA, are valid and name the same version. The earlier releases got
  this signature too, so downgrades work as before. `install.sh` and the
  Ansible roles check it with minisign 2 or OpenSSL 3.5 where available.
  `sign-release.sh` signs with both keys (needs minisign 2) and adds the
  second signature to older releases (`--add-pq`).

### Changed

- Updated dependencies: jiff 1.1 (its first stable major version; time
  zones and maintenance windows unchanged), ureq 3.5.2, rustls 0.23.49,
  toml 1.2, signal-hook 0.4.6, webpki-roots 1.0.12 (current Mozilla root
  certificates); fewer crates in the build. ureq stays on 3.5: from 3.6
  on it would bring the aws-lc C library instead of ring.
- Upgrade test: also reads the data written by 1.6.0.

## [1.6.0] - 2026-12-18

Monitors for UDP services, MQTT brokers and topics, and the Pi itself
(disk, memory, temperature, load); notifications to Matrix, Signal and
any program. Every notifier now has its own queue, a `down` that did not
get through before a restart is sent afterwards, and a full review fixed
a number of older bugs (see below). No new dependency. Existing
configurations work unchanged.

### Added

- `udp` monitors: send a request (`send` or `send_hex`) and wait for a
  reply, optionally with `expect` bytes in it; for SNMP, STUN/TURN, game
  servers and the like. Lost requests are sent again within `timeout`; a
  closed port fails at once. The reply is never parsed or shown.
- `command` notifier: runs an allowed program for each message, with the
  message in `KINOMI_*` environment variables, under the same rules as
  `command` monitors (`[commands] allow`, no shell, cleared environment,
  process group killed at `timeout`). For channels kinomi does not speak
  itself. The documentation shows a Pushover script.
- `mqtt` monitors: log in to an MQTT broker (MQTT 3.1.1, optionally with
  TLS and a password), and optionally wait for a message on a topic,
  e.g. a device's retained `online` state (`topic`, `expect`). kinomi's
  own small client, no new dependency; packets are fuzzed (`mqtt`
  target).
- `system` monitors: free disk space, available memory, temperature or
  load of the machine kinomi runs on, read from the kernel without an
  external program.
- `matrix` notifier: messages to a Matrix room with an access token.
- `signal` notifier: Signal messages through a signal-cli REST server.

### Changed

- Every notifier has its own queue: one that is slow or unreachable no
  longer delays the messages of the others. A newer reminder replaces a
  waiting one of the same monitor, and a reminder to a notifier that just
  failed is tried once.
- Notifications are not sent again after an answer that will not change
  (HTTP 4xx other than 408 and 429, e.g. a wrong token), nor after an
  e-mail whose end the mail server did not confirm (it may have arrived).
- Messages still queued when kinomi stops (e.g. for an update) are sent
  before it ends, one attempt each, for up to 20 s. Before, they were
  lost, and a monitor that was DOWN after the restart never notified.
- A `down` message that did not reach a notifier before a restart is sent
  to it after the restart, if the monitor is still DOWN: with its first
  result, or at once for a push monitor. State files keep which
  notifiers delivered it (`down_delivered`); kinomi 1.5 and older rebuild
  such a state file from the log.
- http monitors follow only real redirects (301, 302, 303, 307, 308); a
  304 or 300 is rated like any other status. A relative `Location` is
  resolved as in RFC 3986 (queries, fragments, `../`).
- `check-config` warns about a `resend_interval` below 1 minute, and
  about tokens of ntfy, Gotify and Matrix sent over `http://` to another
  machine; a token with a space or line break is an error.
- `check-config` lists monitors with their type aligned also for
  `domain`, `command` and `system`.
- The weekly update timer runs at a random point in the week that stays
  the same for each machine, instead of Monday 04:00-06:00 for everyone.
  Installed timers change when `install.sh` or the Ansible role runs
  again.
- Upgrade test: also reads the data written by 1.5.0, and the data of
  every release from 0.2.0 on was made again with monitors that write
  every kind of log line and state (WARN, FAIL/PENDING, MAINT, NOTIFY,
  `cert_expires`, `last_error`), not only UP and DOWN.

### Fixed

- Log: a write that failed part-way (disk full) wrote its lines twice on
  the next attempt; a line cut off by a power cut swallowed the next one.
- A clock far ahead for a moment (a bad real-time clock, a wrong NTP
  answer) deleted all log files and the history, and after the clock was
  right again the events since the last state save were lost at the next
  restart.
- Gap detection measured from the day before if the last log line was cut
  off by a power cut.
- `ntp` monitors and the clock check rejected good answers of fast time
  servers in the LAN now and then as `invalid reply` (millisecond
  rounding); unreachable hosts are reported as such, not as `timeout`.
- dns monitors failed with `network unreachable` when the system's
  nameserver is a link-local IPv6 address (`fe80::1%wlan0`).
- Basic Auth: passwords of exactly 72 bytes were hashed differently from
  htpasswd, nginx and Apache.
- `/metrics` rounded the uptime ratio up (one failed check in 30 days
  showed as `1.00000`); it is rounded down like on the pages.
- A control character in an incident's text made the Atom feed invalid
  XML. Characters XML does not allow are now left out of all generated
  pages and feeds, and `check-config` warns about them in incidents.
- The built-in server did not answer requests whose head ends with bare
  line feeds.
- `--config-dir ../dir` made every `command` program "contain ..".
- `self-update` gave the new binary the mode 0755 minus the umask (with
  umask 077, a root-installed binary the service user could not run).
- `command` programs started while kinomi was stopping could outlive it.
- A power cut right after a state file was saved or `self-update`
  replaced the binary could undo the rename: the directory is now synced
  too.
- The mode B proxy examples did not pass `/healthz` to kinomi (add the
  block to an existing setup to check `/healthz` from elsewhere).

### Security

- The built-in server counts the time a connection waits for a handler
  against its 5 s for the request head, and a client address other than
  loopback (a reverse proxy) may hold at most 8 connections: a few idle
  connections from one machine could block it for many seconds, also for
  push requests.
- TOML errors no longer show the line of the file: it could hold a
  password or token (`check-config` output, journal).
- The keyword search of `http` monitors takes time linear in the body: a
  body made to almost match a long keyword everywhere cost up to 256
  comparisons per byte (slow on a Pi 1 with `max_body_bytes` of 1 MiB).
- Release builds (tags) do not use a cached `cross` binary, and
  `sign-release.sh` passes the GitHub token to curl in a file, not on
  its command line.
- `sign-release.sh` always verifies the build attestations before
  signing, without a GitHub login (with cosign): every binary must have
  been built by the release workflow from the commit the tag has in the
  maintainer's checkout, on a GitHub-hosted runner.

## [1.5.0] - 2026-12-11

E-mail notifications through your mail server, STARTTLS for `tcp`
monitors (mail servers on ports 587, 143, 110) and a new `ntp` monitor
for time servers and the Pi's own clock. No new dependency. Existing
configurations work unchanged.

### Added

- `smtp` notifier: e-mail through a mail server (submission with
  STARTTLS on port 587, TLS on port 465, or a local relay), with
  `AUTH PLAIN` or `AUTH LOGIN`, to 1-20 recipients. kinomi's own small
  SMTP client on the existing rustls setup: no new dependency, no
  external program. TLS is never skipped and a password is never sent
  unencrypted. A refused address does not keep the other recipients
  from getting the message. Server replies are fuzzed (`mail_reply`
  target).
- `tcp` monitors: `starttls = "smtp"`, `"imap"` or `"pop3"` for servers
  that greet in plain text and switch to TLS (ports 587/25, 143, 110):
  the certificate checks of `tls = true`, without logging in. A server
  that does not offer STARTTLS fails the check.
- `ntp` monitors: does a time server answer, and how far is this
  system's clock from it (`offset_warn`, default 1 s; `offset_fail`).

### Changed

- Upgrade test: also reads the data written by 1.4.0.
- serde 1.0.230 (1.0.229 was yanked).
- The clock check of `[time] ntp_server` reports a server that is not
  synchronized, refuses (kiss-o'-death) or whose port is closed at once
  (`event=CLOCK_CHECK ok=false msg=...`), instead of waiting for the
  timeout.

## [1.4.0] - 2026-12-04

Gap detection: kinomi reports when it was not running (Pi off, power
loss, crash), measured with a clock it can trust, optionally checked with
an NTP server. The favicon of a status page shows its state. Existing
configurations work unchanged.

### Added

- The favicon of a status page shows its state: the logo with a red,
  yellow, green, blue (maintenance) or grey (no data) dot. One file per
  state, so browser caches never show a stale one, and each page refresh
  updates the tab. Page option `status_favicon` (default `true`; `false`
  for the plain logo).
- Gap detection: with `[gaps] alert_after` in `kinomi.toml`, kinomi
  reports when it was not running (Pi off, power loss, crash, stopped) for
  at least that long, as a new `gap` notification and `event=GAP` in the
  log. The gap is measured once the clock can be trusted: after an answer
  of the new `[time] ntp_server` (a small SNTP client; the offset is
  logged as `event=CLOCK_CHECK`, the clock is never set), after
  systemd-timesyncd synchronized it, or 15 minutes after the boot.
  Notifier files with an explicit `events` list need `"gap"` added. New
  fuzz target `ntp`.

### Changed

- Upgrade test: also reads the data written by 1.3.0.
- Built-in RDAP server list: IANA's of 2026-12-02 (adds `.gf` and `.mq`).
- Documentation: domain monitors for domains with auto-renewal
  (`expiry_warn = "7d"`, `expiry_fail = "0s"`).

## [1.3.0] - 2026-12-01

Two new monitor types: `domain` (when a domain registration expires, from
the registry's RDAP service) and `tag` (one monitor for all monitors with
a tag, e.g. "the shop" on a public page). Existing configurations work
unchanged; `command` monitors now also work below a group-writable
`~/.config` on Debian and Raspberry Pi OS.

### Added

- `domain` monitors: when the registration of a domain expires, from the
  registry's RDAP service (WARN 30 days, failure 7 days before by
  default; also fails for `redemption period`, `pending delete`,
  `client hold` and `server hold`). The RDAP servers come from IANA's
  list, built into the release (`assets/rdap-servers.txt`, regenerated by
  `contrib/release/update-rdap.py`); `server` overrides it. Checked every
  12 hours by default. Answers are fuzzed (`rdap` target).
- `tag` monitors: one monitor for all monitors with a tag, DOWN when one
  of them is DOWN, WARN when one is WARN. For public pages that should
  show whether "the shop" works without listing its parts. Not polled: it
  follows its members' results at once.

### Changed

- Upgrade test: also reads the data written by 1.2.0.

### Fixed

- `command` monitors on Debian and Raspberry Pi OS: every program below
  `~/.config` was refused, because there new files and directories are
  group-writable (umask 002). Group write permission is now accepted for
  the user's private group (the user's primary group, with no other
  members), like Debian's OpenSSH does for `~/.ssh`.
- The user's UID comes from the system instead of `/proc`. Without `/proc`,
  the check that kinomi does not run as root could not tell, the default
  `output_dir` in `/run/user/<uid>` was not found, and every `command`
  program was refused.

## [1.2.0] - 2026-11-17

Three new kinds of checks: `ping`, `command` (run a local program, e.g. a
monitoring plugin) and TLS for `tcp`. Existing configurations work
unchanged; `command` monitors only run programs listed in the new
`[commands] allow` of `kinomi.toml`.

### Added

- `ping` monitors: ICMP echo requests (`count`, `loss_warn`, `slow_warn`).
  kinomi uses the kernel's unprivileged ICMP sockets, so no root and no
  capabilities are needed; `check-config` warns if the kernel setting
  `net.ipv4.ping_group_range` does not allow them. Replies are fuzzed
  (`icmp` target). New dependency: `rustix` (safe system calls).
- `command` monitors: run a local program and use its exit code (Nagios
  plugin convention: 0 UP, 1 WARN, 2 and others DOWN), so the existing
  monitoring plugins (disk space, NTP, SMTP with STARTTLS, ...) work.
  Only programs listed in the new `[commands] allow` of `kinomi.toml` run,
  from paths no other user can change, without a shell, with a cleared
  environment; at `timeout` the whole process group is killed. The output
  is thrown away, or with `keep_output = true` kept as a download behind
  the login of private pages (`/private/_output/<monitor>.txt`), never
  shown. The mode-B proxy configurations in `contrib/` have a new
  `/private/_output/` block for it: add it to an existing mode-B setup
  before using `keep_output`.
- `tcp` monitors: `tls = true` does a TLS handshake after connecting
  (IMAPS, SMTPS, LDAPS, ...), with `tls_verify`, `tls_expiry_warn` and
  `tls_expiry_fail` as for `http`; `expected_banner` is read through TLS.

### Security

- TLS (the certificate check of `http` monitors, and `tcp` with
  `tls = true`): a server that sent its data one byte at a time could
  hold a check, and a worker, for hours past `timeout`. kinomi now drives
  TLS itself and checks the deadline before every read and write.

### Changed

- Upgrade test: also reads the data written by 1.1.0.

### Fixed

- A relative `--config-dir` (or `$KINOMI_CONFIG_DIR`) is made absolute
  against the current directory. Before, paths in the configuration
  stayed relative too.

## [1.1.0] - 2026-11-04

JSON checks for HTTP monitors, and fixes from a review of spec, code and
documentation. Existing configurations work unchanged.

### Added

- HTTP monitors: JSON checks. `json_path` picks one value of a JSON answer,
  and `json_max_age` (a date not older than this), `json_equals` or
  `json_min`/`json_max` checks it. For example: fail when the latest
  release of a GitHub repository is older than 80 days. kinomi's own
  parser reads the answer in one pass without recursion; it is fuzzed and
  compared with `serde_json`. The value itself is never logged or shown.

### Changed

- CI also runs weekly without changes, so new advisories for dependencies
  and breakage on the latest stable Rust are noticed.
- Upgrade test: also reads the data written by 1.0.0.

### Fixed

- `check-config` now also checks the contents of the htpasswd file (bcrypt
  hashes only, no empty or duplicate users, at least one user). Before, it
  only checked that the file exists, and `run` failed on such a file.
- TCP monitors with `banner`: a server that closes the connection without
  sending the banner (or only its start) is reported as `connection closed
  before banner`, not as `unexpected banner`.
- HTTP monitors with `keyword`: the body buffer is reserved once, so a
  check never needs more than `max_body_bytes` of memory for it.
- Documentation: `check-config` warnings show absolute paths, the install
  script enables lingering (a system setting), and smaller corrections.

## [1.0.0] - 2026-11-02

The first stable release. From now on, updates within 1.x never break a
working configuration, the command line, URLs, `status.json`, `/metrics`
or the data files (SPEC.md §16, "Compatibility and updates" in the
documentation). The weekly update timer will not move to 2.0 on its own.

**Before you update:** nothing to do when you come from 0.8.0. From an
older version, read the "Before you update" notes of 0.7.0 and 0.8.0.

### Added

- Troubleshooting: why `journalctl --user` shows nothing on Raspberry Pi
  OS (the journal is kept only in RAM there) and how to keep it on disk.

### Changed

- The specification's status is "stable"; README and documentation no
  longer call kinomi pre-1.0.
- Upgrade test: also reads the data written by 0.8.0.

### Fixed

- Documentation: the `status.json` shell check matched `"overall":"up"`
  without the space kinomi writes, so it never succeeded; the `output_dir`
  default and the number formats in the `status.json` and `/metrics`
  examples now match the real output; the downgrade example no longer
  suggests a version that rejects today's configuration.

## [0.8.0] - 2026-11-02

The last renames before the configuration is frozen for 1.0.

**Before you update:** rename `expect_banner` in TCP monitors to
`expected_banner`. The weekly update timer checks the configuration with
the new version and stays on 0.7.0 until you have done this. If you scrape
`/metrics`, adapt dashboards and alerts to the new response time metrics.

### Changed (breaking)

- TCP monitors: `expect_banner` is renamed to `expected_banner`, like
  `expected_status` (http) and `expected` (dns). The old name is an error.
- `/metrics`: response times are in seconds, as Prometheus expects:
  `kinomi_check_response_ms_24h` is now `kinomi_check_response_24h_seconds`
  and `kinomi_monitor_response_ms_24h` is now
  `kinomi_monitor_response_24h_seconds`. Adapt dashboards and alerts.

### Added

- Issue templates for bug reports (asking for the version, the system and
  the `check-config` output) and feature requests; security reports are
  pointed to private reporting.

### Changed

- Links to the documentation (README, `install.sh`, the 421 response,
  `contrib/`) point to the documentation of the latest release
  (`/en/stable/`) instead of the development version.
- Documentation built from `main` is labelled "(development)".
- Upgrade test: also reads the data written by 0.7.0.

## [0.7.0] - 2026-11-01

Preparation for 1.0: the compatibility rules, two configuration keys
renamed before they are frozen, the documentation at
https://kinomi.readthedocs.io/, and `SECURITY.md`.

**Before you update:** move `grace` of push monitors into their `[push]`
table, and rename `tls_expiry_down` to `tls_expiry_fail`. The weekly update
timer checks the configuration with the new version and stays on 0.6.0
until you have done this (see `systemctl --user --failed`).

### Changed (breaking)

- Push monitors: `grace` moved into the `[push]` table. A top-level
  `grace` is now an error ("unknown field `grace`"); move the line below
  `[push]`.
- HTTP monitors: `tls_expiry_down` is renamed to `tls_expiry_fail` (the
  check fails; the monitor goes DOWN only after its retries). The old name
  is an error.

### Added

- Compatibility rules for 1.0 (SPEC.md §16, "Compatibility and updates" in
  the documentation): what stays stable within a major version and how
  breaking changes are announced.
- From 1.0 on, `self-update` without `--release`, and so the weekly update
  timer, does not install a new major version; it reports it instead.
- `SECURITY.md`: how to report a vulnerability privately, supported
  versions, and what happens if a release key is exposed.
- Upgrade test: the logs and state files written by the releases 0.2.0 to
  0.6.0 are read by the current version (`tests/compat.rs`).
- Documentation at https://kinomi.readthedocs.io/en/latest/: installation with
  `install.sh`, by hand or with Ansible, a first-steps tutorial, examples
  for every monitor and notifier type, status pages, incidents and
  maintenance, reverse proxies, updates, logs, troubleshooting, and the
  specification. Every configuration example in it is a file in
  `docs/examples/` that `cargo test` runs through `check-config`.

### Changed

- README: shorter, with a screenshot; the details moved to the
  documentation.
- `install.sh`: the starter configuration links to the documentation.
- `contrib/examples/config`: the push monitor has its token inline
  (`token`), with `token_file` as a commented-out alternative.
- Logo and favicon: grey screen without grid, and the pulse line without
  its dark outline.
- `421 Misdirected Request` explains the fix: add the name or address to
  `hostnames` (typically needed after the machine got a new IP address).
- Specification: push URLs are not "uptime-kuma compatible". uptime-kuma
  tokens are valid, but kinomi serves `/push/<token>`, not
  `/api/push/<token>`.

### Fixed

- Documentation: the default of `tls_expiry_warn` is `14d` (it said `0s`),
  log examples show single-word `msg` values without quotes as they are
  written, and a push with `status=up` sends `up` also in a maintenance
  window. Limits of page descriptions, group names and maintenance titles
  are documented.
- The first heartbeat was sent before the built-in server listened, so a
  heartbeat to the same machine logged `ok=false msg="connection refused"`
  at every start.

## [0.6.0] - 2026-10-29

### Security
- `HEAD` on a percent-encoded push URL (`/%70ush/<token>`) still counted
  as a push: the method check used the raw path. Now every decision uses
  the decoded path.
- Built-in server: every response has `Cache-Control` (before, `400`,
  `401`, `429`, `431` and redirects below `/private/` had none, and a `301`
  is cacheable by default); the 10 s write timeout covers the whole
  response; the accept loop pauses after an error (e.g. out of file
  descriptors) instead of spinning.
- `http.url` with a user name or password (`https://user:pw@...`) is
  rejected (it was shown on private pages); `check-config` warns about
  credential headers (`Authorization`, API keys, ...) in monitor files that
  are readable by all users.
- Ansible roles: they stop if `data_dir`, `log_dir` or `output_dir` is
  inside the configuration directory (relative, or an absolute path into
  the live directory), which replacing the directory would delete.

### Added
- `check-config` warns when `data_dir`, `log_dir` or `output_dir` is inside
  the configuration directory.
- `server.hostnames` accepts IPv6 addresses (`"::1"`, compared as
  addresses). install.sh `--listen` accepts IPv6 addresses and then adds
  `::1` to `hostnames`.
- Log: `event=DISABLED monitor=ID` after `event=START` for every disabled
  monitor; state files: `paused = true` while a monitor is disabled.

### Fixed
- Push monitors could stay UP for days without a push. Every start set the
  deadline `interval + grace` after the start, so a monitor never failed if
  kinomi restarted more often than that (deploys, updates, reboots). Now
  the deadline after a start is where it would have been without the
  restart (counted from the last push or missed push), but at least `grace`
  after the start. A monitor that was disabled waits a full
  `interval + grace`, and a wrong clock at the start (fake-hwclock before
  NTP) is corrected when the clock jumps.
- Reminders (`resend_interval`) only came with a result, so a daily push
  monitor reminded at most once a day, and every restart postponed the
  next one. They are now sent on time and keep their schedule from when
  the monitor went DOWN.
- A push monitor that was DOWN stayed DOWN after a maintenance window even
  if pushes came in during it. A push with `status=up` now counts inside a
  window too (see Changed).
- The push examples set `retries = 0`: with `[defaults] retries = 1`, a
  missed daily push only made the monitor DOWN a day later.
- A monitor that came back from DOWN straight into WARN (e.g. with an
  expiring certificate) sent only `up`; now also `warn` (at most once per
  24 h as before).
- A notification endpoint that answered with a redirect (e.g. an `http://`
  ntfy URL redirecting to https) was logged as delivered (`ok=true`) without
  delivering anything. Any non-2xx answer is now an error (`HTTP 301`) and
  retried.
- `timeout` now covers the whole check: before, an `http` check got the
  full timeout for every redirect hop (up to 11 times with
  `max_redirects = 10`), and a `tcp` banner read for every read.
- A state file with an incomplete `last_error` pair was half loaded before
  being rejected; the following replay then skipped the data it had not
  loaded (heartbeat bar, totals, changes). Now a broken file leaves nothing
  behind (regression in 0.5.0).
- Replay counted `event=NOTIFY` lines against `covered_events`, so a result
  of the same second could be counted twice (regression in 0.5.0).
- State files of 0.4.0 with `state = "MAINTENANCE"` kept showing
  MAINTENANCE outside any window; they are read as UNKNOWN. State files
  with more than 100 state changes are trimmed when loaded.
- Results inside a maintenance window did not log `cert_expires`, so a
  rebuilt state lacked it.
- If removing stale pages at startup kept failing, every render rewrote
  all files (SD card wear). The cleanup is now tried once and its error
  reported; the pages count as written.
- Log cleanup: a failed deletion of expired log files was reported as a
  failed log write; it is now a warning, tried again the next day. A file
  that cannot be deleted no longer stops the deletion of the others.
- Paused monitors showed "PAUSED for …" with the time since their last
  state change; now no duration (and `since: null` in `status.json`).
- The Atom feed was invalid without `server.base_url`: entries without a
  link need content. Every entry now has content (its title if there is no
  text).
- `event=AUTH_FAIL` could be logged after `event=STOP` at shutdown.
- `check-config` with a broken `kinomi.toml` also reports duplicate push
  tokens.
- Update timer: a new version that crashed and was restarted by systemd
  within the 15 s check counted as running; now the main process must be
  the same after 15 s.
- `install.sh` never overwrites a starter file (before, all of them were
  written whenever `kinomi.toml` was missing), says that `--listen` only
  applies to a new configuration, its summary shows the address and
  directories of the configuration in effect, and `--uninstall` no longer
  names a fixed data path.
- Ansible root role: installs `sudo` (needed for commands as
  `KINOMI_USER`), and test-runs a downloaded binary as `KINOMI_USER`, not
  as root.
- The mode-B proxy examples send `Cache-Control: no-cache` for public pages
  (kinomi's own server does the same; the proxies also use it for
  `/assets/`).

### Changed
- A push with `status=up` inside a maintenance window is processed as
  outside it (logged `UP`, may change the state and send `up`). Missed
  pushes and `status=down` are still `MAINT`.
- The uptime badge moved from `badge/{monitor}-uptime.svg` to
  `badge/uptime/{monitor}.svg`: monitor `web-uptime`'s state badge and
  monitor `web`'s uptime badge had the same name, and one overwrote the
  other. Old files are removed.
- Ansible roles: the configuration is sent as one archive instead of one
  transfer per file (twice). Ansible Vault files are decrypted and symlinks
  followed on the controller; on the target the archive is unpacked into an
  emptied staging directory (by `KINOMI_USER` in the root role), checked,
  and replaces the live directory only if something differs. A complete
  run takes about 4.5 minutes on an idle Raspberry Pi 1.
- Downgrade to 0.5.0 (e.g. `self-update --rollback`): 0.5.0 cannot read
  the state file of a disabled monitor (`paused` key) and rebuilds that
  monitor from the log.

## [0.5.0] - 2026-10-27

No action is needed for upgrading: state files of 0.4.0 are read as before
(new keys are added on the next save).

### Security
- Built-in server: the 5 s read timeout applied to each read, so four
  clients sending one byte every few seconds could block it. The whole
  request head now has one 5 s deadline, and the 8 KiB head limit is exact.
- The `http` monitor no longer sends `basic_auth_*` credentials and custom
  `headers` to redirect targets on another origin (scheme, host, port).
- `HEAD /push/<token>` no longer counts as a push (link previews and probes
  kept push monitors up); it gets `405` with `Allow: GET, POST`.
- `contrib/nginx/mode-b.conf`: private pages lost the CSP and the other
  security headers, because nginx does not inherit `add_header` into a
  location that sets its own. They are now repeated there.

### Added
- Failed logins are now logged, as promised by the spec: one line
  `event=AUTH_FAIL count=N throttled=M` per log flush with failures.
- Page states and the banner carry a symbol (✓ ⚠ … ✗ ⚙ ‖ ?) besides text
  and colour, as the spec requires (never colour alone).
- The private self status shows the average check time of the last 24 h
  and the time of the last log flush; `/metrics` has them as
  `kinomi_check_response_ms_24h` and `kinomi_last_log_flush_timestamp_seconds`.
- Private pages and the private `status.json` show the last error (time
  and message of the last FAIL or DOWN), not only the last check's message.
  State files keep it (`last_error_time`, `last_error`).
- `check-config` also warns when the htpasswd file, `kinomi.toml` with a
  `[heartbeat]` URL, or a webhook file with an inline URL is readable by all
  users. Webhooks accept `url_file` instead of `url`.

### Fixed
- A restart during a maintenance window forgot the state from before the
  window: a monitor that was DOWN started over and sent a second DOWN
  notification. MAINTENANCE is now derived from the windows when pages are
  built, so it is also shown from the start of a window (not only after the
  first check in it) and ends with the window.
- After a failed write of the status pages (e.g. a full disk), files whose
  content did not change afterwards (style sheet, favicon, badges) were never
  written again. Now everything is written again after a failure.
- `log_dir` and the fallback page directory follow a configured `data_dir`
  (`<data_dir>/log`, `<data_dir>/www`); before, they stayed below
  `~/.local/state/uptime-kinomi`.
- `dns` monitors accept names with `_`, such as `_dmarc.example.org`.
- `check-config` with a broken `kinomi.toml` now still checks monitors and
  pages (with the built-in defaults), so it reports every problem at once.
- Replay at startup dropped log events from the same second as the state
  file's `covered_until` that were logged after the state was saved. State
  files now also store `covered_events`, the number of events of that
  second they include.
- A check could take longer than its `timeout`: the certificate handshake
  of `http` got a full `timeout` of its own after the request, and the
  name lookups of `tcp` and of the certificate check waited for the system
  resolver as long as it took. Now the whole check stays within `timeout`.
- `/healthz` answered `200 ok` even with a stuck scheduler. It now checks
  that the dispatcher and the event loop ran within the last 10 s, and
  answers `503` otherwise.
- Stale badges (monitor removed from a page, or `show_badges` turned off)
  and the private assets without private pages are removed from
  `output_dir` at startup. In mode B the proxy served them from disk.
- Ansible roles: a renamed or removed configuration file stayed on the
  target (in the staging and the live configuration directory), so e.g. a
  renamed push monitor existed twice and `check-config` reported a
  duplicate token. The staging directory is now emptied before each check,
  and files no longer in the source are removed from the live directory.
- Ansible roles: the first installation now also checks the trusted
  comment and test-runs the binary, like `install.sh`.
- Weekly update timer: a service that was enabled but stopped was rolled
  back (and then started) after an update. Now a stopped service stays
  stopped and uses the new version at its next start.
- A monitor that was PENDING before a restart started counting failures
  from 1 again, so with `retries` of 2 or more it went DOWN later than it
  should. The count now continues from the heartbeat bar.

### Changed
- Logo and favicon: the white ring is as wide as the pulse line; the berry
  is correspondingly larger.
- `/metrics` leaves disabled monitors out of every per-monitor metric.
- `check-config` warns about `timeout` in a push monitor (it has no effect).
- SPEC.md and AGENTS.md describe the code as it is: all defaults and limits,
  the state file and log formats, notification texts, server limits.

## [0.4.0] - 2026-10-27

**Upgrading:** with the default `output_dir`, pages of the user service move
from `~/.local/state/uptime-kinomi/www` to the tmpfs
`/run/user/<uid>/uptime-kinomi/www` (if lingering is enabled or you are
logged in). If a web server reads the files directly (mode B), point it to
the new path or set `output_dir` in `kinomi.toml`. Data and logs stay where
they were.

### Added
- `contrib/install.sh`: one-line installation for the current user (no
  root): picks the binary for the CPU, verifies the release signature with
  minisign or OpenSSL 3 and the checksum, creates a starter configuration,
  checks an existing configuration with the new version before replacing
  anything, and installs a systemd user service. `--listen`, `--version`,
  `--no-service`, `--no-auto-update`, `--uninstall`.
- Ansible: the playbook is replaced by two roles. `contrib/ansible-role-user/`
  deploys for the login user without any become. `contrib/ansible-role-root/`
  logs in as root, installs `curl`, `wget` and `minisign` with apt, and
  creates `KINOMI_USER` (default `kinomi`) if it does not exist. Both enable
  lingering, so the service starts at boot without a login, and download and
  verify the latest release only if no binary is installed; an installed one
  is never replaced.
- Weekly self-update: `contrib/systemd/user/uptime-kinomi-update.timer` and
  `.service` run `self-update`, check the configuration with the new version,
  restart the service and roll back if the check fails or the service does
  not stay up. Enabled by `install.sh` (`--no-auto-update` to skip) and the
  Ansible roles (`kinomi_auto_update`).
- Fuzzing: nine cargo-fuzz targets in `fuzz/` for every parser of network
  data (HTTP requests and routing, Basic Auth, push, redirect targets, DNS,
  certificates, release metadata) and of configuration, log and state files,
  some with round-trip properties. CI fuzzes each target for a minute on
  every change and for 30 minutes weekly; `cargo test` runs the seeds on
  stable. The code is now a library plus a small `main.rs`, so that the
  parsers can be fuzzed.
- Favicon: every page links `assets/favicon.svg`, served at
  `/assets/favicon.svg` (and below `/private/`).

### Changed
- New logo: a blackberry with a pulse line, as a round sticker. `docs/logo.py`
  generates `docs/logo.svg` and `assets/favicon.svg`.
- Default directories depend only on the user, never on how kinomi was
  started: the systemd service and a manual `uptime-kinomi run` use the same
  data, log and page directories. `$STATE_DIRECTORY` and the other systemd
  variables are no longer read; pages go to `/run/user/<uid>/uptime-kinomi/www`
  (a tmpfs) when that directory exists. The user unit sets no directories;
  for the system unit, the paths are set in `kinomi.toml`.
- `run` prints the config, data, log and page directories and the server
  address at startup.
- SPEC.md §1 lists resource measurements from a Raspberry Pi 1; §10.2
  explains why pages belong on a tmpfs.

### Fixed
- An htpasswd line with a multi-byte character in the hash crashed
  `check-config` and startup instead of being reported (found by fuzzing).
- Status pages are written without fsync (they are regenerated anyway):
  on a Raspberry Pi 1 with `output_dir` on the SD card, 50 monitors wrote
  4.2 MB in 10 minutes. State files are still written durably.
- The systemd user unit no longer uses `StateDirectory=`: systemd 255+
  linked `~/.local/state/uptime-kinomi` to the configuration directory
  `~/.config/uptime-kinomi` (found on a Raspberry Pi with systemd 257).
- Output to a closed pipe (e.g. `uptime-kinomi check-config | head`) no
  longer panics with "Broken pipe".

## [0.3.0] - 2026-10-23

All planned features: push and DNS monitors, notifications, heartbeat
(M3), incidents, maintenance windows, status.json, feeds, badges,
/metrics and deployment examples (M4).

### Added
- `push` monitors: `GET`/`POST /push/<token>` (uptime-kuma compatible,
  `?status=down` supported, everything else ignored and never stored),
  constant-time token check, one push per second per token, empty
  responses; DOWN after `interval + grace` without a push.
- `dns` monitors with a built-in minimal DNS client (A, AAAA, CNAME, MX,
  TXT, NS; CNAME chains; optional expected answer set).
- Notifications: `webhook` (JSON, Discord, Slack/Mattermost), `ntfy`,
  `gotify` and `telegram`, for the events down, up (with downtime), warn (at
  most once per 24 h) and reminder (`resend_interval`); sent by a separate
  thread with retries, every result logged as `event=NOTIFY`.
- Outbound heartbeat (`[heartbeat]`), changes logged as `event=HEARTBEAT`.
- Incidents (`incidents/*.toml`) on pages and in feeds.
- Maintenance windows (`maintenance/*.toml`, once/daily/weekly in local
  time): results are logged as `MAINT`, counted separately, and neither
  change the state machine nor send notifications.
- `status.json` per page (schema 1), Atom feed per page, SVG badges
  (`show_badges`), `/metrics` in the Prometheus text format
  (`server.metrics`, behind Basic Auth). Public files contain only what the
  public page shows.
- `contrib/`: example configuration (checked in CI), systemd user and
  system units, nginx and Apache examples for both deployment modes, an
  Ansible playbook.
- `check-config` lists pages, notifiers, incidents and maintenance windows.

## [0.2.0] - 2026-10-23

First version that monitors: `http` and `tcp` monitors, the check log and
status pages with the built-in server (milestones M1 and M2).

### Added
- `run`: the monitoring service. A dispatcher with a bounded queue and
  worker threads; every monitor has a fixed time grid; under overload,
  waiting checks are served round-robin and missed grid points are logged as
  `result=SKIPPED count=N`, so all monitors are checked equally often.
  SIGTERM/SIGINT flush the log. Waits for a plausible clock (no RTC) and
  logs clock jumps. Warns when running as root.
- Check log: one logfmt file per UTC day, buffered writes, retention.
- State machine: UP, WARN, PENDING (retries), DOWN; state changes are also
  printed to stderr (journal).
- `check-config` validates `kinomi.toml` and `monitors/*.toml` completely
  and lists the monitors.
- Status pages: public and private pages from `pages/*.toml`, heartbeat
  bar, uptime over 24 h and 30 d, average response time, certificate
  expiry, overall banner, private details and self status; static HTML5 +
  CSS without JavaScript, light and dark mode, time zone from the system
  tz database. Written to `output_dir` only when changed.
- Built-in HTTP server: serves the pages from memory, Basic Auth with
  bcrypt htpasswd files (Apache/nginx compatible) and a verification cache,
  throttling after failed logins, Host header check, strict headers (CSP,
  nosniff, no framing), GET/HEAD only, bounded threads and request sizes.
- State files per monitor (human-readable TOML) and log replay at startup;
  `rebuild-state` regenerates them from the log.
- `hash-password USER` and `gen-token`.
- Pauses of the whole process (e.g. standby of a VM host) are logged as
  `event=PAUSED` and their missed checks as `SKIPPED msg="paused"`.
- Monitor types `http` (status codes and ranges, keyword, redirects checked
  hop by hop, body limit, headers, basic auth, slow warning, TLS
  certificate expiry with WARN/DOWN thresholds) and `tcp` (connect, banner).
  TLS errors are reported as coarse classes (expired, unknown issuer, wrong
  host name, ...), never with data from the server.

## [0.1.1] - 2026-10-22

Second infrastructure preview, to test `self-update` from 0.1.0.

### Fixed
- `contrib/release/sign-release.sh` no longer aborts when an old `gh`
  without `gh attestation` is installed; the provenance check is skipped
  with a message instead.

## [0.1.0] - 2026-10-22

Infrastructure preview: no monitoring yet. Tests the build, release,
signing and self-update chain.

### Added
- Specification (`SPEC.md`), README and contributor/agent guide (`AGENTS.md`).
- Cargo project skeleton with `#![forbid(unsafe_code)]`, strict lints and
  `cargo-deny` configuration.
- Command line interface: `version`, `help`, and `check-config` (resolves the
  configuration directory and default data directories; content validation
  follows in M1). Other commands are recognised but not implemented yet.
- CI (GitHub Actions): fmt, clippy, tests, MSRV check, cargo-deny, static
  builds for armv6, armv7, aarch64, x86_64 and riscv64 with tests and smoke
  tests under QEMU (Raspberry Pi 1 CPU for armv6). Actions are pinned to
  commit SHAs and kept current by Dependabot.
- `self-update` (SPEC.md §12.2): installs the latest release after verifying
  the minisign signature of `SHA256SUMS` (embedded primary and backup keys,
  version bound to the signature), the SHA-256 of the binary, and a test run
  on the local CPU; keeps the previous binary for `--rollback`. `--check`
  exits with code 3 when an update is available. First HTTPS code in kinomi
  (ureq + rustls + ring).
- `version` now shows the exact target triple.
- Release workflow: tag `vX.Y.Z` builds, tests and attests all binaries and
  creates an unsigned pre-release; `contrib/release/sign-release.sh`
  (needs only curl and minisign) verifies, signs and publishes it on the
  maintainer's machine.

[Unreleased]: https://github.com/uptime-kinomi/uptime-kinomi/compare/v1.7.0...HEAD
[1.7.0]: https://github.com/uptime-kinomi/uptime-kinomi/compare/v1.6.0...v1.7.0
[1.6.0]: https://github.com/uptime-kinomi/uptime-kinomi/compare/v1.5.0...v1.6.0
[1.5.0]: https://github.com/uptime-kinomi/uptime-kinomi/compare/v1.4.0...v1.5.0
[1.4.0]: https://github.com/uptime-kinomi/uptime-kinomi/compare/v1.3.0...v1.4.0
[1.3.0]: https://github.com/uptime-kinomi/uptime-kinomi/compare/v1.2.0...v1.3.0
[1.2.0]: https://github.com/uptime-kinomi/uptime-kinomi/compare/v1.1.0...v1.2.0
[1.1.0]: https://github.com/uptime-kinomi/uptime-kinomi/compare/v1.0.0...v1.1.0
[1.0.0]: https://github.com/uptime-kinomi/uptime-kinomi/compare/v0.8.0...v1.0.0
[0.8.0]: https://github.com/uptime-kinomi/uptime-kinomi/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/uptime-kinomi/uptime-kinomi/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/uptime-kinomi/uptime-kinomi/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/uptime-kinomi/uptime-kinomi/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/uptime-kinomi/uptime-kinomi/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/uptime-kinomi/uptime-kinomi/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/uptime-kinomi/uptime-kinomi/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/uptime-kinomi/uptime-kinomi/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/uptime-kinomi/uptime-kinomi/releases/tag/v0.1.0
