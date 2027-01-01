//! A task frozen in auto mode: the model service answered with an error a resend
//! cannot cure (an account problem, a faulty request, a refusal with nothing left to
//! withdraw). Nobody is at the terminal, so cove keeps what it has instead of
//! ending: the session is saved as always, running background agents are parked, and
//! a record here names them. Continuing the task (`/continue`, "继续") wakes them
//! first; cove never resumes a frozen task by itself, also not after a restart.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::domain::{Error, Result};
use crate::safety::permission::Mode;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Frozen {
    pub session_id: String,
    pub project: PathBuf,
    /// The error that froze the task, shortened.
    pub reason: String,
    /// Background agents parked by the freeze, woken when the task continues.
    pub agents: Vec<String>,
    pub at: u64,
}

/// Whether a task that ended on `err` freezes: in auto mode, a model service error
/// that sending the request again cannot cure (transient ones are retried there
/// until the service answers).
pub fn freezes_after(err: &Error, mode: Mode) -> bool {
    crate::safety::unattended::asks_nobody(mode)
        && matches!(err, Error::Provider(_))
        && !crate::model::provider::transient(err)
}

/// Why the task froze, in the user's words.
pub fn cause(err: &Error) -> &'static str {
    if crate::model::provider::account_blocked(err) {
        crate::tr!("engine.account")
    } else if crate::model::provider::refused(err) {
        crate::tr!("engine.refused")
    } else {
        crate::tr!("engine.rejected")
    }
}

fn dir(data_root: &Path) -> PathBuf {
    data_root.join("frozen")
}

fn path(data_root: &Path, session_id: &str) -> PathBuf {
    dir(data_root).join(format!("{session_id}.json"))
}

pub fn save(data_root: &Path, frozen: &Frozen) -> Result<()> {
    std::fs::create_dir_all(dir(data_root))?;
    crate::persist::atomic_json(&path(data_root, &frozen.session_id), frozen)
}

/// The record of a frozen session; a missing or unreadable one is none.
pub fn load(data_root: &Path, session_id: &str) -> Option<Frozen> {
    let text = std::fs::read_to_string(path(data_root, session_id)).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn remove(data_root: &Path, session_id: &str) {
    let _ = std::fs::remove_file(path(data_root, session_id));
}

/// Frozen tasks of `project`, oldest first.
pub fn in_project(data_root: &Path, project: &Path) -> Vec<Frozen> {
    let Ok(entries) = std::fs::read_dir(dir(data_root)) else {
        return Vec::new();
    };
    let mut found: Vec<Frozen> = entries
        .flatten()
        .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
        .filter_map(|text| serde_json::from_str::<Frozen>(&text).ok())
        .filter(|frozen| frozen.project == project)
        .collect();
    found.sort_by_key(|frozen| frozen.at);
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(message: &str) -> Error {
        Error::Provider(message.into())
    }

    #[test]
    fn only_auto_freezes_and_only_on_what_a_resend_cannot_cure() {
        let blocked = provider("HTTP 402 Payment Required: Insufficient Balance");
        let bad = provider("HTTP 400 Bad Request: invalid tool schema");
        let outage = provider("HTTP 503 Service Unavailable after 3 retries");
        assert!(freezes_after(&blocked, Mode::Auto));
        assert!(freezes_after(&bad, Mode::Auto));
        assert!(!freezes_after(&outage, Mode::Auto));
        assert!(!freezes_after(&Error::Cancelled, Mode::Auto));
        assert!(!freezes_after(&Error::Tool("x".into()), Mode::Auto));
        for mode in [Mode::Default, Mode::Bypass, Mode::Plan] {
            assert!(!freezes_after(&blocked, mode), "{mode:?}");
            assert!(!freezes_after(&bad, mode), "{mode:?}");
        }
        assert!(cause(&blocked).contains("余额"));
    }

    #[test]
    fn a_record_is_kept_per_session_and_listed_per_project() {
        let data = tempfile::tempdir().unwrap();
        let record = |session: &str, project: &str, at: u64| Frozen {
            session_id: session.into(),
            project: PathBuf::from(project),
            reason: "HTTP 402".into(),
            agents: vec!["agent-1".into()],
            at,
        };
        assert_eq!(load(data.path(), "s1"), None);
        save(data.path(), &record("s2", "/p", 20)).unwrap();
        save(data.path(), &record("s1", "/p", 10)).unwrap();
        save(data.path(), &record("s3", "/other", 5)).unwrap();
        assert_eq!(load(data.path(), "s1"), Some(record("s1", "/p", 10)));
        let listed: Vec<_> = in_project(data.path(), Path::new("/p"))
            .into_iter()
            .map(|frozen| frozen.session_id)
            .collect();
        assert_eq!(listed, ["s1", "s2"]);
        remove(data.path(), "s1");
        assert_eq!(load(data.path(), "s1"), None);
        assert_eq!(in_project(data.path(), Path::new("/p")).len(), 1);
    }
}
