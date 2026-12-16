//! Pre-commit gate: a shell `git commit` runs the verification checks (when there are
//! any) and, side by side, the review of the staged change (`commit_review`, or the
//! project's review command when `review_when` includes `commit`), and requires the
//! staged content to match the worktree, before and after them. Shell runs of a check
//! command that pass are tied to the work tree's content, so a commit of that content
//! does not run them again.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::{
    review::{CommitReview, Verdict},
    tool_output,
};
use crate::{
    domain::{Progress, Result, ToolDefinition},
    safety::permission::shell::{self, Dialect},
    safety::verify::{CommandVerifier, Outcome, Verification},
    tools::{ToolExecutor, ToolOutput},
};

#[derive(Clone)]
pub enum JudgedTree {
    Passed,
    VerifyFailed(String),
    ReviewFailed { task_seq: u64, message: String },
}

pub struct WithCommitGate {
    pub inner: Arc<dyn ToolExecutor>,
    /// The checks; `None` when there are none or `commit_gate` is off.
    pub verifier: Option<Arc<CommandVerifier>>,
    /// The review; `None` when there is none at commits.
    pub review: Option<Arc<CommitReview>>,
    pub progress: Option<Arc<Progress>>,
    pub evidence: Option<Arc<super::Evidence>>,
    pub max_review_rounds: u32,
    pub root: PathBuf,
    /// Staged trees already judged (`git write-tree` → passed, or the failure): a retried
    /// commit of the same content does not run, or ask for, the checks again.
    pub judged: std::sync::Mutex<std::collections::HashMap<String, JudgedTree>>,
    /// Pre-commit review rejections in the current task `(task_seq, count)`.
    review_rounds: std::sync::Mutex<(u64, u32)>,
}

impl WithCommitGate {
    pub fn new(
        inner: Arc<dyn ToolExecutor>,
        verifier: Option<Arc<CommandVerifier>>,
        review: Option<Arc<CommitReview>>,
        root: PathBuf,
    ) -> Self {
        Self {
            inner,
            verifier: verifier.filter(|verifier| verifier.enabled()),
            review,
            progress: None,
            evidence: None,
            max_review_rounds: super::review_command::DEFAULT_ROUNDS,
            root,
            judged: Default::default(),
            review_rounds: std::sync::Mutex::new((0, 0)),
        }
    }

    pub fn with_progress(mut self, progress: Arc<Progress>) -> Self {
        self.progress = Some(progress);
        self
    }

    pub fn with_evidence(mut self, evidence: Arc<super::Evidence>) -> Self {
        self.evidence = Some(evidence);
        self
    }

    pub fn with_max_review_rounds(mut self, max_rounds: u32) -> Self {
        self.max_review_rounds = max_rounds.max(1);
        self
    }

    async fn say(&self, text: &str) {
        if let Some(progress) = &self.progress {
            progress.line(text.to_owned(), false).await;
        }
    }

    /// The review's verdict on the staged change; `(verdict, passed_only_by_round_cap)`.
    async fn review(&self, review: &CommitReview, cancel: CancellationToken) -> (Verdict, bool) {
        if let Some(tampered) = review.tampered_finding() {
            return (Verdict::Issues(vec![tampered]), false);
        }
        let request = self
            .evidence
            .as_ref()
            .and_then(|e| e.request())
            .unwrap_or_default();
        let task_seq = self.evidence.as_ref().map_or(0, |e| e.task_seq());
        let over_limit = {
            if let Ok(mut state) = self.review_rounds.lock() {
                if state.0 != task_seq {
                    *state = (task_seq, 0);
                }
                state.1 >= self.max_review_rounds
            } else {
                false
            }
        };
        if over_limit {
            self.say(&format!(
                "[提交前审查] 本任务已达审查轮数上限（{} 轮），不再拦截提交",
                self.max_review_rounds
            ))
            .await;
            return (Verdict::Passed, true);
        }
        let Ok(diff) = git(
            &self.root,
            &[
                "diff",
                "--cached",
                "--no-color",
                "--no-ext-diff",
                // The review splits the diff by its `a/`, `b/` headers: the user's
                // `diff.noprefix`, `diff.mnemonicPrefix` and the like must not change them.
                "--src-prefix=a/",
                "--dst-prefix=b/",
            ],
        )
        .await
        else {
            self.say("[提交前审查] 读不到暂存的改动，已跳过").await;
            return (Verdict::Skipped("读不到暂存的改动".into()), false);
        };
        if !review.wanted(&diff) {
            return (Verdict::Passed, false);
        }
        self.say(&format!("[提交前审查] 正在{}…", review.describe()))
            .await;
        let (verdict, advisory) = review
            .review_detailed(&request, &diff, self.progress.as_deref(), cancel)
            .await;
        match &verdict {
            Verdict::Skipped(reason) => {
                self.say(&format!("[提交前审查] 没有完成，已跳过：{reason}"))
                    .await;
            }
            Verdict::Passed if advisory > 0 => {
                self.say(&format!(
                    "[提交前审查] 通过（另有 {advisory} 条低优先级建议，不阻断提交）"
                ))
                .await;
            }
            Verdict::Passed => self.say("[提交前审查] 通过").await,
            Verdict::Issues(_) => {
                if let Ok(mut state) = self.review_rounds.lock() {
                    state.1 = state.1.saturating_add(1);
                }
            }
            Verdict::Unparsed(_) => {}
        }
        (verdict, false)
    }
}

