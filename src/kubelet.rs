//! Kubernetes kubelet node agent component.
//!
//! Runs `kubelet` on each node, responsible for managing pods and
//! containers via the configured CRI runtime.

use crate::{
    component::{ClusterContext, Component, Phase},
    config::Config,
    container::Container,
    cri::{self, MAX_SOCKET_PATH_LEN},
    kubeconfig::KubeConfig,
    network::{HEALTHZ_PORT_BASE, KUBELET_PORT_BASE, Network},
    node::Node,
    pki::Pki,
    process::{Process, ProcessState, Stoppable},
    system::System,
    write_if_changed,
};
use anyhow::{Context, Result, bail};
use std::{
    fs::create_dir_all,
    path::{Path, PathBuf},
};

const KUBELET: &str = "kubelet";

/// The longest socket path the kubelet binds below its root directory: the
/// pod resources socket, which it binds with a temporary name of up to ten
/// digits before renaming it to kubelet.sock. Clients of the pod resources
/// API would need the renamed path to fit as well, but kubernix runs none.
const LONGEST_SOCKET_SUFFIX: &str = "/pod-resources/1234567890";

/// Component wrapper for registry-based startup (per-node).
pub struct KubeletComponent {
    node: u8,
    name: String,
}

impl KubeletComponent {
    /// Create a new Kubelet component for the given node index.
    pub fn new(node: u8) -> Self {
        Self {
            node,
            name: format!("Kubelet (node {node})"),
        }
    }
}

impl Component for KubeletComponent {
    fn name(&self) -> &str {
        &self.name
    }

    fn phase(&self) -> Phase {
        Phase::NodeAgent
    }

    fn start(&self, ctx: &ClusterContext<'_>) -> ProcessState {
        Kubelet::start(ctx.config, self.node, ctx.network, ctx.pki, ctx.kubeconfig)
    }
}

/// Manages the kubelet process lifecycle for a single node.
pub struct Kubelet {
    process: Process,
    /// The executable and the config argument of a kubelet inside a node
    /// container, which identify its process.
    exec: Option<(PathBuf, String)>,
}

impl Kubelet {
    /// The directory of the kubelets in the run root of `config`.
    pub(crate) fn dir(config: &Config) -> PathBuf {
        config.root().join(KUBELET)
    }

    /// Ensure that the unix sockets of the node fit into the length limit.
    pub fn validate_paths(config: &Config, network: &Network, node: u8) -> Result<()> {
        let root_dir = Self::dir(config)
            .join(Node::name(config, network, node))
            .join("run");
        if root_dir.as_os_str().len() + LONGEST_SOCKET_SUFFIX.len() > MAX_SOCKET_PATH_LEN {
            bail!(
                "Kubelet run path '{}' is too long for unix sockets, use a shorter --root",
                root_dir.display()
            )
        }
        cri::cri_socket(config, network, node)?;
        Ok(())
    }

    /// Write the configuration file of the kubelet for the given node index
    /// into `dir` and return its path.
    fn write_config(
        config: &Config,
        node: u8,
        node_name: &str,
        network: &Network,
        pki: &Pki,
        dir: &Path,
    ) -> Result<PathBuf> {
        // The serving certificate, the client certificate is part of the
        // kubeconfig
        let identity = pki
            .kubelet_servers()
            .get(node as usize)
            .with_context(|| format!("Unable to retrieve kubelet identity for {node_name}"))?;

        let ca = pki.ca().cert().display().to_string();
        let dns = network.dns()?;
        let cidr = network
            .pod_cidrs()
            .get(node as usize)
            .context("Unable to retrieve kubelet CIDR")?;
        let cert = identity.cert().display().to_string();
        let key = identity.key().display().to_string();
        let port = KUBELET_PORT_BASE + u16::from(node);
        let healthz_port = HEALTHZ_PORT_BASE + u16::from(node);
        let cri_socket = cri::cri_socket(config, network, node)?.to_socket_string();
        // The node containers mount the directory of the file, see
        // Container::start.
        let resolv_conf = Network::resolv_conf().display().to_string();
        let pod_logs_dir = dir.join("pods").display().to_string();
        let yml = Template {
            ca: &ca,
            dns: &dns.to_string(),
            cidr: &cidr.to_string(),
            cert: &cert,
            key: &key,
            cri_socket: &cri_socket,
            pod_logs_dir: config.is_rootless().then_some(pod_logs_dir.as_str()),
            user_namespace: config.is_rootless(),
            port,
            healthz_port,
            resolv_conf: &resolv_conf,
        }
        .render();
        let cfg = dir.join("config.yml");
        write_if_changed(&cfg, &yml)?;
        Ok(cfg)
    }

