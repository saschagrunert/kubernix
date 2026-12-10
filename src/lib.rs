//! Kubernetes development cluster bootstrapping with Nix packages.
//!
//! This crate implements the `kubernix` binary, which bootstraps a local
//! Kubernetes cluster for testing and development. All components (etcd,
//! the Kubernetes binaries, CRI-O or containerd, crun and runc, the CNI
//! plugins, etc.) come from a pinned Nix environment, so Nix with flakes
//! enabled is the only real host dependency.
//!
//! The library target only exists to share the implementation with the
//! binary and is not a public API: its items are hidden and may change in
//! any release. Semantic versioning covers the command line interface and
//! the other interfaces listed in the
//! [stability documentation](https://github.com/saschagrunert/kubernix/blob/main/docs/stability.md).
//!
//! Internally, `Config` holds the command line options, `Logger` is the log
//! implementation and `Kubernix` runs the cluster based on the
//! configuration. `Kubernix::start` works in these steps:
//!
//! 1. Lock the run directory (`kubernix-run` by default), so that only one
//!    instance uses it. If not started as root, check the prerequisites of
//!    rootless mode on the host. Then write the configuration into the run
//!    directory, write a Nix flake into it and re-execute the binary inside
//!    `nix develop`, forwarding all options. The evaluated environment is
//!    cached as a Nix profile, which is re-entered as long as the flake
//!    files are unchanged.
//! 2. If not started as root, re-execute again inside `rootlesskit`, which
//!    provides a user namespace where all components run as fake root
//!    (rootless mode).
//! 3. Remove the leftovers of an unclean exit and check that the ports of
//!    the components are free. Prepare the system: load the required
//!    kernel modules (root mode only) and set the network sysctls, which
//!    root mode skips inside a container and restores once the last
//!    cluster in root mode stops. Create the CNI bridges of the run
//!    directory, whose gateway addresses are the node IPs in root mode.
//!    With multiple nodes in root mode, prepare the node container image.
//!    Then generate the certificates, kubeconfigs and the encryption
//!    config, and start the components in boot phases: etcd, the API
//!    server, the controllers together with the CRI runtimes and
//!    kube-proxy, and finally the kubelets.
//! 4. Deploy the addons (CoreDNS by default) in the background, and spawn
//!    an interactive shell or wait for a termination signal with
//!    `--no-shell`. Stop all components when it exits.
//!
//! With more than one node, every node gets its own CRI runtime and kubelet.
//! In root mode, they run inside containers (podman by default), which
//! mount the Nix store of the host read-only, while in rootless mode they
//! run as processes inside the rootlesskit namespaces, every kubelet in its
//! own mount namespace. All nodes share one network namespace with a bridge
//! per node, and one iptables rule exempts the traffic between pods from the
//! masquerading of the bridges.
//!
//! The subcommands work on the cluster of an existing run directory:
//! `Kubernix::new_shell` spawns an additional shell (`kubernix shell`) or
//! runs a command in it (`kubernix shell -- <cmd>`), entering the
//! namespaces of the cluster via `nsenter` in rootless mode.
//! `Kubernix::stop_cluster` stops the running instance (`kubernix stop`)
//! and `Kubernix::status` prints its state (`kubernix status`).
//!
//! See the [usage documentation](https://github.com/saschagrunert/kubernix/blob/main/docs/usage.md)
//! for details.
#![deny(missing_docs)]

mod apiserver;
mod component;
mod config;
mod container;
mod containerd;
mod controllermanager;
mod coredns;
mod cri;
mod crio;
mod encryptionconfig;
mod etcd;
mod files;
mod hoststate;
mod kubeconfig;
mod kubectl;
mod kubelet;
mod logger;
mod mounts;
mod network;
mod nix;
mod node;
mod pki;
mod podman;
mod process;
mod progress;
mod proxy;
mod rootless;
mod runlock;
mod scheduler;
mod shell;
mod signals;
mod status;
mod system;

// Only used by the binary, not a public API.
#[doc(hidden)]
pub use config::{Config, SubCommand};
#[doc(hidden)]
pub use logger::Logger;

pub(crate) use files::{write_file, write_if_changed, write_private};

