//! Crash recovery and undo (restores files + pre-apply snapshot).

use super::journal::{
    backup_dir, committed_path, journal_dir, persist_journal, prune_old_journals_and_backups,
    Journal, JournalStatus,
};
use super::report::ApplyReport;
use crate::engine::diag;
use crate::engine::fsutil::{remove_file_resilient, replace_file, ProcessLock};
use crate::engine::paths::{ensure_inside_dir, safe_join, validate_safe_id};
use crate::engine::snapshot::{load_snapshot_from, save_snapshot};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};

/// Detect incomplete journals and roll them back (files + snapshot).
pub fn recover_incomplete() -> Result<Vec<ApplyReport>, String> {
    let _proc_lock = ProcessLock::try_acquire()?;
    recover_incomplete_locked()
}

fn recover_incomplete_locked() -> Result<Vec<ApplyReport>, String> {
    let jdir = journal_dir();
    if !jdir.exists() {
        return Ok(vec![]);
    }
    let mut reports = Vec::new();
    for entry in fs::read_dir(&jdir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".inprogress.json") {
            continue;
        }
        let raw = fs::read_to_string(entry.path()).map_err(|e| e.to_string())?;
        let journal: Journal = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        let mut report = rollback_journal(&journal)?;
        report.recovered = true;
        report.message = Some(format!(
            "Rolled back incomplete apply {}",
            journal.session_id
        ));
        let _ = fs::remove_file(entry.path());
        diag::log_warn(
            "apply.recover",
            format!("Rolled back incomplete journal {}", journal.session_id),
        );
        crate::engine::history::record_from_report(
            "recover",
            Some(&journal.this_pc),
            Some(&journal.brought_over),
            &report,
        );
        reports.push(report);
    }
    Ok(reports)
}

pub fn undo_last() -> Result<ApplyReport, String> {
    let _proc_lock = ProcessLock::try_acquire()?;
    // Prefer recovering incomplete first.
    let recovered = recover_incomplete_locked()?;
    if let Some(r) = recovered.into_iter().next() {
        return Ok(r);
    }

    let jdir = journal_dir();
    let latest =
        fs::read_to_string(jdir.join("latest.txt")).map_err(|_| "Nothing to undo.".to_string())?;
    let session_id = latest.trim().to_string();
    validate_safe_id(&session_id)?;
    let jpath = committed_path(&session_id);
    ensure_inside_dir(&jdir, &jpath)?;
    let raw = fs::read_to_string(&jpath).map_err(|e| e.to_string())?;
    let journal: Journal = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    if journal.session_id != session_id {
        return Err("Journal session ID mismatch — refusing rollback.".into());
    }
    let report = rollback_journal(&journal)?;
    let _ = fs::remove_file(jdir.join("latest.txt"));
    // Mark journal rolled back
    let mut marked = journal;
    marked.status = JournalStatus::RolledBack;
    let _ = persist_journal(&marked, &jpath);
    prune_old_journals_and_backups(20, None);
    diag::log_event(
        "apply.undo",
        json!({
            "sessionId": session_id,
            "applied": report.applied,
            "failed": report.failed,
        }),
    );
    crate::engine::history::record_from_report(
        "undo",
        Some(&marked.this_pc),
        Some(&marked.brought_over),
        &report,
    );
    Ok(report)
}

fn rollback_journal(journal: &Journal) -> Result<ApplyReport, String> {
    validate_safe_id(&journal.session_id)?;
    let this_pc = PathBuf::from(&journal.this_pc);
    let expected_backup_root = backup_dir(&journal.session_id);
    let mut report = ApplyReport::default();

    for entry in journal.entries.iter().rev() {
        let dest = match safe_join(&this_pc, &entry.rel_path) {
            Ok(p) => p,
            Err(e) => {
                report.failed += 1;
                report.failures.push(format!("{}: {e}", entry.rel_path));
                continue;
            }
        };
        match entry.action.as_str() {
            "copy" | "move" => {
                if let Some(backup) = &entry.backup_path {
                    match ensure_inside_dir(&expected_backup_root, Path::new(backup)) {
                        Ok(safe_backup) => match replace_file(&safe_backup, &dest) {
                            Ok(()) => report.applied += 1,
                            Err(e) => {
                                report.failed += 1;
                                report.failures.push(format!("{}: {e}", entry.rel_path));
                            }
                        },
                        Err(e) => {
                            // Never delete dest when its backup is missing or outside backup_dir.
                            report.failed += 1;
                            report.failures.push(format!(
                                "{}: backup unavailable or invalid ({e})",
                                entry.rel_path
                            ));
                        }
                    }
                } else {
                    match remove_file_resilient(&dest) {
                        Ok(()) => report.applied += 1,
                        Err(e) => {
                            report.failed += 1;
                            report.failures.push(format!("{}: {e}", entry.rel_path));
                        }
                    }
                }
                // Restore moved-from path
                if let (Some(from), Some(backup)) = (&entry.moved_from, &entry.moved_from_backup) {
                    match (
                        safe_join(&this_pc, from),
                        ensure_inside_dir(&expected_backup_root, Path::new(backup)),
                    ) {
                        (Ok(old), Ok(safe_backup)) => match replace_file(&safe_backup, &old) {
                            Ok(()) => report.applied += 1,
                            Err(e) => {
                                report.failed += 1;
                                report
                                    .failures
                                    .push(format!("{from}: restore move source: {e}"));
                            }
                        },
                        (Err(e), _) | (_, Err(e)) => {
                            report.failed += 1;
                            report
                                .failures
                                .push(format!("{from}: invalid move backup: {e}"));
                        }
                    }
                } else if let Some(from) = &entry.moved_from {
                    let _ = from;
                }
            }
            "delete" => {
                if let Some(backup) = &entry.backup_path {
                    match ensure_inside_dir(&expected_backup_root, Path::new(backup)) {
                        Ok(safe_backup) => match replace_file(&safe_backup, &dest) {
                            Ok(()) => report.applied += 1,
                            Err(e) => {
                                report.failed += 1;
                                report.failures.push(format!("{}: {e}", entry.rel_path));
                            }
                        },
                        Err(e) => {
                            report.failed += 1;
                            report.failures.push(format!(
                                "{}: delete backup unavailable or invalid ({e})",
                                entry.rel_path
                            ));
                        }
                    }
                }
            }
            other => {
                report.failed += 1;
                report.failures.push(format!(
                    "{}: unrecognized journal action '{}'",
                    entry.rel_path, other
                ));
            }
        }
    }

    // Restore pre-apply snapshot only if confined within this session's backup dir.
    if let Some(pre) = &journal.pre_snapshot_path {
        let pre_path = Path::new(pre);
        if fs::symlink_metadata(pre_path).is_ok() {
            match ensure_inside_dir(&expected_backup_root, pre_path) {
                Ok(safe_pre) => match load_snapshot_from(&safe_pre) {
                    Ok(snap) => {
                        if let Err(e) = save_snapshot(&snap) {
                            report.failed += 1;
                            report
                                .failures
                                .push(format!("snapshot restore failed: {e}"));
                        }
                    }
                    Err(e) => {
                        report.failed += 1;
                        report.failures.push(format!("snapshot load failed: {e}"));
                    }
                },
                Err(e) => {
                    report.failed += 1;
                    report
                        .failures
                        .push(format!("pre-apply snapshot path rejected: {e}"));
                }
            }
        }
    }

    report.journal_id = Some(journal.session_id.clone());
    Ok(report)
}
