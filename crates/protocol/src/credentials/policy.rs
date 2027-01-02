use super::{Access, Provider, Stamp};
use crate::{is_valid_thread_id, validate_non_empty};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadPolicy {
    pub access: Access,
    pub parent: Option<String>,
    pub store: String,
    pub session: Option<String>,
    pub generation: u64,
}

impl ThreadPolicy {
    pub fn validate(&self) -> Result<(), String> {
        validate_non_empty("store", &self.store).map_err(|e| e.to_string())?;
        if let Some(parent) = &self.parent
            && !is_valid_thread_id(parent)
        {
            return Err("Invalid thread policy parent".into());
        }
        if let Some(session) = &self.session {
            validate_non_empty("session", session).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialManifest {
    pub providers: BTreeMap<Provider, Stamp>,
    pub environment: Option<String>,
    pub servers: Option<String>,
    pub names: Vec<String>,
    pub email: Option<String>,
}
