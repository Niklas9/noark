//! Bounded private local records, atomically replaced on their filesystem.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

pub const MAX_RECORD_BYTES: u64 = 4 * 1024 * 1024;

/// Refuse symlinks and non-regular records before opening. Managed directories
/// are private; this is not a defence against a hostile process with our UID.
pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    read_bounded(path, MAX_RECORD_BYTES)
}

pub fn read_bounded(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let limit = limit.min(MAX_RECORD_BYTES);
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err(io::Error::other("unsafe or oversized local record"));
    }
    let mut bytes = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other("local record grew beyond its limit"));
    }
    Ok(bytes)
}

pub fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

pub fn private_dir(path: &Path) -> io::Result<()> {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::other("managed directory must be private and not a symlink"));
    }
    Ok(())
}

use std::os::unix::fs::DirBuilderExt;

pub fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(io::Error::other("local record exceeds its limit"));
    }
    let parent = path.parent().ok_or_else(|| io::Error::other("record has no parent"))?;
    // Never open the destination for writing: replacement cannot follow an
    // existing symlink. NamedTempFile supplies mode 0600 and exclusive creation.
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    sync_dir(parent)
}

/// A migration copy is created only once, so repeated saves cannot overwrite it.
pub fn preserve(path: &Path, bytes: &[u8]) -> io::Result<()> {
    match read(path) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => replace(path, bytes),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests;
