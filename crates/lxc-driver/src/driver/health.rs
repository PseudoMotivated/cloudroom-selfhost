use http::Method;
use serde::Deserialize;

use crate::client::{LxcRequestOptions, encode_uri_component};
use crate::error::LxcError;
use crate::types::{HostHealth, SandboxState};

use super::LxcSandboxDriver;

#[derive(Debug, Deserialize)]
struct LxcServerInfo {
    #[serde(default)]
    environment: Option<LxcServerEnvironment>,
}

#[derive(Debug, Deserialize)]
struct LxcServerEnvironment {
    #[serde(default)]
    os_name: Option<String>,
    #[serde(default)]
    os_version: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LxcResources {
    #[serde(default)]
    cpu: Option<LxcCpuResources>,
    #[serde(default)]
    memory: Option<LxcMemoryResources>,
    #[serde(default)]
    storage: Option<LxcStorageResources>,
}

#[derive(Debug, Deserialize)]
struct LxcCpuResources {
    #[serde(default)]
    total: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct LxcMemoryResources {
    #[serde(default)]
    used: Option<u64>,
    #[serde(default)]
    total: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct LxcStorageResources {
    #[serde(default)]
    disks: Vec<LxcDiskResource>,
}

#[derive(Debug, Deserialize)]
struct LxcDiskResource {
    #[serde(default)]
    size: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct LxcStoragePool {
    name: String,
    #[serde(default)]
    driver: String,
}

#[derive(Debug, Deserialize)]
struct LxcStoragePoolResources {
    #[serde(default)]
    space: Option<LxcStorageSpace>,
}

#[derive(Debug, Deserialize)]
struct LxcStorageSpace {
    #[serde(default)]
    used: Option<u64>,
    #[serde(default)]
    total: Option<u64>,
}

async fn read_proc_loadavg() -> f64 {
    let Ok(content) = tokio::fs::read_to_string("/proc/loadavg").await else {
        return 0.0;
    };
    let Some(first) = content.split_whitespace().next() else {
        return 0.0;
    };
    let Ok(val) = first.parse::<f64>() else {
        return 0.0;
    };
    (val * 1000.0).round() / 1000.0
}

async fn read_proc_meminfo() -> (u64, u64) {
    let Ok(content) = tokio::fs::read_to_string("/proc/meminfo").await else {
        return (0, 0);
    };
    let mut total_kib = 0u64;
    let mut available_kib = 0u64;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kib = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            available_kib = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    let total = total_kib.saturating_mul(1024);
    let avail = available_kib.saturating_mul(1024);
    (total.saturating_sub(avail), total)
}

impl LxcSandboxDriver {
    async fn resolve_storage_pool(&self, configured_pool: Option<&str>) -> Option<String> {
        if let Some(pool) = configured_pool.map(str::trim).filter(|s| !s.is_empty()) {
            return Some(pool.to_owned());
        }
        let pools = self
            .client
            .sync::<Vec<LxcStoragePool>>(
                Method::GET,
                "/1.0/storage-pools?recursion=1",
                LxcRequestOptions::default(),
            )
            .await
            .ok()
            .flatten()?;
        pools
            .into_iter()
            .find(|pool| matches!(pool.driver.as_str(), "btrfs" | "zfs"))
            .map(|pool| pool.name)
    }

    async fn query_storage_space(
        &self,
        configured_pool: Option<&str>,
        resources: Option<&LxcResources>,
    ) -> (u64, u64) {
        if let Some(pool) = self.resolve_storage_pool(configured_pool).await {
            let path = format!("/1.0/storage-pools/{}/resources", encode_uri_component(&pool));
            if let Ok(Some(pool_res)) = self
                .client
                .sync::<LxcStoragePoolResources>(Method::GET, &path, LxcRequestOptions::default())
                .await
                && let Some(space) = pool_res.space
                && let Some(total) = space.total
            {
                let used = space.used.unwrap_or(0);
                return (total.saturating_sub(used), total);
            }
        }

        let total = resources
            .and_then(|r| r.storage.as_ref())
            .map(|s| {
                s.disks
                    .iter()
                    .filter_map(|d| d.size)
                    .fold(0u64, u64::saturating_add)
            })
            .unwrap_or(0);
        (0, total)
    }

    pub async fn health(&self, storage_pool: Option<&str>) -> Result<HostHealth, LxcError> {
        let server_info = self
            .client
            .sync::<LxcServerInfo>(Method::GET, "/1.0", LxcRequestOptions::default())
            .await?;

        let resources = self
            .client
            .sync::<LxcResources>(Method::GET, "/1.0/resources", LxcRequestOptions::default())
            .await
            .ok()
            .flatten();

        let sandboxes = self.list(None).await?;

        let os_parts: Vec<&str> = server_info
            .as_ref()
            .and_then(|info| info.environment.as_ref())
            .map(|env| {
                [env.os_name.as_deref(), env.os_version.as_deref()]
                    .into_iter()
                    .flatten()
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let os = if os_parts.is_empty() {
            std::env::consts::OS.to_owned()
        } else {
            os_parts.join(" ")
        };

        let cpu_count = resources
            .as_ref()
            .and_then(|r| r.cpu.as_ref())
            .and_then(|c| c.total)
            .filter(|&n| n > 0)
            .unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map(|n| n.get() as u32)
                    .unwrap_or(1)
            });
        let cpu_load = read_proc_loadavg().await;

        let (proc_used, proc_total) = read_proc_meminfo().await;
        let memory_total_bytes = resources
            .as_ref()
            .and_then(|r| r.memory.as_ref())
            .and_then(|m| m.total)
            .filter(|&n| n > 0)
            .unwrap_or(proc_total);
        let memory_used_bytes = resources
            .as_ref()
            .and_then(|r| r.memory.as_ref())
            .and_then(|m| m.used)
            .unwrap_or(proc_used);

        let (disk_available_bytes, disk_total_bytes) = self
            .query_storage_space(storage_pool, resources.as_ref())
            .await;

        let running = sandboxes
            .iter()
            .filter(|s| s.status == SandboxState::Running)
            .count();

        Ok(HostHealth {
            ok: true,
            backend: "lxd",
            socket_path: self.socket_path().to_owned(),
            os,
            cpu_count,
            cpu_load,
            memory_used_bytes,
            memory_total_bytes,
            disk_available_bytes,
            disk_total_bytes,
            running,
            sandboxes: sandboxes.len(),
        })
    }
}
