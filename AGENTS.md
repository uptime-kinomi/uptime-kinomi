# AGENTS.md

Guidance for AI coding agents and human contributors working on
uptime-kinomi. The specification is [SPEC.md](SPEC.md). If code and spec
disagree, the spec wins until it is explicitly changed in the same PR.

## Project invariants (never break these)

1. **No `unsafe`.** `#![forbid(unsafe_code)]` in the crate root. Do not work
   around it.
2. **No JavaScript in generated output.** Pages are HTML5 + CSS only. No
   `<script>`, no `on*=` attributes, no `javascript:` URLs.
3. **Raspberry Pi 1 is a first-class target.** Every change must build for
   `arm-unknown-linux-musleabihf` and stay within the resource targets in
   SPEC.md §1. No async runtime. Use blocking I/O on a small thread pool.
4. **Untrusted input is bounded before it is parsed.** Every network read has
   a byte limit and a timeout. Every parser of network data has a fuzz target.
5. **Never reflect fetched content.** Data received from a monitored target or
   a push request is never written to logs, pages or notifications. Only
   kinomi's own summary is (`"HTTP 503"`, `"timeout"`, `"keyword missing"`).
   The one exception is opt-in and download-only: `keep_output` of `command`
   monitors (SPEC.md §4.8), served as an attachment behind Basic Auth.
6. **Strict configuration.** `#[serde(deny_unknown_fields)]` on every config
   struct. New options need a default, documentation in SPEC.md, and a
   `check-config` validation.
7. **Escape all output.** Every user-provided string goes through the HTML/XML
   escaping helper. Never build HTML by concatenating unescaped strings.
8. **Storage is human-readable.** Logs are logfmt with a UTC timestamp first.
   State files are TOML and can always be rebuilt from logs.
9. **No root required.** kinomi must install, configure and run as an ordinary
   user (SPEC.md §10.6). No hard-coded absolute paths: use the config-dir
   resolution (§3.1) and default directories (§10.6). Every example, test and
   doc must work without `sudo`. A feature that needs privileges must be optional.
10. **Compatibility.** Configuration keys, CLI, URLs, `status.json`,
   `/metrics` and the data files follow SPEC.md §16: since 1.0, only
   additions within a major version. Removing or renaming anything there
   needs a deprecation warning first and a new major version.

## Source layout

```
src/
├── main.rs                CLI dispatch (run, check-config, rebuild-state, gen-token, hash-password, self-update, version)
├── lib.rs                 the modules below (a library, so that fuzz/ can link against it)
├── fuzzing.rs             entry points of the fuzz targets (see fuzz/README.md)
├── health.rs              liveness of dispatcher and event loop for /healthz
├── testutil.rs            temporary directories for tests
├── run.rs                 the service: event loop, notifications, push deadlines, tag summaries, maintenance; rebuild-state
├── config/                loading + validation of all TOML files
│   ├── mod.rs             directory walk, problems, cross-file checks
│   ├── global.rs          kinomi.toml
│   ├── pages.rs           pages/*.toml
│   ├── incidents.rs       incidents/*.toml
│   ├── maintenance.rs     maintenance/*.toml (+ window computation)
│   ├── duration.rs        "30s" / "5m" parsing
│   └── secret.rs          inline vs *_file secrets, permission checks
├── paths.rs               config-dir resolution, default directories (XDG, /run/user/<uid>)
├── monitors/              one file per type: http.rs, tcp.rs, udp.rs, mqtt.rs, ping.rs, dns.rs, push.rs, command.rs, domain.rs, tag.rs, ntp.rs, system.rs (+ tls.rs for certificates, starttls.rs for tcp's STARTTLS, json.rs for JSON checks and RDAP answers)
├── notifiers/             one file per type: webhook.rs, ntfy.rs, gotify.rs, telegram.rs, smtp.rs, matrix.rs, signal.rs, command.rs (+ a queue and thread per notifier in mod.rs)
├── program.rs             allowed programs of command monitors and notifiers: [commands] allow, ownership checks, cleared environment, process groups
├── scheduler.rs           time grid, bounded queue, workers, round-robin under overload, pause detection
├── state.rs               state machine (UP/WARN/PENDING/DOWN/MAINTENANCE)
├── history.rs             heartbeat bar, hourly/daily totals, state changes
├── storage/
│   ├── log.rs             buffered logfmt writer, retention
│   ├── replay.rs          logfmt parser, replay into histories
│   └── statefile.rs       per-monitor TOML state
├── render/
│   ├── mod.rs             renderer thread, site, change detection, atomic writes
│   ├── html.rs            pages and the escaping helper `esc` (the only way to emit text)
│   ├── json.rs            status.json
│   ├── feed.rs            Atom feed
│   ├── badge.rs           SVG badges
│   └── metrics.rs         /metrics
├── server/
│   ├── mod.rs             accept loop, limits, routing
│   ├── auth.rs            htpasswd (bcrypt) + verification cache
│   └── push.rs            push endpoint
├── heartbeat.rs           outbound heartbeat
├── gap.rs                 gap detection: end of the previous run, trusted clock, gap length
├── ntp.rs                 SNTP client: offset of the system clock ([time] ntp_server, ntp monitors)
├── clock.rs               UTC formatting, clock plausibility, jump detection
├── encoding.rs            base64 variants, JSON strings, percent-encoding, constant-time comparison
└── update.rs              self-update: signed checksums, download, test run, atomic replace
assets/kinomi.css          default style sheet (embedded with include_str!)
assets/favicon.svg         favicon (embedded; generated by docs/logo.py)
assets/rdap-servers.txt    RDAP servers by top-level domain (embedded; generated by contrib/release/update-rdap.py)
build.rs                   build target name for self-update
contrib/                   install.sh, example config, systemd units, nginx/apache, ansible roles, release tools
docs/                      user documentation (Sphinx, Read the Docs), its tested examples, logo and generator
fuzz/                      cargo-fuzz targets and seed corpus
ci/                        QEMU smoke test of the release binaries
keys/                      the public release keys: two Ed25519 (minisign), two post-quantum SLH-DSA (minisign 2)
tests/                     integration tests: documented configurations, upgrades from old releases
testdata/                  generated test vectors and old releases' data (with their generator scripts)
```

