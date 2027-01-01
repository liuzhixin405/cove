//! Acceptance report per task: the checks that ran with their evidence, the verification
//! outcome, the end-of-task review and the git work state, saved as
//! `<data_dir>/acceptance/<session>.json`.
//! It records what happened; it is not the model's claim of completion.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};

use super::{CheckRecord, Evidence, GitEvent, ReviewRecord};
use crate::{engine::turn::TurnHook, session::Session};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GitState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
    /// Files with uncommitted changes (`git status --porcelain`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uncommitted_files: Option<usize>,
    /// Commits not on the upstream branch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unpushed_commits: Option<u64>,
    #[serde(default)]
    pub events: Vec<GitEvent>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Report {
    pub version: u32,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub cwd: PathBuf,
    pub request: String,
    pub started_at: u64,
    pub finished_at: u64,
    /// The task ended normally (not an error, limit or cancellation).
    pub completed: bool,
    /// passed, failed, not_run, or absent when no automatic verification applied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification: Option<String>,
    pub checks: Vec<CheckRecord>,
    pub git: GitState,
    /// The citation check of an answer that changed no files; absent when none ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub citations: Option<super::cite::CitationStats>,
    /// The end-of-task review; absent when none ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewRecord>,
    /// The change impact: counts and the callers no test refers to; absent
    /// when it was not computed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub impact: Option<crate::safety::impact::ImpactRecord>,
    /// The cove build that wrote the report; absent in older reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    /// Test files and check configuration the task changed (at most 30), so a check
    /// that passes because its own test was changed is visible.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks_touched: Vec<String>,
}

pub fn path(data_dir: &Path, session_id: &str) -> PathBuf {
    data_dir
        .join("acceptance")
        .join(format!("{session_id}.json"))
}

pub fn load(data_dir: &Path, session_id: &str) -> Option<Report> {
    crate::persist::read_json(&path(data_dir, session_id)).ok()
}

pub fn summary(report: &Report) -> String {
    let mut out = crate::trf!(
        "safety.report",
        report.session_id,
        report
            .request
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(200)
            .collect::<String>(),
        if report.completed {
            crate::tr!("safety.ended")
        } else {
            crate::tr!("safety.stopped")
        },
        report
            .verification
            .as_deref()
            .map(super::check_status)
            .unwrap_or(crate::tr!("safety.none_applied"))
    );
    if report.checks.is_empty() {
        out.push_str(crate::tr!("safety.no_checks"));
    }
    if let Some(citations) = &report.citations {
        out.push_str(&citations.summary());
        out.push('\n');
    }
    if let Some(review) = &report.review {
        out.push_str(&review_summary(review));
        out.push('\n');
    }
    if let Some(impact) = &report.impact {
        out.push_str(&impact.summary());
        out.push('\n');
        for caller in impact.untested.iter().take(5) {
            out.push_str(&crate::trf!(
                "safety.untested",
                caller.file,
                caller.line,
                caller.symbol
            ));
        }
    }
    if !report.checks_touched.is_empty() {
        out.push_str(&crate::trf!(
            "safety.checks_touched",
            report.checks_touched.join(crate::tr!("safety.comma"))
        ));
    }
    for check in &report.checks {
        let status = super::check_status(&check.status);
        out.push_str(&format!(
            "  {status}{} {}{}\n",
            " ".repeat(9usize.saturating_sub(crate::text::width(status))),
            check.command,
            check
                .exit_code
                .map(|code| crate::trf!("safety.exit"))
                .unwrap_or_default()
        ));
    }
    let git = &report.git;
    match &git.head {
        None => out.push_str(crate::tr!("safety.no_repo")),
        Some(head) => {
            out.push_str(&crate::trf!(
                "safety.git_report",
                crate::text::head(head, 12),
                git.uncommitted_files.map_or("?".into(), |n| n.to_string()),
                match (&git.upstream, git.unpushed_commits) {
                    (Some(upstream), Some(n)) => crate::trf!("safety.upstream"),
                    _ => crate::tr!("safety.no_upstream").into(),
                }
            ));
        }
    }
    for event in &git.events {
        out.push_str(&format!(
            "  {} {}: {}\n",
            event.action,
            if event.succeeded {
                crate::tr!("safety.succeeded")
            } else {
                crate::tr!("safety.git_failed")
            },
            event.command
        ));
    }
    out
}

/// One line on the end-of-task review: `审查（项目审查命令）：通过，2 轮`.
pub fn review_summary(review: &ReviewRecord) -> String {
    let who = if review.reviewer == "project" {
        crate::tr!("safety.project_reviewer")
    } else {
        crate::tr!("safety.self_reviewer")
    };
    let outcome = match review.outcome.as_str() {
        "passed" => crate::tr!("safety.passed"),
        "failed" => crate::tr!("safety.not_passed"),
        "not_run" => crate::tr!("safety.review_not_run"),
        "unparsed" => crate::tr!("safety.inconclusive"),
        "handed_back" => crate::tr!("safety.issues_returned"),
        other => other,
    };
    let mut text = crate::trf!("safety.review_summary", review.rounds);
    if !review.open.is_empty() {
        let label = if review.outcome == "passed" {
            crate::tr!("safety.no_action")
        } else {
            crate::tr!("safety.unresolved")
        };
        text.push_str(&crate::trf!(
            "safety.open",
            crate::text::short(&review.open.join(crate::tr!("safety.semicolon")), 300)
        ));
    }
    text
}

