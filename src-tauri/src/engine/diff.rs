use crate::engine::hash::{classify_kind, LARGE_TEXT_BYTES};
use crate::engine::paths::{is_symlink_or_reparse, safe_join};
use crate::engine::types::{DiffHunk, FileDiff, FileKind};
use similar::{ChangeTag, TextDiff};
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

const MAX_DIFF_CHARS: usize = 400_000;

enum ReadBounded {
    Missing,
    Text(String),
    Large,
    Binary(Option<String>),
}

fn inspect_side(path: &Path) -> Result<Option<u64>, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) {
                return Err(format!(
                    "Symlink or reparse point rejected: {}",
                    path.display()
                ));
            }
            if !meta.file_type().is_file() {
                return Err(format!("Not a regular file: {}", path.display()));
            }
            Ok(Some(meta.len()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn read_bounded_utf8(path: &Path) -> ReadBounded {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ReadBounded::Missing,
        Err(e) => return ReadBounded::Binary(Some(e.to_string())),
    };
    let mut buf = Vec::new();
    if let Err(e) = file.take(LARGE_TEXT_BYTES + 1).read_to_end(&mut buf) {
        return ReadBounded::Binary(Some(e.to_string()));
    }
    if (buf.len() as u64) > LARGE_TEXT_BYTES {
        return ReadBounded::Large;
    }
    match String::from_utf8(buf) {
        Ok(s) => ReadBounded::Text(s),
        Err(_) => ReadBounded::Binary(None),
    }
}

pub fn file_diff(this_pc: &Path, brought_over: &Path, rel: &str) -> FileDiff {
    let this_path = match safe_join(this_pc, rel) {
        Ok(p) => p,
        Err(e) => {
            return FileDiff {
                rel_path: rel.to_string(),
                kind: FileKind::Binary,
                this_exists: false,
                brought_exists: false,
                hunks: vec![],
                truncated: false,
                error: Some(e),
            };
        }
    };
    let brought_path = match safe_join(brought_over, rel) {
        Ok(p) => p,
        Err(e) => {
            return FileDiff {
                rel_path: rel.to_string(),
                kind: FileKind::Binary,
                this_exists: false,
                brought_exists: false,
                hunks: vec![],
                truncated: false,
                error: Some(e),
            };
        }
    };

    let this_size = match inspect_side(&this_path) {
        Ok(s) => s,
        Err(e) => {
            return FileDiff {
                rel_path: rel.to_string(),
                kind: FileKind::Binary,
                this_exists: false,
                brought_exists: false,
                hunks: vec![],
                truncated: false,
                error: Some(e),
            };
        }
    };
    let brought_size = match inspect_side(&brought_path) {
        Ok(s) => s,
        Err(e) => {
            return FileDiff {
                rel_path: rel.to_string(),
                kind: FileKind::Binary,
                this_exists: this_size.is_some(),
                brought_exists: false,
                hunks: vec![],
                truncated: false,
                error: Some(e),
            };
        }
    };

    let this_exists = this_size.is_some();
    let brought_exists = brought_size.is_some();

    let size = this_size.unwrap_or(0).max(brought_size.unwrap_or(0));
    let kind_path = if this_exists {
        this_path.as_path()
    } else {
        brought_path.as_path()
    };
    let kind = classify_kind(kind_path, size);

    if matches!(kind, FileKind::Binary | FileKind::Large) || size > LARGE_TEXT_BYTES {
        return FileDiff {
            rel_path: rel.to_string(),
            kind,
            this_exists,
            brought_exists,
            hunks: vec![],
            truncated: false,
            error: None,
        };
    }

    let this_text = if this_exists {
        match read_bounded_utf8(&this_path) {
            ReadBounded::Text(s) => s,
            ReadBounded::Missing => String::new(),
            ReadBounded::Large => {
                return FileDiff {
                    rel_path: rel.to_string(),
                    kind: FileKind::Large,
                    this_exists,
                    brought_exists,
                    hunks: vec![],
                    truncated: false,
                    error: None,
                };
            }
            ReadBounded::Binary(err) => {
                return FileDiff {
                    rel_path: rel.to_string(),
                    kind: FileKind::Binary,
                    this_exists,
                    brought_exists,
                    hunks: vec![],
                    truncated: false,
                    error: err,
                };
            }
        }
    } else {
        String::new()
    };

    let brought_text = if brought_exists {
        match read_bounded_utf8(&brought_path) {
            ReadBounded::Text(s) => s,
            ReadBounded::Missing => String::new(),
            ReadBounded::Large => {
                return FileDiff {
                    rel_path: rel.to_string(),
                    kind: FileKind::Large,
                    this_exists,
                    brought_exists,
                    hunks: vec![],
                    truncated: false,
                    error: None,
                };
            }
            ReadBounded::Binary(err) => {
                return FileDiff {
                    rel_path: rel.to_string(),
                    kind: FileKind::Binary,
                    this_exists,
                    brought_exists,
                    hunks: vec![],
                    truncated: false,
                    error: err,
                };
            }
        }
    } else {
        String::new()
    };

    let truncated = this_text.len() + brought_text.len() > MAX_DIFF_CHARS;
    let left = if truncated {
        truncate(&this_text)
    } else {
        this_text.as_str()
    };
    let right = if truncated {
        truncate(&brought_text)
    } else {
        brought_text.as_str()
    };

    let diff = TextDiff::from_lines(left, right);
    let mut hunks = Vec::new();
    for change in diff.iter_all_changes() {
        let tag = match change.tag() {
            ChangeTag::Equal => "equal",
            ChangeTag::Delete => "delete",
            ChangeTag::Insert => "insert",
        };
        let value = change.to_string();
        hunks.push(DiffHunk {
            tag: tag.into(),
            this_text: if tag != "insert" {
                value.clone()
            } else {
                String::new()
            },
            brought_text: if tag != "delete" {
                value
            } else {
                String::new()
            },
        });
        if hunks.len() > 4000 {
            return FileDiff {
                rel_path: rel.to_string(),
                kind: FileKind::Text,
                this_exists,
                brought_exists,
                hunks,
                truncated: true,
                error: None,
            };
        }
    }

    FileDiff {
        rel_path: rel.to_string(),
        kind: FileKind::Text,
        this_exists,
        brought_exists,
        hunks,
        truncated,
        error: None,
    }
}

fn truncate(s: &str) -> &str {
    let mut end = MAX_DIFF_CHARS / 2;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end.min(s.len())]
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn detects_large_brought_file_when_local_missing() {
        let dir = tempdir().unwrap();
        let this_pc = dir.path().join("this");
        let brought = dir.path().join("brought");
        fs::create_dir_all(&this_pc).unwrap();
        fs::create_dir_all(&brought).unwrap();
        let big = vec![b'a'; (LARGE_TEXT_BYTES as usize) + 64];
        fs::write(brought.join("huge.txt"), &big).unwrap();

        let d = file_diff(&this_pc, &brought, "huge.txt");
        assert!(matches!(d.kind, FileKind::Large));
        assert!(!d.this_exists);
        assert!(d.brought_exists);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_in_diff() {
        use std::os::unix::fs::symlink;
        let dir = tempdir().unwrap();
        let this_pc = dir.path().join("this");
        let brought = dir.path().join("brought");
        fs::create_dir_all(&this_pc).unwrap();
        fs::create_dir_all(&brought).unwrap();
        let outside = dir.path().join("secret.txt");
        fs::write(&outside, b"top-secret").unwrap();
        symlink(&outside, this_pc.join("leak.txt")).unwrap();

        let d = file_diff(&this_pc, &brought, "leak.txt");
        assert!(d.error.is_some());
        assert!(d.hunks.is_empty());
    }
}
