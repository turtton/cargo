//! Keeps the unit pins of a `cargo test --no-run` held after it exits, for the
//! process that runs the tests afterwards: `cargo nextest`.
//!
//! The outer `cargo nextest` names the process to follow in [`OWNER_ENV`] and
//! the only process whose build may hand its pins over in [`REQUESTER_ENV`],
//! both as `<pid>:<starttime>` (field 22 of `/proc/<pid>/stat`). The inner
//! `cargo test --no-run` then starts a holder: this executable again, which
//! inherits the open file descriptions of the pins and project guards and
//! exits when the owner does. Nothing is unlocked on the way, so GC never sees
//! a gap.
//!
//! Linux only (pidfd, `close_range`, `/proc`); elsewhere nothing happens.

use crate::compiler::layout::Layout;
use crate::util::{FileLock, GlobalContext};
use std::fs::File;

/// The process whose lifetime the pins follow. A hint given to the outer
/// `cargo nextest` may be a bare pid.
#[cfg(target_os = "linux")]
const OWNER_ENV: &str = "CARGO_FORK_GC_PIN_OWNER";
/// The process whose direct child may hand its pins over: nextest itself.
#[cfg(target_os = "linux")]
const REQUESTER_ENV: &str = "CARGO_FORK_GC_PIN_REQUESTER";
/// First argument of the holder process: `<arg> <pidfd> <owner-pid>`.
#[cfg(target_os = "linux")]
const HOLDER_ARG: &str = "__cargo-fork-gc-pin-holder";

/// Runs the holder and exits if this process was started as one. Must be the
/// first thing `main` does: a holder has an empty environment and null stdio.
pub fn run_gc_pin_holder_if_requested() {
    #[cfg(target_os = "linux")]
    linux::run_holder_if_requested();
}

/// The variables `cargo nextest` is started with, so that the build it runs
/// hands its pins over. Empty outside early-release mode, off Linux, and
/// without a readable `/proc`: the environment is then left as it is.
pub fn nextest_gc_pin_env(gctx: &GlobalContext) -> Vec<(&'static str, String)> {
    #[cfg(target_os = "linux")]
    return linux::nextest_env(gctx);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = gctx;
        Vec::new()
    }
}

/// Duplicates the project GC guards of `layouts` (same open file descriptions),
/// which would otherwise be released before the pins can be handed over.
/// `None` when nothing can be handed over.
pub(in crate::compiler) fn project_guards<'a>(
    gctx: &GlobalContext,
    pins: &[FileLock],
    layouts: impl Iterator<Item = &'a Layout>,
) -> Option<Vec<File>> {
    #[cfg(target_os = "linux")]
    return linux::project_guards(gctx, pins, layouts);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (gctx, pins, layouts);
        None
    }
}

