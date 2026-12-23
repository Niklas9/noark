//! One bounded, read-only queue scanner shared by status and maintenance.

use std::collections::BTreeSet;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::SpoolEntry;

pub const MAX_SCAN_ITEMS: usize = 4096;
const MAX_ENTRY_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    Legacy,
    Staging,
    Pending,
    Quarantine,
    Orphan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Problem {
    UnsafePath,
    InvalidMetadata,
    UnsupportedSchema,
    MissingPayload,
    OrphanedPayload,
    UnexpectedFile,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub class: Class,
    pub entry: Option<SpoolEntry>,
    pub problem: Option<Problem>,
    pub bytes: u64,
    #[serde(skip)]
    pub(crate) path: std::path::PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub records: Vec<Record>,
    pub bytes: u64,
    pub truncated: bool,
    pub accounting_complete: bool,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self { records: Vec::new(), bytes: 0, truncated: false, accounting_complete: true }
    }
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 160
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Enumerate a bounded number of direct children; never follow a directory link.
fn children(path: &Path, budget: &mut usize, truncated: &mut bool) -> io::Result<Vec<std::path::PathBuf>> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
        Ok(metadata) if !metadata.is_dir() => return Err(io::Error::other("unsafe queue directory")),
        Ok(_) => {}
    }
    let mut paths = Vec::new();
    for item in std::fs::read_dir(path)? {
        if *budget == 0 {
            *truncated = true;
            break;
        }
        *budget -= 1;
        paths.push(item?.path());
    }
    paths.sort();
    Ok(paths)
}

fn parse(path: &Path, id: &str) -> Result<SpoolEntry, Problem> {
    let bytes = crate::durable::read_bounded(path, MAX_ENTRY_BYTES).map_err(|_| Problem::InvalidMetadata)?;
    let json: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| Problem::InvalidMetadata)?;
    if json.get("schema_version").is_some_and(|version| version != 2) {
        return Err(Problem::UnsupportedSchema);
    }
    let entry: SpoolEntry = serde_json::from_value(json).map_err(|_| Problem::InvalidMetadata)?;
    if entry.id != id
        || !valid_id(id)
        || entry.keys.iter().any(|key| key.starts_with('/') || key.split('/').any(|part| part == ".."))
    {
        return Err(Problem::UnsafePath);
    }
    if entry.schema_version == 2
        && (entry.bytes_stored.is_none()
            || !entry
                .sha256
                .as_ref()
                .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            || (entry.phase == super::Phase::Delivered && !entry.keys.is_empty())
            || entry.artifact.as_ref().is_some_and(|artifact| {
                artifact.source != entry.source
                    || Some(artifact.bytes_stored) != entry.bytes_stored
                    || Some(&artifact.sha256) != entry.sha256.as_ref()
            }))
    {
        return Err(Problem::InvalidMetadata);
    }
    Ok(entry)
}

fn record(id: String, class: Class, metadata: &Path, payload: &Path, bytes: u64) -> Record {
    let (entry, mut problem) = match parse(metadata, &id) {
        Ok(entry) => (Some(entry), None),
        Err(problem) => (None, Some(problem)),
    };
    if problem == Some(Problem::UnsupportedSchema) {
        return Record {
            id,
            class,
            entry,
            problem,
            bytes,
            path: if class == Class::Legacy {
                metadata.to_path_buf()
            } else {
                metadata.parent().expect("entry directory").to_path_buf()
            },
        };
    }
    match std::fs::symlink_metadata(payload) {
        Ok(meta) if !meta.is_file() => problem = Some(Problem::UnsafePath),
        Err(e) if e.kind() == io::ErrorKind::NotFound => problem = problem.or(Some(Problem::MissingPayload)),
        Err(_) => problem = problem.or(Some(Problem::UnsafePath)),
        Ok(_) => {}
    }
    Record {
        id,
        class,
        entry,
        problem,
        bytes,
        path: if class == Class::Legacy {
            metadata.to_path_buf()
        } else {
            metadata.parent().expect("entry directory").to_path_buf()
        },
    }
}

pub fn inspect(dir: &Path) -> io::Result<Snapshot> {
    inspect_with(dir, &|path| std::fs::symlink_metadata(path))
}

fn inspect_with(dir: &Path, stat: &dyn Fn(&Path) -> io::Result<std::fs::Metadata>) -> io::Result<Snapshot> {
    inspect_selected(dir, stat, None)
}

/// Inspect one exact ID even when the complete queue exceeds the scan budget.
pub fn inspect_id(dir: &Path, id: &str) -> io::Result<Snapshot> {
    if !valid_id(id) {
        return Err(io::Error::other("invalid queue entry ID"));
    }
    inspect_selected(dir, &|path| std::fs::symlink_metadata(path), Some(id))
}