/// A read-only git query for the acceptance report (10 s); `None` on any failure.
async fn git(root: &Path, args: &[&str]) -> Option<String> {
    crate::process::git::Git::new(root)
        .args(args.iter().copied())
        .timeout(Duration::from_secs(10))
        .query(&tokio_util::sync::CancellationToken::new())
        .await
        .map(|text| text.trim().to_owned())
}

pub async fn git_state(root: &Path) -> GitState {
    let head = git(root, &["rev-parse", "HEAD"]).await;
    if head.is_none() {
        return GitState::default();
    }
    let uncommitted_files = git(root, &["status", "--porcelain"])
        .await
        .map(|s| s.lines().count());
    let upstream = git(
        root,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
    )
    .await;
    let unpushed_commits = match upstream {
        Some(_) => git(root, &["rev-list", "--count", "@{u}..HEAD"])
            .await
            .and_then(|n| n.parse().ok()),
        None => None,
    };
    GitState {
        head,
        upstream,
        uncommitted_files,
        unpushed_commits,
        events: Vec::new(),
    }
}

pub struct Acceptance {
    data_dir: PathBuf,
    root: PathBuf,
    evidence: Arc<Evidence>,
    started: Mutex<Option<u64>>,
    workspace: Option<Arc<crate::session::workspace::Workspace>>,
    rules: Option<Arc<crate::memory::rules::RulesFile>>,
    injected: Option<Arc<crate::memory::recall::Injected>>,
}

impl Acceptance {
    pub fn new(data_dir: PathBuf, root: PathBuf, evidence: Arc<Evidence>) -> Self {
        Self {
            data_dir,
            root,
            evidence,
            started: Mutex::new(None),
            workspace: None,
            rules: None,
            injected: None,
        }
    }

    /// The task's changes (for `checks_touched`), the project's rules and the injected
    /// memories (for the task ledger).
    pub fn with_context(
        mut self,
        workspace: Arc<crate::session::workspace::Workspace>,
        rules: Option<Arc<crate::memory::rules::RulesFile>>,
        injected: Option<Arc<crate::memory::recall::Injected>>,
    ) -> Self {
        self.workspace = Some(workspace);
        self.rules = rules;
        self.injected = injected;
        self
    }

    fn checks_touched(&self) -> Vec<String> {
        self.workspace
            .as_ref()
            .and_then(|workspace| workspace.changed_paths().ok())
            .map(|paths| crate::safety::impact::checks_touched(&paths))
            .unwrap_or_default()
    }

    /// Appends the task's line to the task ledger; a failure is dropped.
    fn ledger(&self, session: &Session, report: &Report) {
        let reason = match &session.state {
            crate::session::State::Interrupted(reason) if !report.completed => Some(reason),
            _ => None,
        };
        let rules = self.rules.as_ref().and_then(|rules| rules.list().ok());
        let line = super::tasks::Line {
            session_id: &report.session_id,
            task_id: report.task_id.as_deref(),
            cwd: crate::paths::key(&self.root),
            completed: report.completed,
            error_kind: reason.map(|reason| crate::diagnostics::classify(reason)),
            verification: report.verification.as_deref(),
            failed_checks: report
                .checks
                .iter()
                .filter(|check| check.failed())
                .map(CheckRecord::safe_command)
                .collect(),
            failures: session.task_failures,
            review: report.review.as_ref().map(|review| review.outcome.as_str()),
            checks_touched: report.checks_touched.len(),
            memories: self
                .injected
                .as_ref()
                .map(|injected| injected.take(&session.id))
                .unwrap_or_default(),
            rules: rules.as_deref(),
        };
        super::tasks::log(&self.data_dir).write("task", line.to_json());
    }
}

impl TurnHook for Acceptance {
    fn task_note<'a>(&'a self, _session: &'a Session) -> BoxFuture<'a, Option<String>> {
        if let Ok(mut started) = self.started.lock() {
            *started = Some(crate::session::now());
        }
        Box::pin(async { None })
    }

