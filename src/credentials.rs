//! Loading S3 credentials without ever putting them in the config file.
//!
//! Order of precedence: environment (`NOARK_*`, then `AWS_*`), then the
//! optional credentials file (`KEY=VALUE` lines, mode 0600).

use std::fmt;
use std::path::{Path, PathBuf};

const KEY_ID_VARS: [&str; 2] = ["NOARK_ACCESS_KEY_ID", "AWS_ACCESS_KEY_ID"];
const SECRET_VARS: [&str; 2] = ["NOARK_SECRET_ACCESS_KEY", "AWS_SECRET_ACCESS_KEY"];
const TOKEN_VARS: [&str; 2] = ["NOARK_SESSION_TOKEN", "AWS_SESSION_TOKEN"];

/// S3 access keys. `Debug` redacts the secret so it can never leak into logs.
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

/// Why credentials could not be loaded. Messages name variables, never values.
#[derive(Debug, thiserror::Error)]
pub enum CredentialsError {
    #[error(
        "no credentials: set NOARK_ACCESS_KEY_ID and NOARK_SECRET_ACCESS_KEY, or set storage.credentials_file"
    )]
    Missing,
    #[error("cannot read credentials file {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("credentials file {path} is readable by group/other; chmod 0600 it")]
    Permissions { path: PathBuf },
    #[error("credentials file {path} line {line}: expected KEY=VALUE")]
    Malformed { path: PathBuf, line: usize },
    #[error("credentials file {path} lacks {key}")]
    MissingKey { path: PathBuf, key: &'static str },
}

/// Load credentials from an environment lookup, falling back to `file`.
///
/// `env` is injected so tests do not mutate the process environment.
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

/// Load credentials from the process environment, falling back to `file`.
pub fn load_from_process_env(file: Option<&Path>) -> Result<Credentials, CredentialsError> {
    load(|k| std::env::var(k).ok(), file)
}

/// Parse a `KEY=VALUE` credentials file after checking it is not world-readable.
pub fn load_file(path: &Path) -> Result<Credentials, CredentialsError> {
    let read_err = |source| CredentialsError::Read { path: path.to_path_buf(), source };
    let metadata = std::fs::metadata(path).map_err(read_err)?;
    if !permissions_are_private(&metadata) {
        return Err(CredentialsError::Permissions { path: path.to_path_buf() });
    }
    let text = std::fs::read_to_string(path).map_err(read_err)?;
    let entries = parse_key_values(&text)
        .map_err(|line| CredentialsError::Malformed { path: path.to_path_buf(), line })?;
    let get = |vars: &[&str]| {
        vars.iter().find_map(|v| entries.iter().find(|(k, _)| k == v).map(|(_, v)| v.clone()))
    };
    let missing = |key| CredentialsError::MissingKey { path: path.to_path_buf(), key };
    Ok(Credentials {
        access_key_id: get(&KEY_ID_VARS).ok_or_else(|| missing(KEY_ID_VARS[0]))?,
        secret_access_key: get(&SECRET_VARS).ok_or_else(|| missing(SECRET_VARS[0]))?,
        session_token: get(&TOKEN_VARS),
    })
}

fn permissions_are_private(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o077 == 0
}

/// Parse `KEY=VALUE` lines. Blank lines and `#` comments are ignored; values
/// may be wrapped in single or double quotes. Returns the offending line number
/// on error.
pub fn parse_key_values(text: &str) -> Result<Vec<(String, String)>, usize> {
    let mut out = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(idx + 1);
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(idx + 1);
        }
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(value);
        out.push((key.to_string(), value.to_string()));
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
