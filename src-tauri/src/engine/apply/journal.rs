//! Apply journal types and durable persistence helpers.

use crate::engine::fsutil::write_atomic_private;
use crate::engine::paths::{codesetu_data_dir, ensure_private_dir, validate_safe_id};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JournalEntry {
    pub rel_path: String,
    pub action: String,
    pub backup_path: Option<String>,
    pub previous_hash: Option<String>,
    pub new_hash: Option<String>,
    /// For moves: the old relative path that was removed.
    #[serde(default)]
    pub moved_from: Option<String>,
    #[serde(default)]
    pub moved_from_backup: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum JournalStatus {
    InProgress,
    #[default]
    Committed,
    RolledBack,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Journal {
    pub session_id: String,
    pub this_pc: String,
    pub brought_over: String,
    pub created_at: String,
    #[serde(default)]
    pub status: JournalStatus,
    /// Path to JSON snapshot taken before first mutation.
    #[serde(default)]
    pub pre_snapshot_path: Option<String>,
    pub entries: Vec<JournalEntry>,
}

pub fn journal_dir() -> PathBuf {
    codesetu_data_dir().join("journals")
}

pub fn backup_dir(session_id: &str) -> PathBuf {
    codesetu_data_dir().join("backups").join(session_id)
}

pub fn inprogress_path(session_id: &str) -> PathBuf {
    journal_dir().join(format!("{session_id}.inprogress.json"))
}

pub fn committed_path(session_id: &str) -> PathBuf {
    journal_dir().join(format!("{session_id}.json"))
}

pub fn persist_journal(journal: &Journal, path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let raw = serde_json::to_string_pretty(journal).map_err(|e| e.to_string())?;
    write_atomic_private(path, raw.as_bytes())
}

/// Best-effort bounded retention: keep the newest `max_keep` committed journals
/// and their backups, never deleting active `.inprogress.json` journals or the
/// session referenced by `latest.txt` / `keep_session`.
pub fn prune_old_journals_and_backups(max_keep: usize, keep_session: Option<&str>) {
    let jdir = journal_dir();
    let Ok(rd) = fs::read_dir(&jdir) else {
        return;
    };
    let latest_id = fs::read_to_string(jdir.join("latest.txt"))
        .ok()
        .map(|s| s.trim().to_string());

    let mut committed: Vec<(SystemTime, String, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".json") || name.ends_with(".inprogress.json") {
            continue;
        }
        let sid = name.trim_end_matches(".json").to_string();
        if validate_safe_id(&sid).is_err() {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        committed.push((mtime, sid, entry.path()));
    }

    committed.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, sid, path) in committed.into_iter().skip(max_keep) {
        if keep_session == Some(sid.as_str()) || latest_id.as_deref() == Some(sid.as_str()) {
            continue;
        }
        let _ = fs::remove_file(path);
        let bdir = backup_dir(&sid);
        if bdir.exists() {
            let _ = fs::remove_dir_all(bdir);
        }
    }
}
