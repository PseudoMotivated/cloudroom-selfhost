use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxState {
    Running,
    Stopped,
    Missing,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxSummary {
    pub name: String,
    pub status: SandboxState,
    pub core_port: Option<u16>,
    pub gpu_attached: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct InstanceConfig {
    pub name: String,
    pub config: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HostHealth {
    pub ok: bool,
    pub backend: &'static str,
    pub socket_path: String,
    pub os: String,
    pub cpu_count: u32,
    pub cpu_load: f64,
    pub memory_used_bytes: u64,
    pub memory_total_bytes: u64,
    pub disk_available_bytes: u64,
    pub disk_total_bytes: u64,
    pub running: usize,
    pub sandboxes: usize,
}

#[derive(Debug, Clone)]
pub enum SandboxBootstrap {
    Thread(BTreeMap<String, String>),
    Spare,
}

#[derive(Debug, Clone)]
pub struct CreateSandboxOptions {
    pub template: String,
    pub core_port: u16,
    pub callback_port: Option<u16>,
    pub bootstrap: SandboxBootstrap,
    pub profiles: Vec<String>,
    pub memory_limit: Option<String>,
    pub cpu_limit: Option<String>,
    pub pids_limit: Option<String>,
    pub attach_gpu: bool,
    pub storage_pool: Option<String>,
    pub labels: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct CreateCanaryOptions {
    pub template: String,
    pub profile: String,
    pub callback_port: u16,
    pub core_env: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct CreateMachineOptions {
    pub template: String,
    pub machine_gate_port: u16,
    pub profiles: Vec<String>,
    pub memory_limit: Option<String>,
    pub cpu_limit: Option<String>,
    pub pids_limit: Option<String>,
    pub attach_gpu: bool,
    pub storage_pool: Option<String>,
    pub labels: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default)]
pub struct ExecOptions {
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    pub timeout_ms: Option<u64>,
    pub user: Option<u32>,
    pub group: Option<u32>,
    pub stdin: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "lowercase")]
pub enum ExecOutcome {
    Exited {
        exit_code: Option<i32>,
        stdout: String,
        stderr: String,
    },
    TimedOut,
}

impl ExecOutcome {
    #[must_use]
    pub const fn timed_out(&self) -> bool {
        matches!(self, Self::TimedOut)
    }

    #[must_use]
    pub const fn exit_code(&self) -> Option<i32> {
        match self {
            Self::Exited { exit_code, .. } => *exit_code,
            Self::TimedOut => None,
        }
    }

    #[must_use]
    pub fn stdout(&self) -> &str {
        match self {
            Self::Exited { stdout, .. } => stdout,
            Self::TimedOut => "",
        }
    }

    #[must_use]
    pub fn stderr(&self) -> &str {
        match self {
            Self::Exited { stderr, .. } => stderr,
            Self::TimedOut => "",
        }
    }
}