## How to add a monitor type

1. Create `src/monitors/<type>.rs` (see `tcp.rs` for a small example) with:
   - a file struct `<Type>File` for the `[<type>]` table (`Deserialize`,
     `deny_unknown_fields`),
   - `pub fn build(file, timeout, ..., p: &mut FileProblems) -> Option<<Type>Check>`
     that validates everything and reports problems via `p.error(...)`,
   - an implementation of the `Check` trait:
     ```rust
     pub trait Check: Send + Sync {
         /// One check. Must return within the monitor's timeout and never panic.
         /// `CheckResult::msg` is kinomi's own summary, never received data.
         fn check(&self) -> CheckResult;
         /// Target for private pages, e.g. the URL.
         fn target(&self) -> String;
         /// Only `command` with `keep_output`: the kept output file.
         fn output_file(&self) -> Option<&Path> { None }
     }
     ```
   - unit tests in the same file, against local `TcpListener` servers.
2. In `src/monitors/mod.rs`: `pub mod <type>;`, a variant to `Kind` and its
   `Kind::name` arm, an `Option<<Type>File>` field to `MonitorFile`, the
   field in the "which table is present" list, a field in the `Tables`
   struct (and its line where `parse` fills it), and an arm in
   `build_check`. The compiler points to most places you missed.
3. Document the type in SPEC.md §4 and in a page in `docs/monitors/`, with
   its examples as files in `docs/examples/catalog/monitors/` (checked by
   `cargo test`).
4. If it parses network data: add an entry point to `src/fuzzing.rs` and a
   target in `fuzz/` (see fuzz/README.md).

Adding a notifier works the same way in `src/notifiers/`.

## Dependency policy

Every new dependency needs a justification in the PR description: why it's
needed, its size, its transitive dependencies, its `unsafe` usage, and whether
it builds for ARMv6 musl. Prefer the standard library. Disable default
features. Dependencies must be pure Rust, with one documented exception:
AWS-LC for cryptography (SPEC.md §1). A dependency that compiles or links
other C code needs a change of that section first.

Dependencies in use:

| Crate | Purpose |
|---|---|
| `serde`, `toml` ✅ | configuration (parsing only) and state files (written by hand) |
| `ureq` with `rustls` (aws-lc-rs provider) and `webpki-roots` ✅ | outbound HTTP(S): http monitor, notifications, heartbeat, self-update; bundled Mozilla CA roots |
| `rustls` ✅ | direct use, driven by hand with a deadline per read/write (`monitors/tls.rs`): the certificate expiry handshake, TLS of `tcp` and `mqtt` monitors and of the `smtp` notifier, TLS error classification |
| `aws-lc-rs` ✅ | **the one C dependency** (AWS-LC, built by `aws-lc-sys`): provider of rustls for post-quantum key exchange (X25519MLKEM768), and SHA-256 and random numbers; see SPEC.md §1 for why this exception exists. Do not add a second crypto library (e.g. `ring`) |
| `httparse` ✅ | inbound HTTP request parsing |
| `jiff` ✅ | time zones from the system tz database |
| `bcrypt` ✅ | bcrypt core for htpasswd (without `alloc`; the htpasswd format is ours) |
| `minisign-verify` ✅ | release signature check in `self-update` (no dependencies) |
| `signal-hook` ✅ | SIGTERM/SIGINT for clean shutdown |
| `rustix` ✅ | safe system calls std lacks: ICMP datagram sockets (`ping`), process-group kill and pipes (`command` monitors and notifiers), `statvfs` (`system`), the user's UID; raw Linux syscalls, no libc (adds `linux-raw-sys`, `bitflags`) |

