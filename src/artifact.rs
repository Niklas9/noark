//! Stable facts about one produced artifact, shared by reports and local records.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::encryption::EncryptionInfo;
use crate::sources::SourceKind;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Compression {
    pub method: String,
    pub level: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactDescriptor {
    pub artifact_id: String,
    pub run_id: String,
    pub host: String,
    pub source: String,
    pub source_type: SourceKind,
    pub captured_at: Timestamp,
    pub bytes_uncompressed: u64,
    pub bytes_compressed: u64,
    pub bytes_stored: u64,
    pub sha256: String,
    pub compression: Compression,
    pub encrypted: bool,
    pub encryption: Option<EncryptionInfo>,
    pub tool: Option<String>,
    pub extension: String,
}

#[cfg(test)]
pub(crate) mod tests;
