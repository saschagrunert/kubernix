//! The state and status of the cluster in a run root, as shown by
//! `kubernix status`.

use crate::{
    Config,
    config::{CriRuntime, OciRuntime},
    kubeconfig::KubeConfig,
    nix::Nix,
    process,
};
use anyhow::{Context, Result};
use serde::Serialize;
use std::path::PathBuf;

/// The state of the cluster in a run root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    /// No kubernix instance uses the run root.
    Stopped,
    /// A kubernix instance bootstraps the cluster, with the PID of the
    /// process which took the lock if known.
    Starting(Option<i32>),
    /// The cluster is up, run by the kubernix instance with the PID.
    Running(i32),
}

impl State {
    pub(crate) fn name(self) -> &'static str {
        match self {
            State::Stopped => "stopped",
            State::Starting(_) => "starting",
            State::Running(_) => "running",
        }
    }

    pub(crate) fn pid(self) -> Option<i32> {
        match self {
            State::Stopped => None,
            State::Starting(pid) => pid,
            State::Running(pid) => Some(pid),
        }
    }
}

/// The status of the cluster in a run root, as shown by `kubernix status`.
/// The JSON fields use kebab-case like the options and `kubernix.toml`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) struct Status {
    pub(crate) root: PathBuf,
    pub(crate) state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pid: Option<i32>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub(crate) cluster: Option<ClusterStatus>,
}

/// The settings and nodes of an existing cluster.
#[derive(Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) struct ClusterStatus {
    pub(crate) mode: &'static str,
    pub(crate) nodes: u8,
    pub(crate) cri_runtime: CriRuntime,
    pub(crate) oci_runtime: OciRuntime,
    pub(crate) nri: bool,
    pub(crate) api_server: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) node_status: Option<Vec<NodeStatus>>,
}

/// The readiness of a node.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) struct NodeStatus {
    pub(crate) name: String,
    pub(crate) ready: bool,
}

impl NodeStatus {
    /// The kubectl output template for `parse`.
    const TEMPLATE: &'static str = concat!(
        "go-template={{range .items}}{{.metadata.name}}",
        "{{range .status.conditions}}{{if eq .type \"Ready\"}} {{.status}}{{end}}{{end}}",
        "{{\"\\n\"}}{{end}}",
    );

    /// Retrieve the readiness of the nodes via kubectl.
    pub(crate) fn query(config: &Config) -> Result<Vec<NodeStatus>> {
        let kubeconfig = KubeConfig::admin_path(config).display().to_string();
        let output = Nix::command(
            config,
            &[
                "kubectl",
                "--kubeconfig",
                &kubeconfig,
                "--request-timeout=10s",
                "get",
                "nodes",
                "-o",
                Self::TEMPLATE,
            ],
        )?
        .output()
        .context("Unable to run kubectl")?;
        process::check_output(&output, "Unable to retrieve the nodes via kubectl")?;
        Ok(Self::parse(&String::from_utf8_lossy(&output.stdout)))
    }

    /// Parse the kubectl output of `TEMPLATE`.
    fn parse(output: &str) -> Vec<NodeStatus> {
        output
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                Some(NodeStatus {
                    name: fields.next()?.into(),
                    ready: fields.next() == Some("True"),
                })
            })
            .collect()
    }
}

impl Status {
    /// The human-readable status.
    pub(crate) fn text(&self) -> String {
        let mut lines = vec![("Root", self.root.display().to_string())];
        lines.push((
            "State",
            match self.pid {
                Some(pid) => format!("{} (PID {})", self.state, pid),
                None => self.state.into(),
            },
        ));
        if let Some(c) = &self.cluster {
            lines.extend([
                ("Mode", c.mode.into()),
                ("Nodes", c.nodes.to_string()),
                ("CRI runtime", c.cri_runtime.to_string()),
                ("OCI runtime", c.oci_runtime.to_string()),
                ("NRI", if c.nri { "enabled" } else { "disabled" }.into()),
                ("API server", c.api_server.clone()),
            ]);
        }
        let mut out: String = lines
            .iter()
            .map(|(k, v)| format!("{:<12} {v}\n", format!("{k}:")))
            .collect();
        for node in self
            .cluster
            .iter()
            .flat_map(|c| c.node_status.iter().flatten())
        {
            let ready = if node.ready { "Ready" } else { "NotReady" };
            out.push_str(&format!("{:<12} {} {}\n", "Node:", node.name, ready));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_status_parse() {
        assert_eq!(
            NodeStatus::parse("node-0 True\nnode-1 False\nnode-2\n\n"),
            vec![
                NodeStatus {
                    name: "node-0".into(),
                    ready: true
                },
                NodeStatus {
                    name: "node-1".into(),
                    ready: false
                },
                NodeStatus {
                    name: "node-2".into(),
                    ready: false
                },
            ]
        );
        assert!(NodeStatus::TEMPLATE.starts_with("go-template="));
    }

    fn test_status() -> Status {
        Status {
            root: "/kubernix-run".into(),
            state: State::Running(42).name(),
            pid: Some(42),
            cluster: Some(ClusterStatus {
                mode: "rootless",
                nodes: 2,
                cri_runtime: CriRuntime::Containerd,
                oci_runtime: OciRuntime::Runc,
                nri: true,
                api_server: "https://127.0.0.1:6443".into(),
                node_status: Some(vec![
                    NodeStatus {
                        name: "node-0".into(),
                        ready: true,
                    },
                    NodeStatus {
                        name: "node-1".into(),
                        ready: false,
                    },
                ]),
            }),
        }
    }

    #[test]
    fn status_text() {
        assert_eq!(
            test_status().text(),
            concat!(
                "Root:        /kubernix-run\n",
                "State:       running (PID 42)\n",
                "Mode:        rootless\n",
                "Nodes:       2\n",
                "CRI runtime: containerd\n",
                "OCI runtime: runc\n",
                "NRI:         enabled\n",
                "API server:  https://127.0.0.1:6443\n",
                "Node:        node-0 Ready\n",
                "Node:        node-1 NotReady\n",
            )
        );

        let stopped = Status {
            root: "/kubernix-run".into(),
            state: State::Stopped.name(),
            pid: None,
            cluster: None,
        };
        assert_eq!(
            stopped.text(),
            "Root:        /kubernix-run\nState:       stopped\n"
        );
    }

    #[test]
    fn status_json() -> Result<()> {
        let v = serde_json::to_value(test_status())?;
        assert_eq!(
            v,
            serde_json::json!({
                "root": "/kubernix-run",
                "state": "running",
                "pid": 42,
                "mode": "rootless",
                "nodes": 2,
                "cri-runtime": "containerd",
                "oci-runtime": "runc",
                "nri": true,
                "api-server": "https://127.0.0.1:6443",
                "node-status": [
                    {"name": "node-0", "ready": true},
                    {"name": "node-1", "ready": false},
                ],
            })
        );

        let starting = Status {
            root: "/r".into(),
            state: State::Starting(None).name(),
            pid: None,
            cluster: None,
        };
        assert_eq!(
            serde_json::to_value(starting)?,
            serde_json::json!({"root": "/r", "state": "starting"})
        );
        Ok(())
    }
}