/// Whether any command of the line is `git ... commit`.
pub fn is_commit(command: &str) -> bool {
    super::git_actions(command).contains(&"commit")
}

const VALUE_OPTIONS: &[&str] = &[
    "-m",
    "--message",
    "-F",
    "--file",
    "--author",
    "--date",
    "--cleanup",
];
const FLAG_OPTIONS: &[&str] = &[
    "--amend",
    "--no-edit",
    "--allow-empty",
    "--allow-empty-message",
    "-s",
    "--signoff",
    "-S",
    "--gpg-sign",
    "--no-gpg-sign",
    "-v",
    "--verbose",
    "-q",
    "--quiet",
    "-n",
    "--no-verify",
];

/// A commit the gate can judge: exactly `git commit` with options that keep the staged set.
fn check_shape(command: &str) -> std::result::Result<(), String> {
    let line = shell::parse(command, Dialect::for_command(command));
    let commands: Vec<_> = line.commands().collect();
    let split = "the pre-commit gate needs the commit on its own: stage with a separate `git add`, then run `git commit -m ...` alone (no cd, chaining or push in the same command)";
    if !line.opaque.is_empty() || commands.len() != 1 || !commands[0].redirects.is_empty() {
        return Err(split.into());
    }
    let words = commands[0].argv();
    if words.len() < 2 || shell::program_name(words[0]) != "git" || words[1] != "commit" {
        return Err(split.into());
    }
    let mut index = 2;
    while index < words.len() {
        let word = words[index];
        let option = word.split('=').next().unwrap_or(word);
        if VALUE_OPTIONS.contains(&option) {
            if !word.contains('=') {
                index += 1;
                if index >= words.len() {
                    return Err(format!("commit option {word} needs a value"));
                }
            }
        } else if !FLAG_OPTIONS.contains(&word)
            && !word.starts_with("-m")
            && !word.starts_with("-F")
        {
            return Err(format!(
                "stage files with a separate `git add` first; the gate only accepts commit options that keep the staged set (not {word})"
            ));
        }
        index += 1;
    }
    Ok(())
}

async fn git(root: &Path, args: &[&str]) -> std::result::Result<String, String> {
    crate::process::git::Git::new(root)
        .args(args.iter().copied())
        .timeout(Duration::from_secs(30))
        .limit(32 * 1024 * 1024)
        .text(&tokio_util::sync::CancellationToken::new())
        .await
        .map_err(|err| crate::process::git::error_text(&err))
}

impl WithCommitGate {
    async fn staged_matches(&self, paths: &[String]) -> std::result::Result<(), String> {
        if paths.is_empty() {
            return Ok(());
        }
        let staged_set: std::collections::HashSet<&str> =
            paths.iter().map(String::as_str).collect();
        let unstaged = git(&self.root, &["diff", "--name-only", "-z"]).await?;
        let differed: Vec<&str> = unstaged
            .split('\0')
            .filter(|path| !path.is_empty() && staged_set.contains(*path))
            .collect();
        if !differed.is_empty() {
            let shown: Vec<&str> = differed.iter().copied().take(20).collect();
            let suffix = if differed.len() > 20 {
                format!(" (+{} more)", differed.len() - 20)
            } else {
                String::new()
            };
            return Err(format!(
                "the staged snapshot differs from the worktree; stage again (git add) so the checked content is what gets committed: {}{suffix}",
                shown.join(", ")
            ));
        }
        Ok(())
    }

