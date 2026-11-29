//! Path confinement helpers — reject traversal, symlinks/reparse points, and unsafe names.

use parking_lot::{Mutex, RwLock};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

/// Windows DOS reserved device names (stem before first `.`).
fn is_windows_reserved_name(component: &str) -> bool {
    let stem = component.split('.').next().unwrap_or(component);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Normalize a relative project path: reject absolute, `..`, NTFS ADS/reserved names,
/// trailing dots/spaces, control/BiDi characters, and empty inputs.
pub fn normalize_rel_path(rel: &str) -> Result<String, String> {
    if rel.is_empty() || rel.trim().is_empty() {
        return Err("Empty relative path.".into());
    }
    // Reject raw control / BiDi characters before splitting.
    if rel.chars().any(|c| c.is_control() || is_bidi_control(c)) {
        return Err(format!("Control or BiDi character rejected in path: {rel}"));
    }
    // Treat Windows separators as separators even on Unix hosts.
    let replaced = rel.replace('\\', "/");
    let path = Path::new(&replaced);
    if path.is_absolute() {
        return Err(format!("Absolute paths are not allowed: {replaced}"));
    }
    let mut parts: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(s) => {
                let s = s
                    .to_str()
                    .ok_or_else(|| format!("Non-UTF-8 path component in: {replaced}"))?;
                if s.contains(':') {
                    return Err(format!("Colon/ADS component rejected in path: {replaced}"));
                }
                if s.ends_with('.') || s.ends_with(' ') {
                    return Err(format!(
                        "Trailing dot or space rejected in path component: {replaced}"
                    ));
                }
                if is_windows_reserved_name(s) {
                    return Err(format!("Reserved device name rejected in path: {replaced}"));
                }
                parts.push(s.to_string());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!("Path traversal rejected: {replaced}"));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("Absolute paths are not allowed: {replaced}"));
            }
        }
    }
    if parts.is_empty() {
        return Err(format!("Empty relative path after normalize: {replaced}"));
    }
    Ok(parts.join("/"))
}

/// True when `meta` (obtained from `fs::symlink_metadata`) represents a symlink
/// or, on Windows, any reparse point (NTFS junction, mount point, symlink).
pub fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

/// Verify an existing path is a regular non-symlink, non-reparse file.
pub fn validate_existing_regular_file(path: &Path) -> Result<fs::Metadata, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("cannot inspect {}: {e}", path.display()))?;
    if is_symlink_or_reparse(&meta) {
        return Err(format!(
            "Symlink or reparse point rejected: {}",
            path.display()
        ));
    }
    if !meta.file_type().is_file() {
        return Err(format!("Not a regular file: {}", path.display()));
    }
    Ok(meta)
}

/// Join `rel` under `root` and ensure the result stays inside `root` both
/// lexically and on-disk (rejecting any symlink or reparse point along the path).
pub fn safe_join(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let normalized = normalize_rel_path(rel)?;
    let joined = root.join(&normalized);
    let root_norm = normalize_for_compare(root);
    let joined_norm = normalize_for_compare(&joined);
    if !joined_norm.starts_with(&root_norm) {
        return Err(format!("Path escapes project root: {rel}"));
    }

    // When `root` exists on disk, walk every existing component beneath `root`
    // using `symlink_metadata` so symlinks/junctions cannot redirect outside `root`.
    if fs::symlink_metadata(root).is_ok() {
        let canon_root = fs::canonicalize(root)
            .map_err(|e| format!("Cannot resolve project root {}: {e}", root.display()))?;
        let mut cur = root.to_path_buf();
        let mut deepest_existing = root.to_path_buf();
        for seg in normalized.split('/') {
            cur.push(seg);
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if is_symlink_or_reparse(&meta) {
                        return Err(format!("Symlink or reparse point rejected: {rel}"));
                    }
                    deepest_existing = cur.clone();
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => {
                    return Err(format!("Cannot inspect path component {rel}: {e}"));
                }
            }
        }
        let canon_deepest = fs::canonicalize(&deepest_existing)
            .map_err(|e| format!("Cannot resolve path ancestor for {rel}: {e}"))?;
        if !canon_deepest.starts_with(&canon_root) {
            return Err(format!("Path escapes project root via link: {rel}"));
        }
    }

    Ok(joined)
}

/// Verify that `target` resolves inside `base_dir` (both must exist on disk,
/// and `target` itself must not be a symlink/reparse point).
pub fn ensure_inside_dir(base_dir: &Path, target: &Path) -> Result<PathBuf, String> {
    let base_canon = fs::canonicalize(base_dir)
        .map_err(|e| format!("Cannot resolve base directory {}: {e}", base_dir.display()))?;
    let meta = fs::symlink_metadata(target)
        .map_err(|e| format!("Cannot inspect {}: {e}", target.display()))?;
    if is_symlink_or_reparse(&meta) {
        return Err(format!(
            "Symlink or reparse point rejected: {}",
            target.display()
        ));
    }
    let target_canon = fs::canonicalize(target)
        .map_err(|e| format!("Cannot resolve {}: {e}", target.display()))?;
    if !target_canon.starts_with(&base_canon) {
        return Err(format!(
            "Path escapes expected directory: {}",
            target.display()
        ));
    }
    Ok(target_canon)
}

