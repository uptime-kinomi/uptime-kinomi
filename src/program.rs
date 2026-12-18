//! Running a local program, for `command` monitors (SPEC.md §4.8) and
//! `command` notifiers (§5.3). Only programs allowed in `kinomi.toml` run,
//! without a shell, with a cleared environment, in their own process
//! group, which is killed when the program ends or times out.

use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, WaitId, WaitIdOptions};

use crate::config::FileProblems;
use crate::config::global::{Allowed, Commands, lexical_path};
use crate::paths;

const MAX_ARGS: usize = 32;
const MAX_ARG_BYTES: usize = 1024;
const PATH: &str = "/usr/local/bin:/usr/bin:/bin";
/// How often a running program is looked at.
pub const POLL: Duration = Duration::from_millis(20);
/// How long a killed program may take to become reapable.
const KILL_GRACE: Duration = Duration::from_secs(1);

/// An allowed program with its arguments, checked at `check-config`.
pub struct Program {
    /// The resolved file that runs ...
    pub program: PathBuf,
    /// ... and the name it is called by (argv[0]), as written.
    pub name: PathBuf,
    pub args: Vec<String>,
    pub home: Option<String>,
}

/// Check `program` (as written in the `[command]` table) and `args`
/// against `[commands]` of kinomi.toml. `what` names the users in errors
/// ("command monitors").
pub fn build(
    what: &str,
    program: &Path,
    args: Vec<String>,
    commands: Option<&Commands>,
    config_dir: &Path,
    p: &mut FileProblems,
) -> Option<Program> {
    let Some(commands) = commands.filter(|c| !c.allow.is_empty()) else {
        p.error(format!(
            "{what} need [commands] allow in kinomi.toml, listing the programs they may run"
        ));
        return None;
    };
    if paths::running_as_root() {
        p.error(format!(
            "{what} are not run as root; run kinomi as an ordinary user"
        ));
    }
    let Some(written) = lexical_path(config_dir, program) else {
        p.error("command.program must not contain ..");
        return None;
    };
    let Ok(real) = fs::canonicalize(&written) else {
        p.error(format!(
            "command.program {} does not exist",
            written.display()
        ));
        return None;
    };
    // Both the path as written and the file it resolves to must be
    // allowed: a symlink in an allowed directory cannot lead to a shell,
    // and a symlink to a multi-call program (busybox) keeps its name.
    let matches = |path: &Path, of: fn(&Allowed) -> &Path| {
        commands.allow.iter().any(|a| {
            if a.dir {
                path.parent() == Some(of(a))
            } else {
                path == of(a)
            }
        })
    };
    if !matches(&written, |a| &a.written) || !matches(&real, |a| &a.real) {
        p.error(format!(
            "command.program {} is not allowed by [commands] allow in kinomi.toml",
            written.display()
        ));
    }
    match fs::metadata(&real) {
        Ok(meta) if meta.is_file() && meta.permissions().mode() & 0o111 != 0 => {}
        _ => p.error(format!(
            "command.program {} is not an executable file",
            real.display()
        )),
    }
    // The symlinks on the way count too: whoever can change them decides
    // what runs.
    if let Some(unsafe_path) = writable_by_others(&written).or_else(|| writable_by_others(&real)) {
        p.error(format!(
            "command.program: {} can be changed by other users (owner must be root or you, \
             not writable by group or others, except your own private group)",
            unsafe_path.display()
        ));
    }
    if args.len() > MAX_ARGS {
        p.error(format!("command.args: at most {MAX_ARGS} arguments"));
    }
    if args
        .iter()
        .any(|a| a.len() > MAX_ARG_BYTES || a.contains('\0'))
    {
        p.error(format!(
            "command.args: each argument at most {MAX_ARG_BYTES} bytes, without NUL"
        ));
    }
    Some(Program {
        program: real,
        name: written,
        args,
        home: std::env::var("HOME").ok(),
    })
}

