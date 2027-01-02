use cloudroom_selfhost_protocol::credentials::Accounts;
use cloudroom_selfhost_protocol::{validate_env_key, validate_env_value};
use spacetimedb::{ReducerContext, Table};

use super::{map_err, timestamp_to_ms, validate_non_empty};
use crate::tables::{ConfigEntry, EnvSecret, LoginEntry, config_entry, env_secret, login_entry};

fn validate_settings_write(ctx: &ReducerContext, value_json: &str) -> Result<(), String> {
    let accounts = Accounts::from_settings(value_json)?;
    if let Some(native_row) = ctx.db.login_entry().name().find("codex".to_string()) {
        accounts.reject_duplicate_native_json(&native_row.payload_json)?;
    }
    Ok(())
}

fn validate_codex_login_write(ctx: &ReducerContext, payload_json: &str) -> Result<(), String> {
    if let Some(settings_row) = ctx.db.config_entry().key().find("settings".to_string()) {
        let accounts = Accounts::from_settings(&settings_row.value_json)?;
        accounts.reject_duplicate_native_json(payload_json)?;
    } else {
        Accounts::default().reject_duplicate_native_json(payload_json)?;
    }
    Ok(())
}

pub(crate) fn seed_config_if_missing(
    ctx: &ReducerContext,
    key: &str,
    value_json: &str,
    now_ms: i64,
) {
    if ctx.db.config_entry().key().find(key.to_string()).is_none() {
        ctx.db.config_entry().insert(ConfigEntry {
            key: key.to_string(),
            value_json: value_json.to_string(),
            updated_at_ms: now_ms,
        });
    }
}

#[spacetimedb::reducer]
pub fn set_config(
    ctx: &ReducerContext,
    key: String,
    value_json: String,
) -> Result<(), String> {
    validate_non_empty("key", &key).map_err(map_err)?;
    if key == "settings" {
        validate_settings_write(ctx, &value_json)?;
    }
    let now_ms = timestamp_to_ms(ctx.timestamp);
    let row = ConfigEntry {
        key: key.clone(),
        value_json,
        updated_at_ms: now_ms,
    };
    if ctx.db.config_entry().key().find(&key).is_some() {
        ctx.db.config_entry().key().update(row);
    } else {
        ctx.db.config_entry().insert(row);
    }
    Ok(())
}

#[spacetimedb::reducer]
pub fn set_env_secret(
    ctx: &ReducerContext,
    key: String,
    value: String,
) -> Result<(), String> {
    validate_env_key(&key).map_err(map_err)?;
    validate_env_value(&value).map_err(map_err)?;
    let now_ms = timestamp_to_ms(ctx.timestamp);
    let row = EnvSecret {
        key: key.clone(),
        value,
        updated_at_ms: now_ms,
    };
    if ctx.db.env_secret().key().find(&key).is_some() {
        ctx.db.env_secret().key().update(row);
    } else {
        ctx.db.env_secret().insert(row);
    }
    Ok(())
}

#[spacetimedb::reducer]
pub fn delete_env_secret(ctx: &ReducerContext, key: String) -> Result<(), String> {
    validate_non_empty("key", &key).map_err(map_err)?;
    ctx.db.env_secret().key().delete(&key);
    Ok(())
}

#[spacetimedb::reducer]
pub fn set_login(
    ctx: &ReducerContext,
    name: String,
    payload_json: String,
) -> Result<(), String> {
    validate_non_empty("name", &name).map_err(map_err)?;
    if name == "codex" {
        validate_codex_login_write(ctx, &payload_json)?;
    }
    let now_ms = timestamp_to_ms(ctx.timestamp);
    let row = LoginEntry {
        name: name.clone(),
        payload_json,
        updated_at_ms: now_ms,
    };
    if ctx.db.login_entry().name().find(&name).is_some() {
        ctx.db.login_entry().name().update(row);
    } else {
        ctx.db.login_entry().insert(row);
    }
    Ok(())
}

#[spacetimedb::reducer]
pub fn delete_login(ctx: &ReducerContext, name: String) -> Result<(), String> {
    validate_non_empty("name", &name).map_err(map_err)?;
    ctx.db.login_entry().name().delete(&name);
    Ok(())
}
