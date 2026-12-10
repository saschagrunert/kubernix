//! Termination signal handling.
//!
//! The cluster components and helper commands run in their own process
//! groups, so they never see terminal signals. Kubernix handles SIGTERM,
//! SIGQUIT, SIGHUP and SIGINT instead of dying, so that the bootstrap and
//! wait loops can abort into the regular cleanup path.
//!
//! Another signal requests a force quit, except for SIGHUP. Signals within
//! one second after the first one are treated as duplicates of it: in
//! rootless mode, rootlesskit forwards the SIGINT of the terminal which
//! kubernix receives as well, and on an SSH hangup both the kernel and the
//! login shell send SIGHUP.

use crate::{Config, process, progress::Progress};
use anyhow::{Result, bail};
use log::{debug, warn};
use signal_hook::{
    consts::signal::{SIGHUP, SIGINT, SIGQUIT, SIGTERM},
    iterator::Signals,
};
use std::{
    fs,
    io::ErrorKind,
    os::raw::c_int,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    thread::{self, sleep},
    time::{Duration, Instant},
};

/// Signals within this time after the first one are duplicates of it.
const DUPLICATE_WINDOW: Duration = Duration::from_secs(1);

#[derive(Default)]
struct State {
    /// Set on the first signal
    requested: AtomicBool,
    /// Set on another signal after the duplicate window
    forced: AtomicBool,
    /// Set while an interactive shell runs in the foreground, which owns
    /// the interrupts
    shell: AtomicBool,
    /// The time of the first signal
    first: Mutex<Option<Instant>>,
}

impl State {
    fn record(&self, signal: c_int, now: Instant) {
        if signal == SIGINT && self.shell.load(Ordering::SeqCst) {
            debug!("Ignoring SIGINT, it is meant for the shell");
            return;
        }
        let Ok(mut first) = self.first.lock() else {
            return;
        };
        match *first {
            None => {
                *first = Some(now);
                self.requested.store(true, Ordering::SeqCst);
            }
            Some(t) if signal != SIGHUP && now.saturating_duration_since(t) >= DUPLICATE_WINDOW => {
                self.forced.store(true, Ordering::SeqCst);
            }
            Some(_) => debug!("Ignoring signal {signal}, it does not force quit"),
        }
    }
}

static STATE: LazyLock<State> = LazyLock::new(State::default);

/// Register the signal handlers. Afterwards the signals no longer
/// terminate the process, but are recorded by a background thread.
pub fn register() -> Result<()> {
    let mut signals = Signals::new([SIGTERM, SIGQUIT, SIGHUP, SIGINT])?;
    thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            for signal in signals.forever() {
                STATE.record(signal, Instant::now());
            }
        })?;
    Ok(())
}

/// Keep running on SIGHUP with a handler which does nothing. Unlike an
/// ignored signal, a handler gets reset on exec, so child processes still
/// terminate on SIGHUP.
pub fn survive_hangup() -> Result<()> {
    signal_hook::flag::register(SIGHUP, Arc::new(AtomicBool::new(false)))?;
    Ok(())
}

/// Returns true if a termination signal has been received.
pub fn requested() -> bool {
    STATE.requested.load(Ordering::SeqCst)
}

/// Returns true if another termination signal requested a force quit.
pub fn forced() -> bool {
    STATE.forced.load(Ordering::SeqCst)
}

/// Ignore SIGINT while an interactive shell runs in the foreground, the
/// interrupts of the terminal are meant for it.
pub fn set_shell(running: bool) {
    STATE.shell.store(running, Ordering::SeqCst);
}

/// Fail if a termination signal has been received.
pub fn check() -> Result<()> {
    if requested() {
        bail!("Received termination signal, aborting")
    }
    Ok(())
}

/// The lifecycle stage of the cluster, which decides how the force quit
/// watcher reports the first termination signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Stage {
    Bootstrap,
    Running,
    Cleanup,
    Done,
}

static STAGE: AtomicU8 = AtomicU8::new(Stage::Bootstrap as u8);

/// Set once the first termination signal got reported, or the cleanup
/// started because of it.
static SIGNAL_NOTICED: AtomicBool = AtomicBool::new(false);

/// The restore of the hosts file, which a force quit still does.
pub(crate) type HostsRestore = Box<dyn FnOnce() + Send>;
static FORCE_QUIT_HOSTS: Mutex<Option<HostsRestore>> = Mutex::new(None);

impl Stage {
    fn get() -> Self {
        match STAGE.load(Ordering::SeqCst) {
            0 => Stage::Bootstrap,
            1 => Stage::Running,
            2 => Stage::Cleanup,
            _ => Stage::Done,
        }
    }

    pub(crate) fn set(self) {
        STAGE.store(self as u8, Ordering::SeqCst);
    }
}

/// Set the restore of the hosts file, which a force quit still does.
pub(crate) fn set_hosts_restore(restore: HostsRestore) {
    if let Ok(mut hosts) = FORCE_QUIT_HOSTS.lock() {
        *hosts = Some(restore);
    }
}