impl Program {
    /// The command to run: no shell, the environment cleared but for
    /// `PATH`, `LC_ALL` and `HOME`, working directory `/`, its own process
    /// group, stdin, stdout and stderr `/dev/null` (callers may change the
    /// output).
    pub fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command
            .arg0(&self.name)
            .args(&self.args)
            .env_clear()
            .env("PATH", PATH)
            .env("LC_ALL", "C")
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        if let Some(home) = &self.home {
            command.env("HOME", home);
        }
        command
    }
}

/// The first of `path` and its parent directories that another user could
/// change: owned by someone other than root or us, writable by others, or
/// writable by a group that has other members (like OpenSSH's StrictModes,
/// with Debian's exception for user private groups).
pub fn writable_by_others(path: &Path) -> Option<PathBuf> {
    let uid = paths::current_uid();
    let own_group = (|| {
        let passwd = fs::read_to_string("/etc/passwd").ok()?;
        let group = fs::read_to_string("/etc/group").ok()?;
        private_group(uid, &passwd, &group)
    })();
    path.ancestors().find_map(|p| match fs::metadata(p) {
        Ok(meta) => {
            let owner_ok = meta.uid() == 0 || meta.uid() == uid;
            let group_ok = meta.mode() & 0o020 == 0 || Some(meta.gid()) == own_group;
            (!owner_ok || !group_ok || meta.mode() & 0o002 != 0).then(|| p.to_path_buf())
        }
        Err(_) => Some(p.to_path_buf()),
    })
}

/// The primary group of user `uid` if no one else is in it: no other user
/// has it as primary group (`passwd`) and it lists no other members
/// (`group`). Debian and Raspberry Pi OS create such a group for every user
/// and make new files group-writable (umask 002); write permission for
/// that group gives no one else access. Only the local files count: a
/// group from another source (LDAP) is never treated as private.
fn private_group(uid: u32, passwd: &str, group: &str) -> Option<u32> {
    let users: Vec<(&str, u32, u32)> = passwd
        .lines()
        .filter_map(|line| {
            let mut f = line.split(':');
            let name = f.next()?;
            let uid = f.nth(1)?.parse().ok()?;
            let gid = f.next()?.parse().ok()?;
            Some((name, uid, gid))
        })
        .collect();
    let &(name, _, gid) = users.iter().find(|u| u.1 == uid)?;
    if users.iter().any(|u| u.2 == gid && u.0 != name) {
        return None;
    }
    let mut entries = group.lines().filter_map(|line| {
        let mut f = line.split(':');
        let _name = f.next()?;
        let g: u32 = f.nth(1)?.parse().ok()?;
        Some((g, f.next()?))
    });
    let (_, members) = entries.find(|e| e.0 == gid)?;
    members
        .split(',')
        .all(|m| m.is_empty() || m == name)
        .then_some(gid)
}

/// The programs running now (their process groups), killed when kinomi
/// stops; after that, no program is started any more.
struct Running {
    groups: Vec<i32>,
    stopping: bool,
}

static RUNNING: Mutex<Running> = Mutex::new(Running {
    groups: Vec::new(),
    stopping: false,
});

fn running() -> std::sync::MutexGuard<'static, Running> {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Start `command` and register its process group, both under one lock:
/// [`kill_running`] either sees the program or it never starts.
pub fn spawn(command: &mut Command) -> io::Result<Child> {
    let mut running = running();
    if running.stopping {
        return Err(io::Error::other("kinomi is stopping"));
    }
    let child = command.spawn()?;
    if let Ok(pid) = i32::try_from(child.id()) {
        running.groups.push(pid);
    }
    Ok(child)
}

/// Kill every program that is still running (at shutdown): they are in
/// their own process groups, so they would not get kinomi's signal. No
/// program starts after this.
pub fn kill_running() {
    let mut running = running();
    running.stopping = true;
    for pid in running.groups.iter().filter_map(|p| Pid::from_raw(*p)) {
        let _ = rustix::process::kill_process_group(pid, Signal::KILL);
    }
}

