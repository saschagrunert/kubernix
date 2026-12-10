//! The shells of the cluster: the interactive shell of the bootstrap, the
//! `shell` subcommand, its environment file and the quoting of words for
//! shell command lines and scripts.

use crate::{
    CLUSTER_SHELL_ENV, Config, Kubernix, ROOT_ENV, ROOTLESS_ENV, SubCommand, cri, cri::RUNTIME_ENV,
    nix::Nix, runlock::RunLock, signals, status::State, write_file,
};
use anyhow::{Context, Result, bail};
use log::{debug, error, info, warn};
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command},
    thread::sleep,
    time::{Duration, Instant},
};

/// The shell command which exports the variable with the quoted value.
fn export(key: &str, value: &str) -> String {
    format!("export {key}={}", quote(value))
}

/// POSIX single-quote escaping for the use as a single word: wraps in
/// single quotes and escapes any embedded single quotes with the '\''
/// sequence.
pub(crate) fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Remove the shell quoting of a single word, the inverse of `quote`. Also
/// supports double quotes and backslash escapes.
pub(crate) fn unquote(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => out.extend(chars.by_ref().take_while(|&c| c != '\'')),
            '"' => {
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => out.extend(chars.next()),
                        c => out.push(c),
                    }
                }
            }
            '\\' => out.extend(chars.next()),
            c => out.push(c),
        }
    }
    out
}

impl Kubernix {
    /// Spawn a new shell into the provided configuration environment, or
    /// run the command of the `shell` subcommand in it. The process gets
    /// replaced, so the exit code is the one of the shell or command.
    /// Returns false if no cluster is running.
    pub fn new_shell(mut config: Config) -> Result<bool> {
        let command = match config.subcommand() {
            Some(SubCommand::Shell { command }) => command.clone(),
            _ => vec![],
        };
        if !Self::prepare_env(&mut config, false)?.exists() {
            error!("No kubernix cluster found in '{}'", config.root().display());
            return Ok(false);
        }
        if Self::state(&config)? == State::Stopped {
            error!(
                "No running kubernix cluster found in '{}'",
                config.root().display()
            );
            return Ok(false);
        }
        let pid = Self::running_pid(&config)?;

        if command.is_empty() {
            info!(
                "Spawning new kubernix shell in: '{}'",
                config.root().display()
            );
        } else {
            debug!(
                "Running {:?} in kubernix shell: '{}'",
                command,
                config.root().display()
            );
        }

        let env_file = Self::env_file(&config);
        if !env_file.exists() {
            bail!(
                "Necessary environment file '{}' does not exist",
                env_file.display()
            )
        }

        // nsenter changes into the root directory of the mount namespace,
        // so keep the current one for relative paths
        let cwd = std::env::current_dir().ok();
        let namespaces = Self::shell_namespaces(&config, pid);
        let args = Self::shell_args(
            &config,
            pid,
            &namespaces,
            &env_file,
            cwd.as_deref(),
            &command,
        )?;
        Nix::exec(&config, &args).map(|()| true)
    }

