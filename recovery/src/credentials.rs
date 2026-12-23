//! The read-only key, never from the config file.
//!
//! Precedence: `NOARK_RECOVERY_*` environment variables, then `AWS_*`, then
//! `storage.credentials_file` (`KEY=VALUE` lines, mode 0600). The writer's
//! `NOARK_ACCESS_KEY_ID` is deliberately not read: the companion must run with
//! its own key, which can list and read but not write.

use std::fmt;
use std::path::{Path, PathBuf};

const KEY_ID_VARS: [&str; 2] = ["NOARK_RECOVERY_ACCESS_KEY_ID", "AWS_ACCESS_KEY_ID"];
const SECRET_VARS: [&str; 2] = ["NOARK_RECOVERY_SECRET_ACCESS_KEY", "AWS_SECRET_ACCESS_KEY"];
const TOKEN_VARS: [&str; 2] = ["NOARK_RECOVERY_SESSION_TOKEN", "AWS_SESSION_TOKEN"];

#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"<redacted>")
            .field("session_token", &self.session_token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CredentialsError {
    #[error(
        "no credentials: set NOARK_RECOVERY_ACCESS_KEY_ID and NOARK_RECOVERY_SECRET_ACCESS_KEY, or storage.credentials_file"
    )]
    Missing,
    #[error("cannot read credentials file {path} ({kind})")]
    Read { path: PathBuf, kind: std::io::ErrorKind },
    #[error("credentials file {path} is accessible by group/other; chmod 0600 it")]
    Permissions { path: PathBuf },
    #[error("credentials file {path} line {line}: expected KEY=VALUE")]
    Malformed { path: PathBuf, line: usize },
    #[error("credentials file {path} lacks {key}")]
    MissingKey { path: PathBuf, key: &'static str },
}

/// `env` is injected so tests never mutate the process environment.
pub fn load(
    env: impl Fn(&str) -> Option<String>,
    file: Option<&Path>,
) -> Result<Credentials, CredentialsError> {
    let lookup = |vars: &[&str]| vars.iter().find_map(|v| env(v).filter(|s| !s.is_empty()));
    if let (Some(id), Some(secret)) = (lookup(&KEY_ID_VARS), lookup(&SECRET_VARS)) {
        return Ok(Credentials {
            access_key_id: id,
            secret_access_key: secret,
            session_token: lookup(&TOKEN_VARS),
        });
    }
    match file {
        Some(path) => load_file(path),
        None => Err(CredentialsError::Missing),
    }
}

pub fn load_from_process_env(file: Option<&Path>) -> Result<Credentials, CredentialsError> {
    load(|k| std::env::var(k).ok(), file)
}

fn load_file(path: &Path) -> Result<Credentials, CredentialsError> {
    let text = read_private(path).map_err(|e| match e {
        PrivateError::Shared => CredentialsError::Permissions { path: path.into() },
        PrivateError::Io(kind) => CredentialsError::Read { path: path.into(), kind },
    })?;
    let mut entries = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=').filter(|(key, _)| !key.trim().is_empty()) else {
            return Err(CredentialsError::Malformed { path: path.into(), line: index + 1 });
        };
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(value);
        entries.push((key.trim().to_string(), value.to_string()));
    }
    let get = |vars: &[&str]| {
        vars.iter().find_map(|v| entries.iter().find(|(k, _)| k == v).map(|(_, v)| v.clone()))
    };
    let missing = |key| CredentialsError::MissingKey { path: path.into(), key };
    Ok(Credentials {
        access_key_id: get(&KEY_ID_VARS).ok_or_else(|| missing(KEY_ID_VARS[0]))?,
        secret_access_key: get(&SECRET_VARS).ok_or_else(|| missing(SECRET_VARS[0]))?,
        session_token: get(&TOKEN_VARS),
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum PrivateError {
    /// Group or other may access the file.
    Shared,
    Io(std::io::ErrorKind),
}

/// Read a secret-bearing file only when nobody but the owner can access it.
pub fn read_private(path: &Path) -> Result<String, PrivateError> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = std::fs::metadata(path).map_err(|e| PrivateError::Io(e.kind()))?;
    if metadata.permissions().mode() & 0o077 != 0 {
        return Err(PrivateError::Shared);
    }
    std::fs::read_to_string(path).map_err(|e| PrivateError::Io(e.kind()))
}

#[cfg(test)]
mod tests;
