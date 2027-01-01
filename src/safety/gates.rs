//! Completion gates and task guards, implemented as `TurnHook`s and tool wrappers:
//! guardrail and loop detection, finish nudges, the end-of-task review loop, plan
//! mode and the review workflow, the pre-commit gate and the acceptance report.

pub mod acceptance;
pub mod cite;
pub mod commit;
pub mod guard;
pub mod impact;
pub mod nudge;
pub mod plan;
pub mod review;
pub mod review_command;
pub mod review_diff;
pub mod tasks;

use std::{
    collections::{HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde::Serialize;
use serde_json::Value;

use crate::{
    engine::turn::TurnHook,
    safety::permission::{classify, shell::Dialect},
    tools::ToolOutput,
};

/// Config keys this module reads from the effective config JSON.
pub const CONFIG_KEYS: &[&str] = &[
    "done_check",
    "done_verify_tests",
    "done_self_review",
    "workflow",
    "commit_gate",
    "commit_review",
    "cite_check",
    "change_impact",
    "review_commands",
    "review_when",
    "review_block",
    "review_max_rounds",
    "review_timeout_seconds",
    "review_instructions",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Switch {
    Off,
    On,
    Auto,
}

impl Switch {
    fn parse(value: Option<&Value>, default: Self) -> Self {
        match value {
            Some(Value::Bool(true)) => Self::On,
            Some(Value::Bool(false)) => Self::Off,
            Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
                "on" | "true" => Self::On,
                "off" | "false" => Self::Off,
                "auto" => Self::Auto,
                _ => default,
            },
            _ => default,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct GateConfig {
    /// One "is the request fully met?" check per task; `auto` = non-Anthropic providers.
    pub done_check: Switch,
    /// Self-review sub-agent; `auto` = at least 40 changed lines. Default off.
    pub self_review: Switch,
    /// Project tests join the automatic verification gate (default on).
    pub verify_tests: bool,
    /// Pre-commit verification gate (default on); `off` keeps only the end-of-task check.
    pub commit_gate: Switch,
    /// AI review of the staged change before a commit (default on); `auto` = at least
    /// 40 changed lines.
    pub commit_review: Switch,
    /// Local check of the code references in answers that change no files (default
    /// `auto` = on, interactive or not, for every provider).
    pub cite_check: Switch,
    /// The callers of the changed symbols at the end of a task (default `auto`).
    pub change_impact: Switch,
}

impl GateConfig {
    pub fn from_json(file: &Value) -> Self {
        Self {
            done_check: Switch::parse(file.get("done_check"), Switch::Auto),
            self_review: Switch::parse(file.get("done_self_review"), Switch::Off),
            verify_tests: file
                .get("done_verify_tests")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            commit_gate: Switch::parse(file.get("commit_gate"), Switch::On),
            commit_review: Switch::parse(file.get("commit_review"), Switch::On),
            cite_check: Switch::parse(file.get("cite_check"), Switch::Auto),
            change_impact: Switch::parse(file.get("change_impact"), Switch::Auto),
        }
    }
}

/// A tool result built in one place, so new `ToolOutput` fields need one change here.
pub(crate) fn tool_output(content: String, failed: bool) -> ToolOutput {
    ToolOutput {
        content,
        failed,
        ..Default::default()
    }
}

/// Collapses whitespace so `cargo  test` and `cargo test` are the same check.
pub fn normalize_command(command: &str) -> String {
    command.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `command` without a leading `cd <dir> &&` (or `cd <dir>;`) whose `<dir>` is the
/// workspace root `root`: the shell tool already starts there, so the prefix changes
/// nothing about what runs. Another directory, or a target the shell would expand or
/// unescape (`$VAR`, `~`, globs, an unquoted backslash), keeps the line as written.
pub(crate) fn without_root_cd<'a>(root: &Path, command: &'a str) -> &'a str {
    let Some(after_cd) = command.trim_start().strip_prefix("cd") else {
        return command;
    };
    if !after_cd.starts_with([' ', '\t']) {
        return command;
    }
    let target_and_rest = after_cd.trim_start();
    let (target, rest) = match target_and_rest.chars().next() {
        Some(quote @ ('"' | '\'')) => {
            let Some((target, rest)) = target_and_rest
                .strip_prefix(quote)
                .and_then(|quoted| quoted.split_once(quote))
            else {
                return command;
            };
            // Inside double quotes `$` and backticks still expand.
            if quote == '"' && target.contains(['$', '`']) {
                return command;
            }
            (target, rest)
        }
        _ => {
            let end = target_and_rest
                .find(|c: char| c.is_whitespace() || c == ';' || c == '&')
                .unwrap_or(target_and_rest.len());
            let (target, rest) = target_and_rest.split_at(end);
            let expands = |c: char| {
                matches!(
                    c,
                    '$' | '`' | '~' | '*' | '?' | '[' | '{' | '\\' | '"' | '\'' | '(' | '|'
                )
            };
            if target.contains(expands) {
                return command;
            }
            (target, rest)
        }
    };
    let rest = rest.trim_start();
    let Some(next) = rest
        .strip_prefix("&&")
        .or_else(|| rest.strip_prefix(';'))
        .map(str::trim_start)
    else {
        return command;
    };
    let is_root = !target.is_empty()
        && crate::safety::permission::file_key(root, target) == crate::paths::key(root);
    if is_root && !next.is_empty() {
        next
    } else {
        command
    }
}

/// `command` without a final `2>&1`: merging stderr into stdout leaves the exit code,
/// and so the check's outcome, unchanged.
fn without_stderr_merge(command: &str) -> &str {
    let trimmed = command.trim_end();
    trimmed
        .strip_suffix("2>&1")
        .filter(|before| before.ends_with([' ', '\t']))
        .map_or(trimmed, str::trim_end)
}

#[derive(Clone, Debug, Serialize, serde::Deserialize)]
pub struct CheckRecord {
    pub command: String,
    /// passed, failed, not_run, timed_out, stalled, cancelled, reused, preexisting
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub duration_ms: u128,
    /// Tail of the output, for failed checks.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub evidence: String,
}

impl CheckRecord {
    pub(crate) fn safe_command(&self) -> &str {
        if crate::safety::secrets::contains_secret(&self.command) {
            crate::tr!("safety.redacted")
        } else {
            &self.command
        }
    }

    pub(crate) fn failed(&self) -> bool {
        matches!(self.status.as_str(), "failed" | "timed_out" | "stalled")
    }
}

pub(crate) fn check_status(status: &str) -> &str {
    match status {
        "passed" => crate::tr!("safety.passed"),
        "failed" => crate::tr!("safety.failed"),
        "timed_out" => crate::tr!("safety.timed_out"),
        "stalled" => crate::tr!("safety.stall_status"),
        "not_run" => crate::tr!("safety.review_not_run"),
        "reused" => crate::tr!("safety.reused"),
        "cancelled" => crate::tr!("safety.cancelled"),
        "preexisting" => crate::tr!("safety.preexisting_status"),
        "invalidated" => crate::tr!("safety.invalidated"),
        other => other,
    }
}

#[derive(Clone, Debug, Serialize, serde::Deserialize)]
pub struct GitEvent {
    /// commit or push
    pub action: String,
    pub command: String,
    pub succeeded: bool,
}

/// How the end-of-task review of a task ended, for the acceptance report.
#[derive(Clone, Debug, Serialize, serde::Deserialize)]
pub struct ReviewRecord {
    /// project (`review_commands`) or builtin (`done_self_review`)
    pub reviewer: String,
    /// passed, failed, not_run, unparsed; handed_back for the built-in review
    pub outcome: String,
    pub rounds: u32,
    /// Findings left: the blocking ones when it failed, the others when it passed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open: Vec<String>,
    /// The line shown to the user.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

struct BackgroundCheck {
    epoch: u64,
    may_write: bool,
    detached: bool,
}

#[derive(Default)]
struct EvidenceState {
    /// Monotonic counter incremented once per `begin_task` (tracks task boundaries).
    task_seq: u64,
    /// Monotonic generation bumped at task start and on every check-invalidating change.
    epoch: u64,
    /// Writes not covered by the file-tool checkpoint need the task snapshot.
    external_changes: bool,
    task: Option<(String, Option<String>)>,
    in_flight: std::collections::HashMap<u32, BackgroundCheck>,
    /// Current user request of the active task, shared with pre-commit reviews.
    request: String,
    /// Shell lines that succeeded after the last change that could affect them.
    passed: HashSet<String>,
    /// A non-read-only tool succeeded this task.
    did_work: bool,
    checks: Vec<CheckRecord>,
    git: Vec<GitEvent>,
    outcome: Option<String>,
    citations: Option<cite::CitationStats>,
    review: Option<ReviewRecord>,
    impact: Option<crate::safety::impact::ImpactRecord>,
    /// The impact's caller list for the built-in reviewer.
    callers: Option<String>,
}

impl EvidenceState {
    fn invalidate(&mut self, external: bool) {
        self.epoch = self.epoch.wrapping_add(1);
        self.passed.clear();
        self.checks.clear();
        self.outcome = None;
        self.external_changes |= external;
    }
}

/// What a task actually did, shared by the verifier, nudges and the acceptance report.
#[derive(Default)]
pub struct Evidence {
    state: Mutex<EvidenceState>,
    /// Checks that passed on a work tree's exact content, by Git tree hash; kept across
    /// tasks, so content tested once is not tested again before a commit.
    by_tree: Mutex<VecDeque<(String, HashSet<String>)>>,
    /// The workspace root: a shell line's leading `cd <root> &&` is not part of its check.
    root: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ReuseSource {
    Task,
    SameContent,
}

/// A fresh run and a task pass concern the work tree, not necessarily the staged tree.
#[derive(Clone, Copy, Default)]
pub(super) struct CheckDecision<'a> {
    pub reuse: Option<ReuseSource>,
    pub tree: Option<&'a str>,
}

/// Trees whose passed checks are kept; the oldest goes first.
const TREES_KEPT: usize = 16;

fn is_simple_cargo_subset(command: &str) -> bool {
    if !is_plain(command) {
        return false;
    }
    let words: Vec<&str> = command.split_whitespace().collect();
    match words.as_slice() {
        ["cargo", "check"] | ["cargo", "check", "--all-targets"] => true,
        ["cargo", "test", "--lib", filter] => !filter.starts_with('-'),
        ["cargo", "test", rest @ ..]
            if !rest.is_empty()
                && rest
                    .chunks(2)
                    .all(|pair| matches!(pair, ["--test", name] if !name.starts_with('-'))) =>
        {
            true
        }
        _ => false,
    }
}

fn command_covered(passed: &HashSet<String>, command: &str) -> bool {
    let command = normalize_command(command);
    passed.contains(&command) || (is_simple_cargo_subset(&command) && passed.contains("cargo test"))
}

/// A single command with no chaining, pipe, redirection or expansion: its exit code is
/// the command's own.
fn is_plain(command: &str) -> bool {
    !command.contains(['&', ';', '|', '>', '<', '\n', '`', '$'])
}

/// Whether a passing run of `key` (a [`Evidence::check_key`]) covers one of `checks`.
pub(crate) fn covers_any(key: &str, checks: &[String]) -> bool {
    let one = HashSet::from([key.to_owned()]);
    checks.iter().any(|check| command_covered(&one, check))
}

pub(crate) fn shell_may_change_files(command: &str) -> bool {
    let dialect = Dialect::for_command(command);
    (!classify::auto_approvable(command, dialect)
        && !classify::local_git(command, dialect)
        && !classify::remote_git(command, dialect))
        || classify::may_rewrite_sources(command, dialect)
}

pub(crate) fn shell_outcome(output: &ToolOutput) -> (bool, Option<u32>) {
    if let Some(crate::tools::ToolResultMeta::Shell {
        exit_code,
        timed_out,
        stalled,
        background_id,
    }) = &output.meta
    {
        if exit_code.is_none() && background_id.is_some() {
            return (false, *background_id);
        }
        return (
            !output.failed && *exit_code == Some(0) && !*timed_out && !*stalled,
            None,
        );
    }
    if let Some(rest) = output.content.strip_prefix("[background #")
        && let Some(id) = rest
            .split(']')
            .next()
            .and_then(|digits| digits.parse::<u32>().ok())
    {
        return (false, Some(id));
    }
    (
        !output.failed
            && output
                .content
                .starts_with("exit_code=Some(0) timed_out=false"),
        None,
    )
}

impl Evidence {
    /// Evidence for the workspace at `root`.
    pub fn for_root(root: PathBuf) -> Self {
        Self {
            root: Some(root),
            ..Self::default()
        }
    }

    /// The form a shell line is recorded and compared in: whitespace collapsed, a
    /// leading `cd <workspace root> &&` and a final `2>&1` dropped (neither changes what
    /// runs or its exit code). Pipes and other chaining stay, so they never match a check.
    pub fn check_key(&self, command: &str) -> String {
        let command = match &self.root {
            Some(root) => without_root_cd(root, command),
            None => command,
        };
        normalize_command(without_stderr_merge(command))
    }

    /// Only foreground runs covering a gate check warrant hashing the work tree.
    fn content_check_key(
        &self,
        input: &Value,
        covers: impl FnOnce(&str) -> bool,
    ) -> Option<String> {
        if input["run_in_background"] == true {
            return None;
        }
        let key = self.check_key(input.get("command")?.as_str()?);
        covers(&key).then_some(key)
    }

    fn record_content_pass(&self, before: &str, after: Option<&str>, key: &str) {
        if after == Some(before)
            && self
                .with(|state| !state.in_flight.values().any(|job| job.may_write))
                .unwrap_or(false)
        {
            self.record_tree_pass(before, key);
        }
    }

    fn with<T>(&self, f: impl FnOnce(&mut EvidenceState) -> T) -> Option<T> {
        self.state.lock().ok().map(|mut state| f(&mut state))
    }

    pub fn reset(&self) {
        self.begin_task("");
    }

    pub fn begin_task(&self, request: &str) {
        self.with(|state| {
            let next_task = state.task_seq.wrapping_add(1);
            let next_epoch = state.epoch.wrapping_add(1);
            // A background command still running from an earlier task may yet change files.
            let in_flight = std::mem::take(&mut state.in_flight);
            *state = EvidenceState {
                task_seq: next_task,
                epoch: next_epoch,
                request: request.to_owned(),
                external_changes: in_flight.values().any(|job| job.may_write),
                in_flight,
                ..Default::default()
            };
        });
    }

    pub fn task_seq(&self) -> u64 {
        self.with(|state| state.task_seq).unwrap_or(0)
    }

    pub fn request(&self) -> Option<String> {
        self.with(|state| {
            let text = state.request.trim();
            (!text.is_empty()).then(|| text.to_owned())
        })
        .flatten()
    }

    pub fn epoch(&self) -> u64 {
        self.with(|state| state.epoch).unwrap_or(0)
    }

    pub(super) fn external_changes(&self) -> bool {
        self.with(|state| state.external_changes).unwrap_or(true)
    }

    pub(super) fn task(&self) -> Option<(String, Option<String>)> {
        self.with(|state| state.task.clone()).flatten()
    }

    pub(super) fn begin_checks(&self) {
        self.with(|state| {
            state.checks.clear();
            state.outcome = None;
        });
    }

    pub(super) fn invalidate_checks(&self) {
        self.with(|state| state.invalidate(true));
    }

    pub(super) fn pending_write(&self) -> bool {
        self.with(|state| {
            state
                .in_flight
                .values()
                .any(|job| job.may_write && !job.detached)
        })
        .unwrap_or(true)
    }

    pub(super) fn detached_writer(&self) -> bool {
        self.with(|state| {
            state
                .in_flight
                .values()
                .any(|job| job.may_write && job.detached)
        })
        .unwrap_or(true)
    }

    fn track_jobs(self: &std::sync::Arc<Self>, jobs: &crate::tools::jobs::Jobs) {
        let evidence = self.clone();
        jobs.on_close(Box::new(move || {
            evidence.with(|state| {
                if state.in_flight.values().any(|job| job.may_write) {
                    state.invalidate(true);
                }
                state.in_flight.clear();
            });
        }));
    }

    pub fn passed(&self, command: &str) -> bool {
        self.with(|state| {
            !state.in_flight.values().any(|job| job.may_write)
                && command_covered(&state.passed, command)
        })
        .unwrap_or(false)
    }

    pub(super) fn decide_check<'a>(
        &self,
        command: &str,
        work: Option<&'a str>,
        judged: Option<&'a str>,
    ) -> CheckDecision<'a> {
        if self.passed(command) {
            if let Some(tree) = work {
                self.record_tree_pass(tree, command);
            }
            return CheckDecision {
                reuse: Some(ReuseSource::Task),
                tree: work,
            };
        }
        if let Some(tree) = judged.or(work)
            && self.passed_at(tree, command)
        {
            return CheckDecision {
                reuse: Some(ReuseSource::SameContent),
                tree: Some(tree),
            };
        }
        CheckDecision {
            reuse: None,
            tree: work,
        }
    }

    /// No initial hash permits a task-only pass; losing a known hash invalidates the run.
    #[must_use]
    pub(super) fn record_gate_pass(
        &self,
        command: &str,
        before: Option<&str>,
        after: Option<&str>,
    ) -> bool {
        if let Some(tree) = before {
            if after != Some(tree) {
                return false;
            }
            self.record_tree_pass(tree, command);
        }
        self.with(|state| state.passed.insert(normalize_command(command)));
        true
    }

    /// Copies the currently valid passes that cover one of `commands` (the checks this
    /// verification runs) into `by_tree[tree]`, so a full `cargo test` run by the model
    /// stays available to a later commit task even when turn-end verification only asked
    /// for a scoped `--lib` command. Unrelated passes are not tied to this content.
    pub fn snapshot_tree_passes(&self, tree: &str, commands: &[String]) {
        let Some(current) = self.with(|state| {
            if state.in_flight.values().any(|job| job.may_write) {
                Vec::new()
            } else {
                state
                    .passed
                    .iter()
                    .filter(|pass| covers_any(pass, commands))
                    .cloned()
                    .collect()
            }
        }) else {
            return;
        };
        for cmd in current {
            self.record_tree_pass(tree, &cmd);
        }
    }

    /// `command` passed on the work tree whose content hashes to `tree`.
    pub fn record_tree_pass(&self, tree: &str, command: &str) {
        let Ok(mut trees) = self.by_tree.lock() else {
            return;
        };
        let tree = tree.trim();
        let command = normalize_command(command);
        if let Some((_, passed)) = trees.iter_mut().find(|(known, _)| known == tree) {
            passed.insert(command);
            return;
        }
        if trees.len() >= TREES_KEPT {
            trees.pop_front();
        }
        trees.push_back((tree.to_owned(), HashSet::from([command])));
    }

    /// Whether `command` passed on content that hashes to `tree`, in any task.
    pub fn passed_at(&self, tree: &str, command: &str) -> bool {
        let tree = tree.trim();
        self.by_tree.lock().is_ok_and(|trees| {
            trees
                .iter()
                .any(|(known, passed)| known == tree && command_covered(passed, command))
        })
    }

    pub fn did_work(&self) -> bool {
        self.with(|state| state.did_work).unwrap_or(false)
    }

    pub fn record_check(&self, check: CheckRecord) {
        self.with(|state| {
            state.checks.retain(|c| c.command != check.command);
            state.checks.push(check);
        });
    }

    pub fn set_citations(&self, stats: cite::CitationStats) {
        self.with(|state| state.citations = Some(stats));
    }

    /// The citation check of this task, when one ran.
    pub fn citations(&self) -> Option<cite::CitationStats> {
        self.with(|state| state.citations.clone()).flatten()
    }

    pub fn set_review(&self, review: ReviewRecord) {
        self.with(|state| state.review = Some(review));
    }

    /// The end-of-task review of this task, when one ran.
    pub fn review(&self) -> Option<ReviewRecord> {
        self.with(|state| state.review.clone()).flatten()
    }

    /// The change impact of this task: the record for the acceptance report and
    /// the caller list for the built-in reviewer.
    pub fn set_impact(&self, record: crate::safety::impact::ImpactRecord, callers: Option<String>) {
        self.with(|state| {
            state.impact = Some(record);
            state.callers = callers;
        });
    }

    pub fn impact(&self) -> Option<crate::safety::impact::ImpactRecord> {
        self.with(|state| state.impact.clone()).flatten()
    }

    pub fn callers(&self) -> Option<String> {
        self.with(|state| state.callers.clone()).flatten()
    }

    pub fn set_outcome(&self, outcome: &str) {
        self.with(|state| state.outcome = Some(outcome.into()));
    }

    pub fn snapshot(&self) -> (Vec<CheckRecord>, Vec<GitEvent>, Option<String>) {
        self.with(|state| {
            (
                state.checks.clone(),
                state.git.clone(),
                state.outcome.clone(),
            )
        })
        .unwrap_or_default()
    }

    /// Updates the evidence from one finished tool call.
    pub fn observe(&self, name: &str, input: &Value, output: &ToolOutput) {
        let raw = input
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or_default();
        // The whole line decides what it may change; the key is what a check compares.
        let command = normalize_command(raw);
        let key = self.check_key(raw);
        self.with(|state| {
            if !output.failed && !crate::tools::meta::non_mutating_tool(name) {
                state.did_work = true;
            }
            if name == "shell" {
                if command.is_empty() {
                    return;
                }
                // A line that may have changed files invalidates earlier passes.
                // Formatters/autofixers are auto-approvable yet rewrite sources; local
                // git bookkeeping (add/commit/tag) never touches the working tree, so
                // it must not invalidate passing checks — or every commit in a row
                // re-runs the whole verification suite for nothing.
                let may_write = shell_may_change_files(&command);
                if may_write {
                    state.invalidate(true);
                }
                let (passed, background_id) = shell_outcome(output);
                if let Some(id) = background_id {
                    state.in_flight.insert(
                        id,
                        BackgroundCheck {
                            epoch: state.epoch,
                            may_write,
                            detached: input["run_in_background"] == true,
                        },
                    );
                    return;
                }
                if passed {
                    state.passed.insert(key);
                } else {
                    state.passed.remove(&key);
                }
                for action in git_actions(&command) {
                    state.git.push(GitEvent {
                        action: action.into(),
                        command: command.clone(),
                        succeeded: passed,
                    });
                }
                return;
            }
            if crate::tools::meta::invalidates_checks(name, input) {
                state.invalidate(
                    !matches!(name, "write" | "edit" | "draw_image")
                        && crate::tools::meta::needs_snapshot(name, input),
                );
            }
        });
    }

    /// Updates evidence when background shell command `id` finishes: only valid if no
    /// check-invalidating change bumped `epoch` since `id` started.
    pub fn observe_background(&self, id: u32, command: &str, output: &ToolOutput) {
        let key = self.check_key(command);
        self.with(|state| {
            let command = normalize_command(command);
            if command.is_empty() {
                return;
            }
            let started = state.in_flight.remove(&id);
            let epoch_matches = started.is_some_and(|job| job.epoch == state.epoch);
            if shell_may_change_files(&command) {
                state.invalidate(true);
            }
            let (passed, _) = shell_outcome(output);
            if !output.failed {
                state.did_work = true;
            }
            if epoch_matches {
                if passed {
                    state.passed.insert(key);
                } else {
                    state.passed.remove(&key);
                }
            }
            for action in git_actions(&command) {
                state.git.push(GitEvent {
                    action: action.into(),
                    command: command.clone(),
                    succeeded: passed,
                });
            }
        });
    }
}

/// `commit`/`push` subcommands of git in a shell line.
pub fn git_actions(command: &str) -> Vec<&'static str> {
    let line = crate::safety::permission::shell::parse(command, Dialect::for_command(command));
    let mut out = Vec::new();
    for simple in line.commands() {
        let argv: Vec<String> = simple.argv().iter().map(|w| (*w).to_owned()).collect();
        let words = crate::safety::permission::shell::strip_runners(&argv);
        if words
            .first()
            .map(|w| crate::safety::permission::shell::program_name(w))
            .as_deref()
            != Some("git")
        {
            continue;
        }
        match words
            .iter()
            .skip(1)
            .find(|w| !w.starts_with('-'))
            .map(String::as_str)
        {
            Some("commit") => out.push("commit"),
            Some("push") => out.push("push"),
            _ => {}
        }
    }
    out
}

/// Feeds `Evidence` and resets it per task.
pub struct EvidenceHook(pub std::sync::Arc<Evidence>);

impl TurnHook for EvidenceHook {
    fn task_note<'a>(
        &'a self,
        session: &'a crate::session::Session,
    ) -> futures_util::future::BoxFuture<'a, Option<String>> {
        self.0.begin_task(&session.current_request);
        self.0
            .with(|state| state.task = Some((session.id.clone(), session.task_id.clone())));
        Box::pin(async { None })
    }

    fn tool_note(&self, name: &str, input: &Value, output: &ToolOutput) -> Option<String> {
        self.0.observe(name, input, output);
        None
    }

    fn background_finished(&self, id: u32, command: &str, output: &ToolOutput) {
        self.0.observe_background(id, command, output);
    }
}

