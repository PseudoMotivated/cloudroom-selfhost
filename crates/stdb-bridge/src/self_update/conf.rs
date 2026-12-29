use super::{DEFAULT_REPO, O_NOFOLLOW, O_NONBLOCK};
use cloudroom_selfhost_protocol::update::{GitRepo, SemVer, TemplateName};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, ErrorKind};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub(super) struct Config {
    pub allowed_repos: Vec<GitRepo>,
    pub sandbox_profile: String,
    pub legacy_template_name: String,
    pub stdb_db: String,
    pub local_selfhost_repo: String,
    pub local_release_dir: String,
    pub template_base_image: String,
    pub core_version_default: String,
    pub template_core_bin: String,
    pub template_core_install_dir: String,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, String> {
        let mut config = Self {
            allowed_repos: vec![GitRepo::new(DEFAULT_REPO).expect("default repository is valid")],
            sandbox_profile: super::env_value("CLOUDROOM_SANDBOX_PROFILE", "cloudroom-sandbox"),
            legacy_template_name: super::env_value(
                "CLOUDROOM_SANDBOX_TEMPLATE",
                "cloudroom-sandbox",
            ),
            stdb_db: super::env_value("SPACETIMEDB_DB", "cloudroom"),
            local_selfhost_repo: String::new(),
            local_release_dir: String::new(),
            template_base_image: String::new(),
            core_version_default: String::new(),
            template_core_bin: String::new(),
            template_core_install_dir: String::new(),
        };
        let open = || {
            OpenOptions::new()
                .read(true)
                .custom_flags(O_NOFOLLOW | O_NONBLOCK)
                .open(path)
        };
        let invalid = |reason: &dyn std::fmt::Display| format!("{}: {reason}", path.display());
        let file = match open() {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(config),
            Err(error) => return Err(invalid(&error)),
        };
        if !file.metadata().map_err(|error| invalid(&error))?.is_file() {
            return Err(invalid(&"configuration must be a regular file"));
        }
        let mut keys = std::collections::BTreeSet::new();
        for (index, line) in BufReader::new(file).lines().enumerate() {
            let at_line = |reason: &dyn std::fmt::Display| {
                format!("{}:{}: {reason}", path.display(), index + 1)
            };
            let line = line.map_err(|error| at_line(&error))?;
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, value) = line
                .split_once('=')
                .ok_or_else(|| at_line(&"expected KEY=VALUE"))?;
            if !keys.insert(key.to_owned()) {
                return Err(at_line(&"duplicate configuration key"));
            }
            let value = literal(value).ok_or_else(|| at_line(&"invalid configuration value"))?;
            config.set(key, value).map_err(|error| at_line(&error))?;
        }
        Ok(config)
    }

    fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        let invalid = || format!("invalid value for {key}");
        let target = match key {
            "ALLOWED_REPOS" => {
                self.allowed_repos = value
                    .split(|c: char| c == ',' || c.is_ascii_whitespace())
                    .filter(|repo| !repo.is_empty())
                    .map(|repo| GitRepo::new(repo).map_err(|_| invalid()))
                    .collect::<Result<_, _>>()?;
                return Ok(());
            }
            "SANDBOX_PROFILE" if identifier(value, "_.-") => &mut self.sandbox_profile,
            "LEGACY_TEMPLATE_NAME"
                if TemplateName::new(value).is_ok_and(|name| name.as_str() == value) =>
            {
                &mut self.legacy_template_name
            }
            "STDB_DB" if identifier(value, "_-") => &mut self.stdb_db,
            "LOCAL_SELFHOST_REPO" if optional_path(value) => &mut self.local_selfhost_repo,
            "LOCAL_RELEASE_DIR" if optional_path(value) => &mut self.local_release_dir,
            "TEMPLATE_BASE_IMAGE" if value.is_empty() || identifier(value, "_./:+@-") => {
                &mut self.template_base_image
            }
            "CORE_VERSION_DEFAULT"
                if value.is_empty()
                    || SemVer::new(value).is_ok_and(|version| version.as_str() == value) =>
            {
                &mut self.core_version_default
            }
            "TEMPLATE_CORE_BIN" if optional_path(value) => &mut self.template_core_bin,
            "TEMPLATE_CORE_INSTALL_DIR" if optional_path(value) => {
                &mut self.template_core_install_dir
            }
            "SANDBOX_PROFILE"
            | "LEGACY_TEMPLATE_NAME"
            | "STDB_DB"
            | "LOCAL_SELFHOST_REPO"
            | "LOCAL_RELEASE_DIR"
            | "TEMPLATE_BASE_IMAGE"
            | "CORE_VERSION_DEFAULT"
            | "TEMPLATE_CORE_BIN"
            | "TEMPLATE_CORE_INSTALL_DIR" => return Err(invalid()),
            _ => return Err("unallowlisted configuration key".to_owned()),
        };
        *target = value.to_owned();
        Ok(())
    }
}

fn literal(raw: &str) -> Option<&str> {
    let value = if let Some(quoted) = raw.strip_prefix('"') {
        quoted.strip_suffix('"')?
    } else if let Some(quoted) = raw.strip_prefix('\'') {
        quoted.strip_suffix('\'')?
    } else {
        if raw.contains(char::is_whitespace) {
            return None;
        }
        raw
    };
    value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b" _./,:+@-".contains(&byte))
        .then_some(value)
}

fn identifier(value: &str, punctuation: &str) -> bool {
    value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || punctuation.as_bytes().contains(&byte))
}

fn optional_path(value: &str) -> bool {
    value.is_empty() || (Path::new(value).is_absolute() && value.trim_end() == value)
}