    fn task_end_with_verification<'a>(
        &'a self,
        session: &'a Session,
        completed: bool,
        verification: Option<crate::safety::verify::Outcome>,
    ) -> BoxFuture<'a, ()> {
        if let Some(outcome) = verification {
            self.evidence.set_outcome(outcome.name());
        }
        self.task_end(session, completed)
    }

    fn task_end<'a>(&'a self, session: &'a Session, completed: bool) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let (checks, events, verification) = self.evidence.snapshot();
            let started_at = self
                .started
                .lock()
                .ok()
                .and_then(|s| *s)
                .unwrap_or_else(crate::session::now);
            let mut git = git_state(&self.root).await;
            git.events = events;
            let report = Report {
                version: 1,
                session_id: session.id.clone(),
                task_id: session.task_id.clone(),
                cwd: crate::paths::plain(&self.root),
                request: session.current_request.clone(),
                started_at,
                finished_at: crate::session::now(),
                completed,
                verification,
                checks,
                git,
                citations: self.evidence.citations(),
                review: self.evidence.review(),
                impact: self.evidence.impact(),
                build: Some(crate::build_id::BUILD.into()),
                checks_touched: self.checks_touched(),
            };
            self.ledger(session, &report);
            let target = path(&self.data_dir, &session.id);
            if let Some(parent) = target.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            // A failed report must not fail the task it describes.
            let _ = crate::persist::atomic_json(&target, &report);
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn report_is_saved_and_summarized() {
        let data = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let evidence = Arc::new(Evidence::default());
        evidence.record_check(CheckRecord {
            command: "cargo test".into(),
            status: "passed".into(),
            exit_code: Some(0),
            duration_ms: 5,
            evidence: String::new(),
        });
        evidence.set_outcome("passed");
        evidence.set_review(ReviewRecord {
            reviewer: "project".into(),
            outcome: "passed".into(),
            rounds: 2,
            open: vec!["[LOW] a.py:3 命名".into()],
            note: String::new(),
        });
        evidence.set_impact(
            crate::safety::impact::ImpactRecord {
                symbols: 2,
                removed: 0,
                signature: 1,
                body: 1,
                callers: 3,
                untested: vec![crate::safety::impact::UntestedCaller {
                    file: "invoice.py".into(),
                    line: 30,
                    symbol: "price".into(),
                }],
                partial: false,
                handed_back: true,
            },
            None,
        );
        let canonical = root.path().canonicalize().unwrap();
        std::fs::create_dir_all(canonical.join("tests")).unwrap();
        std::fs::write(canonical.join("tests/a.rs"), "old").unwrap();
        let store = crate::session::Store::open(&data.path().join("store")).unwrap();
        let workspace =
            Arc::new(crate::session::workspace::Workspace::new(canonical.clone(), store).unwrap());
        workspace.begin().unwrap();
        workspace
            .replace(&canonical.join("tests/a.rs"), Some("old"), "new")
            .unwrap();
        let rules = Arc::new(crate::memory::rules::RulesFile::at(
            crate::memory::rules::Kind::Project,
            canonical.join(crate::memory::rules::FILE),
        ));
        rules.add("不要猜，先读代码").unwrap();
        let injected = Arc::new(crate::memory::recall::Injected::default());
        let hook = Acceptance::new(data.path().into(), root.path().into(), evidence).with_context(
            workspace,
            Some(rules),
            Some(injected),
        );
        let mut session = Session::new(root.path().into(), String::new(), String::new(), None);
        session.current_request = "fix the bug".into();
        session.task_id = Some("task-1".into());
        hook.task_note(&session).await;
        hook.task_end(&session, true).await;
        session.task_id = Some("task-2".into());
        hook.task_end(&session, false).await;
        // One ledger line per task, unlike the per-session report.
        let lines: Vec<serde_json::Value> =
            std::fs::read_to_string(super::super::tasks::path(data.path()))
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["task_id"], "task-1");
        assert_eq!(lines[0]["verification"], "passed");
        assert_eq!(lines[0]["review"], "passed");
        assert_eq!(lines[0]["rules"], 1);
        assert_eq!(lines[0]["checks_touched"], 1);
        assert_eq!(lines[1]["task_id"], "task-2");
        assert_eq!(lines[1]["completed"], false);
        let report = load(data.path(), &session.id).unwrap();
        assert_eq!(report.task_id.as_deref(), Some("task-2"));
        assert_eq!(report.checks_touched, ["tests/a.rs"]);
        assert!(summary(&report).contains("改了测试或检查配置：tests/a.rs"));
        assert_eq!(report.verification.as_deref(), Some("passed"));
        assert_eq!(report.build.as_deref(), Some(crate::build_id::BUILD));
        let text = summary(&report);
        assert!(text.contains("验证：通过"), "{text}");
        assert!(
            text.contains("cargo test") && text.contains("fix the bug"),
            "{text}"
        );
        assert!(
            text.contains("审查（项目审查命令）：通过，2 轮；未要求处理：[LOW] a.py:3 命名"),
            "{text}"
        );
        assert!(
            text.contains("其他文件 3 处使用，1 处没有测试引用（已交给模型核对）"),
            "{text}"
        );
        assert!(
            text.contains("  没有测试引用：invoice.py:30 使用 price"),
            "{text}"
        );
        // A report written before the field existed still loads.
        let mut old = serde_json::to_value(&report).unwrap();
        old.as_object_mut().unwrap().remove("impact");
        old.as_object_mut().unwrap().remove("build");
        old.as_object_mut().unwrap().remove("checks_touched");
        let old: Report = serde_json::from_value(old).unwrap();
        assert!(old.impact.is_none());
        assert!(old.build.is_none());
        assert!(old.checks_touched.is_empty());
    }
}