/// Gives `pins` and `guards` to a holder, if the parent asked for it. Never
/// fails the command. Once a holder is attempted the pins are only closed,
/// never unlocked; otherwise they stay where they are.
pub(in crate::compiler) fn hand_over(
    gctx: &GlobalContext,
    pins: &mut Vec<FileLock>,
    guards: Option<Vec<File>>,
) {
    #[cfg(target_os = "linux")]
    linux::hand_over(gctx, pins, guards);
    #[cfg(not(target_os = "linux"))]
    let _ = (gctx, pins, guards);
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{HOLDER_ARG, OWNER_ENV, REQUESTER_ENV};
    use crate::compiler::layout::Layout;
    use crate::compiler::locking::early_release_mode;
    use crate::util::{CargoResult, FileLock, GlobalContext};
    use anyhow::Context as _;
    use cargo_util::collections::HashSet;
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};

    /// A process that a reused pid cannot stand in for.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Identity {
        pid: libc::pid_t,
        start: u64,
    }

    impl Identity {
        fn of(pid: libc::pid_t) -> Option<Self> {
            let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
            let start = parse_start_time(&stat)?;
            Some(Self { pid, start })
        }

        /// Only the canonical `<pid>:<starttime>` form.
        fn parse(value: &OsStr) -> Option<Self> {
            let value = value.to_str()?;
            let (pid, start) = value.split_once(':')?;
            let identity = Self {
                pid: pid.parse().ok().filter(|pid| *pid > 0)?,
                start: start.parse().ok()?,
            };
            (identity.to_string() == value).then_some(identity)
        }
    }

    impl std::fmt::Display for Identity {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "{}:{}", self.pid, self.start)
        }
    }

    /// Field 22 of `/proc/<pid>/stat`. The process name (field 2) may contain
    /// anything, so count from the last `)`.
    fn parse_start_time(stat: &[u8]) -> Option<u64> {
        let end = stat.iter().rposition(|&byte| byte == b')')?;
        let rest = std::str::from_utf8(&stat[end + 1..]).ok()?;
        // `rest` starts at field 3.
        rest.split_ascii_whitespace().nth(19)?.parse().ok()
    }

    fn parent_pid() -> libc::pid_t {
        // SAFETY: cannot fail and touches no memory.
        unsafe { libc::getppid() }
    }

    pub(super) fn nextest_env(gctx: &GlobalContext) -> Vec<(&'static str, String)> {
        if !early_release_mode(gctx) {
            return Vec::new();
        }
        let Ok(pid) = libc::pid_t::try_from(std::process::id()) else {
            return Vec::new();
        };
        let Some(myself) = Identity::of(pid) else {
            return Vec::new();
        };
        // A hint is only believed about the parent: one inherited from further
        // up (a nextest run by a test) names a process that is not waiting for
        // this run.
        let hinted = gctx.get_env_os(OWNER_ENV).and_then(|value| {
            value
                .to_str()?
                .split(':')
                .next()?
                .parse::<libc::pid_t>()
                .ok()
        });
        let owner = hinted
            .filter(|&pid| pid == parent_pid())
            .and_then(Identity::of)
            .filter(|parent| parent.pid == parent_pid())
            .unwrap_or(myself);
        vec![
            (OWNER_ENV, owner.to_string()),
            (REQUESTER_ENV, myself.to_string()),
        ]
    }

    pub(super) fn project_guards<'a>(
        gctx: &GlobalContext,
        pins: &[FileLock],
        layouts: impl Iterator<Item = &'a Layout>,
    ) -> Option<Vec<File>> {
        if pins.is_empty() || gctx.get_env_os(REQUESTER_ENV).is_none() {
            return None;
        }
        let mut seen = HashSet::default();
        let mut guards = Vec::new();
        for file in layouts.flat_map(Layout::project_lock_files) {
            let guard = file.metadata().and_then(|meta| {
                seen.insert((meta.dev(), meta.ino()))
                    .then(|| file.try_clone())
                    .transpose()
            });
            match guard {
                Ok(guard) => guards.extend(guard),
                Err(e) => {
                    warn(gctx, &e.into());
                    return None;
                }
            }
        }
        Some(guards)
    }

    pub(super) fn hand_over(
        gctx: &GlobalContext,
        pins: &mut Vec<FileLock>,
        guards: Option<Vec<File>>,
    ) {
        let Some(mut files) = guards else {
            return;
        };
        let Some((owner, pidfd)) = requested_owner(gctx) else {
            return;
        };
        // From here on the locks are only closed: the holder shares their open
        // file descriptions, and an unlock would release them for it too.
        files.extend(
            std::mem::take(pins)
                .into_iter()
                .map(FileLock::into_file_keeping_lock),
        );
        if let Err(e) = spawn_holder(gctx, &pidfd, owner, &files) {
            warn(gctx, &e);
        }
    }

    fn warn(gctx: &GlobalContext, error: &anyhow::Error) {
        let _ = gctx.shell().warn(format!(
            "failed to keep the build units protected from GC while the tests run: {error:#}"
        ));
    }

    /// The owner to follow, if this Cargo is a direct child of the requester
    /// and the owner is still the process that was named.
    fn requested_owner(gctx: &GlobalContext) -> Option<(libc::pid_t, OwnedFd)> {
        let requester = Identity::parse(gctx.get_env_os(REQUESTER_ENV)?)?;
        let owner = Identity::parse(gctx.get_env_os(OWNER_ENV)?)?;
        if requester.pid != parent_pid() || Identity::of(requester.pid) != Some(requester) {
            return None;
        }
        // Open first and check afterwards: the descriptor then refers to the
        // checked process even if its pid is reused.
        let pidfd = pidfd_open(owner.pid)?;
        (Identity::of(owner.pid) == Some(owner)).then_some((owner.pid, pidfd))
    }

    fn pidfd_open(pid: libc::pid_t) -> Option<OwnedFd> {
        // SAFETY: the system call takes two integers.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        let fd = RawFd::try_from(fd).ok().filter(|&fd| fd >= 0)?;
        // SAFETY: a new descriptor that nothing else owns.
        Some(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// Starts the holder with `files` and `pidfd` as its only descriptors
    /// besides null stdio. It is not waited for.
    fn spawn_holder(
        gctx: &GlobalContext,
        pidfd: &OwnedFd,
        owner: libc::pid_t,
        files: &[File],
    ) -> CargoResult<()> {
        let inherited: Vec<RawFd> = files
            .iter()
            .map(File::as_raw_fd)
            .chain([pidfd.as_raw_fd()])
            .collect();
        // Fault injection for Cargo's own tests, decided before forking. A
        // released binary never reads it.
        let fail = if cfg!(debug_assertions) {
            gctx.get_env_os("__CARGO_TEST_PIN_HOLDER_FAIL")
        } else {
            None
        };
        let fail_close_range = fail.is_some_and(|stage| stage == "close_range");
        let fail_fcntl = fail.is_some_and(|stage| stage == "fcntl");

        let exe = std::env::current_exe().context("failed to locate the Cargo executable")?;
        let mut holder = Command::new(exe);
        holder
            .arg(HOLDER_ARG)
            .arg(pidfd.as_raw_fd().to_string())
            .arg(owner.to_string())
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: only async-signal-safe system calls, and no allocation,
        // between fork and exec.
        unsafe {
            holder.pre_exec(move || {
                let injected = || Err(io::Error::from_raw_os_error(libc::EPERM));
                // The holder stays in Cargo's process group, so that killing
                // the job ends it. An interrupt of that group must not: the
                // owner may handle it and go on using the units. Ignored
                // signals stay ignored across `exec`.
                for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM] {
                    if libc::signal(signal, libc::SIG_IGN) == libc::SIG_ERR {
                        return Err(io::Error::last_os_error());
                    }
                }
                if fail_close_range {
                    return injected();
                }
                // Everything above stdio closes on exec, except the list below.
                if libc::syscall(
                    libc::SYS_close_range,
                    3 as libc::c_uint,
                    libc::c_uint::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                ) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                if fail_fcntl {
                    return injected();
                }
                for &fd in &inherited {
                    if libc::fcntl(fd, libc::F_SETFD, 0) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        holder
            .spawn()
            .context("failed to start the GC pin holder")?;
        Ok(())
    }

    pub(super) fn run_holder_if_requested() {
        let mut args = std::env::args_os().skip(1);
        if args.next().is_none_or(|arg| arg != HOLDER_ARG) {
            return;
        }
        let mut number = || args.next()?.to_str()?.parse::<i32>().ok();
        // The owner's pid is only there to be read in a process listing.
        let (Some(pidfd), Some(_owner), None) = (number(), number(), args.next()) else {
            return;
        };
        wait_for_exit(pidfd);
        std::process::exit(0);
    }

    /// Blocks until the process of `pidfd` has exited, zombie or reaped.
    fn wait_for_exit(pidfd: RawFd) {
        let mut fds = [libc::pollfd {
            fd: pidfd,
            events: libc::POLLIN,
            revents: 0,
        }];
        loop {
            // SAFETY: one initialized `pollfd`.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), 1, -1) };
            if ready >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return;
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn start_time_is_field_22_after_the_last_parenthesis() {
            let fields = (4..22).map(|n| n.to_string()).collect::<Vec<_>>();
            let stat = format!("7 (a) S 1 (x y)) S {} 4242 23 24\n", fields.join(" "));
            assert_eq!(parse_start_time(stat.as_bytes()), Some(4242));
            let not_utf8 = [
                b"7 (\xff)".as_slice(),
                &stat.as_bytes()[stat.rfind(')').unwrap() + 1..],
            ]
            .concat();
            assert_eq!(parse_start_time(&not_utf8), Some(4242));
            assert_eq!(parse_start_time(b"7 (short) S 1 2"), None);
            assert_eq!(parse_start_time(b"no parenthesis"), None);
        }

        #[test]
        fn identity_accepts_only_the_canonical_form() {
            let parse = |value: &str| Identity::parse(OsStr::new(value));
            assert_eq!(parse("12:34"), Some(Identity { pid: 12, start: 34 }));
            for value in [
                "12", "012:34", "12:034", "+12:34", "0:34", "-1:34", "12:34:5", "",
            ] {
                assert_eq!(parse(value), None, "{value:?}");
            }
        }

        #[test]
        fn identity_of_this_process_is_stable() {
            let pid = libc::pid_t::try_from(std::process::id()).unwrap();
            let identity = Identity::of(pid).unwrap();
            assert_eq!(Identity::of(pid), Some(identity));
            assert_eq!(
                Identity::parse(OsStr::new(&identity.to_string())),
                Some(identity)
            );
        }
    }
}