/// What `app` needs from this area, built from the settings in one place.
pub struct Assembly {
    pub verifier: Option<std::sync::Arc<crate::safety::verify::CommandVerifier>>,
    /// The tools wrapped with the pre-commit gate (for write-mode sub-agents too).
    pub gated: std::sync::Arc<dyn crate::tools::ToolExecutor>,
    /// `gated` plus the plan-mode tools, for the main agent.
    pub tools: std::sync::Arc<dyn crate::tools::ToolExecutor>,
    pub workflow: std::sync::Arc<plan::Workflow>,
    pub hooks: Vec<std::sync::Arc<dyn TurnHook>>,
    /// The review before a commit, for `/commit` too; `None` when there is none
    /// (`commit_review` off, or a project review that does not run at commits).
    pub commit_review: Option<std::sync::Arc<review::CommitReview>>,
    /// The end-of-task review, run by the agent loop after the verification.
    pub review: Option<std::sync::Arc<review::DoneReview>>,
}

pub struct Parts {
    pub snapshots: Option<std::sync::Arc<crate::session::snapshot::Snapshots>>,
    pub permissions: std::sync::Arc<crate::safety::permission::Permissions>,
    pub input: Option<std::sync::Arc<dyn crate::domain::UserInput>>,
    pub workspace: std::sync::Arc<crate::session::workspace::Workspace>,
    pub authorizer: std::sync::Arc<dyn crate::safety::permission::Authorizer>,
    pub progress: std::sync::Arc<crate::domain::Progress>,
    pub tools: std::sync::Arc<dyn crate::tools::ToolExecutor>,
    pub provider: std::sync::Arc<dyn crate::domain::Provider>,
    /// The fast model when set: the review before a commit runs on it.
    pub background: std::sync::Arc<dyn crate::domain::Provider>,
    /// Read-only tools for the review sub-agents.
    pub readonly: std::sync::Arc<dyn crate::tools::ToolExecutor>,
    pub ledger: std::sync::Arc<crate::engine::agent::Ledger>,
    pub project_context: Option<String>,
    pub trust: std::sync::Arc<dyn crate::safety::verify::ProjectTrust>,
    /// The project's rules, for the reviews and the task ledger.
    pub rules: Option<std::sync::Arc<crate::memory::rules::RulesFile>>,
    /// The memories each task was given, for the task ledger.
    pub injected: Option<std::sync::Arc<crate::memory::recall::Injected>>,
}