    /// Start the kubelet for the given node index.
    pub fn start(
        config: &Config,
        node: u8,
        network: &Network,
        pki: &Pki,
        kubeconfig: &KubeConfig,
    ) -> ProcessState {
        let node_name = Node::name(config, network, node);

        let dir = Self::dir(config).join(&node_name);
        let root_dir = dir.join("run");

        create_dir_all(&dir).context("Unable to create kubelet directory")?;

        let cfg = Self::write_config(config, node, &node_name, network, pki, &dir)?;

        let arg_config = format!("--config={}", cfg.display());
        let mut args = vec![
            arg_config.clone(),
            format!("--root-dir={}", root_dir.display()),
            format!(
                "--kubeconfig={}",
                kubeconfig
                    .kubelets()
                    .get(node as usize)
                    .with_context(|| format!("Unable to retrieve kubelet config for {node_name}"))?
                    .display()
            ),
            "--v=2".into(),
        ];
        // The node IP is not part of the configuration file
        if let Some(ip) = network.node_ip(node)? {
            args.push(format!("--node-ip={ip}"));
        }
        // The nodes of a multi-node cluster share the hostname
        if config.multi_node() {
            args.insert(0, format!("--hostname-override={node_name}"));
        }

        let mut exec = None;
        let process = if config.multi_node() && !config.is_rootless() {
            // Run inside a container
            exec = Some((System::find_executable(KUBELET)?, arg_config.clone()));
            Container::exec(
                config,
                &dir,
                &format!("Kubelet {node_name}"),
                KUBELET,
                &node_name,
                &args,
            )?
        } else if config.multi_node() {
            // Rootless multi-node: direct process with its own device plugin
            // directory
            let device_plugins = dir.join("device-plugins");
            create_dir_all(&device_plugins)
                .context("Unable to create kubelet device plugin directory")?;
            Process::start_with_bind_mount(
                &dir,
                "Kubelet",
                KUBELET,
                &args,
                &device_plugins,
                Path::new(System::DEVICE_PLUGINS_DIR),
            )?
        } else {
            // Single-node: run as usual process
            Process::start(&dir, "Kubelet", KUBELET, &args)?
        };
        let mut kubelet = Self { process, exec };
        if let Err(e) = kubelet.process.wait_ready("Successfully registered node") {
            let _ = kubelet.stop();
            return Err(e);
        }
        Ok(Box::new(kubelet))
    }
}

impl Stoppable for Kubelet {
    fn stop(&mut self) -> Result<()> {
        // The exec of the container runtime does not forward signals, so
        // the kubelet would keep running inside the node container and
        // race with the pod removal of the CRI runtime. It runs from the
        // Nix store of the host, so its process is found by the same
        // executable path.
        if let Some((executable, arg_config)) = &self.exec {
            self.process.stop_exec(executable, arg_config);
        }
        self.process.stop()
    }

    fn died(&mut self) -> bool {
        self.process.died()
    }
}

/// The values of the kubelet configuration template.
struct Template<'a> {
    ca: &'a str,
    dns: &'a str,
    cidr: &'a str,
    cert: &'a str,
    key: &'a str,
    cri_socket: &'a str,
    /// The directory of the pod logs, unless the default one
    pod_logs_dir: Option<&'a str>,
    /// Whether the kubelet runs in a user namespace (rootless mode)
    user_namespace: bool,
    port: u16,
    healthz_port: u16,
    resolv_conf: &'a str,
}