    async fn gate(
        &self,
        command: &str,
        cancel: CancellationToken,
    ) -> Result<std::result::Result<(), String>> {
        if self.verifier.is_none() && self.review.is_none() {
            return Ok(Ok(()));
        }
        // `cd <root> &&` changes nothing: the shell already starts in the root.
        if let Err(err) = check_shape(super::without_root_cd(&self.root, command)) {
            return Ok(Err(err));
        }
        let staged = match git(&self.root, &["diff", "--cached", "--name-only", "-z"]).await {
            Ok(staged) => staged,
            Err(err) => return Ok(Err(err)),
        };
        let paths: Vec<String> = staged
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect();
        if paths.is_empty() {
            return Ok(Ok(()));
        }
        let tree = match git(&self.root, &["write-tree"]).await {
            Ok(tree) => tree.trim().to_owned(),
            Err(err) => return Ok(Err(err)),
        };
        if let Err(err) = self.staged_matches(&paths).await {
            return Ok(Err(err));
        }
        let current_seq = self.evidence.as_ref().map_or(0, |e| e.task_seq());
        let review_cap_reached = self
            .review_rounds
            .lock()
            .ok()
            .is_some_and(|state| state.0 == current_seq && state.1 >= self.max_review_rounds);
        let known = self
            .judged
            .lock()
            .ok()
            .and_then(|judged| judged.get(&tree).cloned());
        match known {
            Some(JudgedTree::Passed) => return Ok(Ok(())),
            Some(JudgedTree::VerifyFailed(failure)) => {
                return Ok(Err(format!(
                    "this exact staged content already failed, or the user declined, the pre-commit checks (not run or asked again); nothing was committed. Change the staged content, or tell the user the checks fail and ask how to proceed instead of retrying.\n{failure}"
                )));
            }
            Some(JudgedTree::ReviewFailed { task_seq, message })
                if task_seq == current_seq && !review_cap_reached =>
            {
                return Ok(Err(format!(
                    "this exact staged content already failed, or the user declined, the pre-commit checks (not run or asked again); nothing was committed. Change the staged content, or tell the user the checks fail and ask how to proceed instead of retrying.\n{message}"
                )));
            }
            Some(JudgedTree::ReviewFailed { .. }) | None => {}
        }
        let (entry, passed_by_cap) = self
            .check_and_review(&paths, &tree, current_seq, cancel.clone())
            .await?;
        // Declined checks count too: asking again on a retry is what made commits drag.
        if !passed_by_cap && let Ok(mut judged) = self.judged.lock() {
            judged.insert(tree.clone(), entry.clone());
        }
        match entry {
            JudgedTree::Passed => {}
            JudgedTree::VerifyFailed(failure)
            | JudgedTree::ReviewFailed {
                message: failure, ..
            } => return Ok(Err(failure)),
        }
        if let Err(err) = self.staged_matches(&paths).await {
            return Ok(Err(err));
        }
        match git(&self.root, &["write-tree"]).await {
            Ok(current) if current.trim() == tree => Ok(Ok(())),
            Ok(_) => Ok(Err(
                "the index changed during verification; nothing was committed".into(),
            )),
            Err(err) => Ok(Err(err)),
        }
    }
}

/// Which of the two pre-commit runs ended first.
enum FirstDone<C, R> {
    Checks(C),
    Review(R),
}

/// The judgement of failed checks, or `None` when they passed or there were none.
fn checks_failure(verification: Option<&Verification>) -> Option<JudgedTree> {
    let verification = verification.filter(|v| v.outcome != Outcome::Passed)?;
    Some(JudgedTree::VerifyFailed(format!(
        "pre-commit verification did not pass; nothing was committed.\n{}{}",
        verification.summary, verification.detail
    )))
}

/// The judgement of a review that found issues, or `None` when it did not (or none ran).
fn review_failure(reviewed: Option<&(Verdict, bool)>, task_seq: u64) -> Option<JudgedTree> {
    let Some((Verdict::Issues(findings), _)) = reviewed else {
        return None;
    };
    Some(JudgedTree::ReviewFailed {
        task_seq,
        message: format!(
            "the pre-commit review found issues; nothing was committed. Fix the real ones, stage and commit again. If a finding is wrong, do not commit around it: tell the user why and let them decide.\n{}",
            super::review::findings_text(findings)
        ),
    })
}