fn verification_preapproved(
    mode: crate::safety::permission::Mode,
    trusted: bool,
    command: &str,
) -> bool {
    if trusted {
        return true;
    }
    match mode {
        crate::safety::permission::Mode::Auto | crate::safety::permission::Mode::Bypass => true,
        crate::safety::permission::Mode::Default => {
            let dialect = crate::safety::permission::shell::Dialect::for_command(command);
            crate::safety::permission::risk::reasons(command, dialect).is_empty()
        }
        crate::safety::permission::Mode::Plan => false,
    }
}

impl Assembly {
    pub fn new(settings: &crate::config::Settings, parts: Parts) -> Self {
        use std::sync::Arc;
        let config = GateConfig::from_json(&settings.file);
        let root = settings.cwd.clone();
        let evidence = Arc::new(Evidence::for_root(root.clone()));
        if let Some(jobs) = parts.tools.jobs() {
            evidence.track_jobs(&jobs);
        }
        let detected = settings.file.get("done_verify_commands").is_none()
            && settings
                .file
                .get("done_verify_auto")
                .and_then(Value::as_bool)
                != Some(false);
        let tests = detected && config.verify_tests;
        let verifier = (!settings.verify_commands.is_empty() || tests).then(|| {
            let mut verifier = crate::safety::verify::CommandVerifier::new(
                root.clone(),
                settings.verify_commands.clone(),
                settings.verify_timeout,
                parts.workspace.clone(),
                parts.authorizer.clone(),
            )
            .with_idle(settings.verify_idle)
            .with_snapshots(parts.snapshots.clone())
            .with_progress(parts.progress.clone())
            .with_evidence(evidence.clone())
            .with_ledger(settings.data_dir.join("verify_ledger.jsonl"));
            if detected {
                let (permissions, trust, root) =
                    (parts.permissions.clone(), parts.trust.clone(), root.clone());
                verifier = verifier.with_detection(
                    tests,
                    Arc::new(move |command| {
                        verification_preapproved(permissions.mode(), trust.trusted(&root), command)
                    }),
                );
            }
            Arc::new(verifier)
        });
        let review_settings = || review::ReviewSettings {
            // A review is cove's own bounded check, not the user's task: it keeps a
            // cap when sub-agents have none (0092).
            max_turns: settings.subagent_max_turns.min(review::MAX_TURNS),
            max_output_tokens: settings.max_output_tokens,
            prices: settings.prices,
            context_tokens: settings.context_tokens,
            project_context: parts.project_context.clone(),
            time_limit: review::REVIEW_TIME_LIMIT,
            heartbeat: review::REVIEW_HEARTBEAT,
            compact_ahead: settings.compact_ahead(),
        };
        let review_config = review_command::ReviewConfig::from_json(&settings.file);
        let instructions = review_config
            .instructions
            .as_ref()
            .map(|path| root.join(path));
        let reviewer = |provider: &Arc<dyn crate::domain::Provider>| review::Reviewer {
            provider: provider.clone(),
            tools: parts.readonly.clone(),
            settings: review_settings(),
            ledger: parts.ledger.clone(),
            rules: parts.rules.clone(),
            instructions: instructions.clone(),
        };
        // One reviewer per review point: a project review command replaces both
        // built-in reviews.
        let project = (!review_config.commands.is_empty()).then(|| {
            Arc::new(
                review_command::CommandReview::new(
                    root.clone(),
                    review_config.clone(),
                    parts.workspace.clone(),
                )
                .with_ledger(settings.data_dir.join("verify_ledger.jsonl"))
                .with_progress(parts.progress.clone()),
            )
        });
        let commit_review = match &project {
            Some(project) => review_config
                .at_commit
                .then(|| Arc::new(review::CommitReview::Project(project.clone()))),
            None => (config.commit_review != Switch::Off).then(|| {
                Arc::new(review::CommitReview::Builtin {
                    mode: config.commit_review,
                    block: review_config.block,
                    reviewer: reviewer(&parts.background),
                })
            }),
        };
        let done_reviewer = match &project {
            Some(project) => review_config
                .at_done
                .then(|| review::DoneReviewer::Project(project.clone())),
            None => (config.self_review != Switch::Off).then(|| review::DoneReviewer::Builtin {
                mode: config.self_review,
                reviewer: reviewer(&parts.provider),
            }),
        };
        let done_review = done_reviewer.map(|reviewer| {
            Arc::new(review::DoneReview::new(
                reviewer,
                parts.workspace.clone(),
                evidence.clone(),
                Some(parts.progress.clone()),
            ))
        });
        // commit_gate=off leaves the end-of-task verification but no per-commit run.
        let commit_checks = verifier
            .clone()
            .filter(|_| config.commit_gate != Switch::Off);
        let gated: Arc<dyn crate::tools::ToolExecutor> =
            if commit_checks.is_some() || commit_review.is_some() {
                Arc::new(
                    commit::WithCommitGate::new(
                        parts.tools.clone(),
                        commit_checks,
                        commit_review.clone(),
                        root.clone(),
                    )
                    .with_progress(parts.progress.clone())
                    .with_evidence(evidence.clone())
                    .with_max_review_rounds(review_config.max_rounds),
                )
            } else {
                parts.tools.clone()
            };
        let workflow_mode = settings
            .file
            .get("workflow")
            .and_then(Value::as_str)
            .and_then(plan::WorkflowMode::parse)
            .unwrap_or(plan::WorkflowMode::Direct);
        let workflow = Arc::new(plan::Workflow::new(
            workflow_mode,
            parts.permissions.clone(),
            root.clone(),
            settings.data_dir.clone(),
        ));
        let tools: Arc<dyn crate::tools::ToolExecutor> = Arc::new(plan::WithPlanTools {
            inner: gated.clone(),
            workflow: workflow.clone(),
            input: parts.input.clone(),
        });
        let interactive = parts.input.is_some();
        let anthropic = matches!(settings.protocol, crate::config::Protocol::Anthropic);
        let mut hooks: Vec<Arc<dyn TurnHook>> = vec![
            Arc::new(EvidenceHook(evidence.clone())),
            workflow.clone(),
            Arc::new(guard::PolicyGuard {
                permissions: parts.permissions.clone(),
                root: root.clone(),
            }),
            Arc::new(guard::ToolGuard::default()),
            Arc::new(nudge::Nudges::new(
                nudge::NudgeLimits {
                    max_turns: settings.max_turns,
                    done_check: nudge::NudgeLimits::done_check(
                        config.done_check,
                        anthropic,
                        interactive,
                    ),
                    heuristics: interactive,
                },
                Some(parts.workspace.clone()),
                evidence.clone(),
            )),
            Arc::new(impact::ChangeImpact::new(
                config.change_impact,
                settings.max_turns,
                parts.workspace.clone(),
                evidence.clone(),
            )),
            Arc::new(cite::Citations::new(
                config.cite_check != Switch::Off,
                settings.max_turns,
                parts.workspace.clone(),
                evidence.clone(),
                Some(parts.progress.clone()),
            )),
            Arc::new(
                acceptance::Acceptance::new(settings.data_dir.clone(), root, evidence)
                    .with_context(parts.workspace.clone(), parts.rules.clone(), parts.injected),
            ),
        ];
        if let Some(review) = &done_review {
            hooks.push(review.clone());
        }
        if let Some(project) = project {
            hooks.push(Arc::new(review::ReviewGuard(project)));
        }
        Self {
            verifier,
            gated,
            tools,
            workflow,
            hooks,
            commit_review,
            review: done_review,
        }
    }
}

