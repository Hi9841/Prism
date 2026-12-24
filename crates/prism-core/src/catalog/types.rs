use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VolumeState {
    #[default]
    Ready,
    Indexing,
    Offline,
    Error,
}

impl VolumeState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Indexing => "indexing",
            Self::Offline => "offline",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct VolumeCoverage {
    pub drive: String,
    pub state: VolumeState,
    pub indexed_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_progress: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    pub parent: String,
    pub is_directory: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumbnail: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct QuickAccessEntry {
    pub name: String,
    pub path: String,
    pub kind: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileSearchError {
    pub kind: FileSearchErrorKind,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FileSearchErrorKind {
    IndexQuery,
    DirectoryAccess,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FileSearchResponse {
    pub items: Vec<FileEntry>,
    pub ready: bool,
    pub indexing: bool,
    pub path_browse: bool,
    pub volumes: Vec<VolumeCoverage>,
    pub total_indexed: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<FileSearchError>,
}

#[derive(Clone, Debug)]
pub struct VolumeInfo {
    pub volume_id: String,
    pub volume_guid_path: Option<String>,
    pub discovery_sources: Vec<String>,
    pub drive_letter: Option<String>,
    pub mount_paths: Vec<PathBuf>,
    pub drive_type: u32,
    pub label: String,
    pub fs_type: String,
    pub accessible: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JournalMetadata {
    pub journal_id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
    pub lowest_valid_usn: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JournalCheckpoint {
    pub journal_id: u64,
    pub next_usn: i64,
}

#[derive(Clone, Debug)]
pub struct CandidateEntry {
    pub id: i64,
    pub display_path: String,
    pub lower_name: String,
    pub is_directory: bool,
    pub score: i32,
}