impl Template<'_> {
    /// Render the configuration file.
    fn render(&self) -> String {
        let pod_logs_dir = self
            .pod_logs_dir
            .map(|dir| format!("\npodLogsDir: \"{dir}\""))
            .unwrap_or_default();
        let feature_gates = if self.user_namespace {
            "\nfeatureGates:\n  KubeletInUserNamespace: true"
        } else {
            ""
        };
        format!(
            include_str!("assets/kubelet.yml"),
            ca = self.ca,
            dns = self.dns,
            cidr = self.cidr,
            cert = self.cert,
            key = self.key,
            cri_socket = self.cri_socket,
            pod_logs_dir = pod_logs_dir,
            port = self.port,
            healthzPort = self.healthz_port,
            resolv_conf = self.resolv_conf,
            feature_gates = feature_gates,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cri::MAX_SOCKET_PATH_LEN;

    fn template(pod_logs_dir: Option<&str>, user_namespace: bool) -> String {
        Template {
            ca: "/tmp/ca.pem",
            dns: "10.10.64.2",
            cidr: "10.10.128.0/18",
            cert: "/tmp/kubelet.pem",
            key: "/tmp/kubelet-key.pem",
            cri_socket: "unix:///run/crio/crio.sock",
            pod_logs_dir,
            user_namespace,
            port: KUBELET_PORT_BASE,
            healthz_port: HEALTHZ_PORT_BASE,
            resolv_conf: "/run/systemd/resolve/resolv.conf",
        }
        .render()
    }

    /// The rendered configuration, which is the same for both modes except
    /// for the rootless settings.
    const RENDERED: &str = concat!(
        "---\n",
        "kind: KubeletConfiguration\n",
        "apiVersion: kubelet.config.k8s.io/v1beta1\n",
        "authentication:\n",
        "  anonymous:\n",
        "    enabled: false\n",
        "  webhook:\n",
        "    enabled: true\n",
        "  x509:\n",
        "    clientCAFile: \"/tmp/ca.pem\"\n",
        "authorization:\n",
        "  mode: Webhook\n",
        "clusterDomain: \"cluster.local\"\n",
        "clusterDNS:\n",
        "  - \"10.10.64.2\"\n",
        "podCIDR: \"10.10.128.0/18\"\n",
        "runtimeRequestTimeout: \"15m\"\n",
        "tlsCertFile: \"/tmp/kubelet.pem\"\n",
        "tlsPrivateKeyFile: \"/tmp/kubelet-key.pem\"\n",
        "cgroupsPerQOS: false\n",
        "failSwapOn: false\n",
        "enforceNodeAllocatable: []\n",
        "containerRuntimeEndpoint: \"unix:///run/crio/crio.sock\"\n",
        "{pod_logs_dir}",
        "port: 11250\n",
        "healthzPort: 12250\n",
        "resolvConf: \"/run/systemd/resolve/resolv.conf\"\n",
        "{feature_gates}",
    );

    #[test]
    fn config_template_renders() {
        assert_eq!(
            template(None, false),
            RENDERED
                .replace("{pod_logs_dir}", "")
                .replace("{feature_gates}", "")
        );
    }

    #[test]
    fn rootless_config_template_renders() {
        let yml = template(Some("/tmp/kubelet/node-0/pods"), true);
        assert_eq!(
            yml,
            RENDERED
                .replace(
                    "{pod_logs_dir}",
                    "podLogsDir: \"/tmp/kubelet/node-0/pods\"\n"
                )
                .replace(
                    "{feature_gates}",
                    "featureGates:\n  KubeletInUserNamespace: true\n"
                )
        );
        // The kubelet takes the cgroup driver from the CRI runtime
        assert!(!yml.contains("cgroupDriver"));
    }

    #[test]
    fn validate_paths_short_root() -> Result<()> {
        // A fixed root, since the one of test_config depends on TMPDIR
        let config = crate::config::tests::parse(&["--root", "/kx"])?;
        let network = Network::new(&config)?;
        Kubelet::validate_paths(&config, &network, 0)
    }

    #[test]
    fn validate_paths_long_kubelet_root() -> Result<()> {
        // The CRI socket path fits, but the kubelet pod resources socket not
        let node = Network::new(&*crate::config::tests::test_config()?)?
            .hostname()
            .to_string();
        let root = format!("/{}", "a".repeat(MAX_SOCKET_PATH_LEN - node.len() - 20));
        let config = crate::config::tests::parse(&["--root", &root])?;
        let network = Network::new(&config)?;
        cri::cri_socket(&config, &network, 0)?;
        let err = Kubelet::validate_paths(&config, &network, 0).unwrap_err();
        assert!(err.to_string().contains("Kubelet run path"));
        Ok(())
    }

    #[test]
    fn validate_paths_boundary() -> Result<()> {
        // The run path of node 0 is <root>/kubelet/<node>/run
        let node = Network::new(&*crate::config::tests::test_config()?)?
            .hostname()
            .to_string();
        let fixed = "/kubelet/".len() + node.len() + "/run".len();
        let validate = |len: usize| -> Result<Result<()>> {
            let root = format!("/{}", "a".repeat(len - 1));
            let config = crate::config::tests::parse(&["--root", &root])?;
            let network = Network::new(&config)?;
            Ok(Kubelet::validate_paths(&config, &network, 0))
        };
        let max = MAX_SOCKET_PATH_LEN - LONGEST_SOCKET_SUFFIX.len() - fixed;
        validate(max)??;
        let err = validate(max + 1)?.unwrap_err();
        assert!(err.to_string().contains("Kubelet run path"), "{err}");
        Ok(())
    }

    #[test]
    fn component_name_per_node() {
        assert_eq!(KubeletComponent::new(0).name(), "Kubelet (node 0)");
        assert_eq!(KubeletComponent::new(3).name(), "Kubelet (node 3)");
    }
}