fn selected_children(path: &Path, names: &[String]) -> io::Result<Vec<std::path::PathBuf>> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
        Ok(metadata) if !metadata.is_dir() => return Err(io::Error::other("unsafe queue directory")),
        Ok(_) => {}
    }
    let mut paths = BTreeSet::new();
    for name in names {
        let child = path.join(name);
        match std::fs::symlink_metadata(&child) {
            Ok(_) => {
                paths.insert(child);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(paths.into_iter().collect())
}

fn inspect_selected(
    dir: &Path,
    stat: &dyn Fn(&Path) -> io::Result<std::fs::Metadata>,
    id: Option<&str>,
) -> io::Result<Snapshot> {
    let mut snapshot = Snapshot::default();
    let mut budget = MAX_SCAN_ITEMS;
    let paths = match id {
        Some(id) => selected_children(
            dir,
            &[
                "staging".into(),
                "pending".into(),
                "quarantine".into(),
                format!("{id}.json"),
                format!("{id}.zst"),
                id.into(),
            ],
        )?,
        None => children(dir, &mut budget, &mut snapshot.truncated)?,
    };
    let mut legacy_ids = BTreeSet::new();
    for path in &paths {
        let name = path.file_name().expect("directory child").to_string_lossy();
        let meta = match stat(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if meta.is_file() || meta.is_symlink() {
            snapshot.bytes = snapshot.bytes.saturating_add(meta.len());
        }
        let class = match name.as_ref() {
            "staging" => Some(Class::Staging),
            "pending" => Some(Class::Pending),
            "quarantine" => Some(Class::Quarantine),
            _ => None,
        };
        if let Some(class) = class {
            let entries = match id {
                Some(id) => selected_children(path, &[id.into()])?,
                None => children(path, &mut budget, &mut snapshot.truncated)?,
            };
            for child in entries {
                let id = child.file_name().expect("directory child").to_string_lossy().into_owned();
                let child_meta = match stat(&child) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                if !valid_id(&id) || !child_meta.is_dir() {
                    let bytes = child_meta.len();
                    snapshot.bytes = snapshot.bytes.saturating_add(bytes);
                    snapshot.accounting_complete &= !child_meta.is_dir();
                    snapshot.records.push(Record {
                        id,
                        class,
                        entry: None,
                        problem: Some(Problem::UnsafePath),
                        path: child,
                        bytes,
                    });
                    continue;
                }
                let files = children(&child, &mut budget, &mut snapshot.truncated)?;
                let mut bytes = 0u64;
                let mut unexpected = false;
                for file in files {
                    let metadata = match stat(&file) {
                        Ok(metadata) => metadata,
                        Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                        Err(e) => return Err(e),
                    };
                    {
                        bytes = bytes.saturating_add(metadata.len());
                        snapshot.accounting_complete &= !metadata.is_dir();
                        unexpected |= !metadata.is_file()
                            || !matches!(
                                file.file_name().and_then(|n| n.to_str()),
                                Some("entry.json" | "payload")
                            );
                    }
                }
                snapshot.bytes = snapshot.bytes.saturating_add(bytes);
                let mut item = record(id, class, &child.join("entry.json"), &child.join("payload"), bytes);
                if unexpected {
                    item.problem = Some(Problem::UnexpectedFile);
                }
                snapshot.records.push(item);
            }
        } else if let Some(id) = name.strip_suffix(".json").filter(|_| name != "incidents.json") {
            legacy_ids.insert(id.to_string());
            let payload = dir.join(format!("{id}.zst"));
            let bytes = meta.len().saturating_add(std::fs::symlink_metadata(&payload).map_or(0, |m| m.len()));
            snapshot.records.push(record(id.into(), Class::Legacy, path, &payload, bytes));
        } else if name != "incidents.json" && !name.ends_with(".zst") {
            snapshot.accounting_complete &= !meta.is_dir();
            snapshot.records.push(Record {
                id: name.into(),
                class: Class::Orphan,
                entry: None,
                problem: Some(Problem::UnexpectedFile),
                path: path.clone(),
                bytes: meta.len(),
            });
        }
    }
    for path in paths {
        if let Some(id) = path.file_name().and_then(|s| s.to_str()).and_then(|s| s.strip_suffix(".zst"))
            && !legacy_ids.contains(id)
        {
            snapshot.records.push(Record {
                id: id.into(),
                class: Class::Orphan,
                entry: None,
                problem: Some(Problem::OrphanedPayload),
                path: path.clone(),
                bytes: std::fs::symlink_metadata(path).map_or(0, |m| m.len()),
            });
        }
    }
    snapshot.records.sort_by(|a, b| a.id.cmp(&b.id));
    snapshot.accounting_complete &= !snapshot.truncated;
    Ok(snapshot)
}

#[cfg(test)]
mod tests;
