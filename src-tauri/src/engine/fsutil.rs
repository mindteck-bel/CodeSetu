//! Cross-platform durable file helpers (replace, fsync, atomic write, process lock).

use crate::engine::paths::{
    codesetu_data_dir, ensure_private_dir, is_symlink_or_reparse, validate_existing_regular_file,
};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

fn create_unique_temp(dest: &Path, private: bool) -> Result<(PathBuf, File), String> {
    let stem = dest.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    for _ in 0..8 {
        let nonce = Uuid::new_v4().simple();
        let tmp = dest.with_file_name(format!(".{stem}.{nonce}.codesetu.tmp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        match opts.open(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create temp {}: {e}", tmp.display())),
        }
    }
    Err(format!(
        "failed to allocate unique temp file beside {}",
        dest.display()
    ))
}

fn reject_symlink_dest(dest: &Path) -> Result<(), String> {
    match fs::symlink_metadata(dest) {
        Ok(meta) if is_symlink_or_reparse(&meta) => Err(format!(
            "Refusing to overwrite symlink or reparse point: {}",
            dest.display()
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!(
            "cannot inspect destination {}: {e}",
            dest.display()
        )),
    }
}

/// Copy `src` → unique temp beside `dest`, compute BLAKE3 while streaming,
/// optionally verify `expected_hash` BEFORE replacing `dest`, fsync via the
/// write handle, then atomically replace `dest` (Windows-safe `MoveFileExW`).
pub fn replace_file_and_hash(
    src: &Path,
    dest: &Path,
    expected_hash: Option<&str>,
) -> Result<String, String> {
    validate_existing_regular_file(src)?;
    reject_symlink_dest(dest)?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let (tmp, mut out) = create_unique_temp(dest, false)?;

    let copy_result: Result<String, String> = (|| {
        // Copy + hash + sync on the same write handle so Windows FlushFileBuffers works.
        let mut inp = File::open(src).map_err(|e| format!("open source: {e}"))?;
        let mut hasher = blake3::Hasher::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = inp.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        }
        let actual_hash = hasher.finalize().to_hex().to_string();
        if let Some(expected) = expected_hash {
            if actual_hash != expected {
                return Err(format!(
                    "source content changed during copy (expected {expected}, got {actual_hash})"
                ));
            }
        }
        out.sync_all()
            .map_err(|e| format!("fsync temp {}: {e}", tmp.display()))?;
        drop(out);
        drop(inp);
        Ok(actual_hash)
    })();

    let actual_hash = match copy_result {
        Ok(h) => h,
        Err(e) => {
            let _ = remove_file_resilient(&tmp);
            return Err(e);
        }
    };

    if let Err(e) = durable_rename(&tmp, dest) {
        let _ = remove_file_resilient(&tmp);
        return Err(e);
    }
    Ok(actual_hash)
}

/// Copy `src` → unique temp beside `dest`, fsync via a **write** handle, then replace
/// `dest` (Windows-safe `MoveFileExW`).
pub fn replace_file(src: &Path, dest: &Path) -> Result<(), String> {
    replace_file_and_hash(src, dest, None).map(|_| ())
}