/// Text of the last assistant message.
pub fn last_reply(session: &crate::session::Session) -> String {
    session
        .messages
        .iter()
        .rev()
        .find(|message| message.role == crate::domain::Role::Assistant)
        .map(crate::model::oneshot::response_text)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(content: &str, failed: bool) -> ToolOutput {
        ToolOutput {
            content: content.into(),
            failed,
            ..Default::default()
        }
    }

    #[test]
    fn default_verification_preapproval_matches_shell_build_policy() {
        use crate::safety::permission::Mode;
        assert!(verification_preapproved(
            Mode::Default,
            false,
            "cargo check"
        ));
        assert!(verification_preapproved(Mode::Default, false, "cargo test"));
        assert!(!verification_preapproved(Mode::Default, false, "cargo fmt"));
        assert!(!verification_preapproved(
            Mode::Default,
            false,
            "cargo install x"
        ));
        assert!(!verification_preapproved(Mode::Plan, false, "cargo check"));
        assert!(verification_preapproved(Mode::Default, true, "cargo fmt"));
    }

    #[test]
    fn a_cd_to_the_root_and_a_final_stderr_merge_do_not_hide_a_passing_check() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let plain = crate::paths::plain(&root).to_string_lossy().into_owned();
        let ok = "exit_code=Some(0) timed_out=false truncated=false encoding_warning=false";
        let ran = |command: &str| {
            let evidence = Evidence::for_root(root.clone());
            evidence.observe(
                "shell",
                &serde_json::json!({ "command": command }),
                &out(ok, false),
            );
            evidence
        };
        for counted in [
            format!("cd \"{plain}\" && cargo test"),
            format!("cd '{plain}'; cargo test 2>&1"),
            "cd . && cargo  test".to_owned(),
            "cargo test 2>&1".to_owned(),
        ] {
            let evidence = ran(&counted);
            assert!(evidence.passed("cargo test"), "{counted}");
            assert!(evidence.passed("cargo test --lib foo::"), "{counted}");
        }
        for not_counted in [
            "cd .. && cargo test".to_owned(),
            "cd $HOME && cargo test".to_owned(),
            "cargo test 2>&1 | tail -5".to_owned(),
            format!("cd \"{plain}\" && cargo test | grep ok"),
            "cargo test >log 2>&1".to_owned(),
        ] {
            assert!(!ran(&not_counted).passed("cargo test"), "{not_counted}");
        }
        // Without a known root the line is compared as written.
        let unrooted = Evidence::default();
        unrooted.observe(
            "shell",
            &serde_json::json!({ "command": "cd . && cargo test" }),
            &out(ok, false),
        );
        assert!(!unrooted.passed("cargo test"));
    }

    #[tokio::test]
    async fn closing_jobs_releases_pending_writes() {
        let jobs = crate::tools::jobs::Jobs::new(None);
        let evidence = std::sync::Arc::new(Evidence::default());
        evidence.track_jobs(&jobs);
        evidence.observe(
            "shell",
            &serde_json::json!({"command":"./gen.sh"}),
            &out("[background #1] Still running", false),
        );
        assert!(evidence.pending_write());
        jobs.close("session ended").await;
        evidence.begin_task("next");
        assert!(!evidence.pending_write());
        assert!(!evidence.external_changes());
    }

    #[test]
    fn a_background_end_is_evidence_and_shell_task_changes_nothing() {
        let evidence = std::sync::Arc::new(Evidence::default());
        let hook = EvidenceHook(evidence.clone());
        let ok = "exit_code=Some(0) timed_out=false truncated=false encoding_warning=false";
        // Moved to the background: the call itself proves nothing yet.
        hook.tool_note(
            "shell",
            &serde_json::json!({"command":"cargo test"}),
            &out("[background #1] Still running after 120s", false),
        );
        assert!(!evidence.passed("cargo test"));
        hook.background_finished(1, "cargo test", &out(ok, false));
        assert!(evidence.passed("cargo test"));
        assert!(evidence.passed("cargo test --lib foo::"));
        assert!(evidence.passed("cargo check --all-targets"));
        assert!(!evidence.passed("cargo test && ./e2e.sh"));
        assert!(!evidence.passed("cargo test --all-features"));
        // Looking at it or stopping another one neither invalidates nor counts as work,
        // and asking the user a question does not either.
        let fresh = Evidence::default();
        for action in ["list", "output", "stop"] {
            let input = serde_json::json!({"action": action, "id": 2});
            hook.tool_note("shell_task", &input, &out("#2 stopped", false));
            fresh.observe("shell_task", &input, &out("#2 stopped", false));
        }
        hook.tool_note(
            "question",
            &serde_json::json!({"questions":[]}),
            &out("ans", false),
        );
        fresh.observe(
            "question",
            &serde_json::json!({"questions":[]}),
            &out("ans", false),
        );
        assert!(evidence.passed("cargo test"));
        assert!(!fresh.did_work());
        hook.tool_note(
            "shell",
            &serde_json::json!({"command":"cargo test"}),
            &out("[background #3] Still running after 120s", false),
        );
        hook.background_finished(
            3,
            "cargo test",
            &out("exit_code=Some(101) timed_out=false", true),
        );
        assert!(!evidence.passed("cargo test"));
        // A background command started before an edit cannot revive evidence after the edit.
        hook.tool_note(
            "shell",
            &serde_json::json!({"command":"cargo test"}),
            &out("[background #4] Still running after 120s", false),
        );
        hook.tool_note(
            "edit",
            &serde_json::json!({"path":"src/lib.rs"}),
            &out("Edited src/lib.rs: 1 replacement(s)", false),
        );
        hook.background_finished(4, "cargo test", &out(ok, false));
        assert!(!evidence.passed("cargo test"));
        // Nor can a stale background failure from an older epoch erase a fresh pass in the new epoch.
        hook.tool_note(
            "shell",
            &serde_json::json!({"command":"cargo test"}),
            &out("[background #5] Still running after 120s", false),
        );
        hook.tool_note(
            "edit",
            &serde_json::json!({"path":"src/lib.rs"}),
            &out("Edited src/lib.rs: 1 replacement(s)", false),
        );
        hook.tool_note(
            "shell",
            &serde_json::json!({"command":"cargo test"}),
            &out(ok, false),
        );
        assert!(evidence.passed("cargo test"));
        hook.background_finished(
            5,
            "cargo test",
            &out("exit_code=Some(101) timed_out=false", true),
        );
        assert!(evidence.passed("cargo test"));
        // Non-auto-approvable verify scripts moving to background record their own pass
        // when no intervening edits occurred, without self-invalidating via epoch bump.
        hook.tool_note(
            "shell",
            &serde_json::json!({"command":"./verify.sh"}),
            &out("[background #6] Still running after 120s", false),
        );
        hook.background_finished(6, "./verify.sh", &out(ok, false));
        assert!(evidence.passed("./verify.sh"));

        // A command that may change files and still runs from an earlier task keeps the
        // next task's passes from counting until it ends.
        hook.tool_note(
            "shell",
            &serde_json::json!({"command":"./gen.sh"}),
            &out("[background #7] Still running after 120s", false),
        );
        evidence.begin_task("next");
        hook.tool_note(
            "shell",
            &serde_json::json!({"command":"cargo test"}),
            &out(ok, false),
        );
        assert!(!evidence.passed("cargo test"));
        hook.background_finished(7, "./gen.sh", &out(ok, false));
        hook.tool_note(
            "shell",
            &serde_json::json!({"command":"cargo test"}),
            &out(ok, false),
        );
        assert!(evidence.passed("cargo test"));
    }

    #[test]
    fn a_missing_initial_hash_only_allows_task_reuse_but_losing_a_hash_rejects_the_pass() {
        let e = Evidence::default();
        let check = "cargo test";
        assert!(!e.record_gate_pass(check, Some("work"), None));
        assert!(!e.passed_at("work", check));
        let fresh = e.decide_check(check, None, Some("staged"));
        assert_eq!((fresh.reuse, fresh.tree), (None, None));
        assert!(e.record_gate_pass(check, None, None));
        let task = e.decide_check(check, None, Some("staged"));
        assert_eq!((task.reuse, task.tree), (Some(ReuseSource::Task), None));
        assert!(!e.passed_at("staged", check));
    }

    #[test]
    fn a_background_writer_blocks_task_and_shell_binding_but_not_known_content() {
        let e = Evidence::default();
        let check = "cargo test";
        e.record_content_pass("staged", Some("staged"), check);
        e.observe(
            "shell",
            &serde_json::json!({"command":"./gen.sh"}),
            &out("[background #7] Still running", false),
        );
        e.observe(
            "shell",
            &serde_json::json!({"command":check}),
            &out("exit_code=Some(0) timed_out=false", false),
        );
        e.record_content_pass("work", Some("work"), check);
        e.snapshot_tree_passes("work", &[check.into()]);
        let fresh = e.decide_check(check, Some("work"), None);
        assert_eq!((fresh.reuse, fresh.tree), (None, Some("work")));
        let cached = e.decide_check(check, Some("work"), Some("staged"));
        assert_eq!(cached.reuse, Some(ReuseSource::SameContent));
        assert_eq!(cached.tree, Some("staged"));
        assert!(!e.passed_at("work", check));
    }

    #[test]
    fn only_passes_covering_the_run_are_tied_to_its_content() {
        let evidence = Evidence::default();
        let ok = "exit_code=Some(0) timed_out=false truncated=false";
        for command in ["cargo test", "git status"] {
            evidence.observe(
                "shell",
                &serde_json::json!({ "command": command }),
                &out(ok, false),
            );
        }
        evidence.snapshot_tree_passes("t1", &["cargo test --lib ledger::".into()]);
        assert!(evidence.passed_at("t1", "cargo test"));
        assert!(!evidence.passed_at("t1", "git status"));
    }

    #[test]
    fn passed_commands_are_invalidated_by_later_changes() {
        let evidence = Evidence::default();
        let ok = "exit_code=Some(0) timed_out=false truncated=false";
        evidence.observe(
            "shell",
            &serde_json::json!({"command":"cargo  test"}),
            &out(ok, false),
        );
        assert!(evidence.passed("cargo test"));
        assert!(evidence.did_work());
        evidence.observe("read", &serde_json::json!({"path":"a"}), &out("", false));
        assert!(evidence.passed("cargo test"));
        evidence.observe(
            "edit",
            &serde_json::json!({"path":"a"}),
            &out("edited a", false),
        );
        assert!(!evidence.passed("cargo test"));
        evidence.observe(
            "shell",
            &serde_json::json!({"command":"cargo test"}),
            &out(ok, false),
        );
        evidence.observe(
            "shell",
            &serde_json::json!({"command":"echo x > a.txt"}),
            &out(ok, false),
        );
        assert!(!evidence.passed("cargo test"));
        evidence.observe(
            "shell",
            &serde_json::json!({"command":"git commit -m x"}),
            &out(ok, false),
        );
        assert_eq!(evidence.snapshot().1[0].action, "commit");
        // Local git bookkeeping never touches the working tree: evidence survives
        // add/commit, so a row of commits does not re-run the checks each time.
        evidence.observe(
            "shell",
            &serde_json::json!({"command":"cargo test"}),
            &out(ok, false),
        );
        evidence.observe(
            "shell",
            &serde_json::json!({"command":"git add a.txt"}),
            &out(ok, false),
        );
        evidence.observe(
            "shell",
            &serde_json::json!({"command":"git commit -m y"}),
            &out(ok, false),
        );
        assert!(evidence.passed("cargo test"));
        for command in [
            "git push -u origin main 2>&1 | tail -n 8",
            "git fetch origin",
        ] {
            evidence.observe(
                "shell",
                &serde_json::json!({"command":command}),
                &out(ok, false),
            );
            assert!(evidence.passed("cargo test"), "{command}");
        }
        evidence.observe(
            "shell",
            &serde_json::json!({"command":"git pull"}),
            &out(ok, false),
        );
        assert!(!evidence.passed("cargo test"));
        evidence.observe(
            "shell",
            &serde_json::json!({"command":"cargo test"}),
            &out(ok, false),
        );
        // A formatter rewrites sources: evidence must go.
        evidence.observe(
            "shell",
            &serde_json::json!({"command":"cargo fmt"}),
            &out(ok, false),
        );
        assert!(!evidence.passed("cargo test"));
    }

    #[test]
    fn switches_parse_config_values() {
        let config = GateConfig::from_json(
            &serde_json::json!({"done_check":"off","done_self_review":"auto","done_verify_tests":false}),
        );
        assert_eq!(config.done_check, Switch::Off);
        assert_eq!(config.self_review, Switch::Auto);
        assert!(!config.verify_tests);
        let config = GateConfig::from_json(&serde_json::json!({}));
        assert_eq!(config.done_check, Switch::Auto);
        assert_eq!(config.self_review, Switch::Off);
        assert!(config.verify_tests);
        assert_eq!(config.cite_check, Switch::Auto);
        assert_eq!(config.change_impact, Switch::Auto);
        let config = GateConfig::from_json(&serde_json::json!({"cite_check":"off"}));
        assert_eq!(config.cite_check, Switch::Off);
    }
}
