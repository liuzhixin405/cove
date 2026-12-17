//! Which version of each file the model has seen, so `write` cannot replace a file it never
//! read or that changed on disk since (user edits, formatters, shell commands).
//!
//! Any successful read counts, partial ones too: the snapshot always covers the whole file,
//! and a 2000-line window must not make big files unwritable. Content (size + SHA-256)
//! rather than mtime: identical rewrites stay valid, sub-second changes are caught.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Mutex,
};

use sha2::{Digest, Sha256};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Snapshot {
    size: u64,
    sum: [u8; 32],
}

impl Snapshot {
    fn of(bytes: &[u8]) -> Self {
        Self {
            size: bytes.len() as u64,
            sum: Sha256::digest(bytes).into(),
        }
    }
}

/// What `FileTracker::check` says when it refuses; `rejected_before_writing` recognises
/// the same two texts, so wording and recognition cannot drift apart.
const NEVER_READ: &str = "exists and has not been read in this session";
const CHANGED_SINCE_READ: &str = "has changed since you last read it";

/// True when `content` is a `write` result produced by [`FileTracker::check`] refusing:
/// the call changed nothing, so reading the file and writing again leaves no trace of it.
pub fn rejected_before_writing(content: &str) -> bool {
    content.contains(NEVER_READ) || content.contains(CHANGED_SINCE_READ)
}

/// Shared by every `LocalTools` view of one session (including read-only sub-agents).
#[derive(Default)]
pub struct FileTracker {
    seen: Mutex<HashMap<PathBuf, Snapshot>>,
}

impl FileTracker {
    /// `path` is canonical (as `LocalTools::resolve` returns it).
    pub fn record(&self, path: &Path, bytes: &[u8]) {
        if let Ok(mut seen) = self.seen.lock() {
            seen.insert(path.to_path_buf(), Snapshot::of(bytes));
        }
    }

    /// `Err` (worded for the model) unless `current` is the version last read or written.
    pub fn check(&self, path: &Path, shown: &str, current: &[u8]) -> Result<(), String> {
        let known = self
            .seen
            .lock()
            .map_err(|_| "file tracker lock poisoned".to_owned())?
            .get(path)
            .copied();
        match known {
            None => Err(format!(
                "{shown} {NEVER_READ}; read it first so the change is based on its current content"
            )),
            Some(snapshot) if snapshot != Snapshot::of(current) => Err(format!(
                "{shown} {CHANGED_SINCE_READ} (edited by the user or a command); read it again so those changes are not lost"
            )),
            Some(_) => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_need_the_current_version() {
        let tracker = FileTracker::default();
        let path = Path::new("/w/a.txt");
        assert!(
            tracker
                .check(path, "a.txt", b"x")
                .unwrap_err()
                .contains("read it first")
        );
        tracker.record(path, b"x");
        assert!(tracker.check(path, "a.txt", b"x").is_ok());
        assert!(
            tracker
                .check(path, "a.txt", b"y")
                .unwrap_err()
                .contains("changed")
        );
    }

    #[test]
    fn both_refusals_are_recognised_and_other_failures_are_not() {
        let tracker = FileTracker::default();
        let path = Path::new("/w/a.txt");
        let unread = tracker.check(path, "a.txt", b"x").unwrap_err();
        tracker.record(path, b"x");
        let changed = tracker.check(path, "a.txt", b"y").unwrap_err();
        assert!(rejected_before_writing(&unread));
        assert!(rejected_before_writing(&changed));
        assert!(!rejected_before_writing(
            "a.txt: permission denied (os error 5)"
        ));
        assert!(!rejected_before_writing("a.txt is too large to write"));
    }
}