impl WithCommitGate {
    /// Runs the checks and the review of the staged content side by side. Either one
    /// failing decides the commit, so the other is cancelled and awaited (nothing keeps
    /// running or spending unrecorded); a commit needs both to pass. Returns the
    /// judgement and whether the review passed only because its round cap was reached.
    async fn check_and_review(
        &self,
        paths: &[String],
        tree: &str,
        task_seq: u64,
        cancel: CancellationToken,
    ) -> Result<(JudgedTree, bool)> {
        let checks_cancel = cancel.child_token();
        let review_cancel = cancel.child_token();
        let changed: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
        let checks = async {
            match &self.verifier {
                Some(verifier) => verifier
                    .verify_commit(&changed, Some(tree), checks_cancel.clone())
                    .await
                    .map(Some),
                None => Ok(None),
            }
        };
        let review = async {
            match &self.review {
                Some(review) => Some(self.review(review, review_cancel.clone()).await),
                None => None,
            }
        };
        tokio::pin!(checks);
        tokio::pin!(review);
        let first = tokio::select! {
            verification = &mut checks => FirstDone::Checks(verification),
            reviewed = &mut review => FirstDone::Review(reviewed),
        };
        let (verification, reviewed) = match first {
            FirstDone::Checks(verification) => {
                let verification = match verification {
                    Ok(verification) => verification,
                    Err(err) => {
                        review_cancel.cancel();
                        review.await;
                        return Err(err);
                    }
                };
                if cancel.is_cancelled() {
                    review.await;
                    return Err(crate::domain::Error::Cancelled);
                }
                if let Some(failure) = checks_failure(verification.as_ref()) {
                    review_cancel.cancel();
                    review.await;
                    return Ok((failure, false));
                }
                (verification, review.await)
            }
            FirstDone::Review(reviewed) => {
                if cancel.is_cancelled() {
                    let _ = checks.await;
                    return Err(crate::domain::Error::Cancelled);
                }
                if let Some(failure) = review_failure(reviewed.as_ref(), task_seq) {
                    checks_cancel.cancel();
                    let _ = checks.await;
                    return Ok((failure, false));
                }
                (checks.await?, reviewed)
            }
        };
        if cancel.is_cancelled() {
            return Err(crate::domain::Error::Cancelled);
        }
        if let Some(failure) = checks_failure(verification.as_ref())
            .or_else(|| review_failure(reviewed.as_ref(), task_seq))
        {
            return Ok((failure, false));
        }
        let passed_by_cap = reviewed.is_some_and(|(_, by_cap)| by_cap);
        Ok((JudgedTree::Passed, passed_by_cap))
    }

    /// The check key of a shell call worth tying to the work tree's content when it
    /// passes: a foreground command that can stand in for one of the checks.
    fn content_check_key(&self, input: &Value) -> Option<String> {
        let evidence = self.evidence.as_ref()?;
        let verifier = self.verifier.as_ref()?;
        if input.get("run_in_background").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        let command = input.get("command").and_then(Value::as_str)?;
        let key = evidence.check_key(command);
        verifier.may_reuse(&key).then_some(key)
    }

    /// Runs shell call `input` and, when it passes on content that did not change while
    /// it ran, records `key` as passed on that content: a later write to an ignored file
    /// clears the task's passes but not this, so the commit reuses it.
    async fn run_recording_content(
        &self,
        key: String,
        input: Value,
        cancel: CancellationToken,
    ) -> Result<ToolOutput> {
        let before = crate::safety::verify::work_tree_hash(&self.root, &cancel).await;
        let output = self
            .inner
            .execute("shell".into(), input, cancel.clone())
            .await?;
        let (passed, background) = super::shell_outcome(&output);
        if passed
            && background.is_none()
            && let Some(before) = before
            && let Some(evidence) = &self.evidence
            && crate::safety::verify::work_tree_hash(&self.root, &cancel)
                .await
                .as_deref()
                == Some(before.as_str())
        {
            evidence.record_content_pass(&before, &key);
        }
        Ok(output)
    }
}

impl ToolExecutor for WithCommitGate {
    fn definitions(&self) -> Vec<ToolDefinition> {
        self.inner.definitions()
    }

    fn metered(&self, name: &str) -> bool {
        self.inner.metered(name)
    }

    fn jobs(&self) -> Option<std::sync::Arc<crate::tools::jobs::Jobs>> {
        self.inner.jobs()
    }

    fn concurrent(&self, name: &str, input: &Value) -> bool {
        self.inner.concurrent(name, input)
    }

