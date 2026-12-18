//! `command` monitor: run a local program and use its exit code, following
//! the Nagios plugin convention (SPEC.md §4.8). How programs are allowed
//! and run is in `src/program.rs`. The output is not read unless
//! `keep_output` is set; then it is copied unparsed into a file that is
//! only offered as a download.

use std::fs::{self, DirBuilder, File};
use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use rustix::pipe::PipeFlags;
use serde::Deserialize;

use super::{Check, CheckResult, Context};
use crate::clock;
use crate::config::FileProblems;
use crate::program::{self, POLL, Program};
use crate::storage::statefile::{Durability, write_atomic};

/// How long the end of the output may take after the program ended.
const OUTPUT_GRACE: Duration = Duration::from_secs(1);
/// Below `output_dir`; not a valid page ID, so never a page.
pub const OUTPUT_DIR: &str = "private/_output";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandFile {
    program: PathBuf,
    #[serde(default)]
    args: Vec<String>,
    keep_output: Option<bool>,
}

pub struct CommandCheck {
    program: Program,
    timeout: Duration,
    output: Option<Output>,
}

/// `keep_output = true`: where the output of the last run goes.
struct Output {
    file: PathBuf,
    max_bytes: u64,
}

pub fn build(
    id: &str,
    file: CommandFile,
    timeout: Duration,
    ctx: &Context,
    p: &mut FileProblems,
) -> Option<CommandCheck> {
    let program = program::build(
        "command monitors",
        &file.program,
        file.args,
        ctx.commands,
        ctx.config_dir,
        p,
    )?;
    let output = file.keep_output.unwrap_or(false).then(|| Output {
        file: ctx
            .output_dir
            .unwrap_or(Path::new("/nonexistent"))
            .join(OUTPUT_DIR)
            .join(format!("{id}.txt")),
        max_bytes: ctx.commands.map_or(65536, |c| c.output_max_bytes),
    });
    Some(CommandCheck {
        program,
        timeout,
        output,
    })
}

impl Check for CommandCheck {
    fn check(&self) -> CheckResult {
        let start = Instant::now();
        let mut command = self.program.command();
        let reader = match &self.output {
            None => None,
            Some(output) => match pipe_into(&mut command, output.max_bytes) {
                Some(reader) => Some(reader),
                None => return CheckResult::fail(Some(start.elapsed()), "cannot start program"),
            },
        };
        let spawned = program::spawn(&mut command);
        // Command holds the write end of the pipe: closing it lets the
        // reader see the end of the output once the program is done.
        drop(command);
        let child = match spawned {
            Ok(child) => child,
            Err(_) => return CheckResult::fail(Some(start.elapsed()), "cannot start program"),
        };
        let finished = program::wait(child, self.timeout);
        let elapsed = start.elapsed();
        let result = match finished {
            None => CheckResult::fail(Some(elapsed), "timeout"),
            Some(status) => match (status.code(), status.signal()) {
                (Some(0), _) => CheckResult::up(elapsed, "exit 0"),
                (Some(1), _) => CheckResult::warn(elapsed, "exit 1 (warning)"),
                (Some(2), _) => CheckResult::fail(Some(elapsed), "exit 2 (critical)"),
                (Some(3), _) => CheckResult::fail(Some(elapsed), "exit 3 (unknown)"),
                (Some(code), _) => CheckResult::fail(Some(elapsed), format!("exit {code}")),
                (None, Some(signal)) => {
                    CheckResult::fail(Some(elapsed), format!("killed by signal {signal}"))
                }
                (None, None) => CheckResult::fail(Some(elapsed), "cannot start program"),
            },
        };
        if let (Some(output), Some((reader, stop))) = (&self.output, reader) {
            // The process group is gone, so the pipe is closed and the
            // reader ends. A process that left the group (setsid) could
            // keep it open: after a short grace the reader stops anyway,
            // and what arrived so far is saved.
            let grace = Instant::now();
            while !reader.is_finished() && grace.elapsed() < OUTPUT_GRACE {
                thread::sleep(POLL);
            }
            stop.store(true, Ordering::Relaxed);
            let (bytes, truncated) = reader.join().unwrap_or_default();
            save_output(output, bytes, truncated, &result, elapsed);
        }
        result
    }

    fn target(&self) -> String {
        self.program.name.display().to_string()
    }

    fn output_file(&self) -> Option<&Path> {
        self.output.as_ref().map(|o| o.file.as_path())
    }
}

