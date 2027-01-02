use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Access {
    Default {
        mac: bool,
    },
    Restricted {
        keys: BTreeSet<String>,
        mac: bool,
    },
    Named(String),
}

impl Access {
    pub fn from_parts(
        environment: Option<String>,
        keys: Option<Vec<String>>,
        mac: bool,
    ) -> Result<Self, String> {
        if let Some(id) = environment {
            if id.trim().is_empty() {
                return Err("Empty environment id".into());
            }
            return Ok(Self::Named(id));
        }
        match keys {
            None => Ok(Self::Default { mac }),
            Some(keys) => {
                for key in &keys {
                    if key != ".env" {
                        crate::validate_env_key(key).map_err(|e| e.to_string())?;
                    }
                }
                Ok(Self::Restricted {
                    keys: keys.into_iter().collect(),
                    mac,
                })
            }
        }
    }

    pub fn validate_stored(
        environment: Option<&str>,
        secrets_json: Option<&str>,
        mac: bool,
    ) -> Result<Self, String> {
        let keys = secrets_json
            .map(|raw| {
                serde_json::from_str::<Vec<String>>(raw)
                    .map_err(|_| "Invalid sandbox secrets_json".to_string())
            })
            .transpose()?;
        if environment.is_some() && (mac || keys.as_ref().is_some_and(|k| !k.is_empty())) {
            return Err("Named sandbox environment cannot carry secrets or mac access".into());
        }
        Self::from_parts(environment.map(str::to_owned), keys, mac)
    }

    pub fn delegate(&self, requested: Self) -> Result<Self, String> {
        let mac = self.mac() && requested.mac();
        match (self, requested) {
            (Self::Named(a), Self::Named(b)) if a != &b => {
                Err("Cannot delegate another environment".into())
            }
            (Self::Named(a), _) => Ok(Self::Named(a.clone())),
            (Self::Restricted { .. }, Self::Named(_)) => {
                Err("Cannot change a restricted environment".into())
            }
            (_, Self::Named(b)) => Ok(Self::Named(b)),
            (Self::Default { .. }, Self::Default { .. }) => Ok(Self::Default { mac }),
            (Self::Restricted { keys, .. }, Self::Default { .. }) => Ok(Self::Restricted {
                keys: keys.clone(),
                mac,
            }),
            (Self::Default { .. }, Self::Restricted { keys, .. }) => {
                Ok(Self::Restricted { keys, mac })
            }
            (Self::Restricted { keys, .. }, Self::Restricted { keys: other, .. }) => {
                Ok(Self::Restricted {
                    keys: keys.intersection(&other).cloned().collect(),
                    mac,
                })
            }
        }
    }

    pub fn grant(&self, grant: Grant) -> Result<Self, String> {
        match (self, grant) {
            (Self::Named(_), _) => {
                Err("Named environments cannot inherit default credentials".into())
            }
            (Self::Restricted { keys, .. }, Grant::Mac) => Ok(Self::Restricted {
                keys: keys.clone(),
                mac: true,
            }),
            _ => Ok(Self::Default { mac: true }),
        }
    }

    pub fn mac(&self) -> bool {
        match self {
            Self::Default { mac } | Self::Restricted { mac, .. } => *mac,
            Self::Named(_) => false,
        }
    }

    pub fn keys(&self) -> Option<Vec<String>> {
        match self {
            Self::Default { .. } => None,
            Self::Restricted { keys, .. } => Some(keys.iter().cloned().collect()),
            Self::Named(_) => Some(vec![]),
        }
    }

    pub fn environment(&self) -> Option<&str> {
        match self {
            Self::Named(id) => Some(id),
            _ => None,
        }
    }

    pub fn allows(&self, key: &str) -> bool {
        match self {
            Self::Default { .. } => true,
            Self::Restricted { keys, .. } => keys.contains(key),
            Self::Named(_) => false,
        }
    }

    pub fn providers(&self) -> bool {
        matches!(self, Self::Default { .. })
    }
}

pub enum Grant {
    Mac,
    Unlock,
}

#[derive(Clone, Copy)]
pub enum Workload<'a> {
    Thread(&'a Access),
    Machine(&'a Access),
    Spare,
}

pub enum Materialization<'a> {
    Bare,
    Providers,
    ThreadEnvironment(&'a Access),
    FullThread,
}

impl<'a> Workload<'a> {
    pub fn plan(self) -> Materialization<'a> {
        match self {
            Self::Spare => Materialization::Bare,
            Self::Machine(access) if access.providers() => Materialization::Providers,
            Self::Machine(_) => Materialization::Bare,
            Self::Thread(access) if access.providers() => Materialization::FullThread,
            Self::Thread(access) => Materialization::ThreadEnvironment(access),
        }
    }
}