Done in-house instead of with a crate (small, tested, no extra
dependencies): base64 variants, JSON writing for notifications, the SMTP
client of the e-mail notifier, the MQTT client of `mqtt` monitors, the DNS
client, the SNTP client, X.509 `notAfter` reading, UTC date conversion, the JSON parser of
the http monitor's JSON checks and of RDAP answers (`monitors/json.rs`,
fuzzed against `serde_json`).

Not allowed: async runtimes (`tokio`, `async-std`), template engines, web
frameworks, logging frameworks with heavy dependency trees, anything requiring
a C toolchain at build time except where unavoidable for TLS on ARMv6.

## Commands

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cross build --release --target arm-unknown-linux-musleabihf
CC_x86_64_unknown_linux_musl=gcc cargo build --release --target x86_64-unknown-linux-musl   # quick local static build
python3 testdata/update/generate.py   # regenerate self-update test vectors (TEST keys only)
testdata/compat/generate.sh <binary>  # data files of a release for the upgrade test (needs python3, openssl, curl)
cargo deny check
sphinx-build -W --keep-going docs docs/_build/html   # after: pip install -r docs/requirements.txt
cargo +nightly fuzz run <target> fuzz/corpus/<target> fuzz/seeds/<target>   # see fuzz/README.md
```

CI runs fmt, clippy, the tests, an MSRV check and cargo-deny for every push
to main and every PR, builds all five release targets with `cross`, and
smoke-tests every binary (x86_64 natively, the others under QEMU):
`check-config` on `contrib/examples/config/`, a short `run`, and a TLS
handshake (`self-update --check`). Every target is fuzzed for a minute on
changes of the code and for 30 minutes weekly (`.github/workflows/fuzz.yml`).

## Code style

- Small functions, plain structs, few traits. Readability over cleverness. A
  new contributor should understand a monitor file without reading the rest.
- Errors: one `Error` enum per module with `Display`. No `unwrap()`/`expect()`
  outside tests and provably infallible spots (comment why).
- No panics on any input from network or config. Return errors.
- Comments explain *why*, not *what*.
- Every user-visible behaviour change updates SPEC.md and, if relevant,
  README.md, the documentation in `docs/` and CHANGELOG.md. Configuration
  examples in the documentation are files in `docs/examples/` (included
  with `literalinclude`), so `cargo test` checks them.

## Testing

- Unit tests next to the code; network code is tested against local
  `TcpListener`/`UdpSocket` servers (no internet access in tests).
- Rendering: every generated page must contain no `<script`, and a test with
  hostile monitor names checks the escaping (`render/html.rs`).
- Scheduler: simulated overload (more due checks than workers) verifies fair
  round-robin and that runs plus skips add up to the elapsed intervals
  (`scheduler.rs`).
- Fuzzing: `cargo test` runs the seed corpus through every fuzz target on
  stable; add a crashing input to `fuzz/seeds/<target>/` with its fix.
- Upgrades: `tests/compat.rs` reads the log and state files that every
  release since 0.2.0 wrote (`testdata/compat/<version>/`). After a release,
  add its files with `testdata/compat/generate.sh <release binary>`. Never
  edit the files there by hand: they are what users have on disk. To cover
  more kinds of lines, regenerate them all with `generate.sh` and the
  released binaries (as for 1.6).
- Code fixes come with a test that fails without the fix.

## Maintenance

kinomi bundles its dependencies and the Mozilla root certificates
(`webpki-roots`) into the binary, so installations only get their updates
through a release.

- **Weekly, automatic:** CI runs on a schedule (cargo-deny advisories,
  clippy on the latest stable Rust, all tests), and so does fuzzing. A failed
  scheduled run is a task: fix it on `main`. GitHub disables scheduled
  workflows after 60 days without commits; re-enable them in the Actions tab.
- **Monthly:** merge Dependabot's PRs (Cargo, `fuzz/`, Actions pins) once
  CI passes. A new dependency or a new major version of one follows the
  dependency policy above.
- **Security advisory for a dependency:** if kinomi uses the affected code,
  make a patch release right away (SECURITY.md); otherwise update with the
  next release. An advisory that does not apply can be ignored in
  `deny.toml` with the reason, never without one.
- **Every ~3 months:** a patch release, even without features, so that
  dependencies and root certificates on installations stay current:
  `cargo update` (and in `fuzz/`), `python3 -I contrib/release/update-rdap.py`
  (the RDAP server list), all checks of "Commands", a consistency
  check of SPEC.md, README.md and `docs/` against the code, CHANGELOG,
  version bump, tag `vX.Y.Z`; the maintainer signs it
  (`contrib/release/sign-release.sh`). Then add its compat data
  (Testing).
- **MSRV:** raise `rust-version` when a dependency update needs it, in a
  minor release, with a CHANGELOG note (not stable, SPEC.md §16).
- **Yearly, or with a new Debian / Raspberry Pi OS release:** check that all
  release targets are still Rust tier 2, run a release on a real Pi 1,
  and test `install.sh` and the Ansible roles on the new OS.
