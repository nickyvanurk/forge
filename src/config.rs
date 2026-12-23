//! Configuration: `<root>/config.toml` (host-wide) and `<root>/repos/<name>/repo.toml` (per repo).
//! Both live outside every sandbox, so agents can neither read nor change them.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// Hard memory cap, systemd syntax ("8G"). The kernel OOM-kills inside the workspace beyond it.
    pub memory_max: Option<String>,
    /// Reclaim pressure threshold.
    pub memory_high: Option<String>,
    pub swap_max: Option<String>,
    /// CPU cap, systemd syntax ("400%" = four cores).
    pub cpu_quota: Option<String>,
    pub cpu_weight: Option<u32>,
    /// Max processes+threads.
    pub tasks_max: Option<u64>,
    /// Private disk the workspace may use (its changes, home, tmp, cache writes), e.g. "20G".
    pub disk: Option<String>,
    pub inodes: Option<u64>,
    /// Largest single file a process may write (RLIMIT_FSIZE), e.g. "4G".
    pub file_size: Option<String>,
    pub open_files: Option<u64>,
}

impl Limits {
    /// `self` wins over `base` field by field.
    pub fn over(&self, base: &Limits) -> Limits {
        Limits {
            memory_max: self.memory_max.clone().or_else(|| base.memory_max.clone()),
            memory_high: self.memory_high.clone().or_else(|| base.memory_high.clone()),
            swap_max: self.swap_max.clone().or_else(|| base.swap_max.clone()),
            cpu_quota: self.cpu_quota.clone().or_else(|| base.cpu_quota.clone()),
            cpu_weight: self.cpu_weight.or(base.cpu_weight),
            tasks_max: self.tasks_max.or(base.tasks_max),
            disk: self.disk.clone().or_else(|| base.disk.clone()),
            inodes: self.inodes.or(base.inodes),
            file_size: self.file_size.clone().or_else(|| base.file_size.clone()),
            open_files: self.open_files.or(base.open_files),
        }
    }
    pub fn builtin() -> Limits {
        Limits {
            memory_max: Some("8G".into()),
            memory_high: None,
            swap_max: Some("2G".into()),
            cpu_quota: None,
            cpu_weight: Some(100),
            tasks_max: Some(4096),
            disk: Some("20G".into()),
            inodes: Some(2_000_000),
            file_size: Some("8G".into()),
            open_files: Some(65536),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxCfg {
    /// Extra read-only host paths, "host" or "host:dest". Toolchains go here.
    pub ro_binds: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub path: String,
    /// Let sandboxed code create nested user namespaces (needed by some browsers/containers).
    pub allow_userns: bool,
}

impl Default for SandboxCfg {
    fn default() -> Self {
        SandboxCfg {
            ro_binds: vec![],
            env: BTreeMap::new(),
            path: "/home/agent/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin".into(),
            allow_userns: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GlobalConfig {
    /// Ceiling for everything forge runs, all workspaces and jobs together.
    pub total_memory_max: Option<String>,
    pub total_cpu_quota: Option<String>,
    pub total_tasks_max: Option<u64>,
    /// Default per-workspace limits.
    pub limits: Limits,
    pub sandbox: SandboxCfg,
    /// Below this much free space on the store filesystem, forge freezes workspaces and refuses new work.
    pub disk_reserve: String,
    /// Concurrent build/verify/action jobs across the host.
    pub max_parallel_jobs: usize,
    /// Command that decides when a job may start, for hosts where other programs share the memory:
    /// it is run with the job's command appended and starts it when its turn comes. `{memory_gb}`,
    /// `{name}` (the repository) and `{cgroup}` (where the job's own memory is counted, once it
    /// runs) are filled in. Empty: `max_parallel_jobs` alone decides.
    pub job_command: Vec<String>,
    /// Longest a job waits for `job_command` to start it.
    pub job_wait_secs: u64,
    pub monitor_interval_secs: u64,
    /// Stop (free the RAM of) workspaces with no processes for this long. 0 disables.
    pub idle_stop_secs: u64,
    /// Move the memory of workspaces that have done next to nothing for this long to swap. Their
    /// processes keep running and take back what they touch. 0 disables.
    pub sleep_after_secs: u64,
    /// Longest overlay stack before forge refuses to add layers.
    pub max_layers: usize,
}

impl Default for GlobalConfig {
    fn default() -> Self {
        GlobalConfig {
            total_memory_max: None,
            total_cpu_quota: None,
            total_tasks_max: None,
            limits: Limits::default(),
            sandbox: SandboxCfg::default(),
            disk_reserve: "5G".into(),
            max_parallel_jobs: 4,
            job_command: vec![],
            job_wait_secs: 1800,
            monitor_interval_secs: 3,
            idle_stop_secs: 0,
            sleep_after_secs: 0,
            max_layers: 24,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CacheCfg {
    pub name: String,
    /// Absolute path inside the sandbox, e.g. "/home/agent/.cargo/registry" or "/workspace/target".
    pub path: String,
    /// Script that fills the cache from empty at the default branch. The daemon runs it when the
    /// files in `when` change there; with no `when`, when the branch has moved, at most once in
    /// `every_secs`.
    #[serde(default)]
    pub fill: Option<String>,
    #[serde(default)]
    pub when: Vec<String>,
    #[serde(default)]
    pub every_secs: u64,
    /// "host" lets `fill` use the network.
    #[serde(default)]
    pub net: Option<String>,
    /// Work whose `when` files differ from the default branch's gets a copy filled from its own
    /// versions of them. That runs `fill` on input an agent wrote, with this cache's `net`: leave
    /// it off where workspaces have no network and must not get any.
    #[serde(default)]
    pub branches: bool,
    /// The cache makes jobs faster but never changes their result: refilling it leaves the
    /// results of earlier jobs valid.
    #[serde(default)]
    pub hint: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub name: String,
    pub run: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct JobCfg {
    /// Shell script, run with `sh -e` in /workspace.
    pub run: String,
    /// Paths under /workspace to keep as artifacts. Must be untracked build outputs.
    pub outputs: Vec<String>,
    pub timeout_secs: Option<u64>,
    pub net: Option<String>,
    pub limits: Limits,
    /// Agents may ask for this job from inside their workspace with `forge job <name>`.
    pub agents: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RepoConfig {
    pub limits: Limits,
    pub ro_binds: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// "none" (default): loopback only. "host": share the host network.
    pub net: String,
    #[serde(rename = "cache")]
    pub caches: Vec<CacheCfg>,
    /// "internal" (default): forge moves its own branch when a submission passes. "external": the
    /// source repository owns the branches. forge follows them, hands over a verified merge commit
    /// and never moves a branch itself.
    pub merge: String,
    /// Paths (files, or directories ending in "/") that no submission may change: the build
    /// and test definitions the verification gate relies on belong here.
    pub protected_paths: Vec<String>,
    /// Run in order against the merge result before a protected branch moves. Empty = no gate.
    pub verify: Vec<Step>,
    pub verify_timeout_secs: u64,
    /// Limits of the verify steps and of `cache warm`, where they differ from a workspace's.
    pub verify_limits: Limits,
    #[serde(rename = "action")]
    pub actions: BTreeMap<String, JobCfg>,
}

impl Default for RepoConfig {
    fn default() -> Self {
        RepoConfig {
            limits: Limits::default(),
            ro_binds: vec![],
            env: BTreeMap::new(),
            net: "none".into(),
            caches: vec![],
            merge: "internal".into(),
            protected_paths: vec![],
            verify: vec![],
            verify_timeout_secs: 3600,
            verify_limits: Limits::default(),
            actions: BTreeMap::new(),
        }
    }
}

pub fn load<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match std::fs::read_to_string(path) {
        Ok(s) => toml::from_str(&s).with_context(|| format!("parse {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}
