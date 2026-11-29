use crate::engine::paths::is_symlink_or_reparse;
use std::fs;
use std::path::{Path, PathBuf};

/// Validate that `path` is an existing, readable, absolute non-symlink directory
/// and return its canonicalized path.
pub fn validate_folder_path(path: &Path) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err("Folder path cannot be empty.".into());
    }
    if !path.is_absolute() {
        return Err("Folder path must be an absolute path.".into());
    }
    let meta = fs::symlink_metadata(path)
        .map_err(|_| "Folder does not exist. Choose an existing directory.".to_string())?;
    if is_symlink_or_reparse(&meta) {
        return Err("Symlinked or reparse-point folders are not allowed.".into());
    }
    if !meta.is_dir() {
        return Err("Path is not a folder. Choose a directory, not a file.".into());
    }
    fs::read_dir(path).map_err(|e| format!("Cannot read folder (check permissions): {e}"))?;
    fs::canonicalize(path).map_err(|e| format!("Cannot resolve folder path: {e}"))
}

#[tauri::command]
pub fn validate_folder(path: String) -> Result<bool, String> {
    validate_folder_path(Path::new(path.trim()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn rejects_relative_and_missing_paths() {
        assert!(validate_folder("relative/path".into()).is_err());
        assert!(validate_folder("".into()).is_err());
    }

    #[test]
    fn accepts_existing_directory() {
        let dir = tempdir().unwrap();
        assert!(validate_folder(dir.path().display().to_string()).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_folder() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("real");
        let link = dir.path().join("link");
        fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(validate_folder(link.display().to_string()).is_err());
    }
}