/// Enter the cleanup stage, which reports another termination signal as
/// force quit. A signal which caused the cleanup counts as noticed.
pub(crate) fn enter_cleanup() {
    if requested() {
        SIGNAL_NOTICED.store(true, Ordering::SeqCst);
    }
    Stage::Cleanup.set();
}

/// Force quit on another termination signal during the bootstrap or
/// the cleanup. If the cleanup did not start because of a signal, for
/// example after the shell exited, it takes two signals. The force quit
/// removes the `pid_file` and explains the leftover CRI storage below the
/// `rootless_root` of a rootless cluster.
pub(crate) fn watch_force_quit(pid_file: PathBuf, rootless_root: Option<PathBuf>) {
    thread::spawn(move || {
        loop {
            sleep(Duration::from_millis(50));
            let stage = Stage::get();
            if stage == Stage::Done {
                return;
            }
            if forced() {
                force_quit(&pid_file, rootless_root.as_deref());
            }
            if requested() && !SIGNAL_NOTICED.swap(true, Ordering::SeqCst) {
                match stage {
                    Stage::Bootstrap => warn!(
                        "Received termination signal, aborting the bootstrap, \
                         send another one to force quit"
                    ),
                    Stage::Cleanup => warn!(
                        "Received termination signal during the cleanup, \
                         send another one to force quit"
                    ),
                    Stage::Running | Stage::Done => {}
                }
            }
        }
    });
}

/// Kill all process groups, restore the hosts file, remove the PID
/// file and exit, which releases the lock.
fn force_quit(pid_file: &Path, rootless_root: Option<&Path>) -> ! {
    warn!(
        "Received another termination signal, force quitting, pods, node containers, \
         mounts, network interfaces and firewall rules may need a manual cleanup"
    );
    process::kill_all();
    if let Some(restore) = FORCE_QUIT_HOSTS.lock().ok().and_then(|mut r| r.take()) {
        restore();
    }
    if let Err(e) = fs::remove_file(pid_file)
        && e.kind() != ErrorKind::NotFound
    {
        warn!("Unable to remove '{}': {}", pid_file.display(), e);
    }
    if let Some(root) = rootless_root {
        warn!("{}", rootless_storage_hint(root));
    }
    if let Some(p) = Progress::get() {
        p.abandon();
    }
    std::process::exit(1);
}

/// The hint for the CRI storage which a rootless force quit leaves
/// behind, since only a user namespace can remove it.
fn rootless_storage_hint(root: &Path) -> String {
    format!(
        "The rootless CRI storage contains files of subordinate users, the next \
         start in the same run directory removes it, or remove the run directory \
         with: {}",
        Config::remove_command(root, true)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::process::ExitStatusExt, process::Command};

    #[test]
    fn hangup_handler_not_inherited() -> Result<()> {
        survive_hangup()?;
        let status = Command::new("sh")
            .args(["-c", "kill -HUP $$; exit 0"])
            .status()?;
        assert_eq!(status.signal(), Some(SIGHUP));
        Ok(())
    }

    #[test]
    fn second_signal_forces_quit() {
        let s = State::default();
        let t = Instant::now();
        s.record(SIGINT, t);
        assert!(s.requested.load(Ordering::SeqCst));
        assert!(!s.forced.load(Ordering::SeqCst));
        s.record(SIGTERM, t + DUPLICATE_WINDOW);
        assert!(s.forced.load(Ordering::SeqCst));
    }

    #[test]
    fn duplicates_and_hangups_do_not_force_quit() {
        let s = State::default();
        let t = Instant::now();
        s.record(SIGHUP, t);
        assert!(s.requested.load(Ordering::SeqCst));
        s.record(SIGINT, t + Duration::from_millis(500));
        s.record(SIGHUP, t + Duration::from_secs(5));
        assert!(!s.forced.load(Ordering::SeqCst));
        s.record(SIGQUIT, t + Duration::from_secs(5));
        assert!(s.forced.load(Ordering::SeqCst));
    }

    #[test]
    fn interrupts_ignored_while_shell_runs() {
        let s = State::default();
        let t = Instant::now();
        s.shell.store(true, Ordering::SeqCst);
        s.record(SIGINT, t);
        assert!(!s.requested.load(Ordering::SeqCst));
        s.record(SIGTERM, t);
        assert!(s.requested.load(Ordering::SeqCst));
        s.shell.store(false, Ordering::SeqCst);
        s.record(SIGINT, t + DUPLICATE_WINDOW);
        assert!(s.forced.load(Ordering::SeqCst));
    }

    #[test]
    fn rootless_storage_hint_quotes_root() {
        let hint = rootless_storage_hint(Path::new("/run dir"));
        assert!(
            hint.ends_with("unshare --map-auto --map-root-user rm -rf '/run dir'"),
            "{hint}"
        );
    }
}
