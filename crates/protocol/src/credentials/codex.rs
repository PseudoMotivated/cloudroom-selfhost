use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase", deny_unknown_fields)]
pub enum AccountHealth {
    Healthy,
    RenewalFailed { reason: String },
}

impl AccountHealth {
    pub fn failed(reason: impl Into<String>) -> Result<Self, String> {
        let reason = reason.into();
        if reason.trim().is_empty() {
            return Err("Empty Codex renewal error".into());
        }
        Ok(Self::RenewalFailed { reason })
    }

    pub fn is_healthy(&self) -> bool {
        matches!(self, Self::Healthy)
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Healthy => None,
            Self::RenewalFailed { reason } => Some(reason.as_str()),
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub id: String,
    pub name: Option<String>,
    pub email: Option<String>,
    pub plan: Option<String>,
    pub account_id: Option<String>,
    pub access_token: String,
    pub refresh_token: String,
    pub id_token: String,
    pub expires_at: Option<i64>,
    pub health: AccountHealth,
    pub refreshed_at: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SavedAccount {
    id: String,
    name: Option<String>,
    email: Option<String>,
    plan: Option<String>,
    account_id: Option<String>,
    access_token: String,
    refresh_token: String,
    id_token: String,
    expires_at: Option<i64>,
    health: AccountHealth,
    refreshed_at: i64,
}

impl TryFrom<SavedAccount> for Account {
    type Error = String;

    fn try_from(saved: SavedAccount) -> Result<Self, String> {
        if saved.id.is_empty() || saved.access_token.is_empty() {
            return Err("Invalid managed Codex account".into());
        }
        let health = match saved.health {
            AccountHealth::Healthy => AccountHealth::Healthy,
            AccountHealth::RenewalFailed { reason } => AccountHealth::failed(reason)?,
        };
        Ok(Self {
            id: saved.id,
            name: saved.name,
            email: saved.email,
            plan: saved.plan,
            account_id: saved.account_id,
            access_token: saved.access_token,
            refresh_token: saved.refresh_token,
            id_token: saved.id_token,
            expires_at: saved.expires_at,
            health,
            refreshed_at: saved.refreshed_at,
        })
    }
}

pub enum Codex<'a> {
    Disconnected,
    Native(&'a Value),
    Managed(&'a Account),
}

pub enum Renewal {
    Current,
    Due,
    Rejected,
}

impl Account {
    pub fn is_healthy(&self) -> bool {
        self.health.is_healthy()
    }

    pub fn renewal(&self, now: i64) -> Renewal {
        if !self.health.is_healthy() || self.refresh_token.is_empty() {
            Renewal::Rejected
        } else if self.expires_at.is_none_or(|t| t <= now + 432_000_000) {
            Renewal::Due
        } else {
            Renewal::Current
        }
    }

    pub fn public(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "email": self.email,
            "plan": self.plan,
            "accountId": self.account_id,
            "accessToken": self.access_token,
            "expiresAt": self.expires_at,
            "error": self.health.reason()
        })
    }

    fn matches_identity(&self, other: &Self) -> bool {
        (!self.refresh_token.is_empty() && self.refresh_token == other.refresh_token)
            || (self.account_id.is_some()
                && self.account_id == other.account_id
                && self.email.is_some()
                && self.email == other.email)
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(try_from = "Saved")]
pub struct Accounts {
    selected: Option<String>,
    accounts: Vec<Account>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    selected: Option<String>,
    accounts: Vec<SavedAccount>,
}

impl TryFrom<Saved> for Accounts {
    type Error = String;

    fn try_from(saved: Saved) -> Result<Self, String> {
        let mut seen = BTreeSet::new();
        let mut accounts = Vec::with_capacity(saved.accounts.len());
        for raw in saved.accounts {
            let account = Account::try_from(raw)?;
            if !seen.insert(account.id.clone()) {
                return Err("Invalid managed Codex account registry".into());
            }
            accounts.push(account);
        }
        if saved.selected.as_ref().is_some_and(|id| !seen.contains(id)) {
            return Err("Invalid managed Codex account registry".into());
        }
        Ok(Self {
            selected: saved.selected,
            accounts,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AddSelection {
    Select,
    KeepCurrent,
    SelectIfUnselected,
}

pub enum AccountEdit {
    Add {
        account: Box<Account>,
        selection: AddSelection,
    },
    Use(Option<String>),
    Remove(String),
    Rename(String, Option<String>),
    Move {
        id: String,
        up: bool,
    },
}

impl Accounts {
    pub fn public(&self) -> Value {
        json!({
            "selected": self.selected,
            "accounts": self.accounts.iter().map(Account::public).collect::<Vec<_>>()
        })
    }

    pub fn source<'a>(&'a self, native: Option<&'a Value>) -> Codex<'a> {
        match self
            .accounts
            .iter()
            .find(|a| Some(&a.id) == self.selected.as_ref())
        {
            Some(a) => Codex::Managed(a),
            None => native.map_or(Codex::Disconnected, Codex::Native),
        }
    }

    pub fn from_settings(raw: &str) -> Result<Self, String> {
        let value: Value =
            serde_json::from_str(raw).map_err(|_| "Invalid settings JSON".to_string())?;
        let object = value
            .as_object()
            .ok_or_else(|| "Invalid settings JSON".to_string())?;
        let Some(accounts) = object.get("codexAccounts").filter(|v| !v.is_null()) else {
            return Ok(Self::default());
        };
        serde_json::from_value(accounts.clone())
            .map_err(|_| "Invalid Codex account registry".to_string())
    }

    pub fn reject_duplicate_native(&self, native: &Value) -> Result<(), String> {
        if self.contains_managed(native) {
            return Err("Native Codex login duplicates a managed Codex account".into());
        }
        Ok(())
    }

    pub fn reject_duplicate_native_json(&self, native_json: &str) -> Result<(), String> {
        let native: Value = serde_json::from_str(native_json)
            .map_err(|_| "Invalid native Codex login JSON".to_string())?;
        self.reject_duplicate_native(&native)
    }

    pub fn contains_managed(&self, native: &Value) -> bool {
        self.accounts.iter().any(|a| {
            native["tokens"]["access_token"] == a.access_token
                || (!a.refresh_token.is_empty()
                    && native["tokens"]["refresh_token"] == a.refresh_token)
        })
    }

    pub fn entries(&self) -> &[Account] {
        &self.accounts
    }

    fn index(&self, id: &str) -> Result<usize, String> {
        self.accounts
            .iter()
            .position(|a| a.id == id)
            .ok_or_else(|| "Unknown Codex account".into())
    }

    pub fn replace(&mut self, account: Account) -> Result<(), String> {
        let i = self.index(&account.id)?;
        self.accounts[i] = account;
        Ok(())
    }

    pub fn edit(&mut self, edit: AccountEdit) -> Result<(), String> {
        match edit {
            AccountEdit::Add { account, selection } => {
                let select = match selection {
                    AddSelection::Select => true,
                    AddSelection::KeepCurrent => false,
                    AddSelection::SelectIfUnselected => self.selected.is_none(),
                };
                if let Some(i) = self
                    .accounts
                    .iter()
                    .position(|a| a.matches_identity(&account))
                {
                    let mut account = *account;
                    account.id = self.accounts[i].id.clone();
                    self.accounts[i] = account;
                    if select {
                        self.selected = Some(self.accounts[i].id.clone());
                    }
                } else {
                    if select {
                        self.selected = Some(account.id.clone());
                    }
                    self.accounts.push(*account);
                }
            }
            AccountEdit::Use(id) => {
                if let Some(id) = &id {
                    self.index(id)?;
                }
                self.selected = id;
            }
            AccountEdit::Remove(id) => {
                self.accounts.remove(self.index(&id)?);
                if self.selected.as_ref() == Some(&id) {
                    self.selected = self.accounts.first().map(|a| a.id.clone());
                }
            }
            AccountEdit::Rename(id, name) => {
                let i = self.index(&id)?;
                self.accounts[i].name = name;
            }
            AccountEdit::Move { id, up } => {
                let i = self.index(&id)?;
                let dest = if up {
                    i.saturating_sub(1)
                } else {
                    (i + 1).min(self.accounts.len() - 1)
                };
                self.accounts.swap(i, dest);
            }
        }
        Ok(())
    }
}
