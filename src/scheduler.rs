//! Kubernetes scheduler component.
//!
//! Runs `kube-scheduler` which assigns pods to nodes based on resource
//! availability, constraints, and scheduling policies.

use crate::{
    component::{ClusterContext, Component, Phase},
    config::Config,
    kubeconfig::KubeConfig,
    process::{Process, ProcessState},
    write_if_changed,
};
use anyhow::Context;
use std::fs::create_dir_all;

/// Component wrapper for registry-based startup.
pub struct SchedulerComponent;

impl Component for SchedulerComponent {
    fn name(&self) -> &str {
        "Scheduler"
    }

    fn phase(&self) -> Phase {
        Phase::Controller
    }

    fn start(&self, ctx: &ClusterContext<'_>) -> ProcessState {
        Scheduler::start(ctx.config, ctx.kubeconfig)
    }
}

/// Starts the `kube-scheduler` process.
pub struct Scheduler;

impl Scheduler {
    /// Start the scheduler with the given cluster configuration.
    pub fn start(config: &Config, kubeconfig: &KubeConfig) -> ProcessState {
        let dir = config.root().join("scheduler");
        create_dir_all(&dir).context("Unable to create scheduler directory")?;

        let yml = format!(
            include_str!("assets/scheduler.yml"),
            kubeconfig = kubeconfig.scheduler().display(),
        );
        let cfg = &dir.join("config.yml");
        write_if_changed(cfg, &yml)?;

        let arg_config = format!("--config={}", cfg.display());
        let mut process = Process::start(
            &dir,
            "Scheduler",
            "kube-scheduler",
            &[
                arg_config.as_str(),
                // The health endpoints allow anonymous access, so they must
                // not be reachable from other hosts
                "--bind-address=127.0.0.1",
                "--v=2",
            ],
        )?;

        process.wait_ready("Serving securely")?;
        Ok(Box::new(process))
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn config_template_renders() {
        let yml = format!(
            include_str!("assets/scheduler.yml"),
            kubeconfig = "/tmp/scheduler.kubeconfig",
        );
        assert!(yml.contains("apiVersion: kubescheduler.config.k8s.io/v1"));
        assert!(yml.contains("kubeconfig: \"/tmp/scheduler.kubeconfig\""));
        assert!(yml.contains("leaderElect: false"));
    }
}