/// Wait for the program until `timeout`. Whatever is left of its process
/// group is killed afterwards, and at the timeout the program and its whole
/// group are. Both are killed before the program is reaped, so its ID
/// cannot have been reused by then. `None`: timed out (or the program
/// could not be stopped; it is then reaped in the background). `child`
/// comes from [`spawn`].
pub fn wait(mut child: Child, timeout: Duration) -> Option<ExitStatus> {
    let start = Instant::now();
    let pid = i32::try_from(child.id()).ok().and_then(Pid::from_raw);
    let raw = pid.map(Pid::as_raw_pid);
    let exited = |pid: Option<Pid>| match pid {
        // Exited (a zombie, still holding its ID), without reaping it.
        Some(pid) => rustix::process::waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        )
        .map(|s| s.is_some())
        .unwrap_or(true),
        None => true,
    };
    let in_time = loop {
        if exited(pid) {
            break true;
        }
        let left = timeout.saturating_sub(start.elapsed());
        if left.is_zero() {
            break false;
        }
        thread::sleep(left.min(POLL));
    };
    if let Some(pid) = pid {
        let _ = rustix::process::kill_process_group(pid, Signal::KILL);
    }
    let mut reapable = in_time;
    if !in_time {
        // Also by PID: it may have moved to another process group.
        let _ = child.kill();
        let grace = Instant::now();
        while !reapable && grace.elapsed() < KILL_GRACE {
            reapable = exited(pid);
            if !reapable {
                thread::sleep(POLL);
            }
        }
    }
    if let Some(raw) = raw {
        running().groups.retain(|p| *p != raw);
    }
    if !reapable {
        // Could not be killed (e.g. it changed its user): never block the
        // caller; reap it whenever it ends.
        let _ = thread::Builder::new()
            .name("command-reaper".into())
            .spawn(move || {
                let _ = child.wait();
            });
        return None;
    }
    let status = child.wait().ok();
    if in_time { status } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TestDir;

    #[test]
    fn writable_paths_are_refused() {
        let dir = TestDir::new("command-perms");
        let script = dir.path().join("check.sh");
        fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        // Only if the test directory itself is safe (not below /tmp).
        if writable_by_others(dir.path()).is_none() {
            assert_eq!(writable_by_others(&script), None);
            fs::set_permissions(&script, fs::Permissions::from_mode(0o757)).unwrap();
            assert_eq!(writable_by_others(&script), Some(script.clone()));
            // Group-writable only with the user's private group.
            fs::set_permissions(&script, fs::Permissions::from_mode(0o775)).unwrap();
            let own_group = private_group(
                paths::current_uid(),
                &fs::read_to_string("/etc/passwd").unwrap(),
                &fs::read_to_string("/etc/group").unwrap(),
            );
            let expected =
                (Some(fs::metadata(&script).unwrap().gid()) != own_group).then(|| script.clone());
            assert_eq!(writable_by_others(&script), expected);
        }
        assert_eq!(
            writable_by_others(Path::new("/tmp/x")),
            Some(PathBuf::from("/tmp/x"))
        );
        assert_eq!(writable_by_others(Path::new("/bin/sh")), None);
    }

    #[test]
    fn private_groups_may_write() {
        let passwd = "root:x:0:0::/root:/bin/sh\n\
                      kinomi:x:1000:1000::/home/kinomi:/bin/bash\n\
                      anna:x:1001:100::/home/anna:/bin/bash\n\
                      bob:x:1002:100::/home/bob:/bin/bash\n\
                      carl:x:1003:1003::/home/carl:/bin/bash\n\
                      dora:x:1004:1004::/home/dora:/bin/bash\n";
        let group = "root:x:0:\n\
                     users:x:100:\n\
                     kinomi:x:1000:\n\
                     carl:x:1003:carl\n\
                     dora:x:1004:dora,kinomi\n";
        // Debian's user private group, also when it lists the user itself.
        assert_eq!(private_group(1000, passwd, group), Some(1000));
        assert_eq!(private_group(1003, passwd, group), Some(1003));
        // Shared as primary group, or with another member.
        assert_eq!(private_group(1001, passwd, group), None);
        assert_eq!(private_group(1004, passwd, group), None);
        // Unknown user, or a group missing from /etc/group (e.g. LDAP).
        assert_eq!(private_group(4242, passwd, group), None);
        assert_eq!(private_group(1000, passwd, "users:x:100:\n"), None);
    }
}
