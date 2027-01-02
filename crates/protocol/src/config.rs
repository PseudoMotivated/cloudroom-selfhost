use crate::credentials::{Access, Accounts, CredentialManifest, ThreadPolicy};
use crate::{AutoDeletePolicy, ThreadAccessLevel, is_valid_launch_key, is_valid_thread_id, sanitize_segment};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigKey {
    Settings,
    ProjectCatalog,
    ThreadPolicy(String),
    MachinePolicy(String),
    CredentialsManifest(String),
}

impl ConfigKey {
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw == "settings" {
            return Ok(Self::Settings);
        }
        if raw == "project_catalog" {
            return Ok(Self::ProjectCatalog);
        }
        if let Some(thread) = raw.strip_prefix("thread-policy.v1.") {
            if !is_valid_thread_id(thread) {
                return Err(format!("Invalid thread policy key: {raw}"));
            }
            return Ok(Self::ThreadPolicy(thread.to_owned()));
        }
        if let Some(key) = raw.strip_prefix("machine-policy.v1.") {
            if !is_valid_launch_key(key) {
                return Err(format!("Invalid machine policy key: {raw}"));
            }
            return Ok(Self::MachinePolicy(key.to_owned()));
        }
        if let Some(name) = raw.strip_prefix("credentials.v1.") {
            if sanitize_segment(name).is_none() {
                return Err(format!("Invalid credentials manifest key: {raw}"));
            }
            return Ok(Self::CredentialsManifest(name.to_owned()));
        }
        Err(format!("Unknown config key: {raw}"))
    }

    pub fn validate_value(&self, raw: &str) -> Result<(), String> {
        match self {
            Self::Settings => validate_settings_json(raw),
            Self::ProjectCatalog => {
                let value: Value = serde_json::from_str(raw)
                    .map_err(|_| "Invalid project_catalog JSON".to_string())?;
                if !value.is_object() {
                    return Err("project_catalog must be a JSON object".into());
                }
                Ok(())
            }
            Self::ThreadPolicy(_) => {
                let policy: ThreadPolicy =
                    serde_json::from_str(raw).map_err(|_| "Invalid thread policy".to_string())?;
                policy.validate()
            }
            Self::MachinePolicy(_) => {
                let _: Access =
                    serde_json::from_str(raw).map_err(|_| "Invalid machine policy".to_string())?;
                Ok(())
            }
            Self::CredentialsManifest(_) => {
                let _: CredentialManifest = serde_json::from_str(raw)
                    .map_err(|_| "Invalid credential manifest".to_string())?;
                Ok(())
            }
        }
    }
}

fn validate_settings_json(raw: &str) -> Result<(), String> {
    let value: Value =
        serde_json::from_str(raw).map_err(|_| "Invalid settings JSON".to_string())?;
    let obj = value
        .as_object()
        .ok_or_else(|| "Invalid settings JSON".to_string())?;
    for (key, val) in obj {
        match key.as_str() {
            "codexAccounts" => {
                if !val.is_null() {
                    serde_json::from_value::<Accounts>(val.clone())
                        .map_err(|_| "Invalid Codex account registry".to_string())?;
                }
            }
            "envMcp" | "automationSettings" => {
                if !val.is_null() && !val.is_object() {
                    return Err(format!("Invalid {key} setting"));
                }
            }
            "envSetup" | "envCommitEmail" => {
                if !val.is_null() && !val.is_string() {
                    return Err(format!("Invalid {key} setting"));
                }
            }
            "envRepos" => {
                if !val.is_null()
                    && val
                        .as_array()
                        .is_none_or(|arr| arr.iter().any(|v| !v.is_string()))
                {
                    return Err("Invalid envRepos setting".into());
                }
            }
            "envRepoSync" => {
                if !val.is_null()
                    && val
                        .as_array()
                        .is_none_or(|arr| arr.iter().any(|v| !v.is_object()))
                {
                    return Err("Invalid envRepoSync setting".into());
                }
            }
            "threadAccessLevel" => {
                if !val.is_null() {
                    let level = val
                        .as_str()
                        .ok_or_else(|| "Invalid threadAccessLevel setting".to_string())?;
                    ThreadAccessLevel::parse(level).map_err(|e| e.to_string())?;
                }
            }
            "autoDeleteDays" => {
                AutoDeletePolicy::from_json(val).map_err(|e| e.to_string())?;
            }
            _ => return Err(format!("Unknown settings field: {key}")),
        }
    }
    Ok(())
}
