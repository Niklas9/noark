//! Files source: a tar stream of matched paths, built on a blocking thread
//! and piped into the async pipeline without touching disk.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use tokio_util::io::SyncIoBridge;
use walkdir::WalkDir;

use super::control::{Control, receive};
use super::{Dump, PreflightReport, RunContext, Source, SourceError, SourceKind};
use crate::config::FilesConfig;

/// One filesystem entry selected for the archive.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Entry {
    pub path: PathBuf,
    /// Regular file (as opposed to directory or symlink).
    pub is_file: bool,
}

/// The `files` source.
#[derive(Debug, Clone)]
pub struct FilesSource {
    name: String,
    paths: Vec<String>,
    exclude: Vec<String>,
}

impl FilesSource {
    pub fn new(cfg: &FilesConfig) -> Self {
        FilesSource { name: cfg.name.clone(), paths: cfg.paths.clone(), exclude: cfg.exclude.clone() }
    }
}

fn has_glob_meta(s: &str) -> bool {
    s.contains(['*', '?', '[', '{'])
}

fn glob(pattern: &str) -> Result<Glob, SourceError> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map_err(|e| SourceError::Pattern { pattern: pattern.to_string(), message: e.kind().to_string() })
}

fn exclude_set(patterns: &[String]) -> Result<GlobSet, SourceError> {
    let mut builder = GlobSetBuilder::new();
    for p in patterns {
        builder.add(glob(p)?);
    }
    builder.build().map_err(|e| SourceError::Pattern { pattern: String::new(), message: e.to_string() })
}

/// Expand one configured path: a literal path, or a glob matched against the
/// filesystem under its longest literal prefix.
fn expand_pattern(pattern: &str) -> Result<Vec<PathBuf>, SourceError> {
    if !has_glob_meta(pattern) {
        let path = PathBuf::from(pattern);
        return Ok(if path.symlink_metadata().is_ok() { vec![path] } else { vec![] });
    }
    let matcher = glob(pattern)?.compile_matcher();
    // Split the pattern into a literal base directory and the globbed remainder.
    let mut base = PathBuf::new();
    let mut remaining = 0usize;
    let mut in_glob = false;
    for component in Path::new(pattern).components() {
        let text = component.as_os_str().to_string_lossy();
        if in_glob || (has_glob_meta(&text) && !matches!(component, Component::RootDir)) {
            in_glob = true;
            remaining += 1;
        } else {
            base.push(component);
        }
    }
    if base.as_os_str().is_empty() {
        base.push(".");
    }
    let mut walker = WalkDir::new(&base).follow_links(false).min_depth(1);
    if !pattern.contains("**") {
        walker = walker.max_depth(remaining);
    }
    let mut matches = Vec::new();
    for entry in walker.into_iter().filter_map(|e| e.ok()) {
        if matcher.is_match(entry.path()) {
            matches.push(entry.into_path());
        }
    }
    Ok(matches)
}

/// Expand `paths` (globs allowed) and walk them, honouring `exclude`.
/// Symlinks are recorded as entries but never followed.
pub fn expand(paths: &[String], exclude: &[String]) -> Result<Vec<Entry>, SourceError> {
    let excludes = exclude_set(exclude)?;
    let mut entries = BTreeSet::new();
    for pattern in paths {
        for root in expand_pattern(pattern)? {
            let walker = WalkDir::new(&root)
                .follow_links(false)
                .into_iter()
                .filter_entry(|e| !excludes.is_match(e.path()));
            for entry in walker {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        tracing::warn!(error = %e, "skipping unreadable path");
                        continue;
                    }
                };
                let is_file = entry.file_type().is_file();
                entries.insert(Entry { path: entry.into_path(), is_file });
            }
        }
    }
    Ok(entries.into_iter().collect())
}

/// Archive member name: the path without its leading `/` so restores land
/// under a chosen directory instead of overwriting the root.
pub fn archive_name(path: &Path) -> PathBuf {
    path.strip_prefix("/").map(Path::to_path_buf).unwrap_or_else(|_| path.to_path_buf())
}

/// Write `entries` as a tar archive. Unreadable entries are skipped with a
/// warning; returns `(written, skipped)`.
pub fn write_tar<W: Write>(entries: &[Entry], mut out: W) -> std::io::Result<(u64, u64)> {
    write_tar_to(entries, &mut out)
}

fn write_tar_to(entries: &[Entry], out: &mut dyn Write) -> std::io::Result<(u64, u64)> {
    let mut builder = tar::Builder::new(out);
    builder.follow_symlinks(false);
    let (mut written, mut skipped) = (0u64, 0u64);
    for entry in entries {
        let name = archive_name(&entry.path);
        match builder.append_path_with_name(&entry.path, &name) {
            Ok(()) => written += 1,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::BrokenPipe {
                    return Err(e);
                }
                tracing::warn!(path = %entry.path.display(), error = %e, "skipping unreadable entry");
                skipped += 1;
            }
        }
    }
    let out = builder.into_inner()?;
    out.flush()?;
    Ok((written, skipped))
}

#[async_trait::async_trait]
impl Source for FilesSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn kind(&self) -> SourceKind {
        SourceKind::Files
    }

    fn extension(&self) -> &'static str {
        "tar.zst"
    }

    async fn preflight(&self) -> Result<PreflightReport, SourceError> {
        let entries = expand(&self.paths, &self.exclude)?;
        let files = entries.iter().filter(|e| e.is_file).count();
        if files == 0 {
            return Err(SourceError::NoFiles);
        }
        Ok(PreflightReport {
            tool_version: None,
            notes: vec![format!("{files} files, {} other entries", entries.len() - files)],
        })
    }

    async fn open(&self, ctx: &RunContext) -> Result<Dump, SourceError> {
        let entries = expand(&self.paths, &self.exclude)?;
        if !entries.iter().any(|e| e.is_file) {
            return Err(SourceError::NoFiles);
        }
        Ok(stream_tar_controlled(entries, &ctx.control))
    }
}

/// Build a tar of `entries` as a streaming [`Dump`].
///
/// The tar crate is synchronous, so it runs on a blocking thread and writes
/// into one end of an in-memory pipe; the pipeline reads the other end.
/// `SyncIoBridge` turns the async writer into a `std::io::Write`.
pub fn stream_tar_controlled(entries: Vec<Entry>, control: &Control) -> Dump {
    let (reader, writer) = tokio::io::duplex(256 * 1024);
    let worker_control = control.clone();
    let result = control.spawn(async move {
        worker_control.blocking(move || Ok(write_tar(&entries, SyncIoBridge::new(writer))?)).await
    });
    let finish = Box::pin(async move {
        let (written, skipped) = receive(result).await?;
        tracing::info!(written, skipped, "tar archive complete");
        Ok(())
    });
    Dump { reader: Box::new(reader), finish: Some(finish), tool_version: None, guard: None }
}

#[cfg(test)]
mod tests;