/// stdout and stderr of `command` into one pipe, read by a thread that
/// keeps at most `max` bytes and discards the rest (so the program never
/// blocks on a full pipe). The thread ends at the end of the output or
/// when the returned flag is set. It returns the output and whether it
/// was cut.
fn pipe_into(command: &mut Command, max: u64) -> Option<(Reader, Arc<AtomicBool>)> {
    // CLOEXEC: programs of other monitors, started meanwhile, must not
    // inherit either end. std's dup2 onto stdout/stderr clears it there.
    let (read, write) = rustix::pipe::pipe_with(PipeFlags::CLOEXEC).ok()?;
    let write2 = write.try_clone().ok()?;
    // Non-blocking, so the reader can notice the stop flag.
    rustix::io::ioctl_fionbio(&read, true).ok()?;
    command
        .stdout(Stdio::from(write))
        .stderr(Stdio::from(write2));
    let mut read = File::from(read);
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let reader = thread::Builder::new()
        .name("command-output".into())
        .spawn(move || {
            let mut kept = Vec::new();
            let mut truncated = false;
            let mut buf = [0u8; 8192];
            loop {
                match read.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let room = usize::try_from(max)
                            .unwrap_or(usize::MAX)
                            .saturating_sub(kept.len());
                        kept.extend_from_slice(&buf[..n.min(room)]);
                        truncated |= n > room;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if stopped.load(Ordering::Relaxed) {
                            break;
                        }
                        thread::sleep(POLL);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            (kept, truncated)
        })
        .ok()?;
    Some((reader, stop))
}

type Reader = thread::JoinHandle<(Vec<u8>, bool)>;

fn save_output(
    output: &Output,
    mut bytes: Vec<u8>,
    truncated: bool,
    result: &CheckResult,
    elapsed: Duration,
) {
    let now = clock::format_rfc3339(SystemTime::now());
    if !bytes.is_empty() && !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    if truncated {
        bytes.extend_from_slice(
            format!("# truncated after {} bytes\n", output.max_bytes).as_bytes(),
        );
    }
    bytes.extend_from_slice(
        format!(
            "# uptime-kinomi: {} after {:.1} s, {now}\n",
            result.msg,
            elapsed.as_secs_f64()
        )
        .as_bytes(),
    );
    if let Some(dir) = output.file.parent() {
        let _ = DirBuilder::new().recursive(true).mode(0o750).create(dir);
    }
    let _ = write_atomic(&output.file, &bytes, 0o640, Durability::Regenerated);
}

/// Remove kept output files of monitors that no longer keep their output
/// (`keep`: their file names).
pub fn remove_stale_outputs(output_dir: &Path, keep: &[&Path]) {
    let Ok(entries) = fs::read_dir(output_dir.join(OUTPUT_DIR)) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let ours = path.extension().is_some_and(|e| e == "txt")
            && entry.file_type().is_ok_and(|t| t.is_file());
        if ours && !keep.contains(&path.as_path()) {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitors::Status;
    use crate::paths;
    use crate::testutil::TestDir;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn run(script: &str, timeout_ms: u64, output: Option<&Path>) -> CheckResult {
        CommandCheck {
            program: Program {
                program: "/bin/sh".into(),
                name: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                home: None,
            },
            timeout: Duration::from_millis(timeout_ms),
            output: output.map(|f| Output {
                file: f.to_path_buf(),
                max_bytes: 1024,
            }),
        }
        .check()
    }

    #[test]
    fn exit_codes() {
        for (script, status, msg) in [
            ("exit 0", Status::Up, "exit 0"),
            ("exit 1", Status::Warn, "exit 1 (warning)"),
            ("exit 2", Status::Fail, "exit 2 (critical)"),
            ("exit 3", Status::Fail, "exit 3 (unknown)"),
            ("exit 42", Status::Fail, "exit 42"),
            ("kill -SEGV $$", Status::Fail, "killed by signal 11"),
        ] {
            let result = run(script, 5000, None);
            assert_eq!(
                (result.status, result.msg.as_str()),
                (status, msg),
                "{script}"
            );
        }
    }

    #[test]
    fn program_keeps_the_name_it_was_called_by() {
        let dir = TestDir::new("command-arg0");
        let out = dir.path().join("arg0.txt");
        let check = CommandCheck {
            program: Program {
                program: "/bin/sh".into(),
                name: "/opt/checks/check_x".into(),
                args: vec![
                    "-c".into(),
                    "tr '\\0' '\\n' < /proc/$$/cmdline | head -n 1".into(),
                ],
                home: None,
            },
            timeout: Duration::from_secs(5),
            output: Some(Output {
                file: out.clone(),
                max_bytes: 1024,
            }),
        };
        assert_eq!(check.check().msg, "exit 0");
        let text = fs::read_to_string(&out).unwrap();
        assert!(text.starts_with("/opt/checks/check_x\n"), "{text}");
    }

    #[test]
    fn environment_is_cleared() {
        let result = run(
            "[ \"$PATH\" = /usr/local/bin:/usr/bin:/bin ] && [ \"$LC_ALL\" = C ] \
             && [ -z \"$CARGO\" ] && [ \"$(pwd)\" = / ]",
            5000,
            None,
        );
        assert_eq!(result.msg, "exit 0");
    }

    #[test]
    fn timeout_kills_the_whole_group() {
        let dir = TestDir::new("command-timeout");
        let marker = dir.path().join("survived");
        let start = Instant::now();
        // A child in the background that would write the marker later.
        let script = format!("(sleep 1; touch {}) & sleep 30", marker.display());
        let result = run(&script, 300, None);
        assert_eq!(
            (result.status, result.msg.as_str()),
            (Status::Fail, "timeout")
        );
        assert!(start.elapsed() < Duration::from_secs(2));
        thread::sleep(Duration::from_millis(1200));
        assert!(!marker.exists(), "a child of the program survived");
    }

    #[test]
    fn leftover_children_are_killed_after_exit() {
        let dir = TestDir::new("command-leftover");
        let marker = dir.path().join("survived");
        let out = dir.path().join("out.txt");
        // The background child keeps the output pipe open; the check must
        // still end when the program does.
        let script = format!("(sleep 1; touch {}) & exit 0", marker.display());
        let start = Instant::now();
        let result = run(&script, 5000, Some(&out));
        assert_eq!(result.msg, "exit 0");
        assert!(start.elapsed() < Duration::from_millis(900));
        thread::sleep(Duration::from_millis(1200));
        assert!(!marker.exists());
    }

    #[test]
    fn no_descriptors_are_inherited() {
        use std::os::fd::AsRawFd;
        let dir = TestDir::new("command-fds");
        let out = dir.path().join("fds.txt");
        // A ping socket and another check's pipe open meanwhile must not
        // reach the program, nor this check's own pipe (ours: every fd
        // above 2 that the program sees and the test process did not get
        // from its own parent, e.g. a CI runner).
        let socket = crate::monitors::ping::tests_open_socket();
        let (r, w) = rustix::pipe::pipe_with(PipeFlags::CLOEXEC).unwrap();
        let inherited = |pid: &str| -> Vec<String> {
            fs::read_dir(format!("/proc/{pid}/fd"))
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        };
        let before = inherited("self");
        run("ls /proc/$$/fd", 5000, Some(&out));
        let text = fs::read_to_string(&out).unwrap();
        let mut ours: Vec<i32> = vec![r.as_raw_fd(), w.as_raw_fd()];
        ours.extend(socket.as_ref().map(|s| s.as_raw_fd()));
        let leaked: Vec<&str> = text
            .lines()
            .filter(|l| !l.starts_with('#') && !["0", "1", "2"].contains(l))
            .filter(|l| {
                // The test process's own non-kinomi fds may be inherited;
                // kinomi's (opened after `before`, or listed in `ours`) not.
                !before.iter().any(|b| b == l) || ours.iter().any(|o| o.to_string() == *l)
            })
            .collect();
        assert!(leaked.is_empty(), "{text}");
    }

    #[test]
    fn output_held_open_by_an_escaped_process_does_not_block() {
        let dir = TestDir::new("command-setsid");
        let out = dir.path().join("out.txt");
        let start = Instant::now();
        let result = run("echo before; setsid sleep 3 & exit 0", 5000, Some(&out));
        assert_eq!(result.msg, "exit 0");
        assert!(
            start.elapsed() < Duration::from_millis(2000),
            "{:?}",
            start.elapsed()
        );
        let text = fs::read_to_string(&out).unwrap();
        assert!(
            text.starts_with("before\n# uptime-kinomi: exit 0"),
            "{text}"
        );
    }

    #[test]
    fn output_is_kept_only_on_request() {
        let dir = TestDir::new("command-output");
        let out = dir.path().join(OUTPUT_DIR).join("disk.txt");
        let result = run("echo out; echo err >&2; exit 2", 5000, Some(&out));
        assert_eq!(result.msg, "exit 2 (critical)");
        let text = fs::read_to_string(&out).unwrap();
        assert!(
            text.starts_with("out\nerr\n# uptime-kinomi: exit 2 (critical) after "),
            "{text}"
        );
        assert_eq!(fs::metadata(&out).unwrap().mode() & 0o777, 0o640);
        // The message never contains the output.
        assert!(!result.msg.contains("out"));

        // Over the limit: cut, and the program is not blocked.
        run(
            "head -c 200000 /dev/zero | tr '\\0' x; exit 0",
            5000,
            Some(&out),
        );
        let text = fs::read_to_string(&out).unwrap();
        assert!(
            text.contains("\n# truncated after 1024 bytes\n# uptime-kinomi: exit 0"),
            "{text}"
        );
        assert!(text.len() < 1200);

        remove_stale_outputs(dir.path(), &[]);
        assert!(!out.exists());
    }

    /// Problems of a config directory with `commands` in kinomi.toml and
    /// one command monitor with `table`.
    fn config_problems(commands: &str, table: &str) -> Vec<String> {
        let dir = TestDir::new("command-config");
        let data = dir.path().join("data");
        dir.write(
            "kinomi.toml",
            &format!(
                "config_version = 1\n[storage]\ndata_dir = \"{}\"\n{commands}",
                data.display()
            ),
        );
        dir.write(
            "monitors/check.toml",
            &format!("config_version = 1\ntype = \"command\"\nname = \"x\"\n[command]\n{table}"),
        );
        let env = |key: &str| (key == "HOME").then(|| std::ffi::OsString::from("/home/u"));
        let (_, problems) = crate::config::load(dir.path(), &env, None);
        problems
            .all()
            .filter(|p| p.severity == crate::config::Severity::Error)
            .map(|p| p.to_string())
            .collect()
    }

    #[test]
    fn only_allowed_programs_run() {
        if paths::running_as_root() {
            return; // every command monitor is an error then
        }
        let allow_true = "[commands]\nallow = [\"/bin/true\"]\n";
        assert_eq!(
            config_problems(allow_true, "program = \"/bin/true\"\nargs = [\"-x\"]"),
            Vec::<String>::new()
        );
        for (commands, table, error) in [
            ("", "program = \"/bin/true\"", "need [commands] allow"),
            (allow_true, "program = \"/bin/false\"", "is not allowed"),
            (allow_true, "program = \"/nonexistent/x\"", "does not exist"),
            (
                "[commands]\nallow = [\"/usr/bin/\"]\n",
                "program = \"/bin/true\"",
                "contains shells",
            ),
            (
                "[commands]\nallow = [\"/bin/\"]\n",
                "program = \"/bin/true\"",
                "contains shells",
            ),
            (
                "[commands]\nallow = [\"/nonexistent/\"]\n",
                "program = \"/bin/true\"",
                "does not exist",
            ),
            (
                "[commands]\nallow = [\"/bin/true\"]\noutput_max_bytes = 10\n",
                "program = \"/bin/true\"",
                "output_max_bytes",
            ),
            (
                allow_true,
                &format!(
                    "program = \"/bin/true\"\nargs = [{}]",
                    vec!["\"a\""; 33].join(",")
                ),
                "at most 32",
            ),
        ] {
            let errors = config_problems(commands, table);
            assert!(
                errors.iter().any(|e| e.contains(error)),
                "{table}: {errors:?}"
            );
        }
        // A symlink in an allowed directory to a program outside it.
        let dir = TestDir::new("command-symlink");
        std::os::unix::fs::symlink("/bin/sh", dir.path().join("check_x")).unwrap();
        let errors = config_problems(
            &format!("[commands]\nallow = [\"{}/\"]\n", dir.path().display()),
            &format!("program = \"{}/check_x\"", dir.path().display()),
        );
        assert!(
            errors.iter().any(|e| e.contains("is not allowed")),
            "{errors:?}"
        );
        for program in ["/bin/../bin/true", "/usr/bin/../../bin/true"] {
            let errors = config_problems(allow_true, &format!("program = \"{program}\""));
            assert!(
                errors.iter().any(|e| e.contains("must not contain ..")),
                "{errors:?}"
            );
        }
        // A script in a directory others can write to (the test dir is
        // below /tmp, which everyone can write to).
        let dir = TestDir::new("command-script");
        let script = dir.write("check.sh", "#!/bin/sh\nexit 0\n");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let errors = config_problems(
            &format!("[commands]\nallow = [\"{}/\"]\n", dir.path().display()),
            &format!("program = \"{}\"", script.display()),
        );
        if program::writable_by_others(dir.path()).is_some() {
            assert!(
                errors
                    .iter()
                    .any(|e| e.contains("can be changed by other users")),
                "{errors:?}"
            );
        }
    }
}