/// Validate a session/journal identifier as a safe single-segment filename token.
pub fn validate_safe_id(id: &str) -> Result<&str, String> {
    if id.is_empty() || id.len() > 128 {
        return Err("Invalid session identifier length.".into());
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!("Invalid session identifier: {id}"));
    }
    Ok(id)
}

/// Create `dir` (and parents) and restrict permissions to owner-only (`0700`) on Unix.
pub fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("create dir {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Restrict an existing file's permissions to owner-only (`0600`) on Unix.
pub fn set_private_file_perms(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::symlink_metadata(path) {
            if !is_symlink_or_reparse(&meta) {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn normalize_for_compare(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn data_dir_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn test_data_dir_slot() -> &'static RwLock<Option<PathBuf>> {
    static SLOT: OnceLock<RwLock<Option<PathBuf>>> = OnceLock::new();
    SLOT.get_or_init(|| RwLock::new(None))
}

/// Application state directory.
///
/// In tests, `with_test_data_dir` installs an in-process override without mutating
/// process environment variables. In debug/test builds, `CODESETU_DATA_DIR` is
/// also honored for local development; release builds always use the OS user data dir.
pub fn codesetu_data_dir() -> PathBuf {
    if let Some(dir) = test_data_dir_slot().read().clone() {
        return dir;
    }
    #[cfg(any(test, debug_assertions))]
    if let Ok(override_dir) = std::env::var("CODESETU_DATA_DIR") {
        if !override_dir.is_empty() {
            return PathBuf::from(override_dir);
        }
    }
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("CodeSetu")
}

/// Run a closure with an exclusive in-process data directory override (for tests).
pub fn with_test_data_dir<T>(dir: &Path, f: impl FnOnce() -> T) -> T {
    struct ResetGuard;
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            *test_data_dir_slot().write() = None;
        }
    }
    let _lock = data_dir_lock().lock();
    *test_data_dir_slot().write() = Some(dir.to_path_buf());
    let _reset = ResetGuard;
    f()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn rejects_traversal() {
        assert!(normalize_rel_path("../etc/passwd").is_err());
        assert!(normalize_rel_path("a/../../b").is_err());
        assert!(normalize_rel_path("/abs").is_err());
        assert!(normalize_rel_path(r"..\..\windows\system32").is_err());
        assert!(normalize_rel_path(r"foo\..\..\bar").is_err());
    }

    #[test]
    fn rejects_windows_edge_cases_and_bidi() {
        assert!(normalize_rel_path("foo:stream").is_err());
        assert!(normalize_rel_path("C:relative.txt").is_err());
        assert!(normalize_rel_path("dir/CON").is_err());
        assert!(normalize_rel_path("dir/nul.txt").is_err());
        assert!(normalize_rel_path("COM1.log").is_err());
        assert!(normalize_rel_path("lpt9").is_err());
        assert!(normalize_rel_path(".env ").is_err());
        assert!(normalize_rel_path("secret.key.").is_err());
        assert!(normalize_rel_path("a/foo\x07bar").is_err());
        assert!(normalize_rel_path("a/\u{202E}txt.exe").is_err());
        assert!(normalize_rel_path("a/\u{2066}b").is_err());
    }

    #[test]
    fn accepts_nested_and_unicode() {
        assert_eq!(
            normalize_rel_path(r"src\app\main.rs").unwrap(),
            "src/app/main.rs"
        );
        assert_eq!(normalize_rel_path("./foo/bar").unwrap(), "foo/bar");
        assert_eq!(
            normalize_rel_path("docs/weird name (1) — café.txt").unwrap(),
            "docs/weird name (1) — café.txt"
        );
        assert_eq!(normalize_rel_path(".gitignore").unwrap(), ".gitignore");
    }

    #[test]
    fn safe_join_stays_in_root() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let ok = safe_join(root, "a/b.txt").unwrap();
        assert!(ok.starts_with(root));
        assert!(safe_join(root, "../escape.txt").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn safe_join_rejects_symlink_escape() {
        use std::os::unix::fs::symlink;
        let outer = tempdir().unwrap();
        let root = outer.path().join("project");
        let outside = outer.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), b"top-secret").unwrap();

        // Directory symlink inside project pointing outside.
        symlink(&outside, root.join("linkdir")).unwrap();
        assert!(safe_join(&root, "linkdir/secret.txt").is_err());
        assert!(safe_join(&root, "linkdir/newfile.txt").is_err());

        // File symlink inside project pointing outside.
        symlink(outside.join("secret.txt"), root.join("linkfile.txt")).unwrap();
        assert!(safe_join(&root, "linkfile.txt").is_err());
    }
}