    /// The `nsenter` options of the namespaces which the shell has to
    /// enter: in rootless mode the user, mount and network namespace of
    /// the rootlesskit session running the cluster (`pid`). The ones which
    /// are already shared get skipped, for example in the shell of the
    /// cluster, since entering the own user namespace fails.
    fn shell_namespaces(config: &Config, pid: i32) -> Vec<&'static str> {
        if !config.is_rootless() || crate::rootless_stage() {
            return vec![];
        }
        let ns = |pid: &str, name: &str| fs::read_link(format!("/proc/{pid}/ns/{name}")).ok();
        [("user", "-U"), ("mnt", "-m"), ("net", "-n")]
            .into_iter()
            .filter(|(name, _)| {
                let own = ns("self", name);
                own.is_none() || own != ns(&pid.to_string(), name)
            })
            .map(|(_, option)| option)
            .collect()
    }

    /// The arguments to run the shell, or the command if not empty, with
    /// the environment of the cluster. They enter the `namespaces` (see
    /// `shell_namespaces`) of `pid` and change into `cwd` afterwards.
    fn shell_args(
        config: &Config,
        pid: i32,
        namespaces: &[&str],
        env_file: &Path,
        cwd: Option<&Path>,
        command: &[String],
    ) -> Result<Vec<String>> {
        let mut args: Vec<String> = vec![];
        if !namespaces.is_empty() {
            args.extend(["nsenter".into(), "-t".into(), pid.to_string()]);
            args.extend(namespaces.iter().map(ToString::to_string));
            if namespaces.contains(&"-U") {
                args.push("--preserve-credentials".into());
            }
            // Opened before entering the namespaces, so it works for any
            // directory of the host
            if let Some(cwd) = cwd {
                args.push(format!("--wd={}", cwd.display()));
            }
        }
        let source = format!(
            ". {} && {}",
            quote(&env_file.display().to_string()),
            Self::exports(&Self::shell_env(config)),
        );
        args.extend(["bash".into(), "-c".into()]);
        if command.is_empty() {
            args.push(format!("{} && exec {}", source, quote(&config.shell_ok()?)));
        } else {
            // Pass the command as positional parameters, which avoids any
            // further quoting.
            args.extend([format!("{source} && exec \"$@\""), "kubernix".into()]);
            args.extend(command.iter().cloned());
        }
        Ok(args)
    }

    /// The variables which the shells of the cluster get in addition to the
    /// env file: the run directory, so that the subcommands find the cluster
    /// from any directory, and the marker of the shells of a rootless
    /// cluster.
    fn shell_env(config: &Config) -> Vec<(&'static str, String)> {
        let root = config.root().display().to_string();
        let mut env = vec![(ROOT_ENV, root.clone())];
        if config.is_rootless() {
            env.push((CLUSTER_SHELL_ENV, root));
        }
        env
    }

    /// The shell commands which export the variables.
    fn exports(vars: &[(&str, String)]) -> String {
        vars.iter()
            .map(|(key, value)| export(key, value))
            .collect::<Vec<_>>()
            .join(" && ")
    }

    /// Spawn a new interactive default system shell
    pub(crate) fn spawn_shell(&mut self) -> Result<()> {
        info!("Spawning interactive shell");
        info!("Please be aware that the cluster stops if you exit the shell");

        let mut cmd = Command::new(self.config.shell_ok()?);
        cmd.current_dir(self.config.root());
        Self::apply_env_file(&Self::env_file(&self.config), &mut cmd)?;
        Self::remove_internal_env(&mut cmd);
        cmd.envs(Self::shell_env(&self.config));

        // An interrupt from the terminal is meant for the shell, but the
        // other termination signals stop the cluster.
        signals::set_shell(true);
        let result = cmd
            .spawn()
            .context("Unable to spawn shell")
            .and_then(|mut child| self.wait_shell(&mut child));
        signals::set_shell(false);
        result
    }

    /// Wait until the shell exits or a termination signal occurs. A died
    /// component only gets reported, the shell stays usable.
    fn wait_shell(&mut self, child: &mut Child) -> Result<()> {
        let mut died = false;
        loop {
            if child.try_wait()?.is_some() {
                return Ok(());
            }
            if signals::requested() {
                info!("Received termination signal, stopping the shell");
                Self::kill_shell(child);
                return Ok(());
            }
            if !died && Self::any_died(&mut self.processes) {
                died = true;
                warn!(
                    "A cluster component died unexpectedly, the cluster may not work \
                     until you exit the shell and start it again"
                );
            }
            sleep(Duration::from_millis(100));
        }
    }

    /// Remove the internal environment variables, which pass the state
    /// between the stages of kubernix, from a command which is not a stage.
    /// Otherwise kubernix started from it would skip its own stages.
    pub(crate) fn remove_internal_env(cmd: &mut Command) {
        cmd.env_remove(ROOTLESS_ENV);
        cmd.env_remove(CLUSTER_SHELL_ENV);
        Nix::remove_internal_env(cmd);
        RunLock::forget(cmd);
    }

    /// Stop the interactive shell, which may ignore SIGTERM but not SIGHUP.
    fn kill_shell(child: &mut Child) {
        if let Ok(pid) = i32::try_from(child.id()) {
            let _ = kill(Pid::from_raw(pid), Signal::SIGHUP);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            sleep(Duration::from_millis(100));
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    /// Parse the env file and apply its variables to a Command.
    /// Handles `export KEY=VALUE` and `KEY=VALUE` formats, removing the
    /// shell quoting of the values.
    fn apply_env_file(env_file: &Path, cmd: &mut Command) -> Result<()> {
        let content = fs::read_to_string(env_file)
            .with_context(|| format!("Unable to read env file '{}'", env_file.display()))?;
        for line in content.lines() {
            let line = line.strip_prefix("export ").unwrap_or(line);
            if let Some((key, value)) = line.split_once('=') {
                cmd.env(key, unquote(value));
            }
        }
        Ok(())
    }

    /// Lay out the env file
    pub(crate) fn write_env_file(&self) -> Result<()> {
        info!("Writing environment file");
        write_file(
            &Self::env_file(&self.config),
            Self::env_file_content(&[
                (
                    RUNTIME_ENV,
                    cri::cri_socket(&self.config, &self.network, 0)?.to_socket_string(),
                ),
                (
                    "KUBECONFIG",
                    self.kubectl.kubeconfig().display().to_string(),
                ),
            ])
            .as_bytes(),
        )
        .context("Unable to write environment file")
    }

    /// The env file content for the provided variables, with shell quoted
    /// values.
    fn env_file_content(vars: &[(&str, String)]) -> String {
        vars.iter()
            .map(|(key, value)| export(key, value) + "\n")
            .collect()
    }

    /// Retrieve the path to the env file
    pub(crate) fn env_file(config: &Config) -> PathBuf {
        config.root().join("kubernix.env")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::tempdir;

    #[test]
    fn quote_single_quotes() {
        assert_eq!(quote("/nix/bin/crun"), "'/nix/bin/crun'");
        assert_eq!(quote("/a b/it's"), r"'/a b/it'\''s'");
    }

    #[test]
    fn unquote_inverts_quote() {
        for s in [
            "",
            "plain",
            "a b",
            "it's",
            "'''",
            "\"quoted\"",
            "back\\slash",
        ] {
            assert_eq!(unquote(&quote(s)), s);
        }
        assert_eq!(unquote(r#""a \"b\"""#), r#"a "b""#);
        assert_eq!(unquote(r"a\ b"), "a b");
    }

    #[test]
    fn apply_env_file_parses_exports() {
        let dir = tempdir().unwrap();
        let env_file = dir.path().join("test.env");
        let mut f = fs::File::create(&env_file).unwrap();
        writeln!(f, "export FOO=bar").unwrap();
        writeln!(f, "BAZ=qux").unwrap();
        writeln!(f, "QUOTED=\"hello world\"").unwrap();
        writeln!(f, "SINGLE='single'").unwrap();

        writeln!(f, "ESCAPED='it'\\''s a /path with spaces'").unwrap();
        writeln!(f).unwrap();

        let mut cmd = Command::new("echo");
        Kubernix::apply_env_file(&env_file, &mut cmd).unwrap();
        assert_eq!(
            envs(&cmd),
            vec![
                ("BAZ".into(), "qux".into()),
                ("ESCAPED".into(), "it's a /path with spaces".into()),
                ("FOO".into(), "bar".into()),
                ("QUOTED".into(), "hello world".into()),
                ("SINGLE".into(), "single".into()),
            ]
        );
    }

    fn envs(cmd: &Command) -> Vec<(String, String)> {
        let mut envs: Vec<(String, String)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into(),
                    v.unwrap_or_default().to_string_lossy().into(),
                )
            })
            .collect();
        envs.sort();
        envs
    }

    #[test]
    fn env_file_roundtrip() {
        let dir = tempdir().unwrap();
        let env_file = dir.path().join("test.env");
        let vars = [
            ("KUBECONFIG", "/run dir/it's/admin.kubeconfig".to_string()),
            ("PLAIN", "unix:///run/crio.sock".to_string()),
        ];
        fs::write(&env_file, Kubernix::env_file_content(&vars)).unwrap();

        let mut cmd = Command::new("echo");
        Kubernix::apply_env_file(&env_file, &mut cmd).unwrap();
        let expected: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        assert_eq!(envs(&cmd), expected);

        // The file is valid shell
        let output = Command::new("sh")
            .arg("-c")
            .arg(format!(
                ". '{}' && printf %s \"$KUBECONFIG\"",
                env_file.display()
            ))
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "/run dir/it's/admin.kubeconfig"
        );
    }

    #[test]
    fn remove_internal_env_removes_markers() {
        let mut cmd = Command::new("true");
        Kubernix::remove_internal_env(&mut cmd);
        let removed: Vec<String> = cmd
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().into())
            .collect();
        assert_eq!(
            removed,
            [
                "_KUBERNIX_CLUSTER_SHELL",
                "_KUBERNIX_IN_NIX",
                "_KUBERNIX_LOCK_FD",
                "_KUBERNIX_ROOTLESS"
            ]
        );
    }

    #[test]
    fn shell_args_interactive() -> Result<()> {
        let config = crate::config::tests::test_config()?;
        let env_file = Path::new("/run dir/kubernix.env");
        let args = Kubernix::shell_args(&config, 42, &[], env_file, Some(Path::new("/cwd")), &[])?;
        assert_eq!(args[..2], ["bash", "-c"]);
        assert_eq!(
            args[2],
            format!(
                ". '/run dir/kubernix.env' && export KUBERNIX_ROOT={} && exec {}",
                quote(&config.root().display().to_string()),
                quote(&config.shell_ok()?)
            )
        );
        assert_eq!(args.len(), 3);
        Ok(())
    }

    #[test]
    fn shell_args_rootless_enter_namespaces() -> Result<()> {
        let config = crate::config::tests::test_config_rootless()?;
        let command = ["kubectl", "get", "nodes"].map(String::from);
        let args = Kubernix::shell_args(
            &config,
            42,
            &["-U", "-m", "-n"],
            Path::new("/env"),
            Some(Path::new("/my dir")),
            &command,
        )?;
        assert_eq!(
            args,
            [
                "nsenter",
                "-t",
                "42",
                "-U",
                "-m",
                "-n",
                "--preserve-credentials",
                "--wd=/my dir",
                "bash",
                "-c",
                &format!(
                    ". '/env' && export KUBERNIX_ROOT={root} && \
                     export _KUBERNIX_CLUSTER_SHELL={root} && exec \"$@\"",
                    root = quote(&config.root().display().to_string())
                ),
                "kubernix",
                "kubectl",
                "get",
                "nodes",
            ]
        );

        // Without the user namespace, the credentials stay unchanged
        let args = Kubernix::shell_args(&config, 42, &["-n"], Path::new("/env"), None, &command)?;
        assert_eq!(args[..5], ["nsenter", "-t", "42", "-n", "bash"]);
        Ok(())
    }

    #[test]
    fn shell_namespaces_skips_shared() -> Result<()> {
        let pid = i32::try_from(std::process::id())?;
        temp_env::with_var_unset(ROOTLESS_ENV, || -> Result<()> {
            // The own namespaces are shared
            let config = crate::config::tests::test_config_rootless()?;
            let got = Kubernix::shell_namespaces(&config, pid);
            assert!(got.is_empty(), "{got:?}");

            // Unknown ones get entered
            assert_eq!(
                Kubernix::shell_namespaces(&config, i32::MAX),
                ["-U", "-m", "-n"]
            );

            // Root mode does not enter any
            let config = crate::config::tests::test_config()?;
            let got = Kubernix::shell_namespaces(&config, i32::MAX);
            assert!(got.is_empty(), "{got:?}");
            Ok(())
        })
    }

    #[test]
    fn shell_args_command_keeps_exit_code_and_env() -> Result<()> {
        let config = crate::config::tests::test_config()?;
        let env_file = config.root().join("kubernix.env");
        fs::write(
            &env_file,
            Kubernix::env_file_content(&[("KUBECONFIG", "/it's/admin".into())]),
        )?;
        let command = [
            "sh",
            "-c",
            "printf '%s %s %s %s' \"$KUBECONFIG\" \"$1\" \"$KUBERNIX_ROOT\" \
             \"${_KUBERNIX_CLUSTER_SHELL-unset}\"; exit 7",
            "sh",
            "a 'b'",
        ]
        .map(String::from);
        let run = |config: &Config| -> Result<(Option<i32>, String)> {
            let args = Kubernix::shell_args(config, 0, &[], &env_file, None, &command)?;
            // A relative root in the environment of the caller gets replaced
            let output = Command::new(&args[0])
                .args(&args[1..])
                .env(ROOT_ENV, "kubernix-run")
                .env_remove(CLUSTER_SHELL_ENV)
                .output()?;
            Ok((
                output.status.code(),
                String::from_utf8_lossy(&output.stdout).into(),
            ))
        };
        let root = config.root().display();
        assert_eq!(
            run(&config)?,
            (Some(7), format!("/it's/admin a 'b' {root} unset"))
        );

        // The shells of a rootless cluster are marked
        let mut rootless = (*config).clone();
        rootless.set_rootless(true);
        assert_eq!(
            run(&rootless)?,
            (Some(7), format!("/it's/admin a 'b' {root} {root}"))
        );
        Ok(())
    }

    #[test]
    fn shell_env_marks_rootless_shells() -> Result<()> {
        let config = crate::config::tests::test_config()?;
        let root = config.root().display().to_string();
        assert_eq!(Kubernix::shell_env(&config), [(ROOT_ENV, root.clone())]);
        let mut cmd = Command::new("true");
        Kubernix::remove_internal_env(&mut cmd);
        cmd.envs(Kubernix::shell_env(&config));
        assert!(envs(&cmd).contains(&(ROOT_ENV.into(), root.clone())));

        let config = crate::config::tests::test_config_rootless()?;
        let root = config.root().display().to_string();
        assert_eq!(
            Kubernix::shell_env(&config),
            [(ROOT_ENV, root.clone()), (CLUSTER_SHELL_ENV, root)]
        );
        Ok(())
    }
}
