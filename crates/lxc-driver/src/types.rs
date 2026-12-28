use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

use serde::{Deserialize, Serialize};

use crate::error::LxcError;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LxcBackendKind {
    Incus,
    Lxd,
}

impl LxcBackendKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Incus => "incus",
            Self::Lxd => "lxd",
        }
    }
}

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostHealth {
    pub ok: bool,
    pub backend: LxcBackendKind,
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

#[derive(Debug, Clone, Default)]
pub struct ExecOptions {
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    pub timeout_ms: Option<u64>,
    pub user: Option<u32>,
}

/// Result of executing a command inside an LXC sandbox.
/// Outcome of executing a command inside a container (a timed-out command has no exit code).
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

pub type ExecResult = ExecOutcome;

pub trait SandboxDriver: Send + Sync {
    fn backend(&self) -> LxcBackendKind;
    fn socket_path(&self) -> &str;
    fn health(&self) -> BoxFuture<'_, Result<HostHealth, LxcError>>;
    fn list(&self, prefix: Option<&str>) -> BoxFuture<'_, Result<Vec<SandboxSummary>, LxcError>>;
    fn status(&self, name: &str) -> BoxFuture<'_, Result<SandboxState, LxcError>>;
    fn get_core_port(&self, name: &str) -> BoxFuture<'_, Result<Option<u16>, LxcError>>;
    fn create(
        &self,
        name: &str,
        options: CreateSandboxOptions,
    ) -> BoxFuture<'_, Result<(String, u16), LxcError>>;
    fn start(&self, name: &str) -> BoxFuture<'_, Result<(), LxcError>>;
    fn stop(&self, name: &str, force: bool) -> BoxFuture<'_, Result<(), LxcError>>;
    fn delete(&self, name: &str) -> BoxFuture<'_, Result<(), LxcError>>;
    fn exec(
        &self,
        name: &str,
        command: Vec<String>,
        options: ExecOptions,
    ) -> BoxFuture<'_, Result<ExecResult, LxcError>>;
    fn push_file(
        &self,
        name: &str,
        remote_path: &str,
        content: Vec<u8>,
        mode: Option<&str>,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> BoxFuture<'_, Result<(), LxcError>>;
    fn pull_file(&self, name: &str, remote_path: &str) -> BoxFuture<'_, Result<Vec<u8>, LxcError>>;
    fn allocate_port(&self, used_ports: &[u16]) -> BoxFuture<'_, Result<u16, LxcError>>;
}
