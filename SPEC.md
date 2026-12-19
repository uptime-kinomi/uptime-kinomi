# uptime-kinomi — Specification

Status: **stable** (1.7), compatibility rules in §16, tested on a Raspberry Pi 1
License: MIT

uptime-kinomi is a self-hosted uptime monitor in the spirit of
[uptime-kuma](https://github.com/louislam/uptime-kuma), designed for
single-board computers (SBCs). The Raspberry Pi 1 (ARMv6, 700 MHz, single
core, 256/512 MB RAM) is a first-class target.

Keywords in this document: **MUST**, **SHOULD**, **MAY** as in RFC 2119.

---

## 1. Goals and non-goals

### Goals
- Written in Rust. The crate uses `#![forbid(unsafe_code)]`. Dependencies are
  few, checked in CI (`cargo-deny`: licenses and advisories; duplicate
  versions are reported), and
  justified in `AGENTS.md`.
- **Exception: one C library, for cryptography (since 1.7).** Everything
  else is Rust. TLS (rustls) and kinomi's own hashing and random numbers
  use **AWS-LC** (AWS's fork of BoringSSL, C and assembly) through the
  `aws-lc-rs` crate, compiled from source by `aws-lc-sys` during the
  build and linked statically, so the binaries stay self-contained
  (§12). Why:
  - **Post-quantum key exchange.** With AWS-LC, rustls offers the hybrid
    X25519MLKEM768 (ML-KEM-768 with X25519) first, so recorded TLS
    traffic of kinomi (passwords to mail servers, tokens to notification
    services, Basic Auth to monitored sites) cannot be decrypted later
    with a quantum computer. The pure-Rust alternative `ring`, used until
    1.6, has no ML-KEM, and rustls has deprecated it for that reason.
  - **No better option:** a pure-Rust ML-KEM (RustCrypto) is not
    supported by rustls as a production provider, and wiring one in by
    hand would be kinomi's own cryptography.
  - **Cost:** a C compiler for the build (in the `cross` images and on
    every Linux system with `gcc`), a larger binary (+0.3 MB on armv6,
    +0.7 MB on x86_64), more CPU per handshake (about 55 ms on a Pi 1,
    see the resource targets above), and C code that
    `forbid(unsafe_code)` does not cover. AWS-LC is widely used (the
    default provider of rustls and of the AWS SDKs), fuzzed upstream,
    formally verified in parts, and its security advisories reach
    `cargo-deny`.
  - **Scope:** only this one library. Every other dependency stays pure
    Rust; a second C library needs a change of this section.
- Simple code structure: **one source file per monitor type** and **one source
  file per notification type**. Adding a type means one new file plus a few
  registry lines in `src/monitors/mod.rs` (see AGENTS.md).
- Configuration only via TOML files: one global file, **one file per
  monitor, notification, status page, incident and maintenance window**. This
  makes deployment with Ansible/Salt/NixOS/plain `scp` trivial.
- Output is **static HTML5 + CSS only. No JavaScript, ever.**
- Runs well on one slow CPU core with little RAM and an SD card.
- Prebuilt static binaries for all common SBC architectures (§12).
- **Runs as an ordinary, unprivileged user.** Root is never required: not to
  install, not to configure, not to run (§10.6). A system-wide installation
  with a dedicated service user is supported as well, but kinomi itself never
  needs root privileges or capabilities.
- Security first: all untrusted input is size-limited and validated before it
  is parsed; nothing fetched from a monitored target is ever reflected into
  pages or notifications.

### Non-goals
- No web UI for configuration, no database, no user accounts beyond HTTP
  Basic Auth for private pages.
- No inbound TLS. TLS termination is done by a reverse proxy
  (nginx/Apache/Caddy, certificates e.g. via certbot / Let's Encrypt).
- No JavaScript, no charts that require JavaScript.
- Not a metrics/observability platform (use Prometheus for that; kinomi
  MAY expose a minimal `/metrics`, §9.5).
- **Linux only.** No Windows or macOS: kinomi relies on Unix permissions and
  Linux system calls (§4.7), and uses `/run/user/<uid>` and systemd where available (§10). Other Unix systems are
  neither built nor tested.

### Resource targets (Raspberry Pi 1, 50 monitors, 60 s interval)

Measured on 2026-10-29 on a Raspberry Pi Model B Rev 1 (ARMv6 700 MHz,
256 MB, Raspbian 13) with 10 HTTPS, 10 DNS and 30 TCP/HTTP monitors, two
pages and 100 badges, over 10 minutes:

| Metric | Target | Measured (0.6.0) |
|---|---|---|
| Resident memory | < 10 MB | 4.2 MB (peak 5.6 MB), 12 threads |
| Average CPU | < 5 % | 2.5 % of the single core |
| Startup until the server answers | < 1 s (excluding log replay of > 1 day) | 0.4–0.7 s |
| Binary size (stripped, static) | < 6 MB | 3.4 MB |
| SD card writes | ≤ 1 log flush per `flush_interval` (default 30 s) | log + state: ~0.3 MB / 10 min; pages on a tmpfs by default (§10.2) |
| Page render (2 pages, JSON, feeds, 100 badges) | – | 195 ms |
| First login (bcrypt cost 10) / cached | – | 0.66 s / 10 ms |
| HTTPS check incl. TLS handshake | – | 150–400 ms (one slow site: 950 ms) |
| `self-update` (download, verify, test run, replace) | – | 4.4 s |

On the same Pi with 1.6 (66 monitors of all 12 types, 2 notifiers), on
2026-12-18: 5.6 MB resident, 16 threads (since 1.6 one per notifier and
one that hands them their messages), binary 3.9 MB.

Post-quantum TLS with AWS-LC (since 1.7, §1), measured on the same Pi on
2026-12-18 against 1.6 (ring), with 4 TLS checks every 10 s: about 55 ms
more CPU time per TLS handshake (the ML-KEM key is made for every
handshake, also when the server picks X25519), each check 25-45 ms
slower, peak memory +0.5 MB, binary 4.2 MB (armv6; AWS-LC is built for
size). Ten HTTPS monitors at one check a minute cost about 1 % more CPU.

---

## 2. Terminology

| Term | Meaning |
|---|---|
| **Monitor** | One thing being checked, defined by one file in `monitors/`. |
| **Active monitor** | kinomi actively performs the check (`http`, `tcp`, `dns`, `ping`, `domain`; `command` runs a local program). |
| **Passive monitor** | Another system calls kinomi (push). kinomi only acknowledges. |
| **Check** | A single execution of an active monitor, or the evaluation of a push deadline. A `tag` monitor (§4.10) has no checks of its own: it sums up other monitors. |
| **Notifier** | A notification channel, defined by one file in `notifications/`. |
| **Page** | A status page, defined by one file in `pages/`. Public or private. |
| **Incident** | A human-written announcement shown on pages (`incidents/`). |
| **Maintenance** | A time window during which monitors are in `MAINTENANCE` and notifications are muted, except `up` from a push (`maintenance/`, §14.2). |

---

## 3. Configuration

### 3.1 Layout

The configuration directory is found in this order (first match wins):

1. `--config-dir DIR` on the command line,
2. the environment variable `KINOMI_CONFIG_DIR`,
3. `$XDG_CONFIG_HOME/uptime-kinomi` (usually `~/.config/uptime-kinomi`) if it exists,
4. `/etc/uptime-kinomi`.

A relative `DIR` (1. or 2.) is taken relative to the current directory.
A `DIR` with `..` in it is resolved to the real directory (since 1.6), so
that the programs of `command` monitors (§4.8) do not contain `..`.

So a normal user gets `~/.config/uptime-kinomi`, and a system-wide
installation uses `/etc/uptime-kinomi`. The directory structure is the same:

```
~/.config/uptime-kinomi/          or /etc/uptime-kinomi/
├── kinomi.toml                   global configuration
├── htpasswd                      bcrypt htpasswd file for private pages (optional)
├── custom.css                    optional user style sheet
├── monitors/*.toml               one file per monitor
├── notifications/*.toml          one file per notifier
├── pages/*.toml                  one file per status page
├── incidents/*.toml              one file per incident (optional)
└── maintenance/*.toml            one file per maintenance window (optional)
```

### 3.2 General rules
- The **ID** of every object is its file name without `.toml`. IDs MUST match
  `^[a-z0-9][a-z0-9_-]{0,63}$`. Files not ending in `.toml` and hidden files
  (starting with `.`) are ignored, so editor backups and `.swp` files are harmless.
- Every file MUST contain `config_version = 1`.
- Unknown keys are an **error** (`deny_unknown_fields`). Typos never pass
  silently.
- Durations are strings with a unit: `"500ms"`, `"30s"`, `"5m"`, `"2h"`, `"1d"`.
- Config files are limited to 64 KiB each. Durations are at most `3650d`.
  Other limits are listed with the keys (§3.3, §4, §5, §8.1, §14). Secret
  files are at most 4096 bytes.
- Relative paths in any config file are resolved against the configuration
  directory, so a configuration directory can be copied between machines and
  users unchanged.
- Secrets (tokens, passwords) MAY be given inline or via a `*_file` key that
  points to a file whose content (trimmed) is the secret. kinomi warns at startup
  and in `check-config` if a file containing secrets is world-readable: secret
  files, config files with inline secrets, `kinomi.toml` with a
  `[heartbeat]` URL, the htpasswd file, and monitor files with a
  credential header in `headers` (a name containing `auth`, `cookie`,
  `key`, `token` or `secret`, ignoring case).
- `check-config` warns if `data_dir`, `log_dir` or `output_dir` is inside
  the configuration directory: tools that deploy the configuration by
  replacing the directory (like the Ansible roles) would delete them.
- Config is read **once at startup**. To apply changes, restart the service
  (`systemctl restart uptime-kinomi`). Startup is designed to be fast.
- `uptime-kinomi check-config [--config-dir DIR]` validates the whole
  configuration (syntax, types, references between files, duplicate push
  tokens, file permissions) and exits non-zero on error. Suitable for CI and
  deployment tools; it checks a whole directory (not a single file), so with
  Ansible check a staging copy first, as the roles in `contrib/` do.
  TOML syntax and type errors name the line and column (`line 5, column
  9: ...`), but do not show the line itself (since 1.6): it may hold a
  password or token.

### 3.3 Global file `kinomi.toml`

```toml
config_version = 1

[server]
enabled = true                       # built-in HTTP server (§9)
listen = "127.0.0.1:8080"            # default; behind a reverse proxy
hostnames = ["status.example.org"]   # allowed Host headers (port ignored; IPv6 as "::1", no brackets); empty = any (warns)
base_url = "https://status.example.org"  # absolute links in the Atom feed (§8.7); max 2048 characters
htpasswd_file = "htpasswd"           # relative to the config dir; needed if any page is private; check-config parses it (§9.3)
metrics = false                      # /metrics (§9.5); needs htpasswd_file

[pages]
# output_dir = "..."                 # default: see §10.6; may be a tmpfs, see §10.2
render_interval = "60s"              # min 10s
timezone = "Europe/Berlin"           # IANA name, default "UTC"; for display and maintenance
                                     # windows (§14.2); storage is always UTC. A name missing
                                     # from the system tz database warns, and UTC is used
custom_css = "custom.css"            # optional, appended after default CSS
auto_refresh = "60s"                 # <meta http-equiv="refresh">, "0s" disables, else min 10s
default_page = "home"                # "/" redirects to it (may be private); default: the
                                     # public page with the alphabetically first ID
recent_checks = 50                   # length of the heartbeat bar, 1-200

[storage]
# data_dir = "..."                   # state files; default: see §10.6
# log_dir = "..."                    # daily check logs; default: see §10.6
flush_interval = "30s"               # buffered log writes, 1s-10m
state_interval = "10m"               # how often state files are written, min 1m
log_retention = "90d"                # log files older than this are deleted (whole days, min 1d)
history_retention = "400d"           # daily aggregates kept in state files (min 1d)

[scheduler]
workers = 4                          # concurrent checks, 1-64 (I/O bound, 4 is fine on 1 core)
max_queue = 32                       # due checks waiting for a worker, 1-10000 (§6)

[heartbeat]                          # optional outbound "dead man's switch"
url = "https://other-pi.example.org/push/abcdef..."
interval = "60s"                     # default 60s, min 10s

[time]                               # since 1.4
ntp_server = "pool.ntp.org"          # optional: check the system clock once after the start (SNTP, §10.1)

[gaps]                               # since 1.4, optional: report when kinomi was not running (§10.7)
alert_after = "15m"                  # required in [gaps]; at least 2m
notifications = ["phone"]            # default: [defaults] notifications

[commands]                           # since 1.2: programs that `command` monitors (§4.8) and notifiers (§5.3) may run
allow = ["/usr/lib/nagios/plugins/"] # programs, or directories ending in "/"; default: none
output_max_bytes = 65536             # limit of a kept output file (§4.8), 1 KiB-1 MiB

[defaults]                           # defaults for all monitors, overridable per monitor
interval = "60s"                     # built-in default 60s
timeout = "10s"                      # built-in default 10s
retries = 1                          # built-in default 1, max 10
notifications = ["phone"]            # built-in default [] (none)
```

---

## 4. Monitors

### 4.1 Common keys (all monitor types)

```toml
config_version = 1
type = "http"                 # http | tcp | dns | push | ping | command | domain | tag | ntp | udp | mqtt | system
name = "My blog"              # display name, 1-100 characters (HTML-escaped on output)
description = "..."           # optional, max 1000 characters, shown on private pages only
interval = "60s"              # min "10s"; domain monitors: default "12h", min "1h" (§4.9)
timeout = "10s"               # must be < interval, also when inherited from [defaults] (not for push and tag: warns)
retries = 1                   # 0-10; failures tolerated: DOWN after retries + 1 in a row (PENDING before)
notifications = ["phone", "telegram"]   # notifier IDs
resend_interval = "0s"        # repeat DOWN notification while down; 0 = never
                              # (on time, also across restarts, §5.1); below "1m" warns (since 1.6)
enabled = true                # false: not checked, shown as PAUSED
tags = ["web", "family"]      # optional, for page groups, maintenance windows and tag monitors; same rules as IDs
```

### 4.2 States

| State | Meaning | Counts as |
|---|---|---|
| `UP` | Last check succeeded | up |
| `WARN` | Succeeded, but a warning condition holds (e.g. certificate expires soon, slow response) | up |
| `PENDING` | Failed, but `retries` not yet exhausted | up |
| `DOWN` | Failed `retries + 1` times in a row | down |
| `MAINTENANCE` | Inside a maintenance window (§14.2); shown only, derived from the windows, never stored or in `changes` | excluded |
| `UNKNOWN` | No data yet (after first start) | excluded |

After a restart a monitor continues where it was: `DOWN` stays down
(§5.1), and `PENDING` keeps counting the FAIL results in a row at the end
of the heartbeat bar (SKIPPED and MAINT entries do not interrupt the row;
at least 1, at most `retries`; a bar shorter than the row counts less). If
`retries` was lowered below the restored count, the next FAIL makes it
`DOWN`.

A disabled monitor (`enabled = false`) is shown as `PAUSED` (also inside a
maintenance window) and counts in nothing. This is unrelated to
`event=PAUSED` and `msg=paused` (§10.1), which mean that the kinomi
process itself did not run. A **skipped** check (§6) is not a state. It is logged as `result=SKIPPED`,
shown as a grey gap, and excluded from uptime percentages.

### 4.3 `http` — HTTP(S)

```toml
type = "http"
[http]
url = "https://blog.example.org/"     # http:// or https:// only, max 2048 characters, no user:password@
method = "GET"                        # GET | HEAD (keyword and JSON checks need GET)
expected_status = [200]               # list; ranges allowed as "200-299"; default ["200-299"]
keyword = "Welcome"                   # optional, 1-256 bytes; must appear in body (case-sensitive)
invert_keyword = false                # true: keyword must NOT appear (needs keyword)
max_body_bytes = 65536                # body read limit for keyword and JSON (default 64 KiB, max 1 MiB)
max_redirects = 0                     # 0 = do not follow, max 10
headers = { "User-Agent" = "uptime-kinomi" }   # optional; names max 64, values max 1024 printable ASCII
basic_auth_user = "..."               # optional (not together with an Authorization header)
basic_auth_password_file = "..."      # or basic_auth_password = "..."
tls_verify = true                     # false warns; tls_* keys only with https://
tls_expiry_warn = "14d"               # default; WARN when certificate expires within this time; "0s" off
tls_expiry_fail = "0s"                # the check fails (DOWN after retries) when the certificate expires within this time; "0s" off
slow_warn = "0s"                      # WARN if response slower than this (< timeout); "0s" off
```

Security requirements:
- Without `keyword` (or a JSON check, below) the body is not read at all. With it, the body is read
  up to `max_body_bytes` and then the connection is closed.
  The body is never decoded beyond what the check needs (byte search for
  `keyword`, kinomi's own JSON parser below; no HTML parsing, no
  decompression bombs: `Accept-Encoding: identity`).
- Only the *fact* of a keyword match is recorded, never body content.
- Redirect targets must be `http(s)://`. A redirect from `https` to `http` fails the check.
  Only 301, 302, 303, 307 and 308 are followed (other 3xx are rated like
  any status); a relative `Location` is resolved as in RFC 3986 §5.2.
- Credentials (`basic_auth_*`) and custom `headers` are only sent to the
  origin (scheme, host, port) of `url`. A redirect to another origin gets
  neither.
- The certificate expiry (`tls_expiry_warn`, `tls_expiry_fail`) is read in a
  separate TLS handshake with the URL's host, at most every 6 hours (every
  10 minutes after a failure), so a Pi 1 does not pay for two handshakes per
  check. Only the validity dates of the leaf certificate are read. The expiry
  date is logged as `cert_expires=YYYY-MM-DD`. If that handshake fails while
  the request succeeded, the result is `WARN` (`HTTP 200, certificate check
  failed`).

#### JSON checks (since 1.1)

An `http` monitor can check one value in a JSON response instead of a
keyword. Example: fail when the latest release of a GitHub repository is
older than 80 days.

```toml
type = "http"
interval = "6h"
[http]
url = "https://api.github.com/repos/uptime-kinomi/uptime-kinomi/releases/latest"
max_body_bytes = 262144
json_path = "published_at"   # 1-256 characters, see below
json_max_age = "80d"         # exactly one check: json_max_age | json_equals | json_min/json_max
# json_equals = "ok"         # string (1-256 bytes), integer or boolean
# json_min = 0.0             # number; json_min and/or json_max, json_min <= json_max
# json_max = 100.0
```

- **Path:** object keys and array indices separated by `.`, at most 16
  segments, each 1-64 characters from `[A-Za-z0-9_$@-]`
  (`assets.0.name`). A segment made only of digits is an index on an array (`00` is index 0)
  and a key on an object. Nothing else: no wildcards, filters, recursive
  descent or regular expressions. Keys with other characters cannot be
  addressed. If a key occurs twice in an object, the first one counts.
- **Checks:**
  - `json_max_age` (1m to 3650d): the value is an RFC 3339 `date-time`
    string with offset or `Z` (max 64 bytes; strictly RFC 3339, no other
    ISO 8601 forms such as a space instead of `T`, `+0200` or week dates),
    or an integer number of Unix seconds.
    It fails when the value is older than `json_max_age`, or more than 5
    minutes in the future (a future date must not hide a missing update).
  - `json_equals`: a string equals a JSON string (after unescaping, byte by
    byte), an integer equals a JSON number with exactly the same integer
    value (`42`, `42.0`, `4.2e1`; computed on the digits, not via `f64`),
    a boolean equals `true`/`false`. Different types fail.
  - `json_min`, `json_max`: the value is a JSON number (max 64 characters),
    compared as `f64`; both bounds inclusive (a number beyond the `f64`
    range counts as infinite).
- **Order:** the status code is checked first (`expected_status`); the JSON
  check only runs for an expected status, and only then is the body read.
  `slow_warn` and the certificate checks apply as usual.
- **Errors in `check-config`:** a check without `json_path` or `json_path`
  without exactly one check; `json_*` together with `keyword`; `method =
  "HEAD"`; values out of range.

**Parsing.** The body is read up to `max_body_bytes` (as for `keyword`) and
must be one complete JSON document (RFC 8259) in UTF-8, without BOM, with
nothing but whitespace after it; a longer body fails. `Content-Type` is not
checked. kinomi's own parser walks the bytes once, without recursion and
without building a tree: memory is the body buffer, a stack of at most 64
nesting levels, and the matched value (at most 1 KiB, longer values fail as
`wrong type`). It validates the whole document (strings, escapes including
surrogate pairs, numbers, nesting) even after the value was found, so a
check never passes on a broken response. No new dependency. A fuzz target
(`json`) compares it with `serde_json` (only in `fuzz/`, never in the
binary) and checks that it never panics.

**Results.** Fixed messages only; nothing from the body appears in the
log, on pages, in `status.json` or in notifications (§11):

| Result | `msg` |
|---|---|
| UP | `HTTP 200, json ok` (WARN `HTTP 200, json ok, slow response` with `slow_warn`) |
| FAIL | `HTTP 200, body read failed` (connection broken or `timeout` while reading the body; as for `keyword`) |
| FAIL | `json: invalid` (not JSON, bad UTF-8, nesting over 64, trailing data) |
| FAIL | `json: body too large` (longer than `max_body_bytes`) |
| FAIL | `json: not found` (path does not exist) |
| FAIL | `json: wrong type` (e.g. a boolean where a date is expected, text where a number is expected, value over 1 KiB) |
| FAIL | `json: not a date` |
| FAIL | `json: date in the future` |
| FAIL | `json: too old (83d)` (the age computed by kinomi: whole days, under a day whole hours `5h`, under an hour whole minutes `12m`) |
| FAIL | `json: value differs` |
| FAIL | `json: out of range` |

The age in `too old` is the only number derived from the response: an
integer kinomi computes, so it cannot carry text.

**Threat model.** The monitored server is untrusted (it may be compromised,
or someone may be in the middle when `tls_verify = false`).

- It can make the check pass or fail wrongly, as with `keyword`. Nothing
  else: it cannot change kinomi's state, files or messages.
- A crafted body (deep nesting, long strings or numbers, invalid escapes,
  huge documents) costs at most `max_body_bytes` of memory and one linear
  pass (the buffer is reserved once, at the limit); there is no recursion to overflow the stack and no tree to blow up.
  With 8 workers and the 1 MiB maximum, that is at most about 8 MiB more
  memory, briefly; with the 64 KiB default, 0.5 MiB.
- `json_max_age` uses the system clock; kinomi already waits for NTP at
  startup (§10.1).
- API tokens go into `headers` (e.g. `Authorization`), which are only sent
  to the origin of `url` (see above). Rate limits are the user's concern: the
  GitHub API allows 60 unauthenticated requests per hour and IP address.

**Compatibility.** New optional keys in `[http]`, so a 1.x minor release
(§16). The `json` monitor type planned before 1.1 is replaced by these keys.

### 4.4 `tcp` — TCP port open

```toml
type = "tcp"
[tcp]
host = "192.168.1.10"     # IP or host name
port = 22
expected_banner = "SSH-"    # optional: bytes the server sends first must start with this (max 256 bytes read)
```

#### TLS (since 1.2)

With `tls = true`, kinomi does a TLS handshake right after connecting
(implicit TLS, as for IMAPS, SMTPS, LDAPS or MQTTS; not PostgreSQL or
MySQL, which start TLS inside their own protocol) and checks the
certificate like `http` does:

```toml
type = "tcp"
[tcp]
host = "mail.example.org"
port = 993
tls = true                  # default false
# starttls = "imap"         # since 1.5, instead of tls = true: smtp | imap | pop3 (see below)
expected_banner = "* OK"    # optional; read through TLS
tls_verify = true           # default; false warns
tls_expiry_warn = "14d"     # default; WARN when the certificate expires within this time; "0s" off
tls_expiry_fail = "0s"      # fail when the certificate expires within this time; "0s" off
```

- `tls_*` keys need `tls = true` or `starttls` (`check-config` error otherwise).
- The same rustls setup as `http` (bundled Mozilla roots, TLS 1.2 and
  1.3). The server name is `host`; for an IP address, no SNI is sent and
  the certificate must contain that IP address.
- TLS I/O is driven by kinomi, not by rustls' blocking helpers: the
  deadline of the check is checked before every read and write, so a peer
  that sends one byte at a time cannot stretch it (also for the separate
  certificate handshake of `http`, §4.3).
- The expiry date comes from the handshake of the check itself, so unlike
  `http` there is no second handshake and no cache: one handshake per
  check. It is logged as `cert_expires=YYYY-MM-DD`. Only the validity
  dates of the leaf certificate are read, with the existing (fuzzed) reader.
- **STARTTLS** (since 1.5): `starttls = "smtp"`, `"imap"` or `"pop3"`
  instead of `tls = true` for servers that greet in plain text first (SMTP
  on port 25/587, IMAP on 143, POP3 on 110). kinomi speaks the plain-text
  part (SMTP: greeting `220`, `EHLO` with the host name, `STARTTLS` in the
  extensions, `STARTTLS` → `220`; IMAP: greeting `* OK`, `a1 STARTTLS` →
  `a1 OK`, untagged lines in between are skipped; POP3: greeting `+OK`,
  `STLS` → `+OK`), then does the handshake and the certificate checks as
  with `tls = true`, and ends the session (`QUIT`, `a2 LOGOUT`) without
  logging in. Anything the server sends after its "go ahead" and before
  the handshake fails the check (plain-text injection, CVE-2011-0411).
  `expected_banner` is compared with the first line of the plain-text
  greeting (for SMTP: `220 ...`). Lines are read up to 2048 bytes, SMTP
  replies with the parser of the `smtp` notifier (§5.3), at most 64
  lines, all within `timeout`; SMTP replies, IMAP and POP3 lines are
  fuzzed (`mail_reply`). `tls = true` and `starttls` together are
  a `check-config` error. Messages: `STARTTLS ok` (or `banner ok`), with
  the certificate classes and expiry rating as above, and `unexpected
  greeting`, `EHLO refused`, `STARTTLS not offered`, `STARTTLS refused`,
  `unexpected banner` (with `expected_banner`), `invalid reply`,
  `connection closed`, `timeout`.
- Messages: `TLS ok`, `banner ok` (with `expected_banner`), WARN
  `TLS ok, certificate expires in 10 days` (or `banner ok, ...`), WARN
  `TLS ok, certificate check failed` (no readable leaf certificate), and
  the TLS error classes of `http`, e.g. `TLS certificate expired`,
  `TLS certificate from unknown issuer`, `TLS certificate not valid for
  this host name`, `TLS certificate not yet valid`, `TLS alert from
  server`, `TLS handshake failed`, `timeout`.
- Compatibility: new optional keys, a 1.x minor release (§16).

### 4.5 `dns` — DNS record

```toml
type = "dns"
[dns]
name = "example.org"         # may contain _ (e.g. "_dmarc.example.org")
record_type = "A"           # A | AAAA | CNAME | MX | TXT | NS (default A)
server = "1.1.1.1:53"       # optional: "1.1.1.1", "1.1.1.1:53", "::1" or "[::1]:53";
                            # default: first nameserver in /etc/resolv.conf, read at
                            # startup (127.0.0.1:53 with a warning if there is none)
expected = ["93.184.216.34"]  # optional, 1-32 values; check fails if the answer set differs
```

Implemented with a minimal built-in DNS client: UDP, one question, EDNS with
a 1232-byte buffer, random query ID, responses with another ID ignored,
strict bounds-checked parser (at most 16 compression pointers per name, at
most 64 matching records). No recursion of its own, no caching, no DNSSEC
validation, no TCP fallback (a truncated answer fails: `DNS response
truncated`).

- The default server is the first usable `nameserver` line. A link-local
  IPv6 address keeps its interface (`fe80::1%wlan0`, as NetworkManager
  writes it; since 1.6), and one whose interface does not exist is
  skipped.
- Records of the requested type behind a CNAME chain in the answer count
  (e.g. `www.github.com` type `A`). `record_type = "CNAME"` checks the CNAME
  itself.
- `expected` is compared as a set after normalization: names lowercase
  without trailing dot, addresses in canonical form, MX as
  `"<preference> <name>"`, TXT strings concatenated.
- Messages: `2 A records`, `no MX record`, `domain does not exist`,
  `unexpected A records` (the received values are never shown), `timeout`,
  and error classes such as `DNS server failure`, `DNS query refused`,
  `malformed DNS response`, `DNS response truncated`.

### 4.6 `push` — passive / heartbeat

```toml
type = "push"
interval = "5m"            # expected push interval
[push]
token_file = "secrets/backup-job.token"   # relative to the config dir; or token = "..."
grace = "1m"               # extra time before the monitor fails (default 1m, max 1d)
```

- URL: `GET` or `POST` `{base_url}/push/{token}`. uptime-kuma tokens are valid kinomi
  tokens, but kinomi does not serve uptime-kuma's `/api/push/{token}` path.
  `HEAD` gets `405`, so link previews and probes never count as a push.
- Tokens MUST be 32 to 128 characters from `[A-Za-z0-9_-]` and unique across monitors.
  `uptime-kinomi gen-token` prints a new random token.
- Query parameters: `status=up|down` (default `up`). `msg` and `ping` are
  accepted (they appear in uptime-kuma push URLs) but **ignored and never stored**.
  Any other parameter is ignored. Values are not percent-decoded. A query
  string over 256 bytes gets `400`.
- The request body is never read.
- Responses: `204 No Content` (accepted), `404` (unknown token, same timing as a
  valid token thanks to constant-time comparison), `429` (more than one push per
  second for this token), `400` (malformed `status`). Response bodies are empty.
- A missing push after `interval + grace` counts as a failed check
  (`msg="no push received"`), and again after every further `interval`
  without a push. `retries` applies as usual, also `[defaults] retries`:
  with daily pushes, `retries = 0` makes the monitor DOWN at the first missed
  push instead of a day later. `grace` defaults to `1m`, max `1d`.
- `?status=down` counts as a failed check (`msg="push: status=down"`). Every
  push (also `status=down`) starts a new `interval + grace`.
- After a restart, the deadline is where it would be without the restart,
  counted from the monitor's last logged result (`last_check` and
  `last_msg` in the state file): `interval` after a missed push (a result
  with `msg="no push received"`, also `MAINT`), else `interval + grace`
  (any push, also `status=down` or `MAINT`). So restarts do not postpone
  it; but it is at least `grace` after the start, for a push sent while
  kinomi was down. A push monitor without any result yet, or one that was
  disabled at the last start (`paused` in the state file, rebuilt from
  `event=DISABLED` in the log, §7.1), waits `interval + grace` from the
  start. If the wall clock jumps after the start (e.g. NTP correcting a
  fake-hwclock time), deadlines from the state file that no push or missed
  push has replaced yet are computed again when the jump is detected
  (§10.1).
- A disabled push monitor answers `404` like an unknown token.
- Push monitors are not polled, so they have no `timeout` (a `timeout` in
  the push monitor's file warns; `[defaults] timeout` does not apply) and do
  not use the queue. They need the built-in server (`check-config` warns otherwise).

### 4.7 `ping` — ICMP echo (since 1.2)

```toml
type = "ping"
[ping]
host = "192.168.1.1"      # IP or host name
count = 3                 # echo requests per check, 1-10 (default 3), 500 ms apart
loss_warn = false         # true: WARN when some (not all) requests got no reply
slow_warn = "0s"          # WARN if the average round trip is slower than this (< timeout); "0s" off
```

- **No root, no capabilities.** kinomi uses Linux's unprivileged ICMP
  datagram sockets (`socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP)`, and
  `IPPROTO_ICMPV6` for IPv6), never raw sockets and never the `ping`
  program. The kernel allows them for the groups in
  `net.ipv4.ping_group_range` (also for IPv6). systemd sets it to all
  groups (`/usr/lib/sysctl.d/50-default.conf`), and Raspberry Pi OS does
  too, so it works out of the box on current distributions. If the kernel
  refuses, `check-config` warns (it opens a socket, sends nothing) and the
  check fails with `ping not permitted (net.ipv4.ping_group_range)`;
  the documentation shows the one-line fix for an administrator.
- **Address:** `host` is resolved within `timeout` as for `tcp`; the first
  address is used (the system's preference, usually IPv6 first when it is
  reachable).
- **Packets:** each check opens one socket, sends `count` echo requests
  500 ms apart, and waits for replies until `timeout`. Each request carries
  16 random bytes (new for every check) and a sequence number. `(count - 1)
  × 500 ms` must be shorter than `timeout` (`check-config` error).
- **Replies:** the kernel sets the ICMP identifier and only delivers echo
  replies for this socket. kinomi accepts a reply only if it is at most 64
  bytes, its type is echo reply (0, or 129 for IPv6) with code 0, its
  sequence number is one it sent, and the payload equals the 16 bytes sent.
  Duplicates count once; everything else is ignored. The reply parser is a
  fuzz target (`icmp`). Round trips are measured by kinomi on the monotonic
  clock, never taken from the packet.
- **Result:** UP with at least one reply; the latency is the average round
  trip of the replies. Lost packets are shown but do not fail the check;
  with `loss_warn = true` they make it WARN (and so a `warn` notification,
  at most once a day, §5.1). No reply at all always fails.

| Result | `msg` |
|---|---|
| UP | `3/3 replies` (`2/3 replies` with loss) |
| WARN | `2/3 replies, packet loss` (with `loss_warn`), `3/3 replies, slow response` (with `slow_warn`) |
| FAIL | `no reply` |
| FAIL | `host not found`, `timeout` (name lookup), `network unreachable`, `host unreachable` |
| FAIL | `ping not permitted (net.ipv4.ping_group_range)` |
| FAIL | `IPv6 not available` (the kernel has no IPv6) |

- Cost: one socket and at most `count` small packets per check; a worker
  is busy for at most `timeout`. No extra threads (except the name lookup
  thread for a host name, as for `tcp`). With both `loss_warn` and
  `slow_warn` applying, the message says `packet loss`. `check-config`
  probes with an IPv4 socket only.
- Dependency: std cannot open ICMP sockets, and `forbid(unsafe_code)` rules
  out calling the system directly. `rustix` (features `net`, `process` and
  `pipe`: safe wrappers of the Linux system calls, no libc on Linux)
  provides the socket here, and the process-group kill and the output pipe
  for `command` (§4.8; `std::io::pipe` needs Rust 1.87, above the MSRV);
  since 1.3 also the user's UID (§10.6). It is the one new dependency of 1.2 (with `linux-raw-sys` and `bitflags`),
  justified in AGENTS.md.
- Compatibility: a new monitor type, a 1.x minor release (§16).

### 4.8 `command` — run a local program (since 1.2)

The most general check: kinomi runs a program and maps its exit code to the
result, following the Nagios plugin convention. With the
`monitoring-plugins` package (Debian, Raspberry Pi OS; installed by an
administrator) this covers disk space, load, databases, SNMP and more
without new monitor types in kinomi. (Since 1.5, the clock and mail
servers with STARTTLS need no plugin: `ntp`, §4.11, and `tcp`, §4.4.)

```toml
# kinomi.toml
[commands]
allow = ["/usr/lib/nagios/plugins/check_disk", "checks/backup-age.sh"]   # default: none
output_max_bytes = 65536     # limit of a kept output file, 1 KiB-1 MiB (default 64 KiB)
```

```toml
# monitors/disk.toml
type = "command"
interval = "5m"
timeout = "30s"
[command]
program = "/usr/lib/nagios/plugins/check_disk"   # absolute or relative to the config dir
args = ["-w", "20%", "-c", "10%", "-p", "/"]     # optional
keep_output = false          # true: keep the output of the last run for download
```

**Who may run what.** Writing other configuration files cannot run code.
A `command` monitor can (and a `command` notifier, §5.3, since 1.6), so
`kinomi.toml` decides which programs may be run:

- `[commands] allow` lists programs, or directories (ending in `/`) whose
  programs may be run (only files directly in them, not in subdirectories).
  Relative entries are resolved against the config dir. Without `allow`,
  every `command` monitor (and notifier) is a `check-config` error.
- The general system directories (`/bin/`, `/sbin/`, `/usr/bin/`,
  `/usr/sbin/`, `/usr/local/bin/`, `/usr/local/sbin/`) are not accepted as
  directory entries (`check-config` error): that would allow a shell. A
  single program from them may be listed.
- `program` and the `allow` entries must not contain `..`. Both are taken
  as written (absolute, relative to the config dir) and resolved (symlinks
  followed) at `check-config` and at startup. The program must match an
  allowed entry **both** ways: a symlink in an allowed directory cannot
  lead to a program outside it. It must be a regular executable file.
  kinomi runs the resolved file with the name as written as `argv[0]`, so
  a symlink to a multi-call program (busybox, coreutils) keeps its meaning
  (`true` stays `true`), and plugins that dispatch on their name work.
- The program and every directory above it, both as written and resolved,
  must be owned by root or by the user running kinomi and must not be
  writable by group or others (like OpenSSH's `StrictModes`), so no other
  local user can change what runs, also not through a symlink
  (`check-config` error). The one exception: group write permission is
  fine for the user's private group, as Debian and
  Raspberry Pi OS create it (umask 002): the user's primary group, with
  no other members in `/etc/group` and no other user in `/etc/passwd`
  having it as primary group.
- **Allowing a program allows every argument.** Some programs run other
  programs given as arguments: interpreters (`python3`, `sh`), `env`,
  `timeout`, `find`, `ssh`, and among the Nagios plugins `negate`,
  `urlize` and `check_by_ssh`. Whoever may write monitor files can then
  run anything. The documentation therefore lists single plugins, not the
  plugin directory, and names these programs.
- `command` monitors (and notifiers) are refused when kinomi runs as root
  (`check-config` error).

**How it runs.**

- No shell and no `PATH` lookup: `program` with `args` (at most 32, each at
  most 1024 bytes, no NUL bytes), working directory `/`.
- The environment is cleared, then only `PATH=/usr/local/bin:/usr/bin:/bin`,
  `LC_ALL=C` and `HOME` (if kinomi has it) are set.
- No file descriptor of kinomi reaches the program other than its stdin,
  stdout and stderr: everything kinomi opens, including the output pipes
  of other `command` checks and `ping` sockets, is close-on-exec.
- stdin is `/dev/null`. By default stdout and stderr are `/dev/null` too:
  the output is never read, stored or shown (§11), so a program cannot put
  text on a page or into a notification. To see why a check fails, run the
  command by hand, or keep the output (below).
- The program runs in its own process group. At `timeout`, the group and
  the program itself (by PID, in case it changed its group) get `SIGKILL`;
  when the program ends by itself, whatever is left of its group gets
  `SIGKILL` too. Both are killed before the program is reaped (`waitid`
  with `WNOWAIT`), so its ID cannot have been reused. If the program still
  cannot be reaped 1 s after the kill (e.g. it changed its user), the
  check fails with `timeout` and a thread reaps it whenever it ends. A
  process that leaves the group (`setsid`) is not killed. At most
  `workers` programs run at once (§6).
- When kinomi stops, the process groups of programs still running get
  `SIGKILL` (they would not get kinomi's signal without a service manager),
  and no program is started after that.
- Arguments are visible to all local users (`ps`). Passwords do not belong
  in `args`; use a program that reads them from a file (the documentation
  shows how for the common plugins).

**Result.**

| Exit | Result | `msg` |
|---|---|---|
| 0 | UP | `exit 0` |
| 1 | WARN | `exit 1 (warning)` |
| 2 | FAIL | `exit 2 (critical)` |
| 3 | FAIL | `exit 3 (unknown)` |
| other | FAIL | `exit 4` |
| signal | FAIL | `killed by signal 11` |
| – | FAIL | `timeout` (killed at `timeout`), `cannot start program` |

The latency is the run time of the program.

**Keeping the output (`keep_output = true`).** For debugging, the output of
the last run can be kept in a file and downloaded, never shown:

- stdout and stderr go into one pipe. A thread keeps the bytes unchanged
  (never parsed, decoded or interpreted), up to `output_max_bytes`, and
  reads and discards the rest so the program does not block. A process
  that left the group (`setsid`) could keep the pipe open: kinomi waits at
  most 1 s after the program ended for the end of the output, then stops
  reading (the read end is non-blocking) and keeps what arrived.
- After the run, kinomi ends the output with a newline if it has none,
  then adds `# truncated after 65536 bytes` when it was cut, and one line
  of its own (`# uptime-kinomi: exit 2 (critical) after 1.3 s,
  2026-11-16T12:00:00Z`, with the result message). The file is written
  atomically to `{output_dir}/private/_output/{monitor}.txt` (mode `0640`,
  like all generated files, §8.3). Only the last run is kept.
- `_output` is not a valid page ID (IDs start with a letter or digit, §3.2),
  so the path never collides with a page.
- **Download only:** the private page links to the file ("output of the
  last run") for monitors with `keep_output`. The content never appears in
  any page, in `status.json`, the feed, `/metrics`, notifications or the
  check log.
- The built-in server serves `/private/_output/{monitor}.txt` with Basic
  Auth (§9.2) as `Content-Type: application/octet-stream`,
  `Content-Disposition: attachment; filename="{monitor}.txt"`,
  `Cache-Control: private, no-store` and the usual `nosniff` and CSP
  headers (§9.4), so a browser saves the file instead of rendering it. It
  is read from disk at the request, through a fixed map of the monitors
  with `keep_output` built at startup (no path from the request reaches
  the file system); a file over 1 MiB + 4 KiB gets `404`. In mode B
  (§9.1) the proxy configurations in `contrib/` serve that path as
  `application/octet-stream` with `Content-Disposition: attachment`.
- Without `htpasswd_file`, the built-in server does not serve the file;
  it is still written (readable on the Pi, e.g. over SSH), and
  `check-config` warns (unless `server.enabled = false`: mode B).
- Size: at most `output_max_bytes` per monitor with `keep_output`, in
  `output_dir`, which is a tmpfs (RAM) by default (§10.2): 50 such monitors
  with the 64 KiB default need at most about 3.3 MB. Written once per check, so
  without a tmpfs a long `interval` keeps SD card writes low.
- At startup, kinomi removes the `*.txt` files in `private/_output/` of
  monitors that no longer keep their output (§8.3).
- The output may contain whatever the program prints, including secrets
  of the monitored system; it has the visibility of a private page.

- Cost: one `fork`/`exec` per check (std uses `posix_spawn` where it can),
  plus whatever the program needs; the Nagios plugins need 1-3 MB for a
  moment. With `interval = "5m"` this is negligible even on a Pi 1.
- Compatibility: a new monitor type and a new optional table in
  `kinomi.toml`, a 1.x minor release (§16).

### 4.9 `domain` — domain registration expiry (since 1.3)

```toml
type = "domain"
interval = "12h"          # default for domain monitors (not [defaults] interval); at least "1h"
[domain]
name = "example.org"      # the registered domain, not www.example.org; international names as xn--...
expiry_warn = "30d"       # default; WARN when the registration expires within this time; "0s" off
expiry_fail = "7d"        # default; fail when it expires within this time; "0s" off
# server = "https://rdap.example/"   # optional RDAP base URL; default: from the built-in list
```

- **RDAP** (RFC 9083), the successor of whois: kinomi asks the registry of
  the top-level domain with `GET {server}domain/{name}` and
  `Accept: application/rdap+json`. The registry's server comes from a
  list built into kinomi: IANA's RDAP bootstrap file (RFC 9224,
  `https://data.iana.org/rdap/dns.json`) as of the release, regenerated
  before every release by `contrib/release/update-rdap.py` into
  `assets/rdap-servers.txt` (only https servers; the longest matching
  suffix wins). kinomi does not download the bootstrap file at run time,
  so `check-config` knows the server too. `server` overrides it (an http
  or https URL of at most 2048 bytes; kinomi adds a missing `/`), e.g.
  for a registry that is missing from IANA's list.
- Some registries publish no RDAP server (e.g. `.de`, `.eu`, `.ch`, `.at`,
  `.io` as of 2026-11): `check-config` error `no RDAP server is known for
  .de` unless `server` is set. Others answer without an expiry date
  (`.nl`): `no expiry date`. DENIC (`.de`) and SIDN (`.nl`) publish none,
  because their domains do not expire while they are paid.
- Only the registered domain has an RDAP record: `www.example.org` gets
  `domain not found`.
- **Limits:** the answer is read up to 256 KiB, with the monitor's
  `timeout`, without compression, following at most 3 redirects (not
  from https to http). It is parsed with the JSON parser of `http`'s JSON
  checks (§4.3); `events` and `status` are looked at up to 32 entries each.
  The evaluation is a fuzz target (`rdap`). Nothing of the answer is
  logged or shown except kinomi's own summary.
- **Result:** the `eventDate` of the event with `eventAction`
  `expiration` (RFC 3339) is the expiry date. A domain status that means
  the domain is being lost or does not resolve (`redemption period`,
  `pending delete`, `client hold`, `server hold`, RFC 8056) fails the check;
  other statuses (`client transfer prohibited`, ...) are fine.
- **Queries:** registries limit RDAP queries, so domain monitors default
  to `interval = "12h"` instead of `[defaults] interval`, and an
  `interval` below `1h` is a `check-config` error. Only the registry gets
  the domain name; the bootstrap list needs no query.

| Result | `msg` |
|---|---|
| UP | `expires 2027-08-13` |
| WARN | `expires 2026-12-19, in 20 days` (within `expiry_warn`) |
| FAIL | `expires 2026-12-03, in 4 days` (within `expiry_fail`; `in 1 day`, `within a day`), `expired 2026-11-20` |
| FAIL | `status: redemption period`, `status: pending delete`, `status: client hold`, `status: server hold` |
| FAIL | `no expiry date` (the answer has no expiration event), `RDAP: invalid answer`, `RDAP: answer too large`, `RDAP: read failed` |
| FAIL | `domain not found` (HTTP 404), `RDAP 429` (other HTTP statuses likewise), `RDAP: too many redirects`, `RDAP: redirect to http` |
| FAIL | the connection errors of `http`: `timeout`, `host not found`, `connection refused`, `TLS ...`, `invalid HTTP response`, `request failed` |

- Compatibility: a new monitor type, a 1.x minor release (§16). The
  built-in server list may change with every release.

### 4.10 `tag` — one monitor for all monitors with a tag (since 1.3)

```toml
type = "tag"
name = "Shop"
interval = "60s"          # the summary is logged at least this often (heartbeat bar); changes at once
[tag]
tag = "shop"              # stands for all monitors with this tag
```

A tag monitor shows the combined state of several monitors as one, e.g.
on a public page that should say whether "the shop" works without listing
its web server, database and payment API.

- **Members:** every enabled monitor whose `tags` contain `tag`, except
  tag monitors (no nesting; a tag monitor's own `tags` only place it on
  pages and in maintenance windows). Without members, `check-config`
  warns (`no enabled monitor has tag 'shop'`) and the tag monitor stays
  `UNKNOWN`.
- **Summary** of the members' states (after their own `retries`):
  `DOWN` if a member is `DOWN`, else `WARN` if a member is `WARN`, else
  `UP` (`PENDING` counts as up, §4.2). Members without a result yet
  (`UNKNOWN`) and members inside a maintenance window (§14.2) do not
  count. While every member with a result is in maintenance, the tag
  monitor is in maintenance too: it is shown as `MAINTENANCE` (since the
  earliest of those windows began), its results are `MAINT`
  (`msg="all in maintenance"`) and it sends no notifications, as inside
  a window of its own (§14.2).
- **Not polled:** the event loop computes the summary whenever a member's
  result comes in (and at least every 0.5 s), and logs it as the tag
  monitor's result at once when its state changes (also right after a
  maintenance window, when the summary differs from the state kept
  through the window), else every `interval` (so a new message with the
  same state, e.g. a second member DOWN, waits until then). After kinomi
  starts, it waits until every member has a result, at most one
  `interval`; a state restored from before the restart (§4.2) counts as a
  result. So it changes state together with its
  members, has its own heartbeat bar, uptime, incidents and
  notifications, and needs no queue or worker. Results have no latency.
- `retries` is always 0 (the members have their own); `timeout` has no
  effect. Setting either in the tag monitor's file warns, and
  `[defaults] retries` and `timeout` do not apply. `interval` defaults to
  `[defaults] interval` as usual.
- **Messages** name members by `name`, at most three, then `...`; fewer
  names if the message would be longer than the 120 characters the log
  keeps (§7.1), `1 of 1 down: ...` if not even one fits. Like all
  messages they are only on private pages and in notifications, never on
  public pages (§8.2), so a public page shows the state of the tag monitor
  but not which member failed.

| Result | `msg` |
|---|---|
| UP | `4 of 4 up`, `3 of 3 up, 1 in maintenance` |
| WARN | `1 of 4 warn: Payment API` |
| FAIL | `2 of 4 down: Web shop, Database` |
| MAINT | `all in maintenance` |

- A tag monitor's own maintenance windows apply as usual: its result is
  then `MAINT` too. Notifications work as for every monitor: e.g. notify
  for the tag monitor and set `notifications = []` on its members.
- Compatibility: a new monitor type, a 1.x minor release (§16).

### 4.11 `ntp` — time server (since 1.5)

```toml
type = "ntp"
[ntp]
host = "pool.ntp.org"     # IP or host name; port 123
offset_warn = "1s"        # default; WARN when this system's clock is further off; "0s" off
offset_fail = "0s"        # default off; fail when the clock is further off
```

- One SNTP request (RFC 4330) per check with the client of `[time]
  ntp_server` (§10.1): random nonce, a reply is only taken if it echoes
  it, comes from the server, is a server reply of version 3 or 4, and has
  a plausible round trip (fuzz target `ntp`). The latency is the round
  trip without the server's processing time.
- **Two questions in one:** does the server answer with a synchronized
  clock, and how far is the clock of the system kinomi runs on from it
  (the offset: positive when this system is behind)? For a Pi without a
  real-time clock, the offset tells whether its own time is right, as
  `check_ntp_time` does.
- kinomi never sets the clock (§10.6).

| Result | `msg` |
|---|---|
| UP | `stratum 2, offset +3 ms` |
| WARN | `stratum 2, offset -1.2 s, clock off` (beyond `offset_warn`) |
| FAIL | `stratum 2, offset +5.0 s, clock off` (beyond `offset_fail`) |
| FAIL | `server not synchronized` (leap indicator 3 or stratum 16), `server refused (kiss-o'-death)` (stratum 0: rate limit or access denied), `invalid reply`, `timeout`, `connection refused` (the port is closed), `host not found`, `host unreachable`, `network unreachable` |

- Compatibility: a new monitor type, a 1.x minor release (§16).

### 4.12 `udp` — UDP request and reply (since 1.6)

For services that speak UDP and answer a request: SNMP (printers,
switches, NAS), STUN/TURN (e.g. coturn for Nextcloud Talk), game servers,
or your own. kinomi sends one datagram and waits for a reply.

```toml
type = "udp"
[udp]
host = "192.168.1.20"     # IP or host name
port = 161
send_hex = "30 26 02 01 01 04 06 70 75 62 6c 69 63 a0 19 02 01 01 02 01 00 02 01 00 30 0e 30 0c 06 08 2b 06 01 02 01 01 03 00 05 00"
                          # or send = "text": the request, 1-1024 bytes (required)
expect_hex = "2b 06 01 02 01 01 03 00 43"
                          # optional, or expect = "text": the reply must contain these bytes (1-256)
```

- `send` and `send_hex`, `expect` and `expect_hex` exclude each other.
  `send`/`expect` are the UTF-8 bytes of the string (TOML escapes such as
  `"\r\n"` and `"\u0000"` work); `*_hex` are pairs of hex digits,
  optionally separated by whitespace (also line breaks).
- One connected socket per check to the first address of `host`, so only
  datagrams from that address and port count, and an ICMP "port
  unreachable" ends the check at once (`connection refused`).
- UDP may lose packets: without a reply, the request is sent again after
  1 s and after 2 more seconds (at most 3 times), all within `timeout`.
  The first reply counts; the latency is the time since the last send.
- **The reply is never parsed, stored or shown** (§11): kinomi only notes
  that one came and, with `expect`, searches its first 4 KiB for the
  bytes. Nothing is decoded, so there is no parser to fuzz.
- Services that never answer (WireGuard to a stranger, syslog) cannot be
  checked this way: no reply is `timeout`, not UP.

| Result | `msg` |
|---|---|
| UP | `reply received` (without `expect`), `reply ok` (with `expect`) |
| FAIL | `unexpected reply` (without the `expect` bytes), `timeout` (no reply), `connection refused` (the port is closed), `host not found`, `host unreachable`, `network unreachable`, `connection failed` |

- Compatibility: a new monitor type, a 1.x minor release (§16).

### 4.13 `mqtt` — MQTT broker (since 1.6)

```toml
type = "mqtt"
[mqtt]
host = "192.168.1.5"      # IP or host name
port = 1883               # default 1883, with tls = true 8883
tls = false               # default; true: TLS from the first byte, certificate checks as for tcp (§4.4)
# tls_verify, tls_expiry_warn, tls_expiry_fail: as for tcp, only with tls = true
username = "kinomi"       # optional (1-256 bytes), together with password or password_file
password_file = "secrets/mqtt.password"
topic = "zigbee2mqtt/bridge/state"   # optional (1-256 bytes): wait for a message on this topic (wildcards + and # allowed)
expect = "online"         # optional, needs topic: the message must contain these bytes (1-256)
```

- kinomi's own small MQTT 3.1.1 client (no new dependency; brokers for
  MQTT 5 accept 3.1.1): `CONNECT` with a clean session, a random client
  ID (`kinomi` and 8 hex digits) and the optional login, then
  `CONNACK`; with `topic`, `SUBSCRIBE` with QoS 0 and the messages
  until one fits; then `DISCONNECT` (with 200 ms of its own after a wait
  that used up `timeout`). All within `timeout`; TLS is the hand-driven
  rustls of §4.4. The keep-alive is `timeout` + 30 s (at least 60 s), so
  the broker never drops the client during a check.
- `topic` is checked like a topic filter: `+` and `#` only as whole
  levels, `#` only at the end (`check-config` error otherwise).
- The latency is the time until `CONNACK`, also with `topic`: waiting
  for a message on a quiet topic is not the broker being slow.
- With `topic`, the check waits for a message: a **retained** message
  (a device's last state, e.g. `online`) arrives at once; otherwise the
  next one published within `timeout`. Without `expect` the first
  message counts, with `expect` the first that contains the bytes.
- **Messages are never parsed, stored or shown** (§11): only searched
  for `expect`. Packets are read up to 64 KiB (fuzz target `mqtt`); a
  larger one fails the check.
- A password without TLS to a host other than `localhost` or a loopback
  address warns (`check-config`): common in a home LAN, but readable on
  the way.

| Result | `msg` |
|---|---|
| UP | `connected`, `TLS ok, connected` (with certificate expiry rating as for `tcp`), `message received` (with `topic`), `message ok` (with `expect`) |
| FAIL | `MQTT: bad user name or password`, `MQTT: not authorized`, `MQTT: server unavailable`, `MQTT: client ID refused`, `MQTT: protocol version refused`, `MQTT: subscription refused`, `no message` (nothing on `topic` within `timeout`), `unexpected message` (messages, but none with `expect`), `message too large (over 64 KiB)`, `invalid reply` (not MQTT), `connection refused`, `connection closed`, `connection failed`, `host not found`, `host unreachable`, `network unreachable`, `timeout`, the TLS classes of §4.4 |

- Compatibility: a new monitor type, a 1.x minor release (§16).

### 4.14 `system` — this machine (since 1.6)

```toml
type = "system"
[system]
check = "disk"            # disk | memory | temperature | load
path = "/"                # disk only: any path on the file system (default "/")
zone = 0                  # temperature only: /sys/class/thermal/thermal_zone{zone} (default 0)
warn = "20%"              # see below; "0%" (disk, memory) or 0 (temperature, load): off
fail = "10%"
```

The state of the machine kinomi runs on, read from the kernel without an
external program: one value per monitor, so each has its own line,
history and notifications.

| `check` | Reads | `warn`, `fail` (defaults) | `msg` |
|---|---|---|---|
| `disk` | `statvfs(path)`: space available to kinomi's user | free below `"N%"` or `"N MB"`, `"N GB"`, `"N TB"` (`"20%"`, `"10%"`) | `/: 23% free (4.1 GB of 15.9 GB)` |
| `memory` | `MemAvailable` and `MemTotal` of `/proc/meminfo` | as for `disk` (`"10%"`, `"5%"`) | `38% available (380 MB of 1.0 GB)` |
| `temperature` | `/sys/class/thermal/thermal_zone{zone}/temp` | °C above, a number (`70`, `80`) | `52.6 °C` |
| `load` | the 5-minute load average of `/proc/loadavg`, per CPU | per CPU above, a number (`2.0`, off) | `load 0.42 (4 CPUs)` |

- Beyond `fail`: FAIL; beyond `warn`: WARN; else UP, all with the
  message above. Sizes are in decimal units (1 GB = 10⁹ bytes);
  percentages are rounded down, so the message never shows a value that
  seems to meet a limit it missed. The latency is the time of the read.
- `path`, `zone` only with their `check`; `path` must be absolute.
  `check-config` warns if the temperature sensor does not exist on the
  machine it runs on.
- `statvfs` can hang on a dead network file system: it runs in a thread
  and the check fails with `timeout` after `timeout`; while that read is
  still stuck, the next checks fail with `timeout` at once instead of
  starting another thread.
- Errors: `path not found`, `permission denied`, `no temperature
  sensor`, `cannot read`, `timeout`.
- Compatibility: a new monitor type, a 1.x minor release (§16).

## 5. Notifications

### 5.1 Events
| Event | When |
|---|---|
| `down` | Monitor enters `DOWN` |
| `up` | Monitor leaves `DOWN` (recovery), includes downtime duration |
| `warn` | Monitor enters `WARN` (e.g. certificate expiry), at most once per 24 h per monitor (not kept across restarts). From `DOWN` straight to `WARN`: `up`, then `warn` |
| `reminder` | Still `DOWN` after `resend_interval`, checked continuously, not only with results (a push monitor has one result per `interval`) |
| `gap` | kinomi was not running for at least `[gaps] alert_after` (§10.7); sent to `[gaps] notifications`, not tied to a monitor (since 1.4) |

No notifications during `MAINTENANCE`, except `up` from a push (§14.2). Notifications are never
skipped by the queue (§6). Every notifier has its own queue and thread
(since 1.6), so a slow or unreachable one does not hold up the others; its
own messages are sent one after the other, each request with a 15 s timeout (an `smtp` conversation: 30 s; a
`command` notifier: its `timeout`), with up to 3 attempts (retries after
5 s and 30 s). No retry after an answer that will not change (HTTP 4xx
other than 408 and 429: a wrong token, an unknown room), nor after an
e-mail that reached some of its recipients or whose end the server did
not confirm (§5.3): it may have arrived. When kinomi stops, the queued
messages are still sent, one attempt each, for up to 20 s.
A `reminder` replaces a reminder of the same monitor still waiting in
that notifier's queue (logged `ok=false msg="dropped (a newer reminder is
waiting)"`), and gets a single attempt if the notifier's last message
failed. A queue holds at most 500 messages; beyond, the oldest reminder
(or else the oldest message) is dropped (logged `ok=false msg="dropped (too
many messages waiting)"`). Every result is logged:

```
2026-10-22T14:05:11Z event=NOTIFY monitor=blog notifier=phone kind=down ok=true
2026-10-22T14:05:11Z event=NOTIFY monitor=blog notifier=chat kind=down ok=false msg="HTTP 401"
```

A monitor that is already DOWN when kinomi starts (restored from its state
file) gets no new `down` notification, except to notifiers that had not
delivered it (since 1.6: a failure, kinomi stopped before it was sent): it
is sent to them, with the time and reason of the change, at the first
result after the start if the monitor is still DOWN, and at once for a push
monitor (it is not checked after a start). Which notifiers delivered it is
kept in the state file (`down_delivered`) and follows from the
`event=NOTIFY ... kind=down ok=true` lines of the log (a state file
written before 1.6 does not tell: nothing is sent again). Reminders keep
their schedule across restarts: every `resend_interval` after the monitor
went DOWN
(`state_since`); one that was due while kinomi was not running is not sent
late. After a maintenance window the state
machine continues: a monitor that was DOWN before the window and is UP after
it sends `up`.

Notification text is generated by kinomi only. The text contains only
kinomi's own check summary (status code, error class), never content fetched
from a target. Times are in `pages.timezone`:

| Event | Title (ntfy, Gotify; e-mail subject) | Text |
|---|---|---|
| `down` | `My blog is DOWN` | `DOWN: My blog (HTTP 503) at 2026-10-22 16:03 CEST` |
| `up` | `My blog is UP again` | `UP: My blog (HTTP 200) after 12 min down at …` |
| `warn` | `My blog has a warning` | `WARN: My blog (HTTP 200, certificate expires in 10 days) at …` |
| `reminder` | `My blog is still DOWN` | `STILL DOWN: My blog (timeout) for 12 min at …` |
| `gap` | `kinomi on raspberrypi was not running` | `GAP: kinomi on raspberrypi was not running for 2 h 28 min (power loss or crash) until 2026-12-04 05:40 CET` |

### 5.2 Common keys
```toml
config_version = 1
type = "ntfy"
events = ["down", "up", "warn", "reminder"]   # default: all
```

### 5.3 Types

Endpoint URLs may be `http://` (e.g. ntfy or Gotify in the LAN) or
`https://`, never with a user name or password in the URL. Redirects are not
followed. Errors are logged as coarse classes (`HTTP 401`, `timeout`, `TLS
certificate expired`, ...), never with the server's response.
Tokens sent in a header (ntfy, Gotify, Matrix) must be printable ASCII
without spaces (`check-config` error), and `check-config` warns if one is
sent over `http://` to a host other than `localhost` or a loopback
address (since 1.6).

```toml
# notifications/hook.toml: HTTP POST with a JSON body
config_version = 1
type = "webhook"
[webhook]
url = "https://chat.example.org/hooks/abc"   # or url_file = "secrets/hook.url"
format = "json"        # json (default) | discord | slack (also Mattermost, Rocket.Chat)
```
`format = "json"` sends
`{"event","monitor","name","detail","time","down_for_s","text"}`
(`time` in UTC RFC 3339, `down_for_s` only for `up`, `reminder` and `gap`);
`discord` sends `{"content"}`, `slack` sends `{"text"}`. The webhook URL is
often the secret itself (Discord, Slack): keep the file private, or use
`url_file`.

```toml
# notifications/phone.toml: ntfy (JSON publishing API, so any title works)
config_version = 1
type = "ntfy"
[ntfy]
url = "https://ntfy.sh"          # default
topic = "my-secret-topic-name"   # A-Z a-z 0-9 _ -, max 64
token_file = "secrets/ntfy.token"   # optional (access token), or token = "..."
priority = 4                     # optional, 1-5; default 4 for down/reminder, 3 otherwise
```
ntfy messages also get a tag: `red_circle` (down, reminder), `green_circle`
(up), `yellow_circle` (warn).

```toml
# notifications/gotify.toml
config_version = 1
type = "gotify"
[gotify]
url = "https://gotify.example.org"
token_file = "secrets/gotify.token"   # application token, sent as X-Gotify-Key header
priority = 8                          # optional, 0-10; default 8 for down/reminder, 5 otherwise
```

```toml
# notifications/telegram.toml
config_version = 1
type = "telegram"
[telegram]
bot_token_file = "secrets/telegram.token"   # "123456:ABC-..." from @BotFather
chat_id = "-1001234567890"                  # a string: numeric chat ID or "@channelname"
```

```toml
# notifications/mail.toml: e-mail (since 1.5)
config_version = 1
type = "smtp"
[smtp]
host = "smtp.example.org"
port = 587                       # default: 587 (starttls), 465 (implicit), 25 (none)
tls = "starttls"                 # starttls (default) | implicit | none
tls_verify = true                # default; false warns
username = "kinomi@example.org"  # optional, together with password or password_file
password_file = "secrets/smtp.password"   # or password = "..."
from = "kinomi@example.org"
to = ["admin@example.org"]       # 1-20 addresses
```

- **SMTP submission** (RFC 5321, 6409) by kinomi's own client, no
  external program and no new dependency: `EHLO` (with the host name),
  `STARTTLS` or TLS from the first byte (the hand-driven rustls of §4.4,
  so the deadline is checked before every read and write), `AUTH PLAIN`
  (else `AUTH LOGIN`), `MAIL FROM`, `RCPT TO` per address, `DATA`,
  `QUIT`. One conversation per message, at most 30 s for all of it (mail
  servers may greet slowly on purpose), with the retries of §5.1. The
  extensions of the `EHLO` after `STARTTLS` count, not those before.
- **Recipients:** if the server refuses some addresses (`RCPT TO`), the
  others still get the message; it is logged as an error (`SMTP 550
  after RCPT TO for 1 of 2 recipients (sent to the others)`) and not sent
  again. If it refuses all, `SMTP 550 after RCPT TO`, with retries.
- **TLS is never skipped:** with `tls = "starttls"`, a server whose `EHLO`
  does not offer `STARTTLS` gets nothing (`SMTP: server offers no
  STARTTLS`), so no one in between can strip it and read the password. A
  password is never sent without TLS: `tls = "none"` with `username` is a
  `check-config` error; `tls = "none"` to a host other than `localhost`
  or a loopback address warns (a relay on the same machine is the use
  case). The certificate is
  checked like for `http` (bundled Mozilla roots); `tls_verify = false`
  warns. OAuth (XOAUTH2, e.g. for Microsoft 365) is not supported.
- **Addresses:** `from` and `to` are plain `local@domain` (ASCII, no
  quoting, no display name; the domain a host name, also without a dot
  such as `root@localhost` for a local relay), so nothing can be
  injected into headers or commands. The `From` header is
  `uptime-kinomi <from>`, `To` has one address per line.
- **The message:** `Subject` is the title of §5.1 (RFC 2047 encoded words
  if not plain ASCII), the body the text of §5.1, as `text/plain;
  charset=utf-8` in base64 (no line over 76 characters, no 8BITMIME needed), with
  `Date`, a random `Message-ID` in the domain of `from`, and
  `Auto-Submitted: auto-generated` (RFC 3834: no out-of-office replies).
- **Replies** are read up to 2048 bytes per line and 64 lines per reply,
  parsed again only when a line end arrived (fuzz target `mail_reply`).
  Errors are kinomi's own classes: `SMTP 535 after AUTH`, `SMTP 550 after
  RCPT TO`, `SMTP: invalid reply`, `SMTP: server offers no STARTTLS`,
  `SMTP: server offers no AUTH PLAIN or LOGIN`, `SMTP: timeout after the
  message (maybe sent; not sent again)` (no answer to the end of the
  message, since 1.6; also `connection closed` and the like), and the
  connection and
  TLS classes of §4.4 (`timeout`, `connection refused`, `connection
  closed`, `TLS certificate expired`, ...); never the server's text.
- Compatibility: a new notifier type, a 1.x minor release (§16).

```toml
# notifications/script.toml: run a program (since 1.6)
config_version = 1
type = "command"
[command]
program = "scripts/notify.sh"    # absolute or relative to the config dir
args = ["+491701234567"]         # optional, fixed (no placeholders)
timeout = "15s"                  # default 15 s, 1 s to 60 s
```

- For any channel kinomi does not speak itself (Pushover,
  an SMS modem, a buzzer on a GPIO pin): kinomi runs the
  program once per message.
- **Allowed and run like a `command` monitor** (§4.8): only programs in
  `[commands] allow` of `kinomi.toml`, from paths no other user can
  change, never as root (all `check-config` errors); no shell, no `PATH`
  lookup, at most 32 arguments, working directory `/`, own process group,
  killed with everything it started at `timeout`, and when kinomi stops.
  stdin, stdout and stderr are `/dev/null`: the output is never read.
- **The message is in environment variables**, never in arguments (no
  quoting problems, not visible in `ps`). The environment is cleared as
  for monitors (`PATH`, `LC_ALL=C`, `HOME`), then:

  | Variable | Value |
  |---|---|
  | `KINOMI_EVENT` | `down`, `up`, `warn`, `reminder`, `gap` |
  | `KINOMI_MONITOR` | the monitor ID (not for `gap`) |
  | `KINOMI_NAME` | the monitor's name (`gap`: `kinomi on {host}`) |
  | `KINOMI_DETAIL` | kinomi's summary of the check, e.g. `HTTP 503` |
  | `KINOMI_TIME` | UTC, RFC 3339 |
  | `KINOMI_DOWN_FOR_S` | seconds down (`up`, `reminder`) or not running (`gap`); else not set |
  | `KINOMI_TITLE` | the title of §5.1 |
  | `KINOMI_TEXT` | the text of §5.1 |

  The same fields as the `json` webhook, with the same rule: only
  kinomi's own text, nothing from a monitored target.
- Exit code 0: sent. Anything else is an error with the retries of §5.1
  (`exit 1`, `killed by signal 9`, `timeout`, `cannot start program`): a
  program that must not run twice for one message exits 0 once it has
  delivered it.
- The messages of one notifier are sent one after the other (§5.1): a
  slow program delays only its own next messages, at most 60 s per
  attempt.
- Compatibility: a new notifier type, a 1.x minor release (§16).

```toml
# notifications/matrix.toml: a Matrix room (since 1.6)
config_version = 1
type = "matrix"
[matrix]
homeserver = "https://matrix.example.org"   # the client-server API base URL (no .well-known lookup)
room_id = "!AbCdEfGhIjKlMnOp:example.org"   # the room ID, not its #address
access_token_file = "secrets/matrix.token"  # or access_token = "..."
```

- `PUT {homeserver}/_matrix/client/v3/rooms/{room_id}/send/m.room.message/{txn}`
  with `Authorization: Bearer {token}` and `{"msgtype":"m.text","body"}`
  (the text of §5.1); `m.text`, not `m.notice`, so that clients notify.
- The transaction ID is made from the message (`kinomi.{time}.{event}.{monitor}`):
  a retry after a lost answer is not shown twice.
- The account needs to be in the room (invite it, then accept). In an
  encrypted room the messages arrive unencrypted (clients mark them).
- The documentation gets the token by a password login (`/login`): a
  token copied from a client may be short-lived (OAuth sessions of the
  Matrix Authentication Service).
- Compatibility: a new notifier type, a 1.x minor release (§16).
- Errors: the HTTP classes of webhooks (`HTTP 401`: token wrong or
  revoked, `HTTP 403`: not in the room).

```toml
# notifications/signal.toml: Signal through signal-cli REST (since 1.6)
config_version = 1
type = "signal"
[signal]
url = "http://127.0.0.1:8080"               # a signal-cli-rest-api server
number = "+491701234567"                    # the sender, registered there
recipients = ["+491709876543", "group.dGVzdA=="]   # 1-20: numbers, groups, UUIDs
```

- kinomi does not speak the Signal protocol: the REST server
  (`bbernhard/signal-cli-rest-api`) holds the registered account.
  `POST {url}/v2/send` with `{"message","number","recipients"}`.
- `number` is `+` and 7-15 digits; a recipient is such a number,
  `group.` and the group ID as the server lists it, or an account's
  UUID.
- The REST server has no login: it should only listen on the same
  machine or a trusted network.
- Compatibility: a new notifier type, a 1.x minor release (§16).

Services that kinomi does not speak itself (e.g. Pushover) work with a
`command` notifier and a short script; the documentation shows one for
Pushover.

---

## 6. Scheduler and queue

- Every active monitor has a fixed **time grid**: a start offset, then one
  point every `interval`, on the **monotonic clock** (immune to wall-clock
  jumps). Start offsets are spread over the first 10 s so not all monitors
  fire at once after startup.
- A dispatcher thread moves due checks into a bounded queue (`max_queue`).
  `workers` threads take checks from the queue. Checks use blocking I/O with
  timeouts on name lookup, connect, TLS handshake, read and total duration:
  a check never takes longer than its `timeout` (`command` with
  `keep_output`, or a program that cannot be killed: at most 2 s more,
  §4.8). For `http`, the separate
  certificate handshake (§4.3) only gets the time left after the request;
  with less than 1 s left it waits for the next check.
- **Overload and fairness:** a due check that does not fit into the queue
  waits. When room becomes free, the waiting check that was **started least
  recently** goes first (round-robin; completion time and due time do not
  matter, so fast or "lucky" monitors cannot win). Waiting checks are never
  dropped; `max_queue` only bounds the queue itself. When a check is moved
  into the queue late, every grid point it missed is **skipped** and logged
  once as `result=SKIPPED count=N msg="queue full"`. So under overload every monitor is checked
  equally often, no monitor starves, and runs plus skips always add up to the
  elapsed intervals.
- A check that is still running when its next one is due is never started twice.
- Push and tag monitors do not use the queue; push deadlines and tag
  summaries are evaluated by the event loop (every 500 ms, cheap).
- Queue length, skip counts and the average response time are exposed on
  private pages and `/metrics` (refreshed with the pages, so up to 10
  minutes old when nothing else changes).

---

## 7. Storage

All timestamps stored are **UTC, RFC 3339, second precision**.

### 7.1 Check log (source of truth, human-readable)
- One file per UTC day: `{log_dir}/2026-10-22.log`.
- One line per event in [logfmt](https://brandur.org/logfmt) format, timestamp first:

```
2026-10-22T14:00:00Z event=START version=1.7.0 monitors=42
2026-10-22T14:00:00Z event=DISABLED monitor=old-nas
2026-10-22T14:03:11Z monitor=blog result=UP latency_ms=123 cert_expires=2026-12-01 msg="HTTP 200"
2026-10-22T14:04:11Z monitor=shop result=FAIL latency_ms=10000 msg=timeout
2026-10-22T14:05:11Z monitor=shop result=DOWN latency_ms=10000 msg=timeout
2026-10-22T14:05:12Z event=NOTIFY monitor=shop notifier=phone kind=down ok=true
2026-10-22T14:06:00Z monitor=nas result=SKIPPED count=1 msg="queue full"
2026-10-22T14:06:02Z monitor=backup-job result=UP msg=push
2026-10-22T14:07:30Z event=AUTH_FAIL count=3 throttled=0
2026-10-22T14:08:00Z event=HEARTBEAT ok=false msg=timeout
2026-10-22T14:30:00Z event=CLOCK_JUMP delta_s=-75
2026-10-22T18:26:13Z event=PAUSED duration_s=11756
2026-10-22T18:26:13Z monitor=nas result=SKIPPED count=196 msg=paused
2026-10-22T22:00:00Z event=STOP
2026-10-23T05:40:12Z event=START version=1.7.0 monitors=42
2026-10-23T05:40:13Z event=CLOCK_CHECK server=pool.ntp.org ok=true offset_ms=24
2026-10-23T05:40:13Z event=GAP from=2026-10-22T22:00:00Z until=2026-10-23T05:40:12Z duration_s=27612 msg=stopped
2026-10-23T05:40:14Z event=NOTIFY notifier=phone kind=gap ok=true
```

- `result` is `UP`, `WARN`, `FAIL` (failed, retries left), `DOWN`,
  `SKIPPED` or `MAINT` (§14.2). Other lines are events: `START` (followed
  by one `DISABLED monitor=ID` per disabled monitor), `STOP`,
  `NOTIFY` (without `monitor` for `kind=gap`), `HEARTBEAT`, `AUTH_FAIL`,
  `CLOCK_JUMP`, `PAUSED`, `CLOCK_CHECK` (§10.1) and `GAP` (§10.7), and
  `LOG_LINES_DROPPED count=N` if more than 10 000 lines were waiting for a
  flush.
- `msg` values are generated by kinomi (§4, §5.1) or are error classes of
  notifiers and the heartbeat; max 120 characters. Other values are cut at
  200 characters. Values are quoted when needed, `"` and `\` escaped,
  control characters replaced by `?`.
- Writes are buffered and flushed (with fsync) every `flush_interval` and on
  shutdown (SIGTERM/SIGINT) to reduce SD card wear.
- Files older than `log_retention` (whole days) are deleted after each
  midnight UTC, and at the first flush after startup if the newest log
  file is from the day before (from today: at the next midnight). Only
  when the date moved on by exactly one day (since 1.6): a clock that is
  far ahead for a moment (a bad real-time clock, a wrong NTP answer)
  deletes nothing; after a longer pause the cleanup comes a day later.
- A write that fails part-way (disk full) is taken back (the file is cut
  to its previous length), so the next attempt does not write lines
  twice; a line cut off by a power cut gets its line end before new
  lines are added.

### 7.2 State files (derived, human-readable)
- One TOML file per monitor: `{data_dir}/state/{monitor}.toml`, written every
  `state_interval` and on shutdown, atomically (write temp file + rename;
  the file and, since 1.6, its directory are synced, so the rename
  survives a power cut).
- Contains current state, the heartbeat bar and aggregates, and is enough to
  render pages without reading logs:

```toml
# Generated by uptime-kinomi. Rebuild with: uptime-kinomi rebuild-state
monitor = "blog"
covered_until = "2026-10-22T14:10:00Z"   # log events up to here are included
covered_events = 1                       # ... and this many of that second
state = "UP"
state_since = "2026-10-20T08:00:00Z"
last_check = "2026-10-22T14:10:00Z"
cert_expires = "2026-12-01T00:00:00Z"
last_msg = "HTTP 200"
# paused = true                          # only while the monitor is disabled
# down_delivered = ["phone"]             # only while DOWN (since 1.6): notifiers that delivered the down message
last_error_time = "2026-10-19T23:12:00Z"  # last FAIL or DOWN
last_error = "timeout"
# heartbeat bar: time, result, latency in ms
recent = [
  "2026-10-22T14:09:00Z UP 118",
  "2026-10-22T14:10:00Z UP 121",
]
# state changes: time, new state
changes = [
  "2026-10-20T08:00:00Z UP",
]

[hourly]   # the last 48 hours and the current one
"2026-10-22T13" = { up = 60, down = 0, skipped = 0, maint = 0, avg_ms = 118, timed = 60 }

[daily]    # the last history_retention days and today
"2026-10-21" = { up = 1440, down = 0, skipped = 0, maint = 0, avg_ms = 121, timed = 1440 }
```

- `up` counts UP, WARN and FAIL results; `timed` is the number of UP and
  WARN results (their response time is the basis of `avg_ms`, which is 0
  when `timed` is 0). In `recent`, `-` means no response time.
  `cert_expires` is the exact expiry from the last check, or midnight UTC of
  the logged date when rebuilt from the log. Unknown
  keys are an error; a state file that cannot be read is rebuilt from the
  log.
- State files also keep the last 100 state changes (`changes`, for the
  feed, §8.7).
- At startup, kinomi loads state files and **replays log lines after
  `covered_until`** (and the events of that second beyond `covered_events`).
  `covered_until` is the time of the last event processed, not the latest
  time seen (since 1.6): after a clock that was far ahead for a while is
  right again, the events from then on are still replayed (the few events
  from the wrong time may then count twice).
- The hourly and daily totals are pruned by age only down to the number
  they keep (48 hours, `history_retention` days), and the 24 h and 30 d
  windows ignore totals in the future: a result with a clock far ahead
  cannot wipe the history (since 1.6).
- `uptime-kinomi rebuild-state` regenerates all state files from the logs
  (limited to what `log_retention` still holds). Deleting the state directory
  is safe for everything within the log retention; daily totals older than
  that (`history_retention` can be longer) are lost.

---

## 8. Status pages

### 8.1 Page config `pages/{id}.toml`

```toml
config_version = 1
title = "Family services"     # 1-100 characters
public = true                 # required; false: requires HTTP Basic Auth (§9.3)
description = "Is the internet broken, or just our Wi-Fi?"   # max 1000 characters, shown on the page, also if public
show_incidents = true         # default true
show_badges = true            # generate SVG badges for monitors on this page; default false
status_favicon = true         # favicon with a dot in the page's state (§8.2); default true (since 1.4)

[[groups]]
name = "Internet"            # 1-100 characters
monitors = ["router", "dns-cloudflare"]

[[groups]]
name = "Home"
tags = ["family"]             # alternatively select by tag

# A private "everything" page is easy to define:
# [[groups]]
# name = "All"
# monitors = ["*"]
```

A page needs at least one `[[groups]]`. All monitors listed must exist (`check-config`). Without any page,
`check-config` warns that no status pages will be generated.

### 8.2 Content (similar to uptime-kuma)
Per monitor:
- name, current state (text + symbol + colour, never colour alone);
- heartbeat bar of the last `recent_checks` checks (CSS, hover via `title`
  attribute);
- uptime percentage over **24 h** and **30 d**;
- average response time over 24 h (successful checks only: the time a
  timeout or a refused connection takes says nothing about the service);
- certificate expiry date (`http` monitors with certificate checks, `tcp`
  monitors with `tls = true`).

States are shown with a symbol: ✓ UP, ⚠ WARN, … PENDING, ✗ DOWN,
⚙ MAINTENANCE, ‖ PAUSED, ? NO DATA (`UNKNOWN` in `status.json` and badges).

Per page: overall status banner, active and recent incidents, upcoming
maintenance, time of last update (in the configured time zone). The banner,
over the page's enabled monitors ("measured" = not UNKNOWN and not in
maintenance; WARN and PENDING count as up):

| Condition | Banner | `overall` (§8.6) |
|---|---|---|
| no measured monitor, at least one in maintenance | ⚙ Maintenance | `maintenance` |
| no measured monitor | ? No data yet | `unknown` |
| no measured monitor DOWN | ✓ All systems operational | `up` |
| every measured monitor DOWN | ✗ Major outage | `down` |
| otherwise | ⚠ Partial outage | `partial` |

**Favicon** (since 1.4): with `status_favicon = true` (the default), a
page's favicon is the logo with a coloured dot in the bottom right corner
for the state of its enabled monitors: red if one is `DOWN`, else yellow if
one is `WARN` or `PENDING`, else green if one is `UP`, else blue if one is
in `MAINTENANCE`, else grey (no data). Stricter than the banner, which
counts WARN and PENDING as up. Each state has its own file
(`assets/favicon-{up,warn,down,maint,unknown}.svg`) whose content never
changes, and the page links the one for its state: no browser cache can
show a stale state, and every page refresh (`auto_refresh`) updates the
tab. `status_favicon = false` keeps the plain logo (`assets/favicon.svg`,
unchanged). No JavaScript; the files are in the same place as the style
sheet, so the CSP (`img-src 'self'`) allows them.

Private pages additionally show: monitor type and target, last error message,
kinomi self-status (version, uptime, queue length, skipped checks in the last
24 h, average response time of successful checks over 24 h, render
duration, last log flush).

### 8.3 Generated files
```
{output_dir}/                          URL path (built-in server)
├── public/assets/kinomi.css           /assets/kinomi.css
├── public/assets/favicon.svg          /assets/favicon.svg
├── public/assets/favicon-{state}.svg  /assets/favicon-{state}.svg (§8.2: up, warn, down, maint, unknown)
├── public/{page}/index.html           /{page}/
├── public/{page}/status.json          /{page}/status.json         (§8.6)
├── public/{page}/feed.atom            /{page}/feed.atom           (§8.7)
├── public/{page}/badge/{monitor}.svg  /{page}/badge/{monitor}.svg (§8.8, if show_badges)
├── public/{page}/badge/uptime/{monitor}.svg  /{page}/badge/uptime/{monitor}.svg
├── private/assets/kinomi.css          /private/assets/kinomi.css   (if there are private pages)
├── private/assets/favicon.svg         /private/assets/favicon.svg
├── private/assets/favicon-{state}.svg /private/assets/favicon-{state}.svg
├── private/{page}/...                 /private/{page}/...        (public = false)
└── private/_output/{monitor}.txt      /private/_output/{monitor}.txt (§4.8, keep_output)
```
- The file tree mirrors the URL space, so in mode B (§9.1) a proxy serves
  `public/` at `/` and `private/` at `/private/` with no rewriting. All links
  are relative (except the project link in the footer), so pages also work
  below a proxy prefix such as `/status/`.
- Directories are created with mode `0750` and files `0640`, so a web server
  group can read them. At startup, after the first complete write, kinomi
  removes what it no longer generates: directories of removed pages (only
  if they contain nothing but kinomi's own files), badges of monitors no
  longer on a page (also the `badge/{monitor}-uptime.svg` files of 0.5.0),
  and `private/assets/` without private pages. Before that, the kept
  outputs of monitors without `keep_output` (`private/_output/*.txt`,
  §4.8) are removed. Other files are never touched.
- Page IDs `assets`, `private`, `push`, `healthz` and `metrics` are reserved.
- All files are written atomically (temp file + rename) and **only rewritten
  when their content changed**.
- HTML: valid HTML5, `<meta http-equiv="refresh">` per `auto_refresh`, dark mode
  via `prefers-color-scheme`, readable on phones, works in text browsers
  (lynx/w3m). No external resources (fonts, CDNs).
- All user-provided strings are HTML/XML-escaped. Characters XML 1.0 does
  not allow (control characters other than tab and line breaks, U+FFFE,
  U+FFFF) are dropped (since 1.6), so one cannot make a feed reader reject
  the whole feed. `custom.css` is copied as-is (trusted admin input).

### 8.4 Rendering
- A renderer thread runs every `render_interval`, only if a monitor's view
  changed (state, results, a maintenance window starting or ending), and at
  least every 10 minutes, so "last updated", durations, incidents and the
  self status stay current. Pages are also served from memory by the
  built-in server.
- It waits until the check queue is empty (at most one `render_interval`),
  so rendering does not delay checks. The shipped systemd unit additionally
  sets `Nice=10`.

### 8.5 Visibility of all generated files

Every file of a page has the page's visibility. For a private page
(`public = false`), its `status.json`, feed and badges live below
`/private/{page}/` and need HTTP Basic Auth exactly like its HTML (§9.3);
in mode B (§9.1) the proxy protects `/private/` as a whole.

Public files contain **only what the public HTML page shows**: no targets
(URLs, hosts), no check messages or errors, no monitor descriptions, no self
status.
Those appear only in the private variants.

### 8.6 `status.json`

The machine-readable status of one page, for scripts, dashboards or another
kinomi. UTF-8 JSON, `Content-Type: application/json`, regenerated with the
page.

```json
{
  "schema": 1,
  "kinomi_version": "1.7.0",
  "page": "home",
  "title": "Our services",
  "generated": "2026-10-23T08:15:00Z",
  "overall": "partial",
  "monitors": [
    {
      "id": "blog",
      "name": "My blog",
      "group": "Web",
      "state": "UP",
      "since": "2026-10-22T18:52:27Z",
      "uptime_24h": 99.980,
      "uptime_30d": 99.950,
      "avg_ms_24h": 120,
      "cert_expires": "2026-12-01",

      "type": "http",
      "target": "https://blog.example.org/",
      "last_check": "2026-10-23T08:14:58Z",
      "last_msg": "HTTP 200",
      "last_error_time": "2026-10-22T18:47:11Z",
      "last_error": "timeout"
    }
  ]
}
```

- `schema` is incremented on incompatible changes; new fields may be added
  without incrementing it.
- `overall`: `up` | `partial` | `down` | `maintenance` | `unknown` (the
  banner of §8.2; `PAUSED` monitors do not count).
- `state`: `UP` | `WARN` | `PENDING` | `DOWN` | `MAINTENANCE` | `UNKNOWN` |
  `PAUSED` (disabled in the configuration).
- Times are UTC (RFC 3339); `cert_expires` is a date. Values that are not
  known (no data yet, no certificate check) are `null`.
- A monitor in several groups of the page appears once per group.
- `type`, `target`, `last_check`, `last_msg`, `last_error_time` and
  `last_error` (the last FAIL or DOWN) are **only present in the private
  variant** (§8.5).

### 8.7 Atom feed `feed.atom`

Per page, an [Atom](https://www.rfc-editor.org/rfc/rfc4287) feed with the
incidents (§14) of the page and the state changes to and from `DOWN` of its
monitors during the last 30 days, newest first, at most 50 entries. Entry
IDs are stable `tag:` URIs (`tag:uptime-kinomi,2026:{page}/{monitor}/{unix
time}`, incidents `tag:uptime-kinomi,2026:{page}/incident/{id}`). A scheduled
incident is dated at its start, so it stays on top until then. Links are
absolute if `server.base_url` is set, otherwise omitted.
For this, each state file keeps the last 100 state changes (§7.2).

### 8.8 Badges

With `show_badges = true`, `badge/{monitor}.svg` (state, e.g. `My blog | UP`)
and `badge/uptime/{monitor}.svg` (`uptime 30d | 99.95 %`; green from
99 %, yellow from 95 %, else red) are generated for every monitor of the
page, in the style of shields.io: plain SVG, no scripts, no external
resources, text XML-escaped, names cut at 40 characters. For embedding in READMEs
and wikis; badges of private pages need Basic Auth like everything else.

---

## 9. Built-in HTTP server

### 9.1 Purpose and deployment modes
The built-in server is small and optional. Two documented modes:

- **Mode A (default):** reverse proxy (TLS) → `127.0.0.1:8080` built-in server.
  kinomi serves pages, Basic Auth and push.
- **Mode B (paranoid):** the reverse proxy serves `{output_dir}/public` and
  `{output_dir}/private` directly and does Basic Auth itself with the same
  htpasswd file. Only `/push/`, `/healthz` (since 1.6) and `/metrics` (if
  enabled) are proxied to kinomi. Without push monitors, `/metrics` and an
  external check of `/healthz`, `server.enabled = false`.

Example configs for nginx and Apache for both modes are shipped in `contrib/`.

### 9.2 Routes
| Route | Auth | Content |
|---|---|---|
| `GET/HEAD /` | – | redirect to `default_page` (default: the public page with the alphabetically first ID; none: `404`) |
| `GET/HEAD /{page}/...` | public pages | files from `public/` |
| `GET/HEAD /private/{page}/...` | Basic Auth | files from `private/` |
| `GET/HEAD /private/_output/{monitor}.txt` | Basic Auth | output of the last run of a `command` monitor, as a download (§4.8) |
| `GET/HEAD /assets/...` | – (below `/private/`: Basic Auth) | style sheet and favicon (also below `/private/`) |
| `GET/POST /push/{token}` | token | §4.6 |
| `GET/HEAD /healthz` | – | `200 ok` while the dispatcher and the event loop run (each seen within 10 s), else `503` |
| `GET/HEAD /metrics` | Basic Auth | Prometheus text format (optional, `server.metrics = true`, §9.5) |

### 9.3 HTTP Basic Auth
- Users and passwords live in an **htpasswd file with bcrypt hashes** (`htpasswd -B -C 10`),
  the same format Apache and nginx use. Other hash formats are rejected.
  `uptime-kinomi hash-password USER` prints such a line. If stdin is not a
  terminal, the password is read from stdin; otherwise a random password is
  generated and printed once to stderr (no terminal handling needed, so no
  extra dependency). The `htpasswd` tool (package `apache2-utils`, needs
  root to install) is not required. `USER` is 1-64 characters without `:`, a
  password from stdin 1-72 bytes (bcrypt's limit); otherwise exit code 2.
- The file is at most 64 KiB; `check-config` parses it as at startup (bcrypt
  only, no empty or duplicate users, at least one user).
- Successful verifications are cached in memory for 10 minutes (key: SHA-256 of
  the `Authorization` header). A Pi 1 needs about 0.8 s per bcrypt check
  (cost 10), and the cache avoids paying that on every request.
- Failed attempts: after 5 failures in a row, at most 1 verification per
  second (global; other attempts get `429`), until a login succeeds. They
  are logged in sums at every log flush, so an attack cannot flood the log:
  `event=AUTH_FAIL count=N throttled=M` (requests without credentials, such
  as a browser's first request, do not count). An `Authorization` header
  longer than 1024 bytes gets `401` without a check and does not count either.
- If `listen` is not a loopback address and private pages exist, kinomi warns
  at startup that passwords would travel unencrypted without a TLS proxy.

### 9.4 Hardening
- Request parsing with `httparse`; request head max 8 KiB (`431` beyond),
  max 32 headers; request bodies are never parsed. A head may also end
  with bare line feeds (`\n\n`, since 1.6), as httparse accepts them.
- `Connection: close` (no keep-alive); the whole request head must arrive
  within 5 s of the connection being accepted (one deadline, not per
  read, and the time waiting for a handler counts, so slow or idle
  clients cannot hold handlers), write timeout 10 s. 4 connections are
  served at a time and 12 more wait; any further connection is closed at
  once. One client address may hold at most 8 of them (more than a
  browser opens; since 1.6), except loopback (a reverse proxy on the same
  machine; one on another machine counts as one client).
- Methods: `GET` and `HEAD`; on `/push/` `GET` and `POST` only. Anything else
  gets `405` with the right `Allow` header. Routing uses the decoded path.
- `Host` header must match `hostnames` → otherwise `421`, with a short text that
  explains the fix (add the name to `hostnames`). The rejected host is not echoed.
- Paths: percent-decoding once, reject (`400`) `..`, `//`, `\`, control
  characters, paths over 512 bytes, and serve nothing outside the generated
  file set (lookup in an in-memory index of generated files, not a file
  system path join).
- Response headers: `Content-Security-Policy: default-src 'none'; style-src 'self';
  img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'`,
  `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`,
  `X-Frame-Options: DENY`. Every response has `Cache-Control`:
  `public, max-age=300` for `/assets/`; `private, no-store` for `/private`,
  everything below `/private/` (also `/private/assets/`) and `/metrics` (also `401` and redirects
  there); `no-cache` for everything else (public pages and their files,
  `/push/`, `/healthz`, errors, redirects). In mode B the proxy sets it for
  the files it serves (see `contrib/nginx/`, `contrib/apache/`).
- `X-Forwarded-*` headers are ignored (not needed: rate limits are per push token
  and global for auth).

### 9.5 `/metrics`

With `server.metrics = true` (needs `server.htpasswd_file` while the
server is enabled), `/metrics` serves the [Prometheus text format](https://prometheus.io/docs/instrumenting/exposition_formats/)
behind Basic Auth, regenerated with the pages:

```
kinomi_build_info{version="1.0.0"} 1
kinomi_start_time_seconds 1792656000
kinomi_queue_length 0
kinomi_skipped_checks_24h 3
kinomi_check_response_24h_seconds 0.095
kinomi_last_log_flush_timestamp_seconds 1792743291
kinomi_monitor_up{monitor="blog",type="http"} 1
kinomi_monitor_uptime_ratio{monitor="blog",window="24h"} 0.99980
kinomi_monitor_uptime_ratio{monitor="blog",window="30d"} 0.99950
kinomi_monitor_response_24h_seconds{monitor="blog"} 0.120
kinomi_monitor_cert_expiry_timestamp_seconds{monitor="blog"} 1796083200
```

`kinomi_monitor_up` is the current health: 1 for UP and WARN, 0 for PENDING
and DOWN (a failure is in progress, even if retries are left; the uptime
ratio counts PENDING as up). Monitors without data or in maintenance are
left out of it. The uptime ratio has 5 decimals, rounded down like on the
pages (since 1.6), so one failed check in 30 days is not `1.00000`.
Response times are averages over successful checks in
seconds (base unit, millisecond precision). Disabled monitors are
left out of all per-monitor metrics, and values without data are left out.

---

## 10. Platform and operations

kinomi runs on Linux only (§1), with the static musl binaries of §12.

### 10.1 Time
- Storage and logs: UTC. Display: `pages.timezone`, using the system tz database
  (`/usr/share/zoneinfo`).
- SBCs often have no real-time clock: the time is wrong until NTP syncs.
  Scheduling uses the monotonic clock. A wall-clock jump of more than 60 s is
  logged as `event=CLOCK_JUMP` (detected at the next log flush). If the
  system time at startup is before 2026-01-01, kinomi waits until the clock
  is plausible before it starts (no checks, no server, no log lines), so a
  Pi without RTC does not write 1970 timestamps.
- **NTP check** (since 1.4): with `[time] ntp_server`, kinomi asks that
  server once after the start how far the system clock is off (SNTP,
  RFC 4330: one 48-byte UDP request to port 123 per attempt, 5 s timeout,
  again every 30 s until it answers or 15 minutes have passed, in a
  thread of its own). It is logged as `event=CLOCK_CHECK server=... ok=true
  offset_ms=N` (positive: the system clock is behind) or `ok=false` with
  `msg=timeout`, `"host not found"`, `"host unreachable"`, `"network
  unreachable"`, `"connection refused"`, `"server not synchronized"`,
  `"server refused (kiss-o'-death)"` or `"invalid reply"` (since 1.5
  these classes come at once instead of after the timeout, since 1.6 also
  an ICMP "host unreachable"), and an offset of more than 10 s is a
  warning on stderr.
  kinomi does not set the clock (that needs root, §10.6); the offset is
  used to measure a gap (§10.7). The request carries a random nonce
  instead of the time (RFC 9109), and a reply is only accepted if it
  echoes it, comes from the server's address, is a server reply of
  version 3 or 4 with stratum 1-15 and no alarm, and has a plausible round
  trip. The reply parser is a fuzz target (`ntp`).
- A pause of the whole process (standby of a VM host, frozen system: the
  dispatcher, which wakes at least once per second, did not run for more
  than 30 s) is logged once as `event=PAUSED duration_s=N`; the checks missed
  meanwhile are logged as `result=SKIPPED msg=paused` instead of
  `"queue full"`. Where the monotonic clock stops during suspend (bare
  metal), the wall-clock jump is logged as `event=CLOCK_JUMP` instead.

### 10.2 SD card friendliness
- Buffered log writes (§7.1), state files every `state_interval` (default 10 min, §7.2), pages only
  rewritten on change (§8.3) and without fsync (they are regenerated anyway).
- Pages change at almost every render (heartbeat bars, durations). Measured
  on a Raspberry Pi 1 with 50 monitors every 60 s: about 370 KB of page
  files per render, i.e. roughly 500 MB per day. Therefore the default
  `output_dir` is a tmpfs: `/run/user/<uid>/uptime-kinomi/www` (§10.6); for
  the system unit, which creates `/run/uptime-kinomi`, `kinomi.toml` must set
  `/run/uptime-kinomi/www` (§10.6). Losing the pages is
  harmless: they are regenerated from the state files within one render
  cycle. Log and state files together are about 0.3 MB per 10 minutes for
  the same setup.
- Without `/run/user/<uid>` (no lingering, no login, e.g. `@reboot` in
  crontab), pages go to `<data_dir>/www` on the SD card; set
  `output_dir` to a tmpfs or use `render_interval = "5m"`.
- In mode B (§9.1) the proxy must read the pages: use the system unit
  (`/run/uptime-kinomi`, group `kinomi`); `/run/user/<uid>` is private to
  the user.

### 10.3 Self-monitoring
- Optional outbound heartbeat (`[heartbeat]`): a `GET` of `url` (15 s
  timeout, at most 3 redirects), then a pause of `interval` (so the period is the request time
  plus `interval`). The URL is given inline only (kinomi warns if
  `kinomi.toml` is readable by all users), e.g. the push URL of a second kinomi
  (two Pis monitoring each other) or of a service like healthchecks.io. The
  first result and every change (`ok`, or the error class) are logged
  (`event=HEARTBEAT ok=true|false msg=...`), so a long outage does not flood
  the log.
- Self-status on private pages and `/metrics` (§8.2).

### 10.4 CLI
```
uptime-kinomi run            [--config-dir DIR]   # default command
uptime-kinomi check-config   [--config-dir DIR]
uptime-kinomi rebuild-state  [--config-dir DIR]
uptime-kinomi gen-token
uptime-kinomi hash-password USER     # prints an htpasswd line (bcrypt)
uptime-kinomi self-update [--check] [--release X.Y.Z [--allow-downgrade]] [--rollback]
uptime-kinomi version                 # also -V, --version
uptime-kinomi help                    # also -h, --help
```
`--config-dir DIR` (or `--config-dir=DIR`) is resolved as described in §3.1;
other commands accept and ignore it. `--rollback` cannot be combined with
other `self-update` options.
Exit codes: 0 ok, 1 runtime error, 2 configuration or usage error,
3 update available (`self-update --check` only).

### 10.5 Shipped files (`contrib/`)
- `install.sh`: one-line installation for the current user without root
  (`curl ... | sh`): picks the binary for the CPU, verifies the signature
  (minisign, or OpenSSL 3 as on Raspberry Pi OS) and the checksum, test-runs
  it, writes a starter configuration (never overwrites one), checks an
  existing configuration with the new version before replacing anything,
  installs the user units, enables the update timer and tries to enable
  lingering (else it prints the `sudo loginctl` command). Options:
  `--version X.Y.Z`, `--listen ADDR`, `--no-service`, `--no-auto-update`,
  `--uninstall`. Without minisign and OpenSSL 3, the signature cannot be
  checked and the installation stops, unless `KINOMI_ALLOW_UNSIGNED=1`
  (then only HTTPS and the checksum protect the download).
- `examples/config/`: a complete configuration directory with every file
  type (one notifier, ntfy); CI runs `check-config` on it.
- `systemd/user/uptime-kinomi.service`: **user unit** for `systemctl --user`
  (no root needed, §10.6).
- `systemd/user/uptime-kinomi-update.service` and `.timer`: weekly
  `self-update` with configuration check and rollback (§12.3).
- `systemd/system/uptime-kinomi.service`: system unit running as the dedicated
  user `kinomi` (never root), hardened (`NoNewPrivileges`, empty
  `CapabilityBoundingSet`, `ProtectSystem=strict`, `ProtectHome`,
  `PrivateTmp`, `PrivateDevices`, `MemoryDenyWriteExecute`,
  `RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX`,
  `SystemCallFilter=@system-service`, ...) with `StateDirectory=`,
  `LogsDirectory=`, `RuntimeDirectory=` and `Nice=10`.
- `nginx/mode-a.conf`, `nginx/mode-b.conf`, `apache/mode-a.conf`,
  `apache/mode-b.conf`: reverse proxy examples for both modes (§9.1),
  including `/push/`, `/healthz` and `/metrics` in mode B.
- `ansible-role-user/` and `ansible-role-root/`: Ansible roles. Both enable
  lingering, deploy the configuration and the user units, and check the
  configuration in an emptied staging directory with `check-config` before
  it goes live. The configuration is sent as one archive (not file by
  file, which is slow on a Pi 1) and replaces the live directory only if
  something differs; the live directory then has exactly the files of the
  source, so removed or renamed files are deleted there too.
  If no binary is installed, they download the latest release for the CPU
  and verify it like `install.sh` (minisign signature by a release key,
  trusted comment `uptime-kinomi X.Y.Z`, checksum, and a test run that
  reports X.Y.Z); an installed binary is never touched (updates:
  `self-update`, §12.2).
  - `ansible-role-user`: kinomi runs as the login user; no become.
    `minisign` must be installed, and `loginctl enable-linger` must be
    allowed for the user (or done once by an administrator).
  - `ansible-role-root`: Ansible logs in as root, installs `curl`, `wget`,
    `minisign` and `sudo` with apt, and creates `KINOMI_USER` (default `kinomi`) if
    it does not exist; files belong to that user and user commands run as it.
- `release/sign-release.sh`: maintainer tool (§12.1).
- `release/update-rdap.py`: regenerates `assets/rdap-servers.txt` from IANA before a release (§4.9).

### 10.6 Running without root
kinomi is designed to run as an ordinary user. Nothing needs privileges:
it listens on an unprivileged port (default 8080), uses no raw sockets
(`ping` uses unprivileged ICMP datagram sockets, §4.7), and writes only to
its own directories.

**Default directories** (when not set in `kinomi.toml`). They depend only
on the user (`$HOME`, `$XDG_STATE_HOME`, UID), never on how kinomi was
started (if you set `$XDG_STATE_HOME`, set it for the systemd user manager
too, or set `data_dir`). The systemd service and a manual `uptime-kinomi run` of the same
user (e.g. after `systemctl --user stop uptime-kinomi` for debugging)
therefore use exactly the same directories and, from the same
`kinomi.toml`, the same port. kinomi does not read `$STATE_DIRECTORY`,
`$LOGS_DIRECTORY`, `$RUNTIME_DIRECTORY` or `$XDG_RUNTIME_DIR`.

| Purpose | Default |
|---|---|
| `data_dir` | `$XDG_STATE_HOME/uptime-kinomi` (`~/.local/state/uptime-kinomi`) |
| `log_dir` | `<data_dir>/log` (also for a configured `data_dir`) |
| `output_dir` | `/run/user/<uid>/uptime-kinomi/www` if `/run/user/<uid>` exists and belongs to the user (a tmpfs), else `<data_dir>/www` |

`/run/user/<uid>` is created by systemd-logind. With lingering
(`loginctl enable-linger`, done by `contrib/install.sh`) it exists from boot
to shutdown, with or without a login; otherwise only while the user is
logged in. The UID comes from the system (`getuid`), not from
`$XDG_RUNTIME_DIR`, so the result is the same in a service and in a login
shell. kinomi creates missing directories
with mode `0700` (`0750` for `output_dir`). `check-config` and the start
message of `run` print all directories.

- **User unit** (`contrib/systemd/user/`): sets no directories at all.
- **System unit** (`contrib/systemd/system/`): systemd creates
  `/var/lib/uptime-kinomi`, `/var/log/uptime-kinomi` and
  `/run/uptime-kinomi` (kept when the service stops,
  `RuntimeDirectoryPreserve=yes`), because the `kinomi` user cannot create
  them. The administrator MUST set the same paths (`data_dir`, `log_dir`,
  `output_dir`) in `/etc/uptime-kinomi/kinomi.toml` (see the comment in the
  unit), so a manual run as `kinomi` uses them too.

**Starting automatically without root:**
- `systemctl --user enable --now uptime-kinomi`. To keep it running while
  the user is logged out and to start it at boot, *lingering* must be enabled
  once (`loginctl enable-linger USER`, which may require an administrator, or
  is already enabled by the distribution).
- Alternative without systemd or lingering: a crontab entry
  `@reboot ~/.local/bin/uptime-kinomi run`.

**Root is discouraged:** `run` with effective UID 0 (`geteuid` through
`rustix`, no `unsafe` needed) prints a warning recommending a dedicated
user.

**Features that need a system setting** are optional and documented with
the least privilege needed: ICMP `ping` needs the kernel setting
`net.ipv4.ping_group_range` (the default with systemd and on Raspberry Pi
OS), never root or `CAP_NET_RAW`.

### 10.7 Gap detection (since 1.4)

kinomi cannot report anything while it does not run: when the Pi is off,
has lost power, or kinomi crashed or was stopped. With `[gaps]` in
`kinomi.toml` it reports such a gap once it runs again:

```toml
[gaps]
alert_after = "15m"          # required; at least "2m"
notifications = ["phone"]    # default: [defaults] notifications
```

- **Start of the gap:** at the start, before it writes anything, kinomi
  reads the last line of the newest log file (the last 8 KiB of it; a
  line cut off by a power cut is skipped, since 1.6). Its
  time is when the previous run ended; `event=STOP` there means kinomi was
  stopped (`msg=stopped`), anything else that it lost power or crashed
  (`msg="power loss or crash"`). Log lines are written every
  `flush_interval`, so after a power loss the gap appears up to that much
  longer. No log yet (first start): nothing to report.
- **End of the gap:** the start of this run, measured back from a trusted
  time over the monotonic clock. A Pi without a real-time clock starts
  with the time it saved before it went off (fake-hwclock) until NTP has
  synchronized it, so the system clock is only trusted when one of these
  holds, whichever comes first:
  1. the `[time] ntp_server` answered (§10.1): the system time corrected
     by its offset;
  2. systemd-timesyncd has synchronized the clock since the boot
     (`/run/systemd/timesync/synchronized` exists);
  3. the system has been running for 15 minutes (`/proc/uptime`) or kinomi
     for 15 minutes, or the NTP server did not answer within them.
  With `ntp_server`, kinomi waits for its answer (or for 15 minutes)
  before 2. and 3. are considered.
- **Report:** a gap of at least `alert_after` is logged as
  `event=GAP from=... until=... duration_s=N msg=...`, printed on stderr
  and sent as a `gap` notification (§5.1) to `[gaps] notifications`
  (notifiers whose `events` contain `gap`; all do by default). It is
  measured once per start. `check-config` warns if no notifier would get
  it.
- **While running:** a pause of the whole process (`event=PAUSED`, §10.1)
  of at least `alert_after` is reported the same way (`msg="system
  paused"`).
- This reports a gap after the fact. An alert while the Pi is still off
  needs a second machine: the outbound heartbeat to another kinomi (§3.3)
  or a push monitor elsewhere.
- Compatibility: new optional sections, a new notification event and new
  log events, a 1.x minor release (§16). Notifier files that list their
  `events` explicitly get `gap` messages only once it is added there.

---

## 11. Security summary
1. No `unsafe` in kinomi's code (`#![forbid(unsafe_code)]`).
2. Every byte from the network is size-limited before parsing; every parser
   of network data is fuzzed in CI (`fuzz/`): HTTP requests and routing,
   Basic Auth, push, redirect targets, DNS responses, certificates, release
   metadata, JSON responses (compared with `serde_json`), ICMP echo replies,
   RDAP answers, SNTP replies (also of `ntp` monitors), MQTT packets, SMTP replies (also
   for STARTTLS of `tcp` monitors). So are the parsers of configuration, log and state files. HTTP
   responses are parsed by ureq.
3. Nothing fetched from monitored targets is stored, displayed or forwarded,
   only kinomi's own summary. The output of `command` programs is not read
   by default; with `keep_output` it is copied unparsed into a file that is
   only offered as a download behind Basic Auth, never shown (§4.8).
4. Push endpoint: constant-time token check, rate limit, body never read,
   extra data ignored.
5. No JavaScript, strict CSP, no external resources on pages.
6. Inbound TLS by the proxy; outbound TLS verifies certificates by default
   and prefers the post-quantum hybrid key exchange X25519MLKEM768 (since
   1.7, with AWS-LC: the one C dependency, §1).
7. Secrets via files with permission warnings; bcrypt-hashed passwords.
8. Minimal, audited dependencies (`cargo-deny` for licenses/advisories in CI).
9. Runs as an unprivileged user, no capabilities required (§10.6).
   `command` monitors and notifiers only run programs that `kinomi.toml` allows, from
   paths no other user can change, without a shell, with a cleared
   environment and a hard timeout for the whole process group (§4.8).
10. Releases: checksums signed with offline minisign keys, verified by
    `self-update` before anything is replaced (§12.1, §12.2).
11. Vulnerabilities are reported privately (GitHub security advisories);
    the process and what happens if a release key is exposed are in
    `SECURITY.md`.

---

## 12. Build targets and releases

Static musl binaries, built in GitHub Actions with
[`cross`](https://github.com/cross-rs/cross), smoke-tested under QEMU, attached
to every GitHub release together with a signed checksum file (§12.1).
Asset names do not contain the version (`uptime-kinomi-armv6`), so
`https://github.com/uptime-kinomi/uptime-kinomi/releases/latest/download/<asset>`
always points to the latest release.

| Asset suffix | Rust target | For |
|---|---|---|
| `armv6` | `arm-unknown-linux-musleabihf` | Raspberry Pi 1, Zero, Zero W, CM1; also any 32-bit ARM |
| `armv7` | `armv7-unknown-linux-musleabihf` | Raspberry Pi 2/3/4/5 and Zero 2 W with 32-bit OS, Banana Pi M1/M2/M3, Orange Pi (32-bit), BeagleBone |
| `aarch64` | `aarch64-unknown-linux-musl` | Raspberry Pi 3/4/5, Zero 2 W with 64-bit OS, Banana Pi M5/M7, Orange Pi 5, Rock Pi, Odroid |
| `x86_64` | `x86_64-unknown-linux-musl` | PCs, NUCs, VMs, servers |
| `riscv64` | `riscv64gc-unknown-linux-musl` | VisionFive 2, Banana Pi BPI-F3 (best effort) |

`.deb` packages for `armhf` (built for **ARMv6**, so they also work on
Raspberry Pi OS on the Pi 1), `arm64` and `amd64` are a later goal.

Outbound TLS (HTTPS monitors, notifications, `self-update`) uses `rustls`
with AWS-LC (`aws-lc-rs`, §1: the one C library, for post-quantum key
exchange) on every target, including ARMv6; it is compiled with the C
compiler of the `cross` image and linked statically. CI's smoke test does a
real TLS handshake under QEMU (`self-update --check`).

### 12.1 Release signing

Checksums alone only protect against corrupted downloads. Whoever can replace
a binary on the release page can also replace the checksum file. Therefore
the checksum file is **signed with a key that is not stored on GitHub**, and
the matching public keys are compiled into kinomi.

- **Format:** [minisign](https://jedisct1.github.io/minisign/), twice
  (since 1.7): **Ed25519** (compatible with OpenBSD signify) and the
  post-quantum **SLH-DSA-SHA2-128s** of Minisign 2 (FIPS 205, a hash-based
  signature: its security rests only on SHA-256). Both must be valid, like
  the hybrid key exchange of TLS (§11): a quantum computer that could forge
  Ed25519 signatures cannot forge the SLH-DSA one, and an unexpected
  weakness of the newer SLH-DSA is still covered by Ed25519. Verification
  in kinomi uses the small, dependency-free `minisign-verify` crate (pure
  Rust, both algorithms).
- **Assets of every release:**

  | File | Content |
  |---|---|
  | `uptime-kinomi-<suffix>` | static binaries (§12, table above) |
  | `SHA256SUMS` | `<64 hex digits>  <file name>` per binary, sorted |
  | `SHA256SUMS.minisig` | minisign signature of `SHA256SUMS` (Ed25519) |
  | `SHA256SUMS.minisig2` | Minisign 2 signature of `SHA256SUMS` (SLH-DSA, 7856 bytes); also added to every release before 1.7, so downgrades need no exception |

- **Trusted comment:** each signature's (signed) trusted comment is exactly
  `uptime-kinomi X.Y.Z`, the same in both. This binds the checksums to a version and prevents
  rollback attacks (serving an old, validly signed release with known bugs).
- **Keys:** for each algorithm two key pairs, a primary and a backup, all
  kept **offline** by the maintainer (password-protected, backed up
  off-site). The public keys are embedded in the binary (from `keys/`) and
  in `install.sh` (a test checks that they match); for each signature, one
  by either key of its algorithm is accepted. Rotation: a release signed
  with an old key ships new public keys.

  | Key | ID | Public key |
  |---|---|---|
  | primary (Ed25519) | `16F640342DF96A16` | `RWQWavktNED2FrnDC8yLcpUPBKv4JeUoguh4zMF2wCBxwRJKVs3vRZu3` |
  | backup (Ed25519) | `6AD1615F6A7966B2` | `RWSyZnlqX2HRasxyKYKZQUmcQYpm5e9zHsDUFWTgvWDerhQj+DccOfUH` |
  | primary (SLH-DSA) | `ABAE9E51A8C235C9` | `U0zJNcKoUZ6uqwqGmSINBw/hyEE7IGoPo/K4Et3ghzK3xOQDcLY6YZUl` |
  | backup (SLH-DSA) | `A4156275153883C0` | `U0zAgzgVdWIVpMzTh25RbD2jYa03eMPJbdtNhJn+OgziMGpqImzaSnVy` |
- **Additionally**, CI attaches GitHub
  [artifact attestations](https://docs.github.com/en/actions/security-for-github-actions/using-artifact-attestations)
  (Sigstore, SLSA build provenance). They prove that a binary was built by the
  workflow from a given commit and can be checked by hand with
  `gh attestation verify uptime-kinomi-armv6 --repo uptime-kinomi/uptime-kinomi`.
  kinomi itself does not verify them (too heavy for a small binary).
- **Release process:**
  1. Pushing a tag `vX.Y.Z` triggers the release workflow: build all targets,
     run the QEMU smoke tests, create `SHA256SUMS` and attestations, and
     upload everything to a **pre-release**. Its files are publicly
     downloadable, but `self-update` ignores it: a pre-release is never
     "latest", and without its signatures it is refused even with
     `--release`.
  2. The maintainer runs `contrib/release/sign-release.sh vX.Y.Z` on their
     own machine, in a checkout of the repository with the reviewed tag
     (for `keys/` and its commit). It needs `sh`, `curl`, `minisign` 2.0 or
     newer (SLH-DSA), `cosign` (Debian package), `python3`, `git` and
     `sha256sum` (or `shasum`), and no GitHub login. It downloads the assets, verifies the
     checksums, then the attestation of every binary (fetched from GitHub's
     public API, checked by cosign): built by `release.yml` for that tag,
     from **the commit the tag has in the local checkout** (not whatever the
     tag on GitHub points to), on a GitHub-hosted runner. Only then it signs
     `SHA256SUMS` with both keys (`minisign -S -t "uptime-kinomi X.Y.Z"`)
     and checks both signatures against `keys/`.
  3. The signatures are uploaded and the release is marked as "latest": by
     the script with a fine-grained `GITHUB_TOKEN` (this repository only,
     "Contents: read and write"), or by hand in the browser.

  `sign-release.sh --add-pq vX.Y.Z` gave the releases before 1.7 their
  `SHA256SUMS.minisig2`: it signs only a `SHA256SUMS` whose Ed25519
  signature by a key in `keys/` names that version.

  So a compromised GitHub account or CI can publish a release, but not one
  that any installed kinomi accepts, and replaced binaries or a moved tag
  are noticed before signing.
- **Manual verification** (documented in the manual installation guide,
  `docs/installation/manual.rst`):
  `minisign -Vm SHA256SUMS -P <Ed25519 key from the table above>`, with
  minisign 2 also `minisign -Vm SHA256SUMS -x SHA256SUMS.minisig2 -P
  <SLH-DSA key>`, and then `sha256sum --ignore-missing -c SHA256SUMS`.
  `install.sh` checks the Ed25519 signature with minisign or OpenSSL 3,
  and the SLH-DSA one with minisign 2 or OpenSSL 3.5; a system with
  neither (e.g. Debian 12) gets a note, and the installed kinomi checks
  both for every update.

### 12.2 `self-update`

`uptime-kinomi self-update` replaces the running binary with the latest
signed release for the same platform. The uptime-kinomi binary never runs
`self-update` automatically. Regular updates come from a systemd timer
(enabled by `install.sh` and the Ansible roles unless switched off): see
[`contrib/systemd/user/`](https://github.com/uptime-kinomi/uptime-kinomi/tree/main/contrib/systemd/user/) and §12.3.

1. **Preconditions:** the binary's own directory must be writable by the
   current user (e.g. `~/.local/bin`). kinomi refuses to update binaries in
   `/usr/bin`, `/bin`, `/usr/sbin` or `/sbin` (those belong to a package
   manager) and never asks for or uses root; this also applies to `--check`.
2. **Fetch metadata:** download `SHA256SUMS` (max 16 KiB),
   `SHA256SUMS.minisig` (max 1 KiB) and `SHA256SUMS.minisig2` (max 16 KiB;
   since 1.7) from
   `releases/latest/download/` (or `releases/download/vX.Y.Z/` with
   `--release`). HTTPS only, certificate verification always on, at most 5
   redirects, all of them HTTPS, timeouts on every step.
3. **Verify:** both signatures must be valid, each for one of the embedded
   public keys of its algorithm (since 1.7; a release without
   `SHA256SUMS.minisig2` is refused). Both trusted comments must be exactly
   `uptime-kinomi X.Y.Z`, with the same version, and
   `X.Y.Z` must be newer than the running version (an older or equal version
   needs `--release X.Y.Z --allow-downgrade`). `SHA256SUMS` is parsed strictly
   (§12.1 line format, only known asset names, no duplicates; the order is
   not checked).
   From 1.0 on, a new major version is only installed with `--release`
   (§16); without it, `self-update` reports it and exits with `0`
   (`--check`: `3`).
4. **Download** the asset for the platform the binary was compiled for (max
   32 MiB) into a temporary file in the same directory, computing SHA-256
   while streaming. A mismatch deletes the file and aborts.
5. **Test run:** the new file is made executable (`0755`) and run as
   `<new> version` with a 10 s timeout. The output must start with
   `uptime-kinomi X.Y.Z (`. This catches binaries that cannot run on this
   CPU (e.g. an ARMv7 build on a Pi 1).
6. **Replace atomically:** the current binary is kept as `<name>.old`
   (e.g. `uptime-kinomi.old`; hard link, or copy), then the new one is
   renamed into place, with the mode 0755 whatever the umask, and the
   directory is synced (since 1.6). A running service keeps using the old
   program until it is restarted.
7. **Tell the user** to restart the service (e.g.
   `systemctl --user restart uptime-kinomi`); kinomi does not restart services
   itself.

Options: `--check` only reports whether a newer signed release exists (exit
code 3 if so, 0 if up to date). `--rollback` test-runs `<name>.old` and moves
it back into place (the newer binary is discarded).

### 12.3 Weekly update timer

`contrib/systemd/user/uptime-kinomi-update.timer` starts
`uptime-kinomi-update.service` (a oneshot user unit) once a week at a
random point in the week that stays the same for each machine
(`RandomizedDelaySec=1w`, `FixedRandomDelay=true`: derived from the machine
ID, systemd 247 or newer), so installations do not all update at the same
moment (`Persistent=true`: a missed run is made up after boot). Before
1.6, it ran on Mondays at 04:00 plus up to 2 h; `install.sh` and the
Ansible roles write the new timer when they run again. The service:

1. runs `self-update`; if the version did not change, it stops (exit 0);
2. runs `check-config` with the new version; if that fails, it runs
   `self-update --rollback` and fails;
3. if `uptime-kinomi.service` is running, restarts it and checks 15 s
   later that it is still active with the same main process (a crash that
   systemd restarted counts as a failure); if not, it rolls back, restarts the
   service with the previous version and fails. A stopped service stays
   stopped and starts with the new version next time.

A failed run is visible in `systemctl --user --failed`, its output in the
journal of `uptime-kinomi-update.service`. `install.sh` and the Ansible roles
enable the timer by default (`--no-auto-update`, `kinomi_auto_update: false`).

---

## 13. Roadmap

| Milestone | Content |
|---|---|
| ✅ **M0** | Repo, CI, cross builds for all targets with QEMU smoke tests, release workflow with signed checksums (§12.1), `self-update` (§12.2) as TLS proof of concept on ARMv6 (QEMU + real Pi 1), logo |
| ✅ **M1** | Config loading + `check-config`, scheduler/queue, `http` and `tcp` monitors, check log |
| ✅ **M2** | State files, replay, page rendering (public/private), built-in server, Basic Auth |
| ✅ **M3** | `push` and `dns` monitors, notifiers (webhook, ntfy, gotify, telegram) |
| ✅ **M4** | Incidents, maintenance, badges, Atom feed, status.json, `/metrics`, contrib files |
| ✅ Fuzzing | cargo-fuzz targets for every parser of network data and of config, log and state files (`fuzz/`), in CI |
| ✅ **v1.0** | Hardening, documentation, compatibility policy (§16), first stable release |
| ✅ **v1.1** | JSON checks for `http` monitors (§4.3) |
| ✅ **v1.2** | `ping` (§4.7), `command` (§4.8), TLS for `tcp` (§4.4) |
| ✅ **v1.3** | `domain` (§4.9), `tag` (§4.10) |
| ✅ **v1.4** | favicon with the page's state (§8.2), gap detection with an NTP clock check (§10.7, §10.1) |
| ✅ **v1.5** | `smtp` notifier (e-mail, §5.3), STARTTLS for `tcp` (§4.4), `ntp` (§4.11) |
| ✅ **v1.6** | `udp` (§4.12), `mqtt` (§4.13), `system` (§4.14), notifiers `command`, `matrix`, `signal` (§5.3) |
| ✅ **v1.7** | post-quantum TLS with AWS-LC (§1, §11), post-quantum release signatures with SLH-DSA (§12.1) |
| later | `.deb` packages, uptime-kuma config importer |

---

## 14. Incidents and maintenance

### 14.1 Incidents

Human-written announcements, one file per incident.

```toml
# incidents/2026-10-22-router.toml
config_version = 1
title = "Router firmware update"   # 1-200 characters
severity = "minor"            # info | minor | major
start = "2026-10-22T18:00:00+02:00"   # RFC 3339 with offset (or Z)
end = "2026-10-22T19:00:00+02:00"     # optional; open incidents omit it
pages = ["home"]              # optional; default: all pages; only shown on pages with show_incidents
text = """
The router is being updated. Internet will be unavailable for a few minutes.
"""   # optional plain text, max 4 KiB; paragraphs separated by empty lines, no Markdown/HTML
```

- Control characters in `text` other than line breaks and tabs are left
  out of the pages and the feed (XML does not allow them, §8.3);
  `check-config` warns about them (since 1.6).

- Shown on the pages above the monitors: **ongoing** (started, not ended),
  **scheduled** (start in the future) and **resolved** (ended within the
  last 7 days). An incident stays in the feed until 30 days after its end
  (§8.7).
- Incidents are pure information: they do not change monitor states.

### 14.2 Maintenance windows

```toml
# maintenance/weekly-backup.toml
config_version = 1
title = "Weekly NAS backup"        # 1-200 characters
monitors = ["nas", "nextcloud"]   # monitor IDs, or ["*"]
tags = ["backup"]                 # optional: also all monitors with these tags (monitors or tags needed)
schedule = "weekly"               # once | daily | weekly
start = "2026-10-25T03:00:00"     # local time in pages.timezone (no offset); a time that
                                  # does not exist (DST gap) moves forward, a repeated
                                  # one (DST end) is the first
duration = "2h"                   # 1m to 7d; daily at most 1d
```

- `daily` repeats at the time of `start` every day from the date of `start`,
  `weekly` on the weekday of `start`. Windows across midnight work.
- During a window the affected monitors show `MAINTENANCE`:
  - checks still run and are logged, but as `result=MAINT`, so the log shows
    what happened;
  - they count neither as up nor as down (`maint` in the totals, §7.2), and
    the heartbeat bar shows them separately;
  - no notifications are sent, and the monitor's state machine (retries,
    DOWN) is left untouched: after the window, the next check continues
    from the state before it;
  - push monitors: a missed deadline and a `status=down` push are logged as
    `MAINT` and both start the next deadline as usual (§4.6), so a push
    that stays overdue fails at the first deadline after the window. A push
    with `status=up` is a report from the client, not a check: it is
    processed as outside the window (logged `UP`, counted as `up`, may
    change the state and send `up`). This is the only exception to the
    rules above.
- Pages list the maintenance windows of their monitors that are active now
  ("now") or start within the next 7 days, each window file with its next
  occurrence only.
- `MAINTENANCE` is shown from the start to the end of a window, also before
  the first check in it. Results in a window (except `status=up` pushes)
  do not change the monitor's state, so a restart during a window continues
  from the state before it.

---

## 15. Branding
- Name: **kinomi** (木の実, Japanese for "tree fruit / nuts / berries"), a nod to
  uptime-kuma (熊, "bear") and to fruit-named SBCs.
- Logo: a blackberry as a round sticker, its drupelets as half-spheres in
  shades of purple (at the face centres of a soccer ball), with a white
  pulse line in front, on a grey screen. A nod to the fruit-named SBCs.
  `docs/logo.py` generates `docs/logo.svg` and the favicon
  `assets/favicon.svg` (no shadow, thicker pulse for 16 px).

---

## 16. Compatibility and stability

From 1.0.0 on, versions follow [semantic versioning](https://semver.org/):
a 1.x release never breaks what this section lists as stable. Versions
before 1.0 could change anything between minor versions (see the changelog).

**Stable within a major version** (minor releases only add):

- **Configuration** (`config_version = 1`): file layout (§3.1), every key,
  its meaning and its default. A configuration that `check-config` accepts
  without errors is accepted by every later 1.x release. Exception: a
  security fix may reject a dangerous value; the changelog announces it
  under "Security". New keys are optional.
- **Command line** (§10.4): commands, options and exit codes.
- **URLs** of the built-in server and of the generated files (§8.3, §9.2):
  pages, `status.json`, `feed.atom`, badges, `/push/{token}`, `/healthz`,
  `/metrics`, `/private/_output/{monitor}.txt` (§4.8).
- **Push requests** (§4.6): methods, `status=up|down`, response codes.
- **`status.json`** `schema = 1` (§8.6): fields are only added.
- **`/metrics`** (§9.5): metric names and labels are only added.
- **Data directory:** a release reads the log (§7.1) and the state files
  (§7.2) of every earlier release from 0.2.0 on (`tests/compat.rs`). Log
  lines may get new keys and new events; readers SHOULD ignore what they do
  not know. An older release is not guaranteed to read newer state files;
  it then rebuilds them from the log (§7.2).

**Not stable** (may change in any release):

- the HTML and CSS of the pages (a `custom.css` may need adjusting), the
  wording of `msg` values, notifications, the Atom feed and error messages,
  and the output of `check-config`;
- the minimum supported Rust version (it only matters when building from
  source).

**Breaking changes** need a new major version (or a new `config_version`,
which that major version reads next to the old one). A key that is going
to be removed is deprecated first: `check-config` warns about it during at
least one minor release before the major release that removes it. A
release target (§12) is only dropped in a major release.

**Updates:** from 1.0 on, `self-update` without `--release` (and so the
weekly update timer, §12.3) never installs a new major version; it says
that one is available and keeps the installed version. The new major
version is installed with `self-update --release X.Y.Z` after reading the
changelog.