fn write_atomic_inner(path: &Path, bytes: &[u8], private: bool) -> Result<(), String> {
    reject_symlink_dest(path)?;
    if let Some(parent) = path.parent() {
        if private {
            ensure_private_dir(parent)?;
        } else {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    let (tmp, mut f) = create_unique_temp(path, private)?;
    let write_res: Result<(), String> = (|| {
        f.write_all(bytes).map_err(|e| e.to_string())?;
        f.sync_all()
            .map_err(|e| format!("fsync temp {}: {e}", tmp.display()))?;
        // Explicit close before rename (important on Windows).
        drop(f);
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = remove_file_resilient(&tmp);
        return Err(e);
    }
    if let Err(e) = durable_rename(&tmp, path) {
        let _ = remove_file_resilient(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Write bytes via unique temp + fsync (writer handle) + atomic replace.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    write_atomic_inner(path, bytes, false)
}

/// Write private state bytes (`0600` on Unix, `0700` parent dir) via unique temp + fsync + replace.
pub fn write_atomic_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    write_atomic_inner(path, bytes, true)
}

/// Durably flush file contents. On Windows the handle must be writable —
/// `File::open` (read-only) + `sync_all` fails with Access Denied.
pub fn fsync_path(path: &Path) -> Result<(), String> {
    validate_existing_regular_file(path)?;
    {
        let f = OpenOptions::new()
            .write(true)
            .read(true)
            .open(path)
            .map_err(|e| format!("fsync open {}: {e}", path.display()))?;
        f.sync_all()
            .map_err(|e| format!("fsync {}: {e}", path.display()))?;
        drop(f);
    }
    // Best-effort directory fsync on Unix.
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

pub fn clear_readonly(path: &Path) {
    // Readonly-bit clearing is only needed on Windows for overwrite/delete.
    // On Unix, `set_readonly(false)` would make the file world-writable — skip.
    #[cfg(windows)]
    {
        if let Ok(meta) = fs::symlink_metadata(path) {
            if is_symlink_or_reparse(&meta) {
                return;
            }
            let mut perms = meta.permissions();
            if perms.readonly() {
                #[allow(clippy::permissions_set_readonly_false)]
                {
                    perms.set_readonly(false);
                }
                let _ = fs::set_permissions(path, perms);
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
    }
}

/// Remove a file (or unlink a dangling symlink), clearing readonly on regular
/// files and retrying on Windows sharing/access errors.
pub fn remove_file_resilient(path: &Path) -> Result<(), String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("cannot inspect {}: {e}", path.display())),
    };
    if !is_symlink_or_reparse(&meta) {
        clear_readonly(path);
    }
    #[cfg(windows)]
    {
        win::remove_resilient(path, !is_symlink_or_reparse(&meta))
    }
    #[cfg(not(windows))]
    {
        fs::remove_file(path).map_err(|e| e.to_string())
    }
}

/// Rename with replace semantics.
///
/// Windows: `MoveFileExW` with `MOVEFILE_REPLACE_EXISTING` (do **not** delete
/// the destination first — that races with AV and fails with Access Denied).
/// Unix: `rename(2)` replaces atomically.
pub fn durable_rename(from: &Path, to: &Path) -> Result<(), String> {
    reject_symlink_dest(to)?;
    #[cfg(windows)]
    {
        win::replace_rename(from, to)
    }
    #[cfg(not(windows))]
    {
        fs::rename(from, to).map_err(|e| e.to_string())
    }
}

/// Overwrite `to` by streaming from `from` (last-resort Windows fallback).
pub fn copy_over_inplace(from: &Path, to: &Path) -> Result<(), String> {
    validate_existing_regular_file(from)?;
    reject_symlink_dest(to)?;
    clear_readonly(to);
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut inp = File::open(from).map_err(|e| e.to_string())?;
    let mut out = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(to)
        .map_err(|e| e.to_string())?;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = inp.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
    }
    out.sync_all().map_err(|e| e.to_string())?;
    drop(out);
    drop(inp);
    let _ = remove_file_resilient(from);
    Ok(())
}

/// Cross-process advisory lock over the CodeSetu state directory.
/// Automatically released by the OS when dropped or if the process terminates.
pub struct ProcessLock {
    _file: File,
}

impl ProcessLock {
    pub fn try_acquire() -> Result<Self, String> {
        let data_dir = codesetu_data_dir();
        ensure_private_dir(&data_dir)?;
        let lock_path = data_dir.join("codesetu.lock");
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts
            .open(&lock_path)
            .map_err(|e| format!("cannot open lock file {}: {e}", lock_path.display()))?;

        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            const LOCK_EX: i32 = 2;
            const LOCK_NB: i32 = 4;
            extern "C" {
                fn flock(fd: i32, operation: i32) -> i32;
            }
            let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
            if rc != 0 {
                return Err(
                    "Another CodeSetu apply, undo, or recovery operation is already in progress."
                        .into(),
                );
            }
        }

        #[cfg(windows)]
        {
            win::try_lock_exclusive(&file)?;
        }

        Ok(Self { _file: file })
    }
}

#[cfg(windows)]
mod win {
    use super::{clear_readonly, copy_over_inplace, reject_symlink_dest};
    use std::ffi::c_void;
    use std::fs::{self, File};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;
    use std::thread;
    use std::time::Duration;

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x0000_0001;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x0000_0008;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_SHARING_VIOLATION: u32 = 32;
    const ERROR_LOCK_VIOLATION: u32 = 33;
    const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x0000_0001;
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: *mut c_void,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(
            lpExistingFileName: *const u16,
            lpNewFileName: *const u16,
            dwFlags: u32,
        ) -> i32;
        fn GetLastError() -> u32;
        fn LockFileEx(
            hFile: *mut c_void,
            dwFlags: u32,
            dwReserved: u32,
            nNumberOfBytesToLockLow: u32,
            nNumberOfBytesToLockHigh: u32,
            lpOverlapped: *mut Overlapped,
        ) -> i32;
    }

    pub fn try_lock_exclusive(file: &File) -> Result<(), String> {
        let mut overlapped = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: std::ptr::null_mut(),
        };
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle(),
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                1,
                0,
                &mut overlapped,
            )
        };
        if ok == 0 {
            return Err(
                "Another CodeSetu apply, undo, or recovery operation is already in progress."
                    .into(),
            );
        }
        Ok(())
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    fn retryable(err: u32) -> bool {
        matches!(
            err,
            ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION
        )
    }

    pub fn replace_rename(from: &Path, to: &Path) -> Result<(), String> {
        reject_symlink_dest(to)?;
        clear_readonly(to);
        clear_readonly(from);
        let from_w = wide(from);
        let to_w = wide(to);
        let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;

        for attempt in 0..10 {
            let ok = unsafe { MoveFileExW(from_w.as_ptr(), to_w.as_ptr(), flags) };
            if ok != 0 {
                return Ok(());
            }
            let err = unsafe { GetLastError() };
            if retryable(err) && attempt < 9 {
                thread::sleep(Duration::from_millis(15 * (1 << attempt.min(5))));
                clear_readonly(to);
                clear_readonly(from);
                continue;
            }
            // Last resort: stream overwrite in place, then delete temp.
            match copy_over_inplace(from, to) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    return Err(format!(
                        "MoveFileExW failed (winerror {err}) replacing {} <- {}: {e}",
                        to.display(),
                        from.display()
                    ));
                }
            }
        }
        Err(format!(
            "MoveFileExW failed after retries: {} <- {}",
            to.display(),
            from.display()
        ))
    }

    pub fn remove_resilient(path: &Path, allow_clear_readonly: bool) -> Result<(), String> {
        if allow_clear_readonly {
            clear_readonly(path);
        }
        for attempt in 0..10 {
            match fs::remove_file(path) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    let code = e.raw_os_error().unwrap_or(0) as u32;
                    if retryable(code) && attempt < 9 {
                        thread::sleep(Duration::from_millis(15 * (1 << attempt.min(5))));
                        if allow_clear_readonly {
                            clear_readonly(path);
                        }
                        continue;
                    }
                    // Treat already-gone as success.
                    if e.kind() == std::io::ErrorKind::NotFound {
                        return Ok(());
                    }
                    return Err(format!("cannot remove {}: {e}", path.display()));
                }
            }
        }
        Err(format!("cannot remove {} after retries", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::paths::with_test_data_dir;
    use tempfile::tempdir;

    #[test]
    fn fsync_path_works_after_write() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("x.txt");
        fs::write(&p, b"data").unwrap();
        // Must not Access Denied on Windows (needs write-capable open).
        fsync_path(&p).unwrap();
    }

    #[test]
    fn overwrite_existing() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src.txt");
        let dest = dir.path().join("dest.txt");
        fs::write(&src, b"new").unwrap();
        fs::write(&dest, b"old").unwrap();
        replace_file(&src, &dest).unwrap();
        assert_eq!(fs::read_to_string(&dest).unwrap(), "new");
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".codesetu.tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn overwrite_existing_twice() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src.txt");
        let dest = dir.path().join("dest.txt");
        fs::write(&src, b"v1").unwrap();
        fs::write(&dest, b"old").unwrap();
        replace_file(&src, &dest).unwrap();
        fs::write(&src, b"v2").unwrap();
        replace_file(&src, &dest).unwrap();
        assert_eq!(fs::read_to_string(&dest).unwrap(), "v2");
    }

    #[test]
    fn replace_file_and_hash_rejects_hash_mismatch_before_rename() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src.txt");
        let dest = dir.path().join("dest.txt");
        fs::write(&src, b"swapped").unwrap();
        fs::write(&dest, b"original").unwrap();
        let err = replace_file_and_hash(&src, &dest, Some("0000000000")).unwrap_err();
        assert!(err.contains("changed during copy"));
        // Destination must remain untouched and no temp file left behind.
        assert_eq!(fs::read_to_string(&dest).unwrap(), "original");
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".codesetu.tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn write_atomic_roundtrip() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("a.json");
        write_atomic(&p, br#"{"ok":true}"#).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), r#"{"ok":true}"#);
        write_atomic(&p, br#"{"ok":false}"#).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), r#"{"ok":false}"#);
    }

    #[test]
    fn remove_file_resilient_deletes() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("gone.txt");
        fs::write(&p, b"x").unwrap();
        remove_file_resilient(&p).unwrap();
        assert!(!p.exists());
    }

    #[cfg(unix)]
    #[test]
    fn ignores_dangling_tmp_symlink_and_rejects_dest_symlink() {
        use std::os::unix::fs::symlink;
        let dir = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let target = outside.path().join("victim.txt");

        // Pre-plant a dangling symlink at the old predictable temp name.
        symlink(&target, dir.path().join("a.json.codesetu.tmp")).unwrap();
        let dest = dir.path().join("a.json");
        write_atomic(&dest, b"safe").unwrap();
        assert!(!target.exists(), "must never follow planted temp symlink");
        assert_eq!(fs::read_to_string(&dest).unwrap(), "safe");

        // Direct symlink destination must be rejected.
        let sym_dest = dir.path().join("link.json");
        symlink(&target, &sym_dest).unwrap();
        assert!(write_atomic(&sym_dest, b"nope").is_err());
        assert!(!target.exists());

        // Dangling symlink must be unlinked cleanly by remove_file_resilient.
        remove_file_resilient(&sym_dest).unwrap();
        assert!(fs::symlink_metadata(&sym_dest).is_err());
    }

    #[test]
    fn process_lock_prevents_overlap_and_releases_on_drop() {
        let dir = tempdir().unwrap();
        with_test_data_dir(dir.path(), || {
            let guard = ProcessLock::try_acquire().unwrap();
            assert!(ProcessLock::try_acquire().is_err());
            drop(guard);
            let _guard2 = ProcessLock::try_acquire().unwrap();
        });
    }
}