/// A hash of the provided inputs, used to detect changed content. FNV-1a,
/// stable across Rust versions and platforms.
pub(crate) fn content_hash(inputs: &[&[u8]]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for input in inputs {
        for byte in (input.len() as u64).to_le_bytes().iter().chain(*input) {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

use crate::nix::Nix;
use component::{ClusterContext, ComponentRegistry};
use config::OutputFormat;
use container::Container;
use coredns::CoreDns;
use encryptionconfig::EncryptionConfig;
use kubeconfig::KubeConfig;
use kubectl::Kubectl;
use kubelet::Kubelet;
use network::{Bridges, NatExemption, Network};
use pki::Pki;
use process::ProcStat;
use process::Stoppables;
use progress::Progress;
use rootless::Rootless;
use runlock::{Holder, RunLock};
use status::{ClusterStatus, NodeStatus, State, Status};
use system::System;

/// The internal environment variable which marks the stage running inside
/// rootlesskit. Not part of the interface, unlike the `KUBERNIX_*` options.
const ROOTLESS_ENV: &str = "_KUBERNIX_ROOTLESS";

/// Whether kubernix runs as the stage inside rootlesskit.
fn rootless_stage() -> bool {
    std::env::var(ROOTLESS_ENV).as_deref() == Ok("1")
}

/// The internal environment variable which marks the shells of a rootless
/// cluster, with its run directory as value. Root in a user namespace runs
/// in rootless mode there, but in root mode otherwise, for example in a
/// rootless container.
const CLUSTER_SHELL_ENV: &str = "_KUBERNIX_CLUSTER_SHELL";

/// The environment variable of the `--root` option, which the shells of the
/// cluster get, so that the subcommands find it from any directory.
const ROOT_ENV: &str = "KUBERNIX_ROOT";

/// The lock file in the root, held by the instance running the cluster.
const LOCK_FILE: &str = "kubernix.lock";

/// The PID file in the root, written once the cluster is up.
const PID_FILE: &str = "kubernix.pid";

/// The file in the root which lists the process groups of the components,
/// so that the next start can kill the leftovers of an unclean exit.
const PROCESS_GROUPS_FILE: &str = "kubernix.pgroups";

/// The port the API server listens on.
pub(crate) const API_SERVER_PORT: u16 = 6443;

/// The exit code of `kubernix stop`, `kubernix status` and `kubernix shell`
/// if no cluster is running in the run root.
#[doc(hidden)]
pub const EXIT_NOT_RUNNING: i32 = 3;

/// The configuration file of a run root, as found by `prepare_env`.
enum ConfigFile {
    /// Not existing yet
    Missing,
    /// Existing and up to date
    Current,
    /// Existing, but has to be replaced by the migrated configuration
    Migrated(Box<Config>),
}

impl ConfigFile {
    fn exists(&self) -> bool {
        !matches!(self, ConfigFile::Missing)
    }
}

use ::nix::{
    errno::Errno,
    sys::signal::{Signal, kill},
    unistd::{Pid, getuid},
};
use anyhow::{Context, Result, bail};
use log::{debug, error, info, warn};
use std::{
    ffi::OsString,
    fs,
    io::ErrorKind,
    net::Ipv4Addr,
    path::PathBuf,
    process::id,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, sleep},
    time::{Duration, Instant},
};

/// The main entry point for the application
#[doc(hidden)]
pub struct Kubernix {
    addon_shutdown: Arc<AtomicBool>,
    addon_thread: Option<thread::JoinHandle<()>>,
    config: Config,
    network: Network,
    kubectl: Kubectl,
    processes: Vec<Stoppables>,
    // Removes the rule on drop, after the processes are stopped
    nat_exemption: Option<NatExemption>,
    // Removes the CNI bridges on drop, after the processes are stopped
    bridges: Option<Bridges>,
    // Restores the system state on drop, after the bridges are removed
    system: Option<System>,
    // Dropped after the cleanup, releases the run directory
    _lock: RunLock,
}

impl Kubernix {
    /// Start kubernix by consuming the provided configuration.
    ///
    /// Re-executes the binary inside the Nix environment (and inside
    /// rootlesskit in rootless mode) if necessary, bootstraps the cluster
    /// and blocks until the shell exits or a termination signal arrives.
    pub fn start(mut config: Config) -> Result<()> {
        let file = Self::prepare_env(&mut config, true)?;

        // Fail early if another instance runs on the same root. The next
        // stages inherit the lock. Only its holder writes the configuration.
        let lock = Self::lock(&config)?;

        // The rootless prerequisites only need the tools of the host. Check
        // them before writing the configuration, otherwise a new run
        // directory would stay a rootless one if they are not met.
        if config.is_rootless() && !Nix::is_active() {
            Rootless::preflight(API_SERVER_PORT)?;
        }
        let new = Self::write_config(&config, file)?;

        // Bootstrap if we're not inside a nix shell
        if Nix::is_active() {
            if config.is_rootless() && !rootless_stage() {
                Network::warn_overlapping_route(config.cidr(), "cluster CIDR", None)?;
                Network::warn_overlapping_route(
                    config::SLIRP4NETNS_CIDR,
                    "slirp4netns network",
                    None,
                )?;
                return Rootless::reexec(&lock);
            }
            Self::bootstrap_cluster(config, lock)
        } else {
            // Abort the evaluation of the Nix environment on termination
            // signals, for example of 'kubernix stop', which removes the
            // configuration of a new run directory below.
            signals::register()?;

            // A new run directory keeps its configuration only if the Nix
            // environment works, which fails for example for packages
            // which do not exist.
            let file = config.file();
            let result = Nix::bootstrap(config, &lock);
            if new
                && result.is_err()
                && let Err(e) = fs::remove_file(&file)
            {
                warn!("Unable to remove '{}': {}", file.display(), e);
            }
            result
        }
    }

    /// Stop the cluster running in the root of the configuration by
    /// sending SIGTERM to its kubernix instance and waiting for the
    /// cleanup to finish. A starting cluster aborts its bootstrap. Returns
    /// false if no cluster is running.
    pub fn stop_cluster(mut config: Config) -> Result<bool> {
        let timeout = match config.subcommand() {
            Some(SubCommand::Stop { timeout }) => *timeout,
            _ => 180,
        };
        // Run from the shell of the cluster, the cleanup sends SIGHUP to the
        // shell, which forwards it to its jobs. Keep waiting for the cleanup
        // to report its result.
        if let Err(e) = signals::survive_hangup() {
            debug!("Unable to handle SIGHUP: {e:#}");
        }
        if !Self::prepare_env(&mut config, false)?.exists() {
            info!("No kubernix cluster found in '{}'", config.root().display());
            return Ok(false);
        }
        let root = config.root().display();

        let state = Self::state(&config)?;
        let pid = match state {
            State::Stopped => {
                info!("No running kubernix cluster found in '{root}'");
                Self::remove_stale(&config);
                return Ok(false);
            }
            State::Starting(None) => bail!(
                "The kubernix cluster in '{root}' is starting and its PID is unknown, \
                 retry once it is up"
            ),
            State::Starting(Some(pid)) | State::Running(pid) => pid,
        };
        // The process which took the lock: the same one in root mode, and
        // rootlesskit in rootless mode, which keeps the API server port
        // published until it exits.
        let holder = RunLock::holder(&Self::lock_file(&config))?.pid();
        // The processes with their start times, which tell apart a PID
        // which gets reused while waiting, without the exited ones.
        let started = |pid| ProcStat::read(pid).map(|s| (pid, s.start_time));
        let processes: Vec<_> = [Some(pid), holder]
            .into_iter()
            .flatten()
            .filter_map(started)
            .collect();

        info!(
            "Stopping {} kubernix (PID {}) in '{}'",
            state.name(),
            pid,
            root
        );
        match kill(Pid::from_raw(pid), Signal::SIGTERM) {
            Ok(()) | Err(Errno::ESRCH) => {}
            Err(Errno::EPERM) => bail!(
                "Not permitted to stop kubernix (PID {}) in '{}', use '{}' instead",
                pid,
                root,
                Config::sudo_command_line(),
            ),
            Err(e) => {
                return Err(e).with_context(|| format!("Unable to stop kubernix (PID {pid})"));
            }
        }

        let deadline = Instant::now() + Duration::from_secs(timeout);
        while RunLock::holder(&Self::lock_file(&config))?.is_held()
            || processes
                .iter()
                .any(|(pid, start)| ProcStat::alive_since(*pid, *start))
        {
            if Instant::now() >= deadline {
                bail!(
                    "kubernix (PID {pid}) did not finish the cleanup within {timeout}s, \
                     run 'kubernix stop' again to force quit it"
                )
            }
            sleep(Duration::from_millis(200));
        }
        info!("Stopped kubernix cluster in '{root}'");
        Ok(true)
    }

    /// Remove the node containers and mounts of a stopped cluster in root
    /// mode, which a killed kubernix instance leaves behind. It holds the
    /// lock of the run directory, so that it does not remove the ones of an
    /// instance which starts in the meantime.
    fn remove_stale(config: &Config) {
        if config.is_rootless() || !getuid().is_root() {
            return;
        }
        match RunLock::acquire(&Self::lock_file(config)) {
            Ok(Some(_lock)) => {
                Self::remove_stale_containers(config);
                mounts::umount_below(config.root(), Duration::ZERO);
            }
            Ok(None) => debug!("Another kubernix instance started, skipping the stale cleanup"),
            Err(e) => warn!("Unable to lock the run directory: {e:#}"),
        }
    }

    /// Remove the node containers of a stopped multi-node cluster. The
    /// container runtime comes from the cached Nix environment, since
    /// `kubernix stop` runs outside of it.
    fn remove_stale_containers(config: &Config) {
        if !config.multi_node() {
            return;
        }
        let host_path = std::env::var_os("PATH").unwrap_or_default();
        let path = match Nix::cached_path(config.root()) {
            Some(nix_path) if !Nix::is_active() => {
                let mut path = OsString::from(nix_path);
                path.push(":");
                path.push(host_path);
                path
            }
            _ => host_path,
        };
        if let Err(e) = Container::remove_stale(config, Some(&path)) {
            debug!("Unable to remove stale node containers: {e:#}");
        }
    }

    /// Print the status of the cluster in the root of the configuration.
    /// Returns false if no cluster is running.
    pub fn status(mut config: Config) -> Result<bool> {
        let output = match config.subcommand() {
            Some(SubCommand::Status { output }) => *output,
            _ => OutputFormat::Text,
        };
        let found = Self::prepare_env(&mut config, false)?.exists();
        let state = if found {
            Self::state(&config)?
        } else {
            State::Stopped
        };

        let cluster = found.then(|| ClusterStatus {
            mode: if config.is_rootless() {
                "rootless"
            } else {
                "root"
            },
            nodes: config.nodes(),
            cri_runtime: config.cri_runtime(),
            oci_runtime: config.oci_runtime(),
            nri: config.nri(),
            api_server: format!("https://{}:{}", Ipv4Addr::LOCALHOST, API_SERVER_PORT),
            node_status: match state {
                State::Running(_) => NodeStatus::query(&config)
                    .inspect_err(|e| warn!("Unable to retrieve the node status: {e:#}"))
                    .ok(),
                _ => None,
            },
        });
        let status = Status {
            // The root is only canonical yet if its configuration file
            // exists, it may not exist at all
            root: fs::canonicalize(config.root())
                .or_else(|_| std::path::absolute(config.root()))
                .with_context(|| {
                    format!(
                        "Unable to resolve the run directory '{}'",
                        config.root().display()
                    )
                })?,
            state: state.name(),
            pid: state.pid(),
            cluster,
        };

        match output {
            OutputFormat::Text => print!("{}", status.text()),
            OutputFormat::Json => println!("{}", serde_json::to_string(&status)?),
        }
        Ok(state != State::Stopped)
    }

    /// Prepare the environment based on the provided config. A new run
    /// directory gets only created if `bootstrap` is set, its configuration
    /// file gets written by `write_config` once the run directory is locked.
    fn prepare_env(config: &mut Config, bootstrap: bool) -> Result<ConfigFile> {
        // Use the log settings of the command line and the environment for
        // the errors before the configuration file got loaded
        Logger::install(config.log_level(), config.log_format())?;

        let rootless = Self::rootless_mode(
            getuid().is_root(),
            System::in_user_namespace(),
            rootless_stage(),
            std::env::var_os(CLUSTER_SHELL_ENV).is_some(),
            bootstrap,
        )?;

        // Set rootless before config loading so that it can be compared
        // with the mode of the existing run directory.
        config.set_rootless(rootless);

        // Prepare the configuration. Only the bootstrap validates it, the
        // subcommands use the existing cluster as it is.
        let file = if config.file_exists() {
            // Root refuses a rootless run directory because of its mode,
            // before it gets refused because of its ownership.
            config.check_stored_mode()?;
            config.canonicalize_root()?;
            let migrated = config.load_file()?;
            if bootstrap {
                config.validate()?;
            }
            match migrated {
                Some(migrated) => ConfigFile::Migrated(migrated.into()),
                None => ConfigFile::Current,
            }
        } else {
            if bootstrap {
                config.check_special_cidr()?;
                config.validate()?;
                // Before creating the run directory, and again for the
                // path it resolves to
                Config::check_root_chars(&std::path::absolute(config.root())?)?;
                config.canonicalize_root()?;
                Config::check_root_chars(config.root())?;
            }
            ConfigFile::Missing
        };

        // The stored log settings apply unless overridden
        Logger::install(config.log_level(), config.log_format())?;

        if bootstrap && config.is_rootless() && !Nix::is_active() {
            info!("Running in rootless mode");
        }

        Ok(file)
    }

    /// Decide whether kubernix runs in rootless mode, which it does as a
    /// regular user. Root in a user namespace (`user_namespace`) runs in
    /// rootless mode inside rootlesskit (`rootless_stage`) and in the shell
    /// of a rootless cluster (`cluster_shell`), where a new cluster cannot
    /// start (`bootstrap`): its system setup would run in the namespaces of
    /// the running cluster. Root in any other user namespace, like a
    /// rootless or user namespaced container, runs in root mode.
    fn rootless_mode(
        root: bool,
        user_namespace: bool,
        rootless_stage: bool,
        cluster_shell: bool,
        bootstrap: bool,
    ) -> Result<bool> {
        if !root {
            return Ok(true);
        }
        if !user_namespace {
            return Ok(false);
        }
        if rootless_stage {
            return Ok(true);
        }
        if cluster_shell {
            if bootstrap {
                bail!(
                    "kubernix cannot start a cluster from the shell of a rootless cluster, \
                     run it as a regular user outside of it"
                )
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// Write the configuration file of a new or migrated run directory
    /// found by `prepare_env`, which requires the lock of the run directory.
    /// So two instances starting at the same time cannot overwrite the
    /// configuration of each other. Returns true if the file is new.
    fn write_config(config: &Config, file: ConfigFile) -> Result<bool> {
        match file {
            ConfigFile::Current => Ok(false),
            ConfigFile::Migrated(migrated) => {
                config.write_migrated(&migrated)?;
                Ok(false)
            }
            // Another instance started and stopped a cluster in the
            // meantime, whose settings would get lost.
            ConfigFile::Missing if config.file_exists() => bail!(
                "Another kubernix instance created a cluster in '{}' in the meantime, \
                 start again to use it",
                config.root().display()
            ),
            ConfigFile::Missing => {
                config.to_file()?;
                Ok(true)
            }
        }
    }

    /// The lock file of the root.
    fn lock_file(config: &Config) -> PathBuf {
        config.root().join(LOCK_FILE)
    }

    /// Take the exclusive lock of the run directory, or adopt the one
    /// of the previous stage, which fails if another instance uses it.
    fn lock(config: &Config) -> Result<RunLock> {
        let path = Self::lock_file(config);
        if let Some(lock) = RunLock::acquire(&path)? {
            // No other instance runs, so the PID file is a leftover of
            // an unclean exit.
            Self::remove_pid_file(config);
            Ok(lock)
        } else {
            let pid = RunLock::holder(&path)
                .ok()
                .and_then(Holder::pid)
                .map(|pid| format!(" (PID {pid})"))
                .unwrap_or_default();
            bail!(
                "Another kubernix instance{} is already running in '{}', \
                 use 'kubernix shell' to access it or a different --root",
                pid,
                config.root().display(),
            )
        }
    }

    /// Retrieve the state of the cluster in the root. A PID file is only
    /// considered while the lock is held, since stale ones get removed
    /// when taking the lock.
    fn state(config: &Config) -> Result<State> {
        let holder = match RunLock::holder(&Self::lock_file(config))? {
            Holder::Free => return Ok(State::Stopped),
            holder => holder.pid(),
        };

        let pid_file = Self::pid_file(config);
        let pid: i32 = match fs::read_to_string(&pid_file) {
            // Not written completely yet, for example by an older version
            Ok(pid) if pid.trim().is_empty() => return Ok(State::Starting(holder)),
            Ok(pid) => pid
                .trim()
                .parse()
                .with_context(|| format!("Invalid PID file '{}'", pid_file.display()))?,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(State::Starting(holder)),
            Err(e) => {
                return Err(e).with_context(|| format!("Unable to read '{}'", pid_file.display()));
            }
        };
        match kill(Pid::from_raw(pid), None) {
            Ok(()) | Err(Errno::EPERM) => Ok(State::Running(pid)),
            Err(_) => bail!(
                "The kubernix instance (PID {}) in '{}' is not running",
                pid,
                config.root().display()
            ),
        }
    }

    /// Retrieve the PID of the instance running the cluster, which fails
    /// if no cluster is running or it is not ready yet.
    fn running_pid(config: &Config) -> Result<i32> {
        let root = config.root().display();
        match Self::state(config)? {
            State::Stopped => bail!("No running kubernix cluster found in '{root}'"),
            State::Starting(_) => bail!("The kubernix cluster in '{root}' is not ready yet"),
            State::Running(pid) => Ok(pid),
        }
    }

    /// Stop kubernix by cleaning up all running processes. The processes
    /// of a phase get stopped in parallel.
    fn stop(&mut self) {
        for group in &mut self.processes {
            thread::scope(|s| {
                for process in group.iter_mut() {
                    s.spawn(move || {
                        if let Err(e) = process.stop() {
                            warn!("{e:#}");
                        }
                    });
                }
            });
        }
    }

    /// The amount of processes to be run, one per component.
    fn processes(config: &Config) -> u64 {
        Self::register_components(config).len() as u64
    }

    /// Bootstrap the whole cluster, which assumes to be inside a nix shell
    fn bootstrap_cluster(config: Config, lock: RunLock) -> Result<()> {
        // Abort into the regular cleanup on termination signals, the
        // components do not receive terminal signals. Another signal force
        // quits, also during the bootstrap.
        signals::register()?;
        signals::watch_force_quit(
            Self::pid_file(&config),
            config.is_rootless().then(|| config.root().to_path_buf()),
        );

        // Remove leftovers of a previous unclean exit, taking the lock
        // already removed the PID file. In rootless mode, the CRI storage
        // can only be removed inside the user namespace, otherwise its
        // stale containers would be reused.
        process::track_in(&config.root().join(PROCESS_GROUPS_FILE));
        if config.is_rootless() {
            mounts::cleanup_rootless_storage(&config);
        } else {
            mounts::umount_below(config.root(), Duration::ZERO);
        }

        // Setup the progress bar
        const BASE_STEPS: u64 = 15;
        let addon_steps = config
            .addons()
            .iter()
            .filter(|a| **a == config::Addon::Coredns)
            .count() as u64;
        let steps = if config.multi_node() {
            u64::from(config.nodes()) * 2 + BASE_STEPS
        } else {
            BASE_STEPS
        } + addon_steps
            + Self::processes(&config);
        let p = Progress::new(steps, config.log_level(), config.log_format());
        info!("Bootstrapping cluster");

        // Setup the network and fail early on unusable socket paths or
        // ports which are in use, for example by the cluster of another
        // root, before changing the system. The kubelets in the node
        // containers of a killed instance keep listening on their ports.
        Container::remove_stale_on_start(&config);
        let network = Network::new(&config)?;
        for node in 0..config.nodes() {
            Kubelet::validate_paths(&config, &network, node)?;
        }
        network
            .check_ports(config.nodes())
            .map_err(|e| Container::explain_port_conflict(&config, e))?;

        // Ensure that the system is prepared
        let system = System::setup(&config).context("Unable to setup system")?;
        signals::set_hosts_restore(Box::new(system.hosts_restore()));
        // Removed again on drop, also if anything below fails
        let bridges = network.setup_bridges()?;
        signals::check()?;
        Container::build(&config)?;
        signals::check()?;

        // Setup the public key infrastructure
        let pki = Pki::new(&config, &network)?;
        signals::check()?;

        // Setup the configs
        let kubeconfig = KubeConfig::new(&config, &pki)?;
        let kubectl = Kubectl::new(kubeconfig.admin());
        let encryptionconfig = EncryptionConfig::new(&config)?;
        signals::check()?;

        let ctx = ClusterContext {
            config: &config,
            network: &network,
            pki: &pki,
            kubeconfig: &kubeconfig,
            encryptionconfig: &encryptionconfig,
            kubectl: &kubectl,
        };

        // Removed again on drop, also if anything below fails
        let nat_exemption = network.setup_nat_exemption(config.root())?;
        let (processes, failures) = Self::register_components(&config).run(&ctx);

        let spawn_shell = !config.no_shell();
        let addon_shutdown = Arc::new(AtomicBool::new(false));
        let mut kubernix = Kubernix {
            addon_shutdown: Arc::clone(&addon_shutdown),
            addon_thread: None,
            config,
            network,
            kubectl,
            processes,
            nat_exemption,
            bridges: Some(bridges),
            system: Some(system),
            _lock: lock,
        };

        // Clear the progress bar before the cleanup on errors
        if !failures.is_empty() {
            drop(p);
            bail!("Unable to start all processes: {}", failures.join("; "))
        }
        if let Err(e) = kubernix.write_env_file() {
            drop(p);
            return Err(e);
        }

        kubernix.spawn_addons(addon_shutdown);
        if let Err(e) = kubernix
            .wait_default_service_account()
            .and_then(|()| kubernix.write_pid_file())
            .and_then(|()| signals::check())
        {
            drop(p);
            return Err(e);
        }
        info!("Everything is up and running");
        p.reset();
        signals::Stage::Running.set();

        if spawn_shell {
            kubernix.spawn_shell()
        } else {
            kubernix.wait()
        }
    }

    fn register_components(config: &Config) -> ComponentRegistry {
        let mut registry = ComponentRegistry::new();
        registry.register(Box::new(etcd::EtcdComponent));
        registry.register(Box::new(apiserver::ApiServerComponent));
        registry.register(Box::new(controllermanager::ControllerManagerComponent));
        registry.register(Box::new(scheduler::SchedulerComponent));
        for node in 0..config.nodes() {
            registry.register(Box::new(cri::CriComponent::new(config.cri_runtime(), node)));
            registry.register(Box::new(kubelet::KubeletComponent::new(node)));
        }
        registry.register(Box::new(proxy::ProxyComponent));
        registry
    }

    /// Wait for the default service account, which pods need, and fail
    /// right away if a component died meanwhile.
    fn wait_default_service_account(&mut self) -> Result<()> {
        let processes = &mut self.processes;
        self.kubectl
            .wait_default_service_account(|| Self::any_died(processes))
    }

    /// Whether a started process died unexpectedly.
    fn any_died(processes: &mut [Stoppables]) -> bool {
        processes.iter_mut().flatten().any(|p| p.died())
    }

    fn spawn_addons(&mut self, addon_shutdown: Arc<AtomicBool>) {
        let addon_config = self.config.clone();
        let addon_network = self.network.clone();
        let addon_kubeconfig = self.kubectl.kubeconfig().to_path_buf();
        // Log before spawning, the interactive shell may own the terminal
        // while the addons get deployed
        if addon_config.addons().contains(&config::Addon::Coredns) {
            info!("Deploying CoreDNS in the background");
        } else if CoreDns::deployed(&addon_config) {
            // Not in the background, so that it does not race with objects
            // which the user creates in the shell
            info!("Removing the disabled CoreDNS addon");
            if let Err(e) = CoreDns::remove(&addon_config, &self.kubectl, &addon_shutdown)
                && !addon_shutdown.load(Ordering::Relaxed)
            {
                warn!(
                    "Unable to remove the CoreDNS addon, its objects may stay in the cluster: {e:#}"
                );
            }
        }
        self.addon_thread = Some(thread::spawn(move || {
            let kubectl = Kubectl::new(&addon_kubeconfig);
            if addon_shutdown.load(Ordering::Relaxed) {
                return;
            }
            if addon_config.addons().contains(&config::Addon::Coredns)
                && let Err(e) =
                    CoreDns::apply(&addon_config, &addon_network, &kubectl, &addon_shutdown)
                && !addon_shutdown.load(Ordering::Relaxed)
            {
                error!("Failed to deploy CoreDNS addon: {e:#}");
            }
        }));
    }

    /// Wait until a termination signal occurs or a component dies
    fn wait(&mut self) -> Result<()> {
        info!("Cluster running, stop it with Ctrl+C or 'kubernix stop'");
        loop {
            if signals::requested() {
                return Ok(());
            }
            if Self::any_died(&mut self.processes) {
                bail!("A cluster component died unexpectedly, shutting down")
            }
            sleep(Duration::from_millis(100));
        }
    }

    /// Retrieve the path to the PID file
    fn pid_file(config: &Config) -> PathBuf {
        config.root().join(PID_FILE)
    }

    /// Write the PID file, which indicates that the cluster is ready
    fn write_pid_file(&self) -> Result<()> {
        let pid_file = Self::pid_file(&self.config);
        debug!("Writing pid file to: {}", pid_file.display());
        write_file(&pid_file, id().to_string().as_bytes()).context("Unable to write pid file")
    }

    /// Remove the PID file if it exists
    fn remove_pid_file(config: &Config) {
        let pid_file = Self::pid_file(config);
        if let Err(e) = fs::remove_file(&pid_file)
            && e.kind() != ErrorKind::NotFound
        {
            warn!("Unable to remove '{}': {}", pid_file.display(), e);
        }
    }

    /// Remove all stale mounts
    fn umount(&self) {
        if self.config.is_rootless() {
            debug!("Skipping mount cleanup in rootless mode");
            return;
        }
        debug!("Removing active mounts");
        mounts::umount_below(self.config.root(), Duration::from_secs(15));
    }
}

impl Drop for Kubernix {
    fn drop(&mut self) {
        let p = Progress::new(
            Self::processes(&self.config),
            self.config.log_level(),
            self.config.log_format(),
        );

        info!("Cleaning up");
        signals::enter_cleanup();

        self.addon_shutdown.store(true, Ordering::Relaxed);
        if let Some(handle) = self.addon_thread.take() {
            debug!("Waiting for addon deployment to finish");
            let deadline = Instant::now() + Duration::from_secs(5);
            while !handle.is_finished() && Instant::now() < deadline {
                sleep(Duration::from_millis(10));
            }
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                debug!("Addon thread did not finish in time, detaching");
            }
        }

        self.stop();
        self.umount();
        mounts::cleanup_rootless_storage(&self.config);
        // Remove the firewall rule and the bridges, and restore the host
        // state, while another signal still force quits
        drop(self.nat_exemption.take());
        drop(self.bridges.take());
        drop(self.system.take());
        Self::remove_pid_file(&self.config);
        signals::Stage::Done.set();
        info!("Cleanup done");

        p.reset();
        debug!("All done");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::Phase;

    #[test]
    fn register_components_orders_phases() {
        let names = |args: &[&str]| -> Vec<(Phase, Vec<String>)> {
            let config = config::tests::parse(args).unwrap();
            Kubernix::register_components(&config)
                .by_phase()
                .into_iter()
                .map(|(phase, c)| (phase, c.iter().map(|c| c.name().to_owned()).collect()))
                .collect()
        };
        let expected = |runtime: &str| {
            vec![
                (Phase::Infrastructure, vec!["etcd".to_owned()]),
                (Phase::ControlPlane, vec!["API Server".to_owned()]),
                (
                    Phase::Controller,
                    vec![
                        "Controller Manager".to_owned(),
                        "Scheduler".to_owned(),
                        format!("{runtime} (node 0)"),
                        format!("{runtime} (node 1)"),
                        "Proxy".to_owned(),
                    ],
                ),
                (
                    Phase::NodeAgent,
                    vec!["Kubelet (node 0)".to_owned(), "Kubelet (node 1)".to_owned()],
                ),
            ]
        };
        assert_eq!(
            names(&["--nodes=2", "--cri-runtime=crio"]),
            expected("CRI-O")
        );
        assert_eq!(
            names(&["--nodes=2", "--cri-runtime=containerd"]),
            expected("Containerd")
        );
    }

    #[test]
    fn processes_per_component() -> Result<()> {
        for nodes in [1u8, 3] {
            let config = config::tests::parse(&[&format!("--nodes={nodes}")])?;
            assert_eq!(Kubernix::processes(&config), 5 + 2 * u64::from(nodes));
        }
        Ok(())
    }

    #[test]
    fn content_hash_depends_on_inputs() {
        let a = content_hash(&[b"crun", b"df"]);
        assert_eq!(a, content_hash(&[b"crun", b"df"]));
        assert_ne!(a, content_hash(&[b"crun runc", b"df"]));
        assert_ne!(a, content_hash(&[b"crund", b"f"]));
    }

    #[test]
    fn lock_is_exclusive() -> Result<()> {
        let config = config::tests::test_config()?;
        let lock = Kubernix::lock(&config)?;
        let err = Kubernix::lock(&config)
            .err()
            .context("expected error")?
            .to_string();
        assert!(err.contains("already running"), "{err}");
        drop(lock);
        assert!(runlock::tests::released(&Kubernix::lock_file(&config))?);
        Kubernix::lock(&config)?;
        Ok(())
    }

    #[test]
    fn running_pid_requires_running_instance() -> Result<()> {
        let config = config::tests::test_config()?;
        let err = Kubernix::running_pid(&config).unwrap_err().to_string();
        assert!(err.contains("No running kubernix cluster"), "{err}");

        let _lock = Kubernix::lock(&config)?;
        let err = Kubernix::running_pid(&config).unwrap_err().to_string();
        assert!(err.contains("not ready yet"), "{err}");

        fs::write(Kubernix::pid_file(&config), id().to_string())?;
        assert_eq!(Kubernix::running_pid(&config)?, i32::try_from(id())?);

        Kubernix::remove_pid_file(&config);
        assert!(!Kubernix::pid_file(&config).exists());
        Ok(())
    }

    #[test]
    fn state_follows_lock_and_pid_file() -> Result<()> {
        let config = config::tests::test_config()?;
        assert_eq!(Kubernix::state(&config)?, State::Stopped);

        // A stale PID file without the lock does not count
        fs::write(Kubernix::pid_file(&config), id().to_string())?;
        assert_eq!(Kubernix::state(&config)?, State::Stopped);
        assert_eq!(
            RunLock::holder(&Kubernix::lock_file(&config))?,
            Holder::Free
        );

        // Taking the lock removes the stale PID file
        let lock = Kubernix::lock(&config)?;
        let pid = i32::try_from(id())?;
        assert_eq!(
            RunLock::holder(&Kubernix::lock_file(&config))?,
            Holder::Pid(pid)
        );
        assert!(!Kubernix::pid_file(&config).exists());
        assert_eq!(Kubernix::state(&config)?, State::Starting(Some(pid)));

        fs::write(Kubernix::pid_file(&config), id().to_string())?;
        assert_eq!(
            Kubernix::state(&config)?,
            State::Running(i32::try_from(id())?)
        );

        fs::write(Kubernix::pid_file(&config), "invalid")?;
        assert!(Kubernix::state(&config).is_err());

        // An empty PID file is not written completely yet
        fs::write(Kubernix::pid_file(&config), "\n")?;
        assert_eq!(Kubernix::state(&config)?, State::Starting(Some(pid)));

        drop(lock);
        assert!(runlock::tests::released(&Kubernix::lock_file(&config))?);
        assert_eq!(Kubernix::state(&config)?, State::Stopped);
        Ok(())
    }

    #[test]
    fn write_config_only_new_files() -> Result<()> {
        let config = config::tests::test_config()?;
        assert!(Kubernix::write_config(&config, ConfigFile::Missing)?);
        assert!(config.file_exists());

        // The file of another instance which took the lock first is kept
        fs::write(config.file(), "other")?;
        let err = Kubernix::write_config(&config, ConfigFile::Missing).unwrap_err();
        assert!(err.to_string().contains("in the meantime"), "{err}");
        assert!(!Kubernix::write_config(&config, ConfigFile::Current)?);
        assert_eq!(fs::read_to_string(config.file())?, "other");

        let migrated = Box::new((*config).clone());
        assert!(!Kubernix::write_config(
            &config,
            ConfigFile::Migrated(migrated)
        )?);
        assert_ne!(fs::read_to_string(config.file())?, "other");
        Ok(())
    }

    #[test]
    fn rootless_mode_decision() -> Result<()> {
        let mode = |root, userns, stage, shell, bootstrap| {
            Kubernix::rootless_mode(root, userns, stage, shell, bootstrap)
        };
        for bootstrap in [false, true] {
            // Regular users
            assert!(mode(false, false, false, false, bootstrap)?);
            assert!(mode(false, true, false, true, bootstrap)?);
            // Real root, where the markers do not count
            assert!(!mode(true, false, false, false, bootstrap)?);
            assert!(!mode(true, false, true, true, bootstrap)?);
            // Root in a rootless or user namespaced container
            assert!(!mode(true, true, false, false, bootstrap)?);
            // Inside rootlesskit
            assert!(mode(true, true, true, false, bootstrap)?);
            assert!(mode(true, true, true, true, bootstrap)?);
        }
        // The shell of a rootless cluster runs the subcommands, but cannot
        // start a cluster
        assert!(mode(true, true, false, true, false)?);
        let err = mode(true, true, false, true, true).unwrap_err().to_string();
        assert!(err.contains("shell of a rootless cluster"), "{err}");
        Ok(())
    }
}
