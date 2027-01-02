use cloudroom_selfhost_protocol::time::unix_ms_to_iso8601;
use cloudroom_selfhost_protocol::update::{NonEmptyText, TemplateRegistryState};
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};
use serde::Serialize;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub const O_NONBLOCK: i32 = 0o4000;
#[cfg(not(target_arch = "aarch64"))]
pub const O_NOFOLLOW: i32 = 0o400000;
#[cfg(target_arch = "aarch64")]
pub const O_NOFOLLOW: i32 = 0o100000;

const TEMPLATE_STATE_MAX_BYTES: usize = 1024 * 1024;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

pub fn now_iso8601() -> NonEmptyText {
    NonEmptyText::new(unix_ms_to_iso8601(now_ms())).expect("ISO8601 timestamp is non-empty")
}

pub fn now_template_stamp() -> String {
    unix_ms_to_iso8601(now_ms())
        .split_once('.')
        .expect("ISO8601 timestamp includes milliseconds")
        .0
        .replace(['-', 'T', ':'], "")
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(digest(&SHA256, bytes).as_ref())
}

pub fn random_hex_32() -> Result<String, &'static str> {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "random generation failed")?;
    Ok(hex::encode(bytes))
}

pub fn open_regular_read_nofollow(path: &Path) -> Result<Option<File>, String> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("opening {}: {error}", path.display())),
    };
    if !file
        .metadata()
        .map_err(|error| format!("inspecting {}: {error}", path.display()))?
        .is_file()
    {
        return Err(format!("{} must be a regular file", path.display()));
    }
    Ok(Some(file))
}

pub fn read_regular_string_nofollow(
    path: &Path,
    max_bytes: usize,
) -> Result<Option<String>, String> {
    let Some(file) = open_regular_read_nofollow(path)? else {
        return Ok(None);
    };
    let limit = (max_bytes as u64).saturating_add(1);
    let mut bytes = Vec::new();
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
    if bytes.len() > max_bytes {
        return Err(format!("{} exceeds {max_bytes} bytes", path.display()));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|error| format!("{} is not valid UTF-8: {error}", path.display()))
}

pub fn open_regular_write_nofollow(path: &Path, mode: u32) -> Result<File, String> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(mode)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)
        .map_err(|error| format!("opening {}: {error}", path.display()))?;
    if !file
        .metadata()
        .map_err(|error| format!("inspecting {}: {error}", path.display()))?
        .is_file()
    {
        return Err(format!("{} must be a regular file", path.display()));
    }
    Ok(file)
}

pub fn state_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn ensure_regular_or_absent(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(()),
        Ok(_) => Err(format!("{} must be a regular file", path.display())),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("inspecting {}: {err}", path.display())),
    }
}

pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T, mode: u32) -> Result<(), String> {
    ensure_regular_or_absent(path)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;
    }
    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("state.json");
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{suffix}"));
    let mut encoded =
        serde_json::to_vec_pretty(value).map_err(|e| format!("json encode failed: {e}"))?;
    encoded.push(b'\n');

    let write = || -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp_path)?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.write_all(&encoded)?;
        file.sync_all()?;
        fs::rename(&tmp_path, path)?;
        File::open(state_directory(path))?.sync_all()
    };
    write().map_err(|err| {
        let _ = fs::remove_file(&tmp_path);
        format!("failed to atomically write {}: {err}", path.display())
    })
}

pub fn lock_template_directory(path: &Path, exclusive: bool) -> Result<Option<File>, String> {
    let dir = state_directory(path);
    let lock = match File::open(dir) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound && !exclusive => return Ok(None),
        Err(err) => {
            return Err(format!(
                "cannot open template directory {}: {err}",
                dir.display()
            ));
        }
    };
    if exclusive {
        lock.lock()
    } else {
        lock.lock_shared()
    }
    .map_err(|e| format!("cannot lock template directory {}: {e}", dir.display()))?;
    Ok(Some(lock))
}

pub fn read_template_state(path: &Path) -> Result<Option<TemplateRegistryState>, String> {
    let Some(raw) = read_regular_string_nofollow(path, TEMPLATE_STATE_MAX_BYTES)? else {
        return Ok(None);
    };
    let parsed: TemplateRegistryState = serde_json::from_str(&raw)
        .map_err(|e| format!("invalid template state in {}: {e}", path.display()))?;
    Ok(Some(parsed))
}
