//! Per-file backup / durable copy helpers used by apply.

use crate::engine::fsutil::{remove_file_resilient, replace_file, replace_file_and_hash};
use crate::engine::paths::{
    ensure_private_dir, is_symlink_or_reparse, safe_join, set_private_file_perms,
    validate_existing_regular_file,
};
use std::fs;
use std::path::Path;

pub fn backup_and_remove(dest: &Path, backups: &Path, rel: &str) -> Result<Option<String>, String> {
    match fs::symlink_metadata(dest) {
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) {
                return Err(format!(
                    "Refusing to remove symlink or reparse point: {}",
                    dest.display()
                ));
            }
            if !meta.file_type().is_file() {
                return Err(format!("Not a regular file: {}", dest.display()));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot inspect {}: {e}", dest.display())),
    }

    let backup = safe_join(backups, rel)?;
    if let Some(parent) = backup.parent() {
        ensure_private_dir(parent)?;
    }
    replace_file(dest, &backup)?;
    set_private_file_perms(&backup);
    remove_file_resilient(dest)?;
    Ok(Some(backup.display().to_string()))
}

pub fn copy_atomic(
    src: &Path,
    dest: &Path,
    backups: &Path,
    rel: &str,
    expected_src_hash: Option<&str>,
) -> Result<(Option<String>, String), String> {
    validate_existing_regular_file(src)?;
    let mut backup = None;
    match fs::symlink_metadata(dest) {
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) {
                return Err(format!(
                    "Refusing to overwrite symlink or reparse point: {}",
                    dest.display()
                ));
            }
            if !meta.file_type().is_file() {
                return Err(format!(
                    "Destination is not a regular file: {}",
                    dest.display()
                ));
            }
            let b = safe_join(backups, rel)?;
            if let Some(parent) = b.parent() {
                ensure_private_dir(parent)?;
            }
            replace_file(dest, &b)?;
            set_private_file_perms(&b);
            backup = Some(b.display().to_string());
            // Keep dest in place until replace — Windows MoveFileEx replaces without
            // a prior delete (delete-first races AV and yields Access Denied).
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "cannot inspect destination {}: {e}",
                dest.display()
            ))
        }
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    // Single-pass stream copy + hash verification + fsync + durable replace.
    let hash = replace_file_and_hash(src, dest, expected_src_hash)?;
    Ok((backup, hash))
}
