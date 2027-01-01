//! The task ledger (0089): one JSON line per finished task in `<data_dir>/tasks.jsonl`,
//! appended like the trace (size-capped, rotated once). It ties a task to its result and
//! to the memories and rules it ran with, which the per-session acceptance report cannot:
//! that file is rewritten by every task of the session.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::app::diagnostics::JsonLog;

pub const FILE: &str = "tasks.jsonl";
const LIMIT: u64 = 4 * 1024 * 1024;

pub fn path(data_dir: &Path) -> PathBuf {
    data_dir.join(FILE)
}

pub fn log(data_dir: &Path) -> JsonLog {
    JsonLog::new(path(data_dir), LIMIT)
}

/// What one line holds besides the timestamp, kind and build `JsonLog` adds.
#[derive(Default)]
pub struct Line<'a> {
    pub session_id: &'a str,
    pub task_id: Option<&'a str>,
    pub cwd: String,
    pub completed: bool,
    pub error_kind: Option<&'static str>,
    pub verification: Option<&'a str>,
    pub failed_checks: Vec<&'a str>,
    pub failures: u32,
    pub review: Option<&'a str>,
    pub checks_touched: usize,
    pub memories: Vec<String>,
    pub rules: Option<&'a [String]>,
}

impl Line<'_> {
    pub fn to_json(&self) -> Value {
        let mut value = json!({
            "session_id": self.session_id,
            "cwd": self.cwd,
            "completed": self.completed,
            "failures": self.failures,
            "checks_touched": self.checks_touched,
            "memories": self.memories,
        });
        let map = value.as_object_mut().expect("object literal");
        let mut put = |key: &str, field: Option<Value>| {
            if let Some(field) = field {
                map.insert(key.into(), field);
            }
        };
        put("task_id", self.task_id.map(Value::from));
        put("error_kind", self.error_kind.map(Value::from));
        if !self.completed {
            let stop = match self.error_kind {
                Some("E5002") => "cancel",
                Some("E5003") => "compact",
                Some("E5009") => "verify",
                Some("E5010") => "refusal",
                _ => "other",
            };
            put("stop", Some(Value::from(stop)));
        }
        put("verification", self.verification.map(Value::from));
        put(
            "failed_checks",
            (!self.failed_checks.is_empty()).then(|| json!(self.failed_checks)),
        );
        put("review", self.review.map(Value::from));
        if let Some(rules) = self.rules {
            put("rules", Some(json!(rules.len())));
            put("rules_hash", Some(Value::from(rules_hash(rules))));
        }
        value
    }
}

/// The first 16 hex digits of the SHA-256 of the rules, one per line.
pub fn rules_hash(rules: &[String]) -> String {
    let digest = format!("{:x}", Sha256::digest(rules.join("\n").as_bytes()));
    crate::text::head(&digest, 16).to_owned()
}

/// Entry id → the latest time (Unix seconds) a task injected it, from the current and
/// the rotated file; unreadable lines are skipped. Also the earliest line's time.
pub fn last_injected(data_dir: &Path) -> (HashMap<String, u64>, Option<u64>) {
    let mut last: HashMap<String, u64> = HashMap::new();
    let mut first: Option<u64> = None;
    let current = path(data_dir);
    let mut rotated = current.as_os_str().to_owned();
    rotated.push(".1");
    for file in [PathBuf::from(rotated), current] {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        for line in text.lines() {
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(at) = value
                .get("t")
                .and_then(Value::as_str)
                .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                .and_then(|t| u64::try_from(t.timestamp()).ok())
            else {
                continue;
            };
            first = Some(first.map_or(at, |first| first.min(at)));
            for id in value
                .get("memories")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                let slot = last.entry(id.to_owned()).or_default();
                *slot = (*slot).max(at);
            }
        }
    }
    (last, first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_uses_the_final_reason_not_an_earlier_failure() {
        for (code, stop) in [
            ("E5002", "cancel"),
            ("E5003", "compact"),
            ("E5009", "verify"),
            ("E5010", "refusal"),
            ("E5008", "other"),
        ] {
            let line = Line {
                verification: Some("failed"),
                error_kind: Some(code),
                ..Line::default()
            };
            assert_eq!(line.to_json()["stop"], stop);
        }
    }

    #[test]
    fn lines_round_trip_and_bad_lines_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let rules = vec!["a".to_owned(), "b".to_owned()];
        let line = Line {
            session_id: "s1",
            task_id: Some("t1"),
            cwd: "d:/x".into(),
            completed: true,
            verification: Some("failed"),
            failed_checks: vec!["cargo test"],
            memories: vec!["m1".into(), "m2".into()],
            rules: Some(&rules),
            ..Line::default()
        };
        let value = line.to_json();
        assert_eq!(value["task_id"], "t1");
        assert_eq!(value["rules"], 2);
        assert_eq!(value["rules_hash"].as_str().unwrap().len(), 16);
        assert_eq!(value["failed_checks"], json!(["cargo test"]));
        assert!(value.get("review").is_none() && value.get("error_kind").is_none());
        let log = log(dir.path());
        log.write("task", value);
        log.write(
            "task",
            Line {
                session_id: "s1",
                memories: vec!["m1".into()],
                ..Line::default()
            }
            .to_json(),
        );
        // A truncated last line, as after a crash mid-write.
        let mut text = std::fs::read_to_string(path(dir.path())).unwrap();
        text.push_str("{\"t\":\"2026-");
        std::fs::write(path(dir.path()), text).unwrap();
        let (last, first) = last_injected(dir.path());
        assert_eq!(last.len(), 2);
        assert!(last["m1"] >= last["m2"]);
        assert!(first.is_some_and(|first| first <= last["m2"]));
        assert!(last_injected(&dir.path().join("none")).0.is_empty());
    }

    #[test]
    fn the_rules_hash_follows_the_rules() {
        let one = rules_hash(&["a".into()]);
        assert_eq!(one, rules_hash(&["a".into()]));
        assert_ne!(one, rules_hash(&["a".into(), "b".into()]));
    }
}
