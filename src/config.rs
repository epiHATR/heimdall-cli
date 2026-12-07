//! Where the API key, server and per-station defaults come from.
//!
//! Precedence: command-line flag > environment variable > config file > built-in default.
//!
//! The config file is the first of these that applies (a whole file; settings aren't merged):
//!
//! 1. `$HEIMDALL_CONFIG`
//! 2. `.heimdall/config.json` in the current folder
//! 3. `~/.heimdall/config.json`
//!
//! Until the home file exists, the old location `~/.config/heimdall/config.json` is still read.
//! `heimdall configure` writes the file in use with owner-only permissions, so the key stays out of
//! shell history.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::error::{Error, Result};

/// The public Heimdall server. A self-hosted one is set with `heimdall configure --api-url`.
pub const DEFAULT_API_URL: &str = "https://api.geostationary.dev";

pub type Config = Map<String, Value>;

fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn home() -> PathBuf {
    env_var("HOME")
        .or_else(|| env_var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn expand_user(path: &str) -> PathBuf {
    if path == "~" {
        home()
    } else if let Some(rest) = path.strip_prefix("~/") {
        home().join(rest)
    } else {
        PathBuf::from(path)
    }
}

const DIR: &str = ".heimdall";
const FILE: &str = "config.json";

/// `.heimdall/config.json` in the current folder.
pub fn local_path() -> PathBuf {
    Path::new(DIR).join(FILE)
}

/// `~/.heimdall/config.json`.
pub fn home_path() -> PathBuf {
    home().join(DIR).join(FILE)
}

/// Where versions before 0.2 kept the config.
fn legacy_path() -> PathBuf {
    let base = env_var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"));
    base.join("heimdall").join(FILE)
}

/// The config file in use: read by every command, written by `heimdall configure`.
pub fn config_path() -> PathBuf {
    if let Some(path) = env_var("HEIMDALL_CONFIG") {
        return expand_user(&path);
    }
    let local = local_path();
    if local.is_file() {
        return local;
    }
    let home = home_path();
    if !home.exists() && legacy_path().is_file() {
        return legacy_path();
    }
    home
}

/// Where `heimdall configure` saves: the file in use, except that an old-location file moves home.
pub fn save_path() -> PathBuf {
    let path = config_path();
    if path == legacy_path() && env_var("HEIMDALL_CONFIG").is_none() {
        home_path()
    } else {
        path
    }
}

/// Every config file heimdall may read, in order of precedence, each once: what `logout --all` removes.
pub fn all_paths() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    let candidates = env_var("HEIMDALL_CONFIG")
        .map(|p| expand_user(&p))
        .into_iter()
        .chain([local_path(), home_path(), legacy_path()]);
    for path in candidates {
        let same = |p: &PathBuf| std::path::absolute(p).ok() == std::path::absolute(&path).ok();
        if !paths.iter().any(same) {
            paths.push(path);
        }
    }
    paths
}

/// Delete a config file, and its `.heimdall` (or old `heimdall`) folder if that's left empty.
/// False when there was no file.
pub fn remove(path: &Path) -> Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(Error::fatal(format!(
                "heimdall: can't remove {}: {e}",
                path.display()
            )));
        }
    }
    if let Some(dir) = path.parent().filter(|d| {
        matches!(
            d.file_name().and_then(|n| n.to_str()),
            Some(DIR | "heimdall")
        )
    }) {
        let _ = fs::remove_dir(dir); // only succeeds when empty
    }
    Ok(true)
}

pub fn load() -> Result<Config> {
    let path = config_path();
    let unreadable = |e: &dyn std::fmt::Display| {
        Error::fatal(format!("heimdall: can't read {}: {e}", path.display()))
    };
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(unreadable(&e)),
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Ok(Map::new()),
        Err(e) => Err(unreadable(&e)),
    }
}

/// The value with every object's keys sorted, as the config file is written.
fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), sorted(&map[k])))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

pub fn save(cfg: &Config, path: PathBuf) -> Result<PathBuf> {
    let failed =
        |e: std::io::Error| Error::fatal(format!("heimdall: can't write {}: {e}", path.display()));
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(failed)?;
    }
    let mut text =
        serde_json::to_string_pretty(&sorted(&Value::Object(cfg.clone()))).expect("JSON");
    text.push('\n');
    write_private(&path, text.as_bytes()).map_err(failed)?;
    Ok(path)
}

/// Write a file readable only by its owner: it holds an API key.
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(0o600);
        let mut file = options.open(path)?;
        file.write_all(data)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let mut file = options.open(path)?;
        file.write_all(data)?;
    }
    Ok(())
}

fn cfg_str<'a>(cfg: &'a Config, key: &str) -> Option<&'a str> {
    cfg.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

pub fn api_url(flag: Option<&str>, cfg: &Config) -> String {
    flag.filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| env_var("HEIMDALL_API_URL"))
        .or_else(|| cfg_str(cfg, "api_url").map(str::to_owned))
        .unwrap_or_else(|| DEFAULT_API_URL.to_owned())
}

pub fn api_key(flag: Option<&str>, cfg: &Config) -> Option<String> {
    flag.filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| env_var("HEIMDALL_API_KEY"))
        .or_else(|| cfg_str(cfg, "api_key").map(str::to_owned))
}

/// The key as it may be shown on screen: `hmd_abcdef12_…`.
pub fn mask(key: Option<&str>) -> String {
    let Some(key) = key.filter(|k| !k.is_empty()) else {
        return "(none)".to_owned();
    };
    let parts: Vec<&str> = key.split('_').collect();
    if parts.len() == 3 {
        format!("{}_{}_…", parts[0], parts[1])
    } else {
        format!("{}…", key.chars().take(6).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_keys() {
        assert_eq!(mask(Some("hmd_abcdef12_secret")), "hmd_abcdef12_…");
        assert_eq!(mask(Some("plainkey123")), "plaink…");
        assert_eq!(mask(None), "(none)");
        assert_eq!(mask(Some("")), "(none)");
    }

    #[test]
    fn sorts_nested_keys() {
        let v: Value = serde_json::from_str(r#"{"b": 1, "a": {"d": 2, "c": 3}}"#).unwrap();
        assert_eq!(
            serde_json::to_string(&sorted(&v)).unwrap(),
            r#"{"a":{"c":3,"d":2},"b":1}"#
        );
    }
}
