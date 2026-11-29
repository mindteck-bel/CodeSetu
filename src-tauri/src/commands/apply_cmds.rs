use crate::engine::paths::normalize_rel_path;
use crate::engine::{
    apply_plan, file_diff, load_snapshot, preview_apply, recover_incomplete, undo_last,
    ApplyPreview, ApplyReport, ChangeClass, Decision, FileDiff, FileRow,
};
use crate::session::{ensure_ignore_fresh, AppState};
use tauri::State;

pub(crate) fn verify_delete_ack(deletes: u64, delete_ack: Option<&str>) -> Result<(), String> {
    if deletes == 0 {
        return Ok(());
    }
    let ok = delete_ack
        .map(|s| s.trim().eq_ignore_ascii_case("DELETE"))
        .unwrap_or(false);
    if !ok {
        return Err(format!(
            "Applying {deletes} local deletion(s) requires typing DELETE to confirm."
        ));
    }
    Ok(())
}

#[tauri::command]
pub fn recover_journals(state: State<AppState>) -> Result<Vec<ApplyReport>, String> {
    let _guard = state.apply_lock.try_lock().ok_or_else(|| {
        "An apply or undo is currently in progress. Wait for it to finish before recovering."
            .to_string()
    })?;
    recover_incomplete()
}

#[tauri::command]
pub fn get_apply_preview(
    session_id: String,
    only_ids: Option<Vec<String>>,
    state: State<AppState>,
) -> Result<ApplyPreview, String> {
    let sessions = state.sessions.lock();
    let session = sessions
        .get(&session_id)
        .ok_or_else(|| "Session expired. Run a new scan.".to_string())?;
    Ok(preview_apply(
        &session.rows,
        session.first_sync,
        only_ids.as_deref(),
    ))
}

#[tauri::command]
pub fn update_decisions(
    session_id: String,
    updates: Vec<(String, Decision)>,
    state: State<AppState>,
) -> Result<(), String> {
    let mut sessions = state.sessions.lock();
    let session = sessions
        .get_mut(&session_id)
        .ok_or_else(|| "Session expired. Run a new scan.".to_string())?;
    let epoch = state.ignore_epoch();
    ensure_ignore_fresh(session, epoch)?;
    let map: std::collections::HashMap<_, _> = updates.into_iter().collect();
    for row in &mut session.rows {
        if matches!(
            row.class,
            ChangeClass::IntranetOnly | ChangeClass::InternetOnly | ChangeClass::ParkedSecret
        ) {
            continue;
        }
        if let Some(d) = map.get(&row.id) {
            row.decision = d.clone();
        }
    }
    Ok(())
}

#[tauri::command]
pub fn set_all_needs_you(
    session_id: String,
    decision: Decision,
    only_ids: Option<Vec<String>>,
    state: State<AppState>,
) -> Result<Vec<FileRow>, String> {
    let mut sessions = state.sessions.lock();
    let session = sessions
        .get_mut(&session_id)
        .ok_or_else(|| "Session expired. Run a new scan.".to_string())?;
    let epoch = state.ignore_epoch();
    ensure_ignore_fresh(session, epoch)?;
    if session.first_sync && matches!(decision, Decision::BringIn) && only_ids.is_none() {
        return Err(
            "First sync: resolve conflicts one-by-one or confirm apply — bulk Use source is disabled to avoid overwriting unexpected trees."
                .into(),
        );
    }
    let filter: Option<std::collections::HashSet<String>> =
        only_ids.map(|ids| ids.into_iter().collect());
    for row in &mut session.rows {
        let in_scope = match &filter {
            None => matches!(row.class, ChangeClass::NeedsYou),
            Some(ids) => {
                ids.contains(&row.id)
                    && !matches!(
                        row.class,
                        ChangeClass::IntranetOnly
                            | ChangeClass::InternetOnly
                            | ChangeClass::ParkedSecret
                    )
            }
        };
        if in_scope {
            row.decision = decision.clone();
        }
    }
    Ok(session.rows.clone())
}

#[tauri::command]
pub fn execute_apply(
    session_id: String,
    confirm_destructive: bool,
    only_ids: Option<Vec<String>>,
    delete_ack: Option<String>,
    state: State<AppState>,
) -> Result<ApplyReport, String> {
    let _guard = state.apply_lock.lock();
    let epoch = state.ignore_epoch();
    let (this_pc, brought_over, rows, first_sync) = {
        let sessions = state.sessions.lock();
        let session = sessions
            .get(&session_id)
            .ok_or_else(|| "Session expired. Run a new scan.".to_string())?;
        ensure_ignore_fresh(session, epoch)?;
        (
            session.this_pc.clone(),
            session.brought_over.clone(),
            session.rows.clone(),
            session.first_sync,
        )
    };
    let preview = preview_apply(&rows, first_sync, only_ids.as_deref());
    verify_delete_ack(preview.deletes, delete_ack.as_deref())?;
    let snapshot = load_snapshot(&this_pc, &brought_over);
    apply_plan(
        &this_pc,
        &brought_over,
        &rows,
        &session_id,
        snapshot,
        true,
        confirm_destructive,
        only_ids.as_deref(),
    )
}

#[tauri::command]
pub fn undo_apply(state: State<AppState>) -> Result<ApplyReport, String> {
    let _guard = state.apply_lock.lock();
    undo_last()
}

/// Verify `rel_path` belongs to `rows` (blocks reading ignored/unscanned files like `.git/config`).
pub(crate) fn authorize_diff_rel_path(rows: &[FileRow], rel_path: &str) -> Result<String, String> {
    let normalized = normalize_rel_path(rel_path)?;
    if !rows.iter().any(|r| r.rel_path == normalized) {
        return Err("Requested file is not part of the current scan session.".into());
    }
    Ok(normalized)
}

#[tauri::command]
pub fn get_file_diff(
    session_id: String,
    rel_path: String,
    state: State<AppState>,
) -> Result<FileDiff, String> {
    let sessions = state.sessions.lock();
    let session = sessions
        .get(&session_id)
        .ok_or_else(|| "Session expired. Run a new scan.".to_string())?;
    let authorized = authorize_diff_rel_path(&session.rows, &rel_path)?;
    Ok(file_diff(
        &session.this_pc,
        &session.brought_over,
        &authorized,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{FileKind, PathZone};

    fn sample_row(rel: &str) -> FileRow {
        FileRow {
            id: "1".into(),
            rel_path: rel.into(),
            group: "src".into(),
            class: ChangeClass::NeedsYou,
            decision: Decision::Skip,
            zone: PathZone::Shared,
            kind: FileKind::Text,
            this_size: Some(10),
            brought_size: Some(10),
            this_hash: None,
            brought_hash: None,
            moved_from: None,
            error: None,
        }
    }

    #[test]
    fn get_file_diff_rejects_unscanned_and_ignored_paths() {
        let rows = vec![sample_row("src/app.ts")];
        assert!(authorize_diff_rel_path(&rows, "src/app.ts").is_ok());
        assert!(authorize_diff_rel_path(&rows, ".git/config").is_err());
        assert!(authorize_diff_rel_path(&rows, "../outside.txt").is_err());
    }

    #[test]
    fn verify_delete_ack_requires_delete_keyword() {
        assert!(verify_delete_ack(0, None).is_ok());
        assert!(verify_delete_ack(1, None).is_err());
        assert!(verify_delete_ack(1, Some("yes")).is_err());
        assert!(verify_delete_ack(1, Some("DELETE")).is_ok());
        assert!(verify_delete_ack(2, Some(" delete ")).is_ok());
    }
}