    fn execute(
        &self,
        name: String,
        input: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<ToolOutput>> {
        Box::pin(async move {
            let command = input
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if name == "shell"
                && is_commit(&command)
                && let Err(reason) = self.gate(&command, cancel.clone()).await?
            {
                return Ok(tool_output(format!("[pre-commit gate] {reason}"), true));
            }
            if name == "shell"
                && !is_commit(&command)
                && let Some(key) = self.content_check_key(&input)
            {
                return self.run_recording_content(key, input, cancel).await;
            }
            self.inner.execute(name, input, cancel).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_same_staged_content_is_checked_once() {
        use crate::safety::permission::{Authorizer, LocalAuthorizer, Mode};
        let data = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap()
        };
        git(&["init", "-q"]);
        std::fs::write(root.join("a.txt"), "x\n").unwrap();
        git(&["add", "a.txt"]);
        let store = crate::session::Store::open(data.path()).unwrap();
        let workspace =
            Arc::new(crate::session::workspace::Workspace::new(root.clone(), store).unwrap());
        let authorizer: Arc<dyn Authorizer> = Arc::new(LocalAuthorizer {
            mode: Mode::Bypass,
            input: None,
        });
        // A failing check that leaves a line per run.
        let verifier = Arc::new(CommandVerifier::new(
            root.clone(),
            vec!["echo run >> runs.log; exit 1".into()],
            None,
            workspace,
            authorizer.clone(),
        ));
        let tools = crate::tools::LocalTools::new(root.clone(), authorizer).unwrap();
        let gate = WithCommitGate::new(Arc::new(tools), Some(verifier), None, root.clone());
        let mut outputs = Vec::new();
        for _ in 0..2 {
            let output = gate
                .execute(
                    "shell".into(),
                    serde_json::json!({"command": "git commit -m x"}),
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            assert!(output.failed, "{}", output.content);
            outputs.push(output.content);
        }
        let runs = std::fs::read(root.join("runs.log")).unwrap();
        let runs = String::from_utf8_lossy(&runs).replace('\0', "");
        assert_eq!(runs.matches("run").count(), 1, "{runs}");
        assert!(outputs[1].contains("already failed"), "{}", outputs[1]);
    }

    /// A reviewer model that always gives `reply`, counting its calls.
    struct Reviewing {
        reply: &'static str,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl crate::domain::Provider for Reviewing {
        fn stream(
            &self,
            request: crate::domain::ModelRequest,
            _events: tokio::sync::mpsc::Sender<crate::domain::Event>,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<crate::domain::ModelResponse>> {
            use crate::domain::{Block, Message, ModelResponse, Origin, Role, Usage};
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let asked = request.messages.iter().any(|message| {
                message.blocks.iter().any(
                    |block| matches!(block, Block::Text(text) if text.contains("+uses display")),
                )
            });
            let reply = self.reply.to_owned();
            Box::pin(async move {
                assert!(asked, "the staged diff is what gets reviewed");
                Ok(ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        blocks: vec![Block::Text(reply)],
                        origin: Origin::Unknown,
                    },
                    usage: Usage::default(),
                    complete: true,
                    usage_reported: true,
                    reported_cost: None,
                    model: None,
                })
            })
        }
    }

    #[tokio::test]
    async fn the_review_alone_gates_a_commit_and_judges_each_content_once() {
        use crate::safety::gates::review::{CommitReview, ReviewSettings, Reviewer};
        use crate::safety::permission::{Authorizer, LocalAuthorizer, Mode};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap()
        };
        git(&["init", "-q"]);
        std::fs::write(root.join("a.txt"), "uses display\n").unwrap();
        git(&["add", "a.txt"]);
        let authorizer: Arc<dyn Authorizer> = Arc::new(LocalAuthorizer {
            mode: Mode::Bypass,
            input: None,
        });
        let tools: Arc<dyn ToolExecutor> =
            Arc::new(crate::tools::LocalTools::new(root.clone(), authorizer).unwrap());
        let gate_with = |reply: &'static str| {
            let model = Arc::new(Reviewing {
                reply,
                calls: Default::default(),
            });
            let review = Arc::new(CommitReview::Builtin {
                mode: crate::safety::gates::Switch::On,
                block: crate::safety::gates::review_command::Severity::High,
                reviewer: Reviewer {
                    provider: model.clone(),
                    tools: tools.clone(),
                    settings: ReviewSettings {
                        max_turns: 3,
                        max_output_tokens: 1000,
                        prices: None,
                        context_tokens: 100_000,
                        project_context: None,
                        time_limit: crate::safety::gates::review::REVIEW_TIME_LIMIT,
                        heartbeat: crate::safety::gates::review::REVIEW_HEARTBEAT,
                        compact_ahead: true,
                    },
                    ledger: Default::default(),
                    rules: None,
                    instructions: None,
                },
            });
            let gate = WithCommitGate::new(tools.clone(), None, Some(review), root.clone());
            (gate, model)
        };
        async fn commit(gate: &WithCommitGate) -> ToolOutput {
            gate.execute(
                "shell".into(),
                serde_json::json!({"command": "git commit -m x"}),
                CancellationToken::new(),
            )
            .await
            .unwrap()
        }

        // No verification commands: the review still gates the commit.
        let (gate, model) = gate_with("a.txt:1 - uses display - breaks rule 1");
        let first = commit(&gate).await;
        assert!(first.failed, "{}", first.content);
        assert!(
            first.content.contains("review found issues"),
            "{}",
            first.content
        );
        assert!(first.content.contains("breaks rule 1"), "{}", first.content);
        let second = commit(&gate).await;
        assert!(
            second.content.contains("already failed"),
            "{}",
            second.content
        );
        assert_eq!(model.calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // A clean review lets the commit through to git.
        let (gate, model) = gate_with(crate::safety::gates::review::NO_ISSUES);
        let passed = commit(&gate).await;
        assert!(
            !passed.content.contains("[pre-commit gate]"),
            "{}",
            passed.content
        );
        assert_eq!(model.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn commit_shapes() {
        assert!(is_commit("git add . && git commit -m x"));
        assert!(!is_commit("git status"));
        assert!(check_shape("git commit -m 'fix: x' --signoff").is_ok());
        assert!(check_shape("git commit -am x").is_err());
        assert!(check_shape("git add . && git commit -m x").is_err());
        assert!(check_shape("git commit -m x > log").is_err());
        assert!(check_shape("git commit -m").is_err());
    }

    /// How Git Bash writes `path`: `/d/x` for `D:\x`; other platforms keep it.
    fn bash_path(path: &Path) -> String {
        let plain = crate::paths::plain(path)
            .to_string_lossy()
            .replace('\\', "/");
        let bytes = plain.as_bytes();
        if cfg!(windows) && bytes.get(1) == Some(&b':') {
            let drive = char::from(bytes[0]).to_ascii_lowercase();
            let rest = plain
                .strip_prefix(|c: char| c.is_ascii_alphabetic())
                .unwrap_or(&plain);
            format!("/{drive}{}", rest.strip_prefix(':').unwrap_or(rest))
        } else {
            plain
        }
    }

    #[test]
    fn a_cd_to_the_workspace_root_does_not_split_the_commit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        let plain = crate::paths::plain(&root).to_string_lossy().into_owned();
        let shape = |command: &str| check_shape(super::super::without_root_cd(&root, command));
        for accepted in [
            format!("cd {} && git commit -m x", bash_path(&root)),
            format!("cd \"{plain}\" && git commit -m x"),
            format!("cd '{plain}'; git commit -m 'fix: x'"),
            "cd . && git commit -m x".to_owned(),
        ] {
            assert!(shape(&accepted).is_ok(), "{accepted}");
        }
        for refused in [
            format!("cd {}/sub && git commit -m x", bash_path(&root)),
            "cd .. && git commit -m x".to_owned(),
            "cd $HOME && git commit -m x".to_owned(),
            format!("cd {} || git commit -m x", bash_path(&root)),
            format!("cd {} && git add . && git commit -m x", bash_path(&root)),
            "git add . && git commit -m x".to_owned(),
        ] {
            assert!(shape(&refused).is_err(), "{refused}");
        }
    }

    /// A Git repository with `a.txt` staged, `runs.log` and `.local/` ignored, and a
    /// committer, so a gate that lets the commit through really commits.
    fn staged_repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join(".gitignore"), "runs.log\n.local/\n").unwrap();
        std::fs::write(root.join("a.txt"), "uses display\n").unwrap();
        git(&["add", ".gitignore", "a.txt"]);
        (dir, root)
    }

    fn bypass() -> Arc<dyn crate::safety::permission::Authorizer> {
        use crate::safety::permission::{LocalAuthorizer, Mode};
        Arc::new(LocalAuthorizer {
            mode: Mode::Bypass,
            input: None,
        })
    }

    fn checks(root: &Path, data: &Path, command: &str) -> CommandVerifier {
        let store = crate::session::Store::open(data).unwrap();
        let workspace =
            Arc::new(crate::session::workspace::Workspace::new(root.to_path_buf(), store).unwrap());
        CommandVerifier::new(
            root.to_path_buf(),
            vec![command.into()],
            None,
            workspace,
            bypass(),
        )
    }

    fn runs(root: &Path) -> usize {
        std::fs::read_to_string(root.join("runs.log"))
            .unwrap_or_default()
            .matches("run")
            .count()
    }

    async fn shell(gate: &WithCommitGate, command: &str) -> ToolOutput {
        gate.execute(
            "shell".into(),
            serde_json::json!({ "command": command }),
            CancellationToken::new(),
        )
        .await
        .unwrap()
    }

    fn ok_note(text: &str) -> ToolOutput {
        ToolOutput {
            content: text.into(),
            failed: false,
            ..ToolOutput::default()
        }
    }

    #[tokio::test]
    async fn a_check_the_model_passed_is_reused_by_the_commit_after_an_ignored_write() {
        let (_dir, root) = staged_repo();
        let data = tempfile::tempdir().unwrap();
        let check = "echo run >> runs.log";
        let evidence = Arc::new(super::super::Evidence::for_root(root.clone()));
        let verifier = Arc::new(checks(&root, data.path(), check).with_evidence(evidence.clone()));
        let tools = Arc::new(crate::tools::LocalTools::new(root.clone(), bypass()).unwrap());
        let gate = WithCommitGate::new(tools, Some(verifier), None, root.clone())
            .with_evidence(evidence.clone());

        // The model runs the check itself, as the agent loop would note it.
        let input = serde_json::json!({ "command": check });
        let output = shell(&gate, check).await;
        assert!(!output.failed, "{}", output.content);
        evidence.observe("shell", &input, &output);
        assert_eq!(runs(&root), 1);
        // A note in an ignored file: the task's passes are cleared, the content is not.
        std::fs::create_dir_all(root.join(".local")).unwrap();
        std::fs::write(root.join(".local/notes.md"), "n\n").unwrap();
        evidence.observe(
            "write",
            &serde_json::json!({ "path": ".local/notes.md" }),
            &ok_note("Created .local/notes.md"),
        );
        assert!(!evidence.passed(check));
        let committed = shell(&gate, "git commit -m first").await;
        assert!(
            !committed.content.contains("[pre-commit gate]"),
            "{}",
            committed.content
        );
        assert_eq!(runs(&root), 1, "the commit reused the model's run");

        // A tracked file changed: that content was never checked, so the check runs.
        std::fs::write(root.join("a.txt"), "uses display\nmore\n").unwrap();
        evidence.observe(
            "write",
            &serde_json::json!({ "path": "a.txt" }),
            &ok_note("Edited a.txt"),
        );
        let output = shell(&gate, "git add a.txt").await;
        assert!(!output.failed, "{}", output.content);
        let committed = shell(&gate, "git commit -m second").await;
        assert!(
            !committed.content.contains("[pre-commit gate]"),
            "{}",
            committed.content
        );
        assert_eq!(runs(&root), 2);
    }

    /// A reviewer model that never answers until it is cancelled: it marks the moment it
    /// is asked (`started`, an ignored file) and notes the cancellation.
    struct Hanging {
        started: PathBuf,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    }

    impl crate::domain::Provider for Hanging {
        fn stream(
            &self,
            _request: crate::domain::ModelRequest,
            _events: tokio::sync::mpsc::Sender<crate::domain::Event>,
            cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<crate::domain::ModelResponse>> {
            let cancelled = self.cancelled.clone();
            std::fs::write(&self.started, "asked\n").unwrap();
            Box::pin(async move {
                cancel.cancelled().await;
                cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
                Err(crate::domain::Error::Cancelled)
            })
        }
    }

    fn builtin_review(
        provider: Arc<dyn crate::domain::Provider>,
        tools: Arc<dyn ToolExecutor>,
    ) -> Arc<CommitReview> {
        builtin_review_with(provider, tools, review_settings())
    }

    fn review_settings() -> crate::safety::gates::review::ReviewSettings {
        crate::safety::gates::review::ReviewSettings {
            max_turns: 3,
            max_output_tokens: 1000,
            prices: None,
            context_tokens: 100_000,
            project_context: None,
            time_limit: crate::safety::gates::review::REVIEW_TIME_LIMIT,
            heartbeat: crate::safety::gates::review::REVIEW_HEARTBEAT,
            compact_ahead: true,
        }
    }

    fn builtin_review_with(
        provider: Arc<dyn crate::domain::Provider>,
        tools: Arc<dyn ToolExecutor>,
        settings: crate::safety::gates::review::ReviewSettings,
    ) -> Arc<CommitReview> {
        use crate::safety::gates::review::Reviewer;
        Arc::new(CommitReview::Builtin {
            mode: crate::safety::gates::Switch::On,
            block: crate::safety::gates::review_command::Severity::High,
            reviewer: Reviewer {
                provider,
                tools,
                settings,
                ledger: Default::default(),
                rules: None,
                instructions: None,
            },
        })
    }

    #[tokio::test]
    async fn a_review_past_its_time_limit_is_stopped_and_the_commit_goes_through() {
        let (_dir, root) = staged_repo();
        let tools: Arc<dyn ToolExecutor> =
            Arc::new(crate::tools::LocalTools::new(root.clone(), bypass()).unwrap());
        std::fs::create_dir_all(root.join(".local")).unwrap();
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hanging = Arc::new(Hanging {
            started: root.join(".local/review.started"),
            cancelled: cancelled.clone(),
        });
        let settings = crate::safety::gates::review::ReviewSettings {
            time_limit: Duration::from_secs(1),
            heartbeat: Duration::from_millis(300),
            ..review_settings()
        };
        let progress = Arc::new(Progress::default());
        let (lines, mut receiver) = tokio::sync::mpsc::channel(64);
        progress.attach(Some(lines));
        let gate = WithCommitGate::new(
            tools.clone(),
            None,
            Some(builtin_review_with(hanging, tools.clone(), settings)),
            root.clone(),
        )
        .with_progress(progress.clone());
        let committed =
            tokio::time::timeout(Duration::from_secs(60), shell(&gate, "git commit -m x"))
                .await
                .expect("the time limit stops the review");
        progress.attach(None);
        drop(gate);
        let mut shown = Vec::new();
        while let Some(event) = receiver.recv().await {
            if let crate::domain::Event::Notice(line) | crate::domain::Event::Output { line, .. } =
                event
            {
                shown.push(line);
            }
        }
        assert!(
            !committed.content.contains("[pre-commit gate]"),
            "{}",
            committed.content
        );
        assert!(cancelled.load(std::sync::atomic::Ordering::SeqCst));
        assert!(
            shown
                .iter()
                .any(|line| line.starts_with("[提交前审查] 仍在审查：已 0 秒，0 次模型调用")),
            "{shown:?}"
        );
        assert!(
            shown.iter().any(
                |line| line == "[提交前审查] 没有完成，已跳过：审查超过 1 秒仍没有结论，已停止"
            ),
            "{shown:?}"
        );
        let log = std::process::Command::new("git")
            .args(["log", "--oneline"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&log.stdout).lines().count(), 1);
    }

    #[tokio::test]
    async fn the_checks_and_the_review_run_side_by_side_and_either_failure_stops_the_other() {
        let data = tempfile::tempdir().unwrap();

        // A slow check and a review that finds an issue at once: the review decides.
        let (_dir, root) = staged_repo();
        let tools: Arc<dyn ToolExecutor> =
            Arc::new(crate::tools::LocalTools::new(root.clone(), bypass()).unwrap());
        let reviewer = Arc::new(Reviewing {
            reply: "a.txt:1 - uses display - breaks rule 1",
            calls: Default::default(),
        });
        let gate = WithCommitGate::new(
            tools.clone(),
            Some(Arc::new(checks(&root, data.path(), "sleep 60"))),
            Some(builtin_review(reviewer, tools.clone())),
            root.clone(),
        );
        let started = std::time::Instant::now();
        let refused = shell(&gate, "git commit -m x").await;
        assert!(
            refused.content.contains("review found issues"),
            "{}",
            refused.content
        );
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the check was cancelled, not waited for: {:?}",
            started.elapsed()
        );

        // A check that fails only once the review has been asked, and a review that
        // never answers: the check decides and the review is cancelled.
        std::fs::create_dir_all(root.join(".local")).unwrap();
        let review_asked = root.join(".local/review.started");
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hanging = Arc::new(Hanging {
            started: review_asked.clone(),
            cancelled: cancelled.clone(),
        });
        let fails_once_the_review_is_asked = "for i in $(seq 600); do \
             [ -f .local/review.started ] && exit 1; sleep 0.1; done; exit 2";
        let gate = WithCommitGate::new(
            tools.clone(),
            Some(Arc::new(checks(
                &root,
                data.path(),
                fails_once_the_review_is_asked,
            ))),
            Some(builtin_review(hanging, tools.clone())),
            root.clone(),
        );
        let refused =
            tokio::time::timeout(Duration::from_secs(90), shell(&gate, "git commit -m x"))
                .await
                .expect("the failed check cancels the review instead of waiting for it");
        assert!(
            refused.content.contains("verification did not pass"),
            "{}",
            refused.content
        );
        assert!(
            review_asked.exists(),
            "the review was asked while the check ran"
        );
        assert!(cancelled.load(std::sync::atomic::Ordering::SeqCst));

        // Both pass: the commit goes through.
        let clean = Arc::new(Reviewing {
            reply: crate::safety::gates::review::NO_ISSUES,
            calls: Default::default(),
        });
        let gate = WithCommitGate::new(
            tools.clone(),
            Some(Arc::new(checks(&root, data.path(), "exit 0"))),
            Some(builtin_review(clean, tools.clone())),
            root.clone(),
        );
        let committed = shell(&gate, "git commit -m x").await;
        assert!(
            !committed.content.contains("[pre-commit gate]"),
            "{}",
            committed.content
        );
        let log = std::process::Command::new("git")
            .args(["log", "--oneline"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&log.stdout).lines().count(), 1);
    }
}
