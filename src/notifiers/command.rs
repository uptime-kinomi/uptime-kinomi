//! `command` notifier: run a local program for each message (SPEC.md
//! §5.3), allowed and run like a `command` monitor (`src/program.rs`). The
//! message goes into environment variables, never into arguments; the
//! program's output is not read.

use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;

use super::{Context, Failure, Message, Target};
use crate::config::FileProblems;
use crate::config::duration::Dur;
use crate::program::{self, Program};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandFile {
    program: PathBuf,
    #[serde(default)]
    args: Vec<String>,
    timeout: Option<Dur>,
}

pub struct CommandNotifier {
    program: Program,
    timeout: Duration,
}

pub fn build(file: CommandFile, ctx: &Context, p: &mut FileProblems) -> Option<CommandNotifier> {
    let timeout = file.timeout.map_or(DEFAULT_TIMEOUT, |t| t.0);
    if timeout < Duration::from_secs(1) || timeout > MAX_TIMEOUT {
        p.error("command.timeout must be between 1s and 60s");
    }
    let program = program::build(
        "command notifiers",
        &file.program,
        file.args,
        ctx.commands,
        ctx.config_dir,
        p,
    )?;
    Some(CommandNotifier { program, timeout })
}

/// The environment variables that carry `m` (the fields of the webhook's
/// JSON, §5.3, plus title and text).
pub fn variables(m: &Message) -> Vec<(&'static str, String)> {
    let mut vars = vec![("KINOMI_EVENT", m.kind.name().to_string())];
    // Not for "gap": it is about kinomi, not a monitor.
    if !m.monitor_id.is_empty() {
        vars.push(("KINOMI_MONITOR", m.monitor_id.clone()));
    }
    vars.extend([
        ("KINOMI_NAME", m.monitor_name.clone()),
        ("KINOMI_DETAIL", m.detail.clone()),
        ("KINOMI_TIME", m.utc_time()),
    ]);
    if let Some(d) = m.down_for {
        vars.push(("KINOMI_DOWN_FOR_S", d.to_string()));
    }
    vars.extend([("KINOMI_TITLE", m.title()), ("KINOMI_TEXT", m.text())]);
    vars
}

impl Target for CommandNotifier {
    fn send(&self, _agent: &ureq::Agent, m: &Message) -> Result<(), Failure> {
        let mut command = self.program.command();
        command.envs(variables(m));
        let child = program::spawn(&mut command).map_err(|_| "cannot start program")?;
        drop(command);
        match program::wait(child, self.timeout) {
            None => Err("timeout".into()),
            Some(status) => match (status.code(), status.signal()) {
                (Some(0), _) => Ok(()),
                (Some(code), _) => Err(format!("exit {code}").into()),
                (None, Some(signal)) => Err(format!("killed by signal {signal}").into()),
                (None, None) => Err("cannot start program".into()),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notifiers::Kind;
    use crate::notifiers::tests::{agent, message};
    use crate::testutil::TestDir;
    use std::fs;
    use std::time::Instant;

    fn notifier(script: &str, timeout: Duration) -> CommandNotifier {
        CommandNotifier {
            program: Program {
                program: "/bin/sh".into(),
                name: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                home: None,
            },
            timeout,
        }
    }

    #[test]
    fn message_is_in_the_environment() {
        let dir = TestDir::new("notify-command");
        let out = dir.path().join("env.txt");
        let script = format!("env | sort > {}", out.display());
        let n = notifier(&script, Duration::from_secs(5));
        let m = message(Kind::Up);
        n.send(&agent(), &m).unwrap();
        let env = fs::read_to_string(&out).unwrap();
        let mut expected: Vec<String> = variables(&m)
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .chain([
                "LC_ALL=C".into(),
                "PATH=/usr/local/bin:/usr/bin:/bin".into(),
            ])
            .collect();
        expected.sort();
        // Nothing else of kinomi's environment (sh adds PWD, SHLVL, _).
        let got: Vec<&str> = env
            .lines()
            .filter(|l| !l.starts_with("PWD=") && !l.starts_with("SHLVL=") && !l.starts_with("_="))
            .collect();
        assert_eq!(got, expected);
        assert!(env.contains("KINOMI_EVENT=up\n"), "{env}");
        assert!(env.contains("KINOMI_DOWN_FOR_S="), "{env}");
        assert!(env.contains("KINOMI_TEXT=UP: "), "{env}");
    }

    #[test]
    fn gap_has_no_monitor() {
        let mut m = message(Kind::Gap);
        m.monitor_id = String::new();
        let names: Vec<&str> = variables(&m).iter().map(|v| v.0).collect();
        assert!(!names.contains(&"KINOMI_MONITOR"));
        assert!(names.contains(&"KINOMI_NAME"));
    }

    #[test]
    fn failures() {
        let m = message(Kind::Down);
        let send = |script: &str, ms: u64| {
            notifier(script, Duration::from_millis(ms))
                .send(&agent(), &m)
                .map_err(|f| (f.msg, f.retry))
        };
        assert_eq!(send("exit 0", 5000), Ok(()));
        assert_eq!(send("exit 1", 5000), Err(("exit 1".into(), true)));
        assert_eq!(
            send("kill -TERM $$", 5000),
            Err(("killed by signal 15".into(), true))
        );
        let start = Instant::now();
        assert_eq!(send("sleep 30", 300), Err(("timeout".into(), true)));
        assert!(start.elapsed() < Duration::from_secs(2));
        let missing = CommandNotifier {
            program: Program {
                program: "/nonexistent/x".into(),
                name: "/nonexistent/x".into(),
                args: vec![],
                home: None,
            },
            timeout: Duration::from_secs(1),
        };
        assert_eq!(
            missing.send(&agent(), &m).unwrap_err().msg,
            "cannot start program"
        );
    }

    fn config_errors(commands: &str, table: &str) -> Vec<String> {
        let dir = TestDir::new("notify-command-config");
        let data = dir.path().join("data");
        dir.write(
            "kinomi.toml",
            &format!(
                "config_version = 1\n[storage]\ndata_dir = \"{}\"\n{commands}",
                data.display()
            ),
        );
        dir.write(
            "notifications/script.toml",
            &format!("config_version = 1\ntype = \"command\"\n[command]\n{table}"),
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
    fn config() {
        if crate::paths::running_as_root() {
            return; // every command notifier is an error then
        }
        let allow_true = "[commands]\nallow = [\"/bin/true\"]\n";
        assert_eq!(
            config_errors(allow_true, "program = \"/bin/true\"\ntimeout = \"1m\""),
            Vec::<String>::new()
        );
        for (commands, table, error) in [
            (
                "",
                "program = \"/bin/true\"",
                "command notifiers need [commands] allow",
            ),
            (allow_true, "program = \"/bin/false\"", "is not allowed"),
            (
                allow_true,
                "program = \"/bin/true\"\ntimeout = \"2m\"",
                "between 1s and 60s",
            ),
            (
                allow_true,
                "program = \"/bin/true\"\nkeep_output = true",
                "unknown field",
            ),
        ] {
            let errors = config_errors(commands, table);
            assert!(
                errors.iter().any(|e| e.contains(error)),
                "{table}: {errors:?}"
            );
        }
    }
}
