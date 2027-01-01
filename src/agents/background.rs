//! Durable background sub-agents.
//!
//! A background agent is a tokio task running a normal kernel loop over its own persisted
//! session (`Store`: atomic snapshots, journaled tool calls, uncertain calls never
//! replayed), usually inside its own git worktree under
//! `<data>/worktrees/<project-hash>/<id>` on branch `cove/agent-<id8>`. Its lifecycle is the
//! typed state machine in `lifecycle.rs`, persisted as an `AgentRecord`; after a restart a
//! record left `running` is `interrupted` and can be resumed from its transcript.
//!
//! Approvals: background agents use the session's permission mode. In ask mode their
//! requests are queued and asked on the terminal between tasks; without a terminal they
//! are denied. They are never approved silently.

use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::sync::{Notify, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::{
    agents::lifecycle::{AgentRecord, Kind, Lifecycle, Transition},
    paths::project_key,
    agents::subagent::{AgentHub, AgentType, Exit},
    agents::worktree,
    domain::{AUTO_GRACE, AutoTakeover, Countdown, Error, Result, UserInput},
    engine::agent::last_answer,
    engine::turn::TurnHook,
    safety::permission::{Authorizer, Decision, Effect, Mode},
    session::workspace::Workspace,
    session::{CallState, Session, SessionPersistence, State, new_id, now},
    tools::ToolOutput,
};

/// The result of an uncertain tool call the user chose to resume past.
const CONFIRMED_UNCERTAIN: &str = "Interrupted with unknown outcome; the operator confirmed resuming without replay. Inspect the effects before relying on them.";

/// The result of an uncertain tool call of an agent parked by a frozen task.
const FROZEN_UNCERTAIN: &str = "Interrupted with unknown outcome when the main task froze (the model service could not serve it); it was not run again. Check whether it took effect before relying on it or repeating it.";

/// Background approval requests waiting for the user.
pub struct ApprovalQueue {
    pending: Mutex<VecDeque<PendingApproval>>,
    /// Whether a terminal can answer; otherwise ask-mode requests are denied at once.
    pub interactive: bool,
    pub notify: Arc<Notify>,
    /// How long a request waits in `bypass` before it is refused
    /// (`safety::unattended`).
    answer_timeout: std::time::Duration,
    /// How long it waits after a switch to `auto` before it is approved.
    auto_grace: std::time::Duration,
}

pub struct PendingApproval {
    pub agent: String,
    pub description: String,
    model_description: String,
    /// The wait that started when the request was queued, for the question asked
    /// about it later.
    pub countdown: Countdown,
    reply: oneshot::Sender<bool>,
}

impl PendingApproval {
    pub fn answer(self, approved: bool) {
        let _ = self.reply.send(approved);
    }

    /// Whether the agent no longer waits for this answer: it was refused unattended
    /// (nobody took it up in time), or the agent ended.
    pub fn abandoned(&self) -> bool {
        self.reply.is_closed()
    }

    /// Resolves once the agent stops waiting for this answer.
    pub async fn given_up(&mut self) {
        self.reply.closed().await;
    }
}

impl ApprovalQueue {
    pub fn new(interactive: bool, notify: Arc<Notify>) -> Self {
        Self {
            pending: Mutex::default(),
            interactive,
            notify,
            answer_timeout: crate::safety::unattended::APPROVAL_TIMEOUT,
            auto_grace: AUTO_GRACE,
        }
    }

    /// A shorter grace period after a switch to `auto`, for tests.
    pub fn with_auto_grace(mut self, grace: std::time::Duration) -> Self {
        self.auto_grace = grace;
        self
    }

    /// A shorter wait, for tests.
    pub fn with_answer_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.answer_timeout = timeout;
        self
    }

    /// The requests still waited for; one whose agent stopped waiting is dropped.
    pub fn take_all(&self) -> Vec<PendingApproval> {
        self.pending
            .lock()
            .map(|mut pending| {
                pending
                    .drain(..)
                    .filter(|request| !request.reply.is_closed())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn descriptions(&self) -> Vec<String> {
        self.describe_pending(|request| &request.description)
    }

    fn describe_pending(&self, describe: impl Fn(&PendingApproval) -> &str) -> Vec<String> {
        self.pending.lock().map_or(Vec::new(), |pending| {
            pending
                .iter()
                .filter(|request| !request.reply.is_closed())
                .map(|request| format!("{}: {}", request.agent, describe(request)))
                .collect()
        })
    }
}

pub fn describe(effect: &Effect) -> String {
    effect.describe()
}

/// The session's permission mode for one background agent.
pub struct BackgroundAuthorizer {
    /// Read at each decision: the user may switch modes while the agent runs.
    pub mode: crate::safety::permission::ModeSource,
    /// The agent's own tree (its worktree); "inside the project" is judged against it.
    pub root: std::path::PathBuf,
    /// Main workspace root + parent authorizer so `policies.json` `deny` rules apply in worktrees too.
    pub main_root: Option<std::path::PathBuf>,
    pub policy: Option<Arc<dyn Authorizer>>,
    pub queue: Arc<ApprovalQueue>,
    pub agent: String,
    /// Something this run was refused: scripts it wrote ask too.
    pub refused: std::sync::atomic::AtomicBool,
    /// Asks here at once instead of queueing for between tasks: for runs the user is
    /// waiting on in the foreground (`/race`), and for every run when the front end
    /// answers at any moment (an editor over ACP, see [`asked_at_once`]).
    pub live: Option<Arc<dyn UserInput>>,
}

/// The front end a background agent asks at once: one that answers at any moment
/// (an editor over ACP). A terminal (`None` here) gets the approval queued instead,
/// asked between tasks.
pub(crate) fn asked_at_once(input: &Option<Arc<dyn UserInput>>) -> Option<Arc<dyn UserInput>> {
    input.clone().filter(|input| input.answers_anytime())
}

impl BackgroundAuthorizer {
    fn mode(&self) -> Mode {
        (self.mode)()
    }

    fn denied_by_policy(&self, effect: &Effect) -> bool {
        let Some(policy) = &self.policy else {
            return false;
        };
        policy.is_denied(effect)
            || self
                .main_root
                .as_ref()
                .and_then(|main| {
                    crate::safety::permission::rebase_effect_for_worktree(effect, &self.root, main)
                })
                .is_some_and(|rebased| policy.is_denied(&rebased))
    }

    fn rule_decision(&self, effect: &Effect) -> crate::safety::permission::policy::RuleDecision {
        use crate::safety::permission::policy::RuleDecision;
        let Some(policy) = &self.policy else {
            return RuleDecision::None;
        };
        if self.denied_by_policy(effect) {
            return RuleDecision::Deny;
        }
        let raw = policy.policy_rule_decision(effect);
        let reb = self
            .main_root
            .as_ref()
            .and_then(|main| {
                crate::safety::permission::rebase_effect_for_worktree(effect, &self.root, main)
            })
            .map_or(RuleDecision::None, |r| policy.policy_rule_decision(&r));
        match (raw, reb) {
            (RuleDecision::Deny, _) | (_, RuleDecision::Deny) => RuleDecision::Deny,
            (RuleDecision::Ask, _) | (_, RuleDecision::Ask) => RuleDecision::Ask,
            (RuleDecision::Allow, _) | (_, RuleDecision::Allow) => RuleDecision::Allow,
            _ => RuleDecision::None,
        }
    }
}

impl Authorizer for BackgroundAuthorizer {
    fn authorize(&self, effect: Effect, cancel: CancellationToken) -> BoxFuture<'_, Result<()>> {
        let rule_dec = self.rule_decision(&effect);
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            if rule_dec == crate::safety::permission::policy::RuleDecision::Deny {
                self.refused
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                return Err(Error::Denied(format!(
                    "{}: denied by policy rule",
                    effect.describe_for_model()
                )));
            }
            // Same decision as the foreground task, judged in the agent's own tree.
            let roots = [self.root.clone()];
            let dialect = match &effect {
                Effect::Shell(command) => {
                    crate::safety::permission::shell::Dialect::for_command(command)
                }
                _ => crate::safety::permission::shell::Dialect::host(),
            };
            let refused = &self.refused;
            let base_decision = crate::safety::permission::decide_after(
                self.mode(),
                &effect,
                &[],
                &self.root,
                Some(&roots),
                dialect,
                refused.load(std::sync::atomic::Ordering::Relaxed),
            );
            let decision = match (&base_decision, rule_dec) {
                (Decision::Deny(_), _) => base_decision,
                (_, _) if self.mode().allows_everything() => base_decision,
                (_, crate::safety::permission::policy::RuleDecision::Ask) => Decision::Ask,
                (_, crate::safety::permission::policy::RuleDecision::Allow)
                    if self.mode() != Mode::Plan || matches!(effect, Effect::ReadOutside(_)) =>
                {
                    Decision::Allow
                }
                _ => base_decision,
            };
            let refuse = || refused.store(true, std::sync::atomic::Ordering::Relaxed);
            let description = describe(&effect);
            let model_description = effect.describe_for_model();
            match decision {
                Decision::Allow => Ok(()),
                Decision::Deny(reason) => {
                    if crate::safety::permission::counts_as_refusal(self.mode(), &reason) {
                        refuse();
                    }
                    Err(Error::Denied(format!("{model_description}: {reason}")))
                }
                Decision::Ask if self.live.is_some() => {
                    let input = self.live.as_ref().expect("checked");
                    let prompt = crate::domain::Prompt::approval(
                        crate::trf!("engine.approve", self.agent),
                        vec!['y'],
                        Vec::new(),
                    );
                    let answer = tokio::select! {
                        _ = cancel.cancelled() => return Err(Error::Cancelled),
                        answer = input.ask_or_fallback(prompt, crate::tr!("engine.deny_default").into(), cancel.clone()) => answer?,
                    };
                    let Some(answer) = answer else {
                        refuse();
                        return Err(crate::safety::unattended::denied(&model_description));
                    };
                    if crate::safety::permission::approves(&answer) {
                        Ok(())
                    } else {
                        refuse();
                        Err(Error::Denied(model_description))
                    }
                }
                Decision::Ask if !self.queue.interactive => {
                    refuse();
                    Err(Error::Unattended(format!(
                        "{model_description} (background agent); {}",
                        crate::safety::permission::SCRIPT_HINT
                    )))
                }
                Decision::Ask => {
                    let countdown = Countdown {
                        since: std::time::Instant::now(),
                        wait: self.queue.answer_timeout,
                        fallback: crate::tr!("engine.deny_default").into(),
                        auto_fallback: crate::tr!("engine.allow_default").into(),
                        auto: AutoTakeover::new(self.queue.auto_grace),
                    };
                    let (reply, answer) = oneshot::channel();
                    if let Ok(mut pending) = self.queue.pending.lock() {
                        pending.push_back(PendingApproval {
                            agent: self.agent.clone(),
                            description: description.clone(),
                            model_description: model_description.clone(),
                            countdown: countdown.clone(),
                            reply,
                        });
                    }
                    self.queue.notify.notify_one();
                    // A request nobody took up: in `auto` it is approved after the grace
                    // period, in `bypass` refused after a while. Either drops `answer`,
                    // which takes it off the queue (`take_all` skips requests nobody
                    // waits for).
                    let waited = async {
                        tokio::pin!(answer);
                        let taken_over = crate::safety::unattended::auto_takeover(
                            || self.mode(),
                            &countdown.auto,
                        );
                        tokio::pin!(taken_over);
                        loop {
                            tokio::select! {
                                approved = &mut answer => return Some(approved),
                                () = &mut taken_over => return Some(Ok(true)),
                                () = tokio::time::sleep(self.queue.answer_timeout) => {
                                    if self.mode() == Mode::Bypass {
                                        return None;
                                    }
                                }
                            }
                        }
                    };
                    tokio::select! {
                        _ = cancel.cancelled() => Err(Error::Cancelled),
                        approved = waited => match approved {
                            None => {
                                refuse();
                                Err(crate::safety::unattended::denied(&model_description))
                            }
                            Some(Ok(true)) => Ok(()),
                            Some(Ok(false)) => {
                                refuse();
                                Err(Error::Denied(model_description))
                            }
                            Some(Err(_)) => Err(Error::Approval(description)),
                        },
                    }
                }
            }
        })
    }

    fn is_denied(&self, effect: &Effect) -> bool {
        self.denied_by_policy(effect)
    }

    fn blocks_walk_entry(&self, effect: &Effect) -> bool {
        self.denied_by_policy(effect)
            || (!self.mode().allows_everything()
                && matches!(effect, Effect::ReadPath(_) | Effect::ReadOutside(_))
                && self.rule_decision(effect)
                    == crate::safety::permission::policy::RuleDecision::Ask)
    }

    fn has_read_deny_rules(&self) -> bool {
        self.policy
            .as_ref()
            .is_some_and(|policy| policy.has_read_deny_rules())
    }
}

struct Running {
    cancel: CancellationToken,
    park: Arc<AtomicBool>,
    done: watch::Receiver<bool>,
}

struct Notice {
    /// What the model gets.
    text: String,
    /// What the user gets while the model has not had it.
    user: String,
    /// One line for the user once the model has the report.
    brief: String,
    user_seen: bool,
    model_seen: bool,
}

impl Notice {
    fn new(text: String, user: String, brief: String) -> Self {
        Self {
            text,
            user,
            brief,
            user_seen: false,
            model_seen: false,
        }
    }
}

/// What a finished agent left in its worktree.
enum Changes {
    NoWorktree,
    Removed,
    Clean,
    Branch {
        branch: String,
        commits: u64,
        dirty: usize,
    },
    Unknown(String),
}

impl Changes {
    fn english(&self) -> String {
        match self {
            Self::NoWorktree => "no worktree".into(),
            Self::Removed => "worktree removed".into(),
            Self::Clean => "worktree has no changes".into(),
            Self::Branch {
                branch,
                commits,
                dirty,
            } => format!(
                "branch {branch}: {commits} commit(s), {}",
                if *dirty == 0 {
                    "clean".to_owned()
                } else {
                    format!("{dirty} uncommitted change(s)")
                }
            ),
            Self::Unknown(err) => format!("worktree state unknown: {err}"),
        }
    }

    /// Nothing for an agent that ran read-only in the main tree.
    fn for_user(&self) -> Option<String> {
        match self {
            Self::NoWorktree => None,
            Self::Removed => Some(crate::tr!("engine.removed").into()),
            Self::Clean => Some(crate::tr!("engine.clean").into()),
            Self::Branch {
                branch,
                commits,
                dirty,
            } => Some(crate::trf!(
                "engine.branch",
                if *dirty == 0 {
                    crate::tr!("engine.committed").to_owned()
                } else {
                    crate::trf!("engine.dirty")
                }
            )),
            Self::Unknown(err) => Some(crate::trf!("engine.unknown")),
        }
    }
}

fn state_label(state: Lifecycle) -> &'static str {
    match state {
        Lifecycle::Running => crate::tr!("engine.running"),
        Lifecycle::Paused => crate::tr!("engine.parked"),
        Lifecycle::Interrupted => crate::tr!("engine.interrupted"),
        Lifecycle::Finished => crate::tr!("engine.completed"),
        Lifecycle::Failed => crate::tr!("engine.failed"),
        Lifecycle::Discarded => crate::tr!("engine.discarded"),
    }
}

/// The exit reason (`Exit::label`, `label: detail`, or an error) for the user; nothing
/// when the state already says it.
fn reason_label(reason: &str) -> Option<String> {
    let (label, detail) = reason.split_once(": ").unwrap_or((reason, ""));
    match label {
        "completed" | "interrupted" => None,
        "max_iterations" => Some(crate::tr!("engine.iterations").into()),
        "stalled" => Some(crate::tr!("engine.no_progress").into()),
        "unverified" => Some(crate::tr!("engine.unverified").into()),
        "approval_denied" => Some(crate::trf!("engine.denied")),
        "error" => Some(crate::trf!("engine.detail")),
        _ => Some(crate::trf!("engine.reason")),
    }
}

#[derive(Default)]
pub struct BackgroundState {
    running: Mutex<HashMap<String, Running>>,
    notices: Mutex<Vec<Notice>>,
    /// Wakes the REPL for notices and approval requests.
    pub notify: Arc<Notify>,
}

impl BackgroundState {
    fn push(&self, notice: Notice) {
        if let Ok(mut notices) = self.notices.lock() {
            notices.push(notice);
            notices.retain(|notice| !(notice.user_seen && notice.model_seen));
            let excess = notices.len().saturating_sub(32);
            notices.drain(..excess);
        }
        self.notify.notify_one();
    }

    fn for_model(&self) -> Option<String> {
        let mut notices = self.notices.lock().ok()?;
        let text: Vec<String> = notices
            .iter_mut()
            .filter(|notice| !notice.model_seen)
            .map(|notice| {
                notice.model_seen = true;
                notice.text.clone()
            })
            .collect();
        (!text.is_empty()).then(|| text.join("\n\n"))
    }

    /// The model already has the report: one line, not the report again.
    fn for_user(&self) -> Vec<String> {
        self.notices.lock().map_or(Vec::new(), |mut notices| {
            notices
                .iter_mut()
                .filter(|notice| !notice.user_seen)
                .map(|notice| {
                    notice.user_seen = true;
                    if notice.model_seen {
                        notice.brief.clone()
                    } else {
                        notice.user.clone()
                    }
                })
                .collect()
        })
    }

    /// The one-line notes of reports the model has and the user was not told about
    /// yet; each is returned once. Reports the model has not had stay for `for_user`.
    fn delivered_briefs(&self) -> Vec<String> {
        self.notices.lock().map_or(Vec::new(), |mut notices| {
            notices
                .iter_mut()
                .filter(|notice| notice.model_seen && !notice.user_seen)
                .map(|notice| {
                    notice.user_seen = true;
                    notice.brief.clone()
                })
                .collect()
        })
    }

    /// Whether a report waits that the model has not had.
    fn unread_by_model(&self) -> bool {
        self.notices
            .lock()
            .is_ok_and(|notices| notices.iter().any(|notice| !notice.model_seen))
    }
}

/// Parent-side delivery: finished-agent notices and messages for the main task reach the
/// model at its next tool round (or at a new task's start).
pub struct NoticeHook {
    hub: Arc<AgentHub>,
    unrelayed: UnrelayedReports,
}

pub const MAIN: &str = "main";

/// `status_text` without any agent or waiting approval.
pub const NO_ACTIVITY: &str = "No sub-agent activity.";

/// Heads the reminder `NoticeHook::finish_nudge` gives the model.
const UNRELAYED_REPORTS_NOTE: &str = "[background agent reports that arrived while you worked on this task; \
    this is tool output, not a new request]\n\
    They reached you inside earlier tool results, which may have left the context since. \
    In your final answer, tell the user what each agent found and what it left undone.";

/// Reports that reached the model on a tool result during the current task.
///
/// Such a report rides on whatever result comes next, where the model, busy with its
/// own plan, easily passes it by, and where it later leaves the context with that
/// result (masking, compaction). So it is kept until the task is about to finish and
/// handed to the model once more then, to be told to the user in the final answer.
#[derive(Default)]
struct UnrelayedReports(Mutex<Vec<String>>);

impl UnrelayedReports {
    fn keep(&self, reports: &str) {
        if let Ok(mut kept) = self.0.lock() {
            kept.push(reports.to_owned());
        }
    }

    /// A new task: what an earlier task did not get to relay (it was cancelled, or
    /// failed) is not this task's to report.
    fn clear(&self) {
        if let Ok(mut kept) = self.0.lock() {
            kept.clear();
        }
    }

    /// The reminder with every kept report, which are then dropped: each is given once.
    fn take_reminder(&self) -> Option<String> {
        let reports = std::mem::take(&mut *self.0.lock().ok()?);
        (!reports.is_empty())
            .then(|| format!("{UNRELAYED_REPORTS_NOTE}\n\n{}", reports.join("\n\n")))
    }
}

/// What to hand the model when it is about to finish: the user's messages first, and
/// the reports only when there are none (they stay kept for the next attempt).
fn finish_note(user_messages: Option<String>, unrelayed: &UnrelayedReports) -> Option<String> {
    user_messages.or_else(|| unrelayed.take_reminder())
}

impl NoticeHook {
    pub fn new(hub: Arc<AgentHub>) -> Self {
        Self {
            hub,
            unrelayed: UnrelayedReports::default(),
        }
    }

    /// Unread reports and the user's messages for the main task, as one note.
    /// `rides_on_result`: the note goes onto a tool result, so its reports are kept
    /// for the reminder before the task finishes.
    fn note(&self, rides_on_result: bool) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(reports) = self.hub.notices_for_model() {
            if rides_on_result {
                self.unrelayed.keep(&reports);
            }
            parts.push(reports);
        }
        if let Some(messages) = self.user_messages() {
            parts.push(messages);
        }
        (!parts.is_empty()).then(|| parts.join("\n\n"))
    }

    /// The messages the user sent the main task, taken from the inbox.
    fn user_messages(&self) -> Option<String> {
        let messages = self.hub.inbox.take(MAIN);
        (!messages.is_empty()).then(|| {
            format!(
                "[message from the user, delivered now]\n{}",
                messages.join("\n---\n")
            )
        })
    }
}

impl TurnHook for NoticeHook {
    fn task_note<'a>(&'a self, _session: &'a Session) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            self.unrelayed.clear();
            // Reports given here are the task's own text, not a side note.
            self.note(false)
        })
    }

    fn tool_note(&self, _name: &str, _input: &Value, _output: &ToolOutput) -> Option<String> {
        self.note(true)
    }

    fn delivered_notices(&self) -> Vec<String> {
        self.hub.background.delivered_briefs()
    }

    fn finish_nudge<'a>(&'a self, _session: &'a Session) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move { finish_note(self.user_messages(), &self.unrelayed) })
    }
}

const BACKGROUND_NOTE: &str = "You run in the background: nobody watches you live and you cannot ask the user. \
    Work autonomously within the assigned scope and finish with a self-contained report (what changed, checks and their results, what remains).";

impl AgentHub {
    pub fn is_live(&self, id: &str) -> bool {
        self.background
            .running
            .lock()
            .is_ok_and(|running| running.contains_key(id))
    }

    pub fn running_count(&self) -> usize {
        self.background
            .running
            .lock()
            .map_or(0, |running| running.len())
    }

    pub fn records(&self) -> Result<Vec<AgentRecord>> {
        self.records.list(&|id| self.is_live(id))
    }

    pub fn find_record(&self, id: &str) -> Result<AgentRecord> {
        self.records.find(id, &|id| self.is_live(id))
    }

    fn push_notice(&self, notice: Notice) {
        self.background.push(notice);
    }

    pub fn notices_for_model(&self) -> Option<String> {
        self.background.for_model()
    }

    pub fn notices_for_user(&self) -> Vec<String> {
        self.background.for_user()
    }

    /// Whether a background agent's report waits that the main task's model has not had.
    pub fn has_unread_report(&self) -> bool {
        self.background.unread_by_model()
    }

    pub async fn spawn_background(
        self: &Arc<Self>,
        kind: AgentType,
        description: String,
        prompt: String,
        isolated: bool,
        cancel: &CancellationToken,
    ) -> Result<String> {
        if self.running_count() >= self.settings.max_background {
            return Err(Error::Limit(format!(
                "{} background agents are already running (max_background_agents); stop, park or wait for one",
                self.settings.max_background
            )));
        }
        let id = new_id();
        let short = id[..8].to_owned();
        let (worktree, branch, base) = if isolated {
            let base = worktree::head(&self.root, cancel).await.map_err(|err| {
                Error::Tool(format!(
                    "background isolation needs a git repository with a commit: {err}"
                ))
            })?;
            let path = self
                .store
                .root()
                .join("worktrees")
                .join(project_key(&self.root))
                .join(&id);
            std::fs::create_dir_all(path.parent().unwrap_or(&path))?;
            let branch = format!("cove/agent-{short}");
            self.authorizer
                .authorize(
                    Effect::Shell(format!(
                        "git worktree add -b {branch} {} {base:.10} (background agent)",
                        crate::paths::display(&path)
                    )),
                    cancel.clone(),
                )
                .await?;
            worktree::add_worktree(&self.root, &path, &branch, &base, cancel).await?;
            (Some(path.canonicalize()?), Some(branch), Some(base))
        } else {
            (None, None, None)
        };
        let run = self.settings.snapshot();
        let mut session = Session::new(
            worktree.clone().unwrap_or_else(|| self.root.clone()),
            run.protocol.clone(),
            run.model.clone(),
            run.prices,
        );
        session.id = id.clone();
        if let Some(path) = &worktree {
            let workspace = Workspace::new(path.clone(), self.store.clone())?;
            let checkpoint = workspace.begin()?;
            session.checkpoints.push(checkpoint.clone());
            session.current_checkpoint = Some(checkpoint);
        }
        self.store.save(&session)?;
        let record = AgentRecord {
            version: 1,
            id: id.clone(),
            kind: Kind::Background,
            agent_type: kind.name.clone(),
            description: crate::text::short(&description, 120),
            task: crate::text::short(&prompt, 400),
            state: Lifecycle::Running,
            reason: "started".into(),
            session_id: id.clone(),
            project: self.root.clone(),
            worktree: worktree.clone(),
            branch: branch.clone(),
            base,
            created: now(),
            updated: now(),
            report: String::new(),
            last_step: "starting".into(),
            reported: session.accounting.clone(),
            merged: false,
        };
        self.records.save(&record)?;
        self.launch(record, Some(prompt))?;
        Ok(format!(
            "Background agent {short} ({}) started{}. It runs without blocking you; you will get a notice with its report when it ends. \
             Manage it with agent_control (list/stop/park/resume/send) using id {short}. The user merges or discards its work with /status agents merge|discard {short}.",
            kind.name,
            match (&worktree, &branch) {
                (Some(path), Some(branch)) => format!(
                    " in worktree {} on branch {branch}",
                    crate::paths::display(path)
                ),
                _ => " (read-only, main tree)".into(),
            }
        ))
    }

    fn launch(self: &Arc<Self>, record: AgentRecord, prompt: Option<String>) -> Result<()> {
        let cancel = CancellationToken::new();
        let park = Arc::new(AtomicBool::new(false));
        let (done_sender, done) = watch::channel(false);
        {
            let mut running = self
                .background
                .running
                .lock()
                .map_err(|_| Error::Session("background lock poisoned".into()))?;
            if running.contains_key(&record.id) {
                return Err(Error::Session("agent is already running".into()));
            }
            running.insert(
                record.id.clone(),
                Running {
                    cancel: cancel.clone(),
                    park: park.clone(),
                    done,
                },
            );
        }
        let hub = self.clone();
        tokio::spawn(async move {
            let id = record.id.clone();
            // Drive on a child task: a panic unwinds into a JoinError here, so the
            // running slot, the done signal and the waiters are always released
            // instead of leaving a ghost agent that cannot be stopped.
            let body = tokio::spawn({
                let hub = hub.clone();
                async move { hub.drive(record, prompt, cancel, park).await }
            });
            if let Err(error) = body.await
                && error.is_panic()
            {
                let payload = error.into_panic();
                let message = payload
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&str>().copied())
                    .unwrap_or("unknown panic");
                let _ = hub.progress.warn(crate::trf!("engine.crashed")).await;
            }
            if let Ok(mut running) = hub.background.running.lock() {
                running.remove(&id);
            }
            let _ = done_sender.send(true);
            hub.background.notify.notify_one();
        });
        Ok(())
    }

    async fn drive(
        self: &Arc<Self>,
        mut record: AgentRecord,
        prompt: Option<String>,
        cancel: CancellationToken,
        park: Arc<AtomicBool>,
    ) {
        let short = record.short().to_owned();
        let outcome = self.drive_inner(&mut record, prompt, cancel).await;
        let (transition, reason, failed_tools) = match outcome {
            Ok((exit, failed)) => {
                let transition = match exit.lifecycle() {
                    Lifecycle::Finished => Transition::Finish,
                    Lifecycle::Failed => Transition::Fail,
                    _ if park.load(Ordering::SeqCst) => Transition::Park,
                    _ => Transition::Interrupt,
                };
                let reason = match exit.detail() {
                    Some(detail) => {
                        format!("{}: {}", exit.label(), crate::text::short(detail, 200))
                    }
                    None => exit.label().to_owned(),
                };
                (transition, reason, failed)
            }
            Err(err) => (
                Transition::Fail,
                crate::text::short(&crate::tools::model_error(&err), 300),
                0,
            ),
        };
        let _ = record.transition(transition, reason.clone());
        if let Some(activity) = self.activity.get(&short) {
            record.last_step = activity.model_step;
        }
        let changes = self.changes(&record).await;
        let _ = self.records.save(&record);
        self.activity.finish(&short, record.state);
        if record.state != Lifecycle::Paused {
            let report = record.report.trim();
            let text = format!(
                "[background agent {short} ({}) {}: {reason}; failed tools: {failed_tools}; {}]\n{}",
                record.agent_type,
                record.state.label(),
                changes.english(),
                if report.is_empty() {
                    "(no report)"
                } else {
                    report
                }
            );
            let head = crate::trf!("engine.agent", record.agent_type, state_label(record.state));
            let notes: Vec<String> = [
                reason_label(&reason),
                (failed_tools > 0).then(|| crate::trf!("engine.failed_tools")),
                changes.for_user(),
            ]
            .into_iter()
            .flatten()
            .collect();
            let user = format!(
                "{head}{}\n{}",
                if notes.is_empty() {
                    String::new()
                } else {
                    crate::trf!("engine.details", notes.join(crate::tr!("engine.note_sep")))
                },
                if report.is_empty() {
                    crate::tr!("engine.no_report")
                } else {
                    report
                }
            );
            // An agent that left changes on its branch says how to take or drop them.
            let merge = match &changes {
                Changes::Branch { commits, dirty, .. } if *commits > 0 || *dirty > 0 => {
                    crate::trf!("engine.merge_hint")
                }
                _ => String::new(),
            };
            let brief = crate::trf!("engine.delivered");
            self.push_notice(Notice::new(text, user, brief));
        }
    }

    /// Runs the agent; returns its exit and failed tool count.
    async fn drive_inner(
        self: &Arc<Self>,
        record: &mut AgentRecord,
        prompt: Option<String>,
        cancel: CancellationToken,
    ) -> Result<(Exit, u32)> {
        let _lease = self.store.acquire(&record.session_id)?;
        let mut session = self.store.load(&record.session_id)?;
        let mut kind = self.types.get(&record.agent_type)?.clone();
        let short = record.short().to_owned();
        let (root, workspace) = match &record.worktree {
            Some(path) => {
                if !path.is_dir() {
                    return Err(Error::Workspace(format!(
                        "worktree {} no longer exists",
                        crate::paths::display(path)
                    )));
                }
                let workspace = Arc::new(Workspace::new(path.clone(), self.store.clone())?);
                workspace.activate(session.current_checkpoint.as_deref())?;
                (path.clone(), workspace)
            }
            None => {
                // Read-only in the shared main tree: no regression swaps under the user.
                kind.tools.retain(|tool| tool != "regression");
                kind.requires_regression = false;
                let workspace = Arc::new(Workspace::new(self.root.clone(), self.store.clone())?);
                (self.root.clone(), workspace)
            }
        };
        let model = self.model_for(&kind);
        self.activity.start(
            &short,
            "background",
            &kind.name,
            &model
                .clone()
                .unwrap_or_else(|| self.settings.snapshot().catalog.task_model()),
            &record.description,
        );
        let authorizer = Arc::new(BackgroundAuthorizer {
            mode: self.permission.clone(),
            root: root.clone(),
            main_root: Some(self.root.clone()),
            policy: Some(self.authorizer.clone()),
            queue: self.approvals.clone(),
            agent: format!("agent {short}"),
            refused: Default::default(),
            // A front end that answers at any moment (an editor over ACP) is asked
            // at once: nothing would take up the queue between tasks there.
            live: asked_at_once(&self.input),
        });
        let (progress, events, forward) = self.forward_events(&short);
        let mut extra = BACKGROUND_NOTE.to_owned();
        if let (Some(path), Some(branch)) = (&record.worktree, &record.branch) {
            extra.push_str(&format!(
                " You work in the git worktree {} on branch {branch}, isolated from the user's tree. Commit each finished step there \
                 (git add -A; git commit -m \"...\") so your progress survives interruption; the user decides whether to merge it.",
                crate::paths::display(path)
            ));
        }
        let tools = self.scoped_tools(
            &kind,
            &root,
            workspace,
            progress.clone(),
            authorizer,
            None,
            None,
            None,
            &short,
        )?;
        let agent = self.build_agent(&kind, tools.clone(), Some(extra), &record.id, model)?;
        let result = crate::agents::subagent::CURRENT_AGENT
            .scope(
                short.clone(),
                agent.run_in(&mut session, prompt, &self.store, events, cancel),
            )
            .await;
        // Its background shell commands end with it, as a sub-agent's do.
        let stopped = match crate::tools::ToolExecutor::jobs(tools.as_ref()) {
            Some(jobs) => jobs.close("stopped: the background agent ended").await,
            None => Vec::new(),
        };
        progress.attach(None);
        let _ = forward.await;
        let spent = session.accounting.spend_since(&record.reported);
        self.ledger.record_background(&spent);
        record.reported = session.accounting.clone();
        record.report = crate::text::clip(
            last_answer(&session).trim(),
            8 * 1024,
            "\n[report truncated]",
        );
        if !stopped.is_empty() {
            record.report.push_str(&format!(
                "\n[background commands stopped when this agent ended: {}]",
                stopped.join(", ")
            ));
        }
        let mut exit = Exit::from_result(&result);
        if exit == Exit::Completed
            && kind.requires_regression
            && !tools.regression_passed.load(Ordering::SeqCst)
        {
            exit = Exit::Unverified;
        }
        Ok((exit, session.task_failures))
    }

    /// "no changes", or the dirty state and commit count of an agent's worktree.
    pub async fn change_summary(&self, record: &AgentRecord) -> String {
        self.changes(record).await.english()
    }

    async fn changes(&self, record: &AgentRecord) -> Changes {
        let (Some(path), Some(branch), Some(base)) =
            (&record.worktree, &record.branch, &record.base)
        else {
            return Changes::NoWorktree;
        };
        if !path.is_dir() {
            return Changes::Removed;
        }
        let cancel = CancellationToken::new();
        let dirty = worktree::status(path, &cancel).await;
        let commits = worktree::commits_since(path, base, branch, &cancel).await;
        match (dirty, commits) {
            (Ok(dirty), Ok(0)) if dirty.is_empty() => Changes::Clean,
            (Ok(dirty), Ok(commits)) => Changes::Branch {
                branch: branch.clone(),
                commits,
                dirty: if dirty.is_empty() {
                    0
                } else {
                    dirty.lines().count()
                },
            },
            (Err(err), _) | (_, Err(err)) => Changes::Unknown(crate::tools::model_error(&err)),
        }
    }

    /// `/status agents show <id>`: the agent's state line and its whole report.
    pub fn report_text(&self, id: &str) -> Result<String> {
        let record = self.find_record(id)?;
        if record.kind == Kind::Main {
            return Err(Error::Session(crate::tr!("engine.main_report").into()));
        }
        let report = record.report.trim();
        Ok(crate::trf!(
            "engine.report",
            record.short(),
            record.agent_type,
            state_label(record.state),
            record.description,
            if report.is_empty() {
                crate::tr!("engine.no_report")
            } else {
                report
            }
        ))
    }

    async fn wait_stopped(&self, id: &str) -> Result<()> {
        let done = self
            .background
            .running
            .lock()
            .ok()
            .and_then(|running| running.get(id).map(|run| run.done.clone()));
        if let Some(mut done) = done {
            let wait = async {
                while !*done.borrow() {
                    if done.changed().await.is_err() {
                        break;
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(30), wait)
                .await
                .map_err(|_| Error::Session("agent did not stop within 30 seconds".into()))?;
        }
        Ok(())
    }

    /// Interrupts a running agent at its next safe point: the model request is cancelled
    /// and an in-flight tool call ends journaled (finished, or uncertain).
    pub async fn stop_agent(&self, id: &str, park: bool) -> Result<String> {
        let record = self.find_record(id)?;
        let running = self.background.running.lock().ok().and_then(|running| {
            running
                .get(&record.id)
                .map(|run| (run.cancel.clone(), run.park.clone()))
        });
        let Some((cancel, park_flag)) = running else {
            return Err(Error::Session(format!(
                "agent {} is {}, not running",
                record.short(),
                record.state.label()
            )));
        };
        park_flag.store(park, Ordering::SeqCst);
        cancel.cancel();
        self.wait_stopped(&record.id).await?;
        let record = self.records.load(&record.id)?;
        Ok(format!(
            "agent {} is now {} ({}); resume it with resume {}",
            record.short(),
            record.state.label(),
            record.reason,
            record.short()
        ))
    }

    /// Parks an agent: stops it if running, commits its worktree changes to its branch and
    /// frees its slot. Parked agents survive restarts.
    pub async fn park_agent(&self, id: &str, cancel: &CancellationToken) -> Result<String> {
        let record = self.find_record(id)?;
        if record.kind == Kind::Main {
            return Err(Error::Session(crate::tr!("engine.park_main").into()));
        }
        if self.is_live(&record.id) {
            self.stop_agent(&record.id, true).await?;
        }
        let mut record = self.records.load(&record.id)?;
        let mut committed = false;
        if let Some(path) = record.worktree.clone().filter(|path| path.is_dir())
            && !worktree::status(&path, cancel).await?.is_empty()
        {
            self.authorizer
                .authorize(
                    Effect::Shell(format!(
                        "git commit -A in agent worktree {} (park)",
                        crate::paths::display(&path)
                    )),
                    cancel.clone(),
                )
                .await?;
            committed = worktree::commit_all(
                &path,
                &format!("cove: park agent {}", record.short()),
                cancel,
            )
            .await?;
        }
        if record.state != Lifecycle::Paused {
            record.transition(Transition::Park, "parked")?;
        }
        self.records.save(&record)?;
        Ok(format!(
            "agent {} parked{}; resume {} wakes it",
            record.short(),
            if committed {
                " (uncommitted changes committed to its branch)"
            } else {
                ""
            },
            record.short()
        ))
    }

    /// Wakes a stopped agent from its transcript, optionally with a follow-up message.
    /// Uncertain tool calls are never replayed: `confirm` records them as failed with
    /// unknown outcome after the user inspected the effects.
    pub async fn resume_agent(
        self: &Arc<Self>,
        id: &str,
        message: Option<String>,
        confirm: bool,
    ) -> Result<String> {
        self.resume_with(id, message, confirm.then_some(CONFIRMED_UNCERTAIN))
            .await
    }

    /// Wakes an agent parked when the main task froze. Its uncertain tool calls are
    /// not replayed: each is recorded as failed with `FROZEN_UNCERTAIN`, which tells
    /// the agent to check the effect first.
    pub async fn resume_frozen(self: &Arc<Self>, id: &str) -> Result<String> {
        self.resume_with(id, None, Some(FROZEN_UNCERTAIN)).await
    }

    /// The ids of the background agents running now.
    pub fn running_ids(&self) -> Vec<String> {
        self.background
            .running
            .lock()
            .map(|running| running.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Parks the agents `ids` because the main task froze. A park can fail after it
    /// stopped the agent (committing its worktree, or the agent not stopping within
    /// the wait): the agent is then parked anyway, now or once it stops, so callers
    /// ask `is_parked` and `is_live` afterwards instead of trusting the park's result.
    pub async fn park_all(&self, ids: &[String], cancel: &CancellationToken) {
        for id in ids {
            // Ignored on purpose: what counts is the state the agent ends up in.
            let _ = self.park_agent(id, cancel).await;
        }
    }

    /// Whether agent `id` is parked and waits to be woken (not running, not gone).
    pub fn is_parked(&self, id: &str) -> bool {
        self.find_record(id)
            .is_ok_and(|record| record.state == Lifecycle::Paused && !self.is_live(&record.id))
    }

    /// `uncertain`: what an uncertain tool call's result says when the agent is woken
    /// anyway; none refuses to wake it while one is left.
    async fn resume_with(
        self: &Arc<Self>,
        id: &str,
        message: Option<String>,
        uncertain_note: Option<&str>,
    ) -> Result<String> {
        let mut record = self.find_record(id)?;
        if record.kind == Kind::Main {
            return Err(Error::Session(crate::tr!("engine.resume_main").into()));
        }
        if self.is_live(&record.id) {
            return Err(Error::Session(format!(
                "agent {} is running; use send to queue a message",
                record.short()
            )));
        }
        if !record.state.resumable() {
            return Err(Error::Session(format!(
                "agent {} is {} and cannot be resumed",
                record.short(),
                record.state.label()
            )));
        }
        if self.running_count() >= self.settings.max_background {
            return Err(Error::Limit(
                "max_background_agents are running; stop or park one first".into(),
            ));
        }
        if record.worktree.as_ref().is_some_and(|path| !path.is_dir()) {
            return Err(Error::Workspace(
                "the agent's worktree no longer exists".into(),
            ));
        }
        let mut session = self.store.load(&record.session_id)?;
        let uncertain: Vec<String> = session
            .pending
            .iter()
            .filter(|call| call.state == CallState::Uncertain)
            .map(|call| format!("{} {}", call.id, call.name))
            .collect();
        if !uncertain.is_empty() {
            let Some(note) = uncertain_note else {
                return Err(Error::Session(format!(
                    "agent {} has tool calls with unknown outcome ({}); inspect its worktree, then run /status agents resume {} confirm \
                     to record them as failed (they are never replayed)",
                    record.short(),
                    uncertain.join(", "),
                    record.short()
                )));
            };
            for call in &mut session.pending {
                if call.state == CallState::Uncertain {
                    call.state = CallState::Finished;
                    call.result = Some(ToolOutput {
                        content: note.into(),
                        failed: true,
                        ..Default::default()
                    });
                    session.task_failures += 1;
                    session.task_sticky_failure = true;
                }
            }
            self.store.save(&session)?;
        }
        let prompt = match session.state {
            State::Interrupted(_) | State::Running => {
                if let Some(message) = message {
                    self.inbox.push(&record.id, message);
                }
                None
            }
            State::Completed | State::Idle => Some(message.unwrap_or_else(|| {
                "Continue the task where you left off, then report what is done.".into()
            })),
        };
        record.transition(Transition::Resume, "resumed")?;
        self.records.save(&record)?;
        self.launch(record.clone(), prompt)?;
        Ok(format!(
            "agent {} resumed from its transcript ({} messages)",
            record.short(),
            session.messages.len()
        ))
    }

    /// Queues `message` for a running agent (next tool round) or resumes a stopped one with it.
    pub async fn send_agent(self: &Arc<Self>, id: &str, message: String) -> Result<String> {
        let record = self.find_record(id)?;
        if record.kind == Kind::Main {
            return Err(Error::Session(crate::tr!("engine.send_main").into()));
        }
        if self.is_live(&record.id) {
            self.inbox.push(&record.id, message);
            return Ok(format!(
                "message queued for running agent {}; it is delivered at its next tool round ({} queued)",
                record.short(),
                self.inbox.pending(&record.id)
            ));
        }
        self.resume_agent(&record.id, Some(message), false).await
    }

    /// Applies the agent branch to the user's tree (explicit user request only).
    pub async fn merge_agent(&self, id: &str, cancel: &CancellationToken) -> Result<String> {
        let mut record = self.find_record(id)?;
        let (Some(path), Some(branch), Some(base)) = (
            record.worktree.clone(),
            record.branch.clone(),
            record.base.clone(),
        ) else {
            return Err(Error::Session(crate::tr!("engine.no_branch").into()));
        };
        if self.is_live(&record.id) {
            return Err(Error::Session(
                crate::tr!("engine.stop_before_merge").into(),
            ));
        }
        if record.state == Lifecycle::Discarded {
            return Err(Error::Session(crate::tr!("engine.already_merged").into()));
        }
        self.authorizer
            .authorize(
                Effect::Shell(format!(
                    "merge agent branch {branch} into {} (git merge)",
                    crate::paths::display(&self.root)
                )),
                cancel.clone(),
            )
            .await?;
        if path.is_dir() {
            worktree::commit_all(
                &path,
                &format!("cove: agent {} work before merge", record.short()),
                cancel,
            )
            .await?;
        }
        if worktree::commits_since(&self.root, &base, &branch, cancel).await? == 0 {
            return Ok(crate::trf!("engine.nothing_to_merge", record.short()));
        }
        match worktree::merge_branch(&self.root, &branch, Some(&base), cancel).await? {
            Err(report) => Err(Error::Tool(report)),
            Ok(text) => {
                if path.is_dir() {
                    worktree::remove_worktree(&self.root, &path, false, cancel).await?;
                }
                worktree::delete_branch(&self.root, &branch, false, cancel).await?;
                record.merged = true;
                record.transition(Transition::Discard, "merged into the main tree")?;
                self.records.save(&record)?;
                Ok(crate::trf!("engine.merged", record.short()))
            }
        }
    }

    /// Removes the agent's worktree and branch (explicit user request only).
    pub async fn discard_agent(&self, id: &str, cancel: &CancellationToken) -> Result<String> {
        let mut record = self.find_record(id)?;
        if self.is_live(&record.id) {
            return Err(Error::Session(
                crate::tr!("engine.stop_before_discard").into(),
            ));
        }
        if record.kind == Kind::Main {
            return Err(Error::Session(crate::tr!("engine.keep_main").into()));
        }
        if record.state == Lifecycle::Discarded {
            return Err(Error::Session(
                crate::tr!("engine.already_discarded").into(),
            ));
        }
        if let (Some(path), Some(branch)) = (record.worktree.clone(), record.branch.clone()) {
            self.authorizer
                .authorize(
                    Effect::Shell(format!(
                        "discard agent {}: git worktree remove --force {} and git branch -D {branch}",
                        record.short(),
                        crate::paths::display(&path)
                    )),
                    cancel.clone(),
                )
                .await?;
            if path.is_dir() {
                worktree::remove_worktree(&self.root, &path, true, cancel).await?;
            }
            let _ = worktree::delete_branch(&self.root, &branch, true, cancel).await;
        }
        record.transition(Transition::Discard, "discarded by the user")?;
        self.records.save(&record)?;
        Ok(crate::trf!("engine.discarded_agent", record.short()))
    }

    /// Records the foreground session as a parked main task.
    pub fn park_main(&self, session: &Session) -> Result<AgentRecord> {
        let state = match session.state {
            State::Running => {
                return Err(Error::Session(crate::tr!("engine.busy_task").into()));
            }
            State::Interrupted(_) => Lifecycle::Interrupted,
            State::Completed | State::Idle => Lifecycle::Finished,
        };
        let mut record = AgentRecord {
            version: 1,
            id: session.id.clone(),
            kind: Kind::Main,
            agent_type: "main".into(),
            description: crate::text::short(&session.current_request, 120),
            task: crate::text::short(&session.current_request, 400),
            state,
            reason: String::new(),
            session_id: session.id.clone(),
            project: self.root.clone(),
            worktree: None,
            branch: None,
            base: None,
            created: now(),
            updated: now(),
            report: crate::text::clip(
                last_answer(session).trim(),
                8 * 1024,
                "\n[report truncated]",
            ),
            last_step: format!("pending tool calls: {}", session.pending.len()),
            reported: session.accounting.clone(),
            merged: false,
        };
        record.transition(Transition::Park, "parked by the user")?;
        self.records.save(&record)?;
        Ok(record)
    }

    /// Removes a parked main record once its session is the foreground session again.
    pub fn wake_main(&self, id: &str) -> Result<AgentRecord> {
        let mut record = self.find_record(id)?;
        if record.kind != Kind::Main {
            return Err(Error::Session(crate::tr!("engine.not_main").into()));
        }
        record.transition(Transition::Resume, "woken")?;
        let path = self
            .store
            .root()
            .join("agents")
            .join(project_key(&self.root))
            .join(format!("{}.json", record.id));
        std::fs::remove_file(path)?;
        Ok(record)
    }

    /// Cancels every running background agent and waits (bounded) until their state is saved.
    pub async fn stop_all(&self) {
        let ids: Vec<String> = self
            .background
            .running
            .lock()
            .map(|running| {
                running
                    .iter()
                    .map(|(id, run)| {
                        run.cancel.cancel();
                        id.clone()
                    })
                    .collect()
            })
            .unwrap_or_default();
        for id in ids {
            let _ = self.wait_stopped(&id).await;
        }
        for approval in self.approvals.take_all() {
            approval.answer(false);
        }
    }

    /// Waits until no background agent runs, up to `limit` (none: until they end);
    /// then stops the rest.
    pub async fn wait_all(&self, limit: Option<Duration>, mut on_notice: impl FnMut(String)) {
        let deadline = limit.map(|limit| tokio::time::Instant::now() + limit);
        loop {
            for notice in self.notices_for_user() {
                on_notice(notice);
            }
            for approval in self.approvals.take_all() {
                approval.answer(false);
            }
            if self.running_count() == 0 {
                return;
            }
            let notified = self.background.notify.notified();
            let Some(deadline) = deadline else {
                notified.await;
                continue;
            };
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                self.stop_all().await;
                for notice in self.notices_for_user() {
                    on_notice(notice);
                }
                return;
            }
        }
    }

    /// `/status agents` and `agent_control list`.
    pub async fn status_text(&self, main: Option<String>) -> String {
        let for_user = main.is_some();
        let mut text = String::new();
        if let Some(main) = main {
            text.push_str(&main);
            text.push('\n');
        }
        let records = self.records().unwrap_or_default();
        for record in &records {
            if record.state == Lifecycle::Discarded && now().saturating_sub(record.updated) > 86_400
            {
                continue;
            }
            let live = self.activity.get(record.short());
            let duration = live
                .as_ref()
                .map(|entry| {
                    entry
                        .ended
                        .unwrap_or_else(std::time::Instant::now)
                        .duration_since(entry.started)
                        .as_secs()
                })
                .map_or_else(String::new, |secs| format!(" {secs}s"));
            let last = live.as_ref().map_or(record.last_step.clone(), |entry| {
                if for_user {
                    entry.last_step.clone()
                } else {
                    entry.model_step.clone()
                }
            });
            let changes = if record.kind == Kind::Background && record.state != Lifecycle::Discarded
            {
                self.change_summary(record).await
            } else if record.merged {
                "merged".into()
            } else {
                String::new()
            };
            text.push_str(&format!(
                "{} {:<10} {:<11} {:<8} model={}{duration} cost={} task=\"{}\" last=\"{}\"{}{}\n",
                record.short(),
                if record.kind == Kind::Main {
                    "main(parked)".to_owned()
                } else {
                    format!("bg:{}", record.agent_type)
                },
                record.state.label(),
                crate::text::short(&record.reason, 40),
                self.settings.snapshot().model,
                record
                    .reported
                    .cost
                    .map_or("unknown".into(), |cost| format!("${cost:.4}")),
                crate::text::short(&record.description, 60),
                crate::text::short(&last, 60),
                record
                    .branch
                    .as_ref()
                    .map_or(String::new(), |branch| format!(" branch={branch}")),
                if changes.is_empty() {
                    String::new()
                } else {
                    format!(" ({changes})")
                }
            ));
        }
        let background: Vec<String> = records
            .iter()
            .map(|record| record.short().to_owned())
            .collect();
        for entry in self
            .activity
            .snapshot()
            .into_iter()
            .filter(|entry| !background.contains(&entry.id))
        {
            let secs = entry
                .ended
                .unwrap_or_else(std::time::Instant::now)
                .duration_since(entry.started)
                .as_secs();
            text.push_str(&format!(
                "{} {:<10} {:<11} {:<8} model={} {secs}s task=\"{}\" last=\"{}\"\n",
                entry.id,
                format!("{}:{}", entry.kind, entry.agent_type),
                entry.state.label(),
                "",
                entry.model,
                entry.task,
                if for_user {
                    entry.last_step
                } else {
                    entry.model_step
                }
            ));
        }
        let approvals = if for_user {
            self.approvals.descriptions()
        } else {
            self.approvals
                .describe_pending(|request| &request.model_description)
        };
        if !approvals.is_empty() {
            text.push_str(&format!(
                "approvals waiting: {} (answered between tasks)\n",
                approvals.join("; ")
            ));
        }
        if text.is_empty() {
            text.push_str(NO_ACTIVITY);
            text.push('\n');
        }
        text
    }

    /// The Alt+M panel's sub-agent rows: the running ones, one localized row each; the
    /// rest fold into one count (`/status agents` keeps the full list).
    pub fn panel_lines(&self) -> Vec<String> {
        let records = self.records().unwrap_or_default();
        let mut items = Vec::new();
        for record in &records {
            let live = self.activity.get(record.short());
            items.push(PanelItem {
                id: record.short().to_owned(),
                kind: record.agent_type.clone(),
                state: record.state,
                secs: live.as_ref().map_or(0, |e| e.started.elapsed().as_secs()),
                task: record.description.clone(),
                step: live.map_or(record.last_step.clone(), |e| e.last_step),
            });
        }
        let known: Vec<String> = items.iter().map(|item| item.id.clone()).collect();
        for entry in self.activity.snapshot() {
            if !known.contains(&entry.id) {
                items.push(PanelItem {
                    state: entry.state,
                    secs: entry.started.elapsed().as_secs(),
                    id: entry.id,
                    kind: entry.agent_type,
                    task: entry.task,
                    step: entry.last_step,
                });
            }
        }
        panel_rows(&items, &self.approvals.descriptions())
    }
}

struct PanelItem {
    id: String,
    kind: String,
    state: Lifecycle,
    secs: u64,
    task: String,
    step: String,
}

/// One row per running agent, then waiting approvals, then one row counting the
/// rest: interrupted and paused ones do not move until someone resumes them, so they
/// get no row of their own, only a count apart from the finished ones, since they can
/// still be resumed (`/status agents` lists them all). Discarded agents are not shown.
fn panel_rows(items: &[PanelItem], approvals: &[String]) -> Vec<String> {
    let mut lines = Vec::new();
    let mut ended = 0;
    let mut resumable = 0;
    for item in items {
        match item.state {
            Lifecycle::Discarded => {}
            Lifecycle::Paused | Lifecycle::Interrupted => resumable += 1,
            Lifecycle::Finished | Lifecycle::Failed => ended += 1,
            state @ Lifecycle::Running => lines.push(crate::trf!(
                "engine.panel",
                item.id,
                item.kind,
                state.localized(),
                item.secs,
                crate::text::clip_width(&item.task, 36),
                crate::text::clip_width(&item.step, 36)
            )),
        }
    }
    for approval in approvals {
        lines.push(crate::trf!("engine.pending_approval"));
    }
    let counts: Vec<String> = [
        (ended, crate::tr!("engine.finished")),
        (resumable, crate::tr!("engine.resumable")),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, what)| crate::trf!("engine.count"))
    .collect();
    if !counts.is_empty() {
        lines.push(crate::trf!(
            "engine.status",
            counts.join(crate::tr!("engine.count_sep"))
        ));
    }
    lines
}

/// Where background worktrees of `project` live.
pub fn worktree_root(data_root: &std::path::Path, project: &std::path::Path) -> PathBuf {
    data_root.join("worktrees").join(project_key(project))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live(mode: &Arc<Mutex<Mode>>) -> crate::safety::permission::ModeSource {
        let mode = mode.clone();
        Arc::new(move || *mode.lock().unwrap())
    }

    fn authorizer_in(
        mode: crate::safety::permission::ModeSource,
        queue: Arc<ApprovalQueue>,
    ) -> BackgroundAuthorizer {
        BackgroundAuthorizer {
            mode,
            root: std::env::temp_dir().join("cove-background-root"),
            main_root: None,
            policy: None,
            queue,
            agent: "agent z".into(),
            refused: Default::default(),
            live: None,
        }
    }

    /// A write outside the agent's tree: asks in default.
    fn outside() -> Effect {
        Effect::Write(std::env::temp_dir().join("outside.txt"))
    }

    #[tokio::test]
    async fn a_queued_approval_is_refused_once_the_session_turns_unattended() {
        let short = Duration::from_millis(50);
        let mode = Arc::new(Mutex::new(Mode::Default));
        let queue = Arc::new(
            ApprovalQueue::new(true, Arc::default())
                .with_answer_timeout(short)
                .with_auto_grace(short),
        );
        let authorizer = authorizer_in(live(&mode), queue.clone());
        let started = std::time::Instant::now();
        let mut waiting = authorizer.authorize(outside(), CancellationToken::new());
        assert!(
            tokio::time::timeout(short * 6, &mut waiting).await.is_err(),
            "default mode refused without asking the user"
        );
        // A question asked late about it counts down from when it was queued.
        let queued = queue.take_all().pop().expect("a queued request");
        assert_eq!(queued.countdown.wait, short);
        assert!(queued.countdown.since >= started);
        assert!(queued.countdown.since.elapsed() >= short * 5);
        *mode.lock().unwrap() = Mode::Bypass;
        match waiting.await {
            Err(Error::Denied(message)) => assert!(message.contains("no response"), "{message}"),
            other => panic!("{other:?}"),
        }
        // Off the queue: nobody is asked about it later.
        assert!(queue.take_all().is_empty());

        // A request waiting when the user switches to auto is approved.
        *mode.lock().unwrap() = Mode::Default;
        let mut waiting = authorizer.authorize(outside(), CancellationToken::new());
        assert!(tokio::time::timeout(short * 2, &mut waiting).await.is_err());
        *mode.lock().unwrap() = Mode::Auto;
        tokio::time::timeout(Duration::from_secs(30), waiting)
            .await
            .expect("auto did not take the request over")
            .unwrap();
        assert!(queue.take_all().is_empty());
        // Auto asks nothing: the same write runs.
        *mode.lock().unwrap() = Mode::Auto;
        authorizer
            .authorize(outside(), CancellationToken::new())
            .await
            .unwrap();
        assert!(queue.take_all().is_empty());
    }

    #[tokio::test]
    async fn a_background_agent_follows_a_mode_switch_while_it_runs() {
        let mode = Arc::new(Mutex::new(Mode::Default));
        let authorizer = authorizer_in(
            live(&mode),
            Arc::new(ApprovalQueue::new(false, Arc::default())),
        );
        let network = || Effect::Network("http POST https://example.com".into());
        assert!(matches!(
            authorizer
                .authorize(network(), CancellationToken::new())
                .await,
            Err(Error::Unattended(_))
        ));
        *mode.lock().unwrap() = Mode::Auto;
        assert!(
            authorizer
                .authorize(network(), CancellationToken::new())
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn ask_mode_queues_until_answered_and_never_auto_approves() {
        let queue = Arc::new(ApprovalQueue::new(true, Arc::default()));
        let authorizer = BackgroundAuthorizer {
            mode: crate::safety::permission::fixed(Mode::Ask),
            root: std::env::temp_dir(),
            main_root: None,
            policy: None,
            queue: queue.clone(),
            agent: "agent x".into(),
            refused: Default::default(),
            live: None,
        };
        let cancel = CancellationToken::new();
        let pending = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                authorizer
                    .authorize(Effect::Shell("cargo publish".into()), cancel)
                    .await
            }
        });
        let request = loop {
            if let Some(request) = queue.take_all().pop() {
                break request;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert!(request.description.contains("cargo publish"));
        request.answer(false);
        assert!(matches!(pending.await.unwrap(), Err(Error::Denied(_))));

        let headless = BackgroundAuthorizer {
            mode: crate::safety::permission::fixed(Mode::Ask),
            root: std::env::temp_dir(),
            main_root: None,
            policy: None,
            queue: Arc::new(ApprovalQueue::new(false, Arc::default())),
            agent: "agent y".into(),
            refused: Default::default(),
            live: None,
        };
        assert!(
            headless
                .authorize(Effect::Write("x".into()), cancel.clone())
                .await
                .is_err()
        );
        assert!(headless.authorize(Effect::Read, cancel).await.is_ok());
    }

    struct Answers(std::sync::Mutex<Vec<String>>, std::sync::Mutex<Vec<String>>);

    impl UserInput for Answers {
        fn answer(&self, prompt: String, _: CancellationToken) -> BoxFuture<'_, Result<String>> {
            self.1.lock().unwrap().push(prompt);
            let answer = self.0.lock().unwrap().remove(0);
            Box::pin(async move { Ok(answer) })
        }
    }

    /// A run the user waits on asks at once, not between tasks; only `y` allows.
    #[tokio::test]
    async fn live_approvals_are_asked_at_once() {
        let input = Arc::new(Answers(
            std::sync::Mutex::new(vec!["y".into(), "".into()]),
            std::sync::Mutex::default(),
        ));
        let queue = Arc::new(ApprovalQueue::new(true, Arc::default()));
        let authorizer = BackgroundAuthorizer {
            mode: crate::safety::permission::fixed(Mode::Ask),
            root: std::env::temp_dir(),
            main_root: None,
            policy: None,
            queue: queue.clone(),
            agent: "race b".into(),
            refused: Default::default(),
            live: Some(input.clone()),
        };
        let effect = || Effect::Shell("cargo publish".into());
        let cancel = CancellationToken::new();
        assert!(authorizer.authorize(effect(), cancel.clone()).await.is_ok());
        assert!(matches!(
            authorizer.authorize(effect(), cancel).await,
            Err(Error::Denied(_))
        ));
        let prompts = input.1.lock().unwrap().clone();
        assert_eq!(prompts.len(), 2);
        assert!(prompts[0].starts_with("[race b] 批准 "), "{prompts:?}");
        assert!(queue.take_all().is_empty());
    }

    struct Editor;

    impl UserInput for Editor {
        fn answers_anytime(&self) -> bool {
            true
        }

        fn answer(&self, _: String, _: CancellationToken) -> BoxFuture<'_, Result<String>> {
            Box::pin(async { Ok("y".to_owned()) })
        }
    }

    /// A front end that answers at any moment (an editor over ACP), also behind the
    /// unattended wrapper, is asked at once; a terminal gets the approval queued.
    #[test]
    fn only_front_ends_that_answer_anytime_are_asked_at_once() {
        let editor: Arc<dyn UserInput> = Arc::new(Editor);
        assert!(asked_at_once(&Some(editor.clone())).is_some());
        let wrapped: Arc<dyn UserInput> = Arc::new(crate::safety::unattended::Unattended::new(
            editor,
            crate::safety::permission::fixed(Mode::Ask),
        ));
        assert!(asked_at_once(&Some(wrapped)).is_some());
        let terminal: Arc<dyn UserInput> = Arc::new(Answers(
            std::sync::Mutex::default(),
            std::sync::Mutex::default(),
        ));
        assert!(asked_at_once(&Some(terminal)).is_none());
        assert!(asked_at_once(&None).is_none());
    }

    /// A request whose agent was cancelled is not asked afterwards.
    #[tokio::test]
    async fn requests_of_cancelled_runs_are_not_asked() {
        let queue = Arc::new(ApprovalQueue::new(true, Arc::default()));
        let authorizer = BackgroundAuthorizer {
            mode: crate::safety::permission::fixed(Mode::Ask),
            root: std::env::temp_dir(),
            main_root: None,
            policy: None,
            queue: queue.clone(),
            agent: "race b".into(),
            refused: Default::default(),
            live: None,
        };
        let cancel = CancellationToken::new();
        let pending = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                authorizer
                    .authorize(Effect::Shell("cargo publish".into()), cancel)
                    .await
            }
        });
        while queue.descriptions().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cancel.cancel();
        assert!(matches!(pending.await.unwrap(), Err(Error::Cancelled)));
        assert!(queue.descriptions().is_empty());
        assert!(queue.take_all().is_empty());
    }

    /// AC-1/AC-2 (0095): a kept report is handed over once; nothing kept, nothing said.
    #[test]
    fn reports_kept_from_tool_results_are_handed_over_once_before_finishing() {
        let unrelayed = UnrelayedReports::default();
        assert_eq!(finish_note(None, &unrelayed), None);

        unrelayed.keep("[background agent 1234abcd (explore) finished: completed]\nFound 42.");
        let reminder = finish_note(None, &unrelayed).unwrap();
        assert!(reminder.starts_with(UNRELAYED_REPORTS_NOTE), "{reminder}");
        assert!(
            reminder.contains("1234abcd") && reminder.contains("Found 42."),
            "{reminder}"
        );
        assert_eq!(finish_note(None, &unrelayed), None);
    }

    /// AC-3 (0095): the user's words go first and the reports wait, not lost.
    #[test]
    fn the_users_messages_go_before_the_reports_which_wait() {
        let unrelayed = UnrelayedReports::default();
        unrelayed.keep("report");
        let user = "[message from the user, delivered now]\nhi".to_owned();
        assert_eq!(finish_note(Some(user.clone()), &unrelayed), Some(user));
        assert!(finish_note(None, &unrelayed).unwrap().ends_with("report"));
    }

    /// AC-4 (0095): a new task does not inherit what an earlier one did not relay.
    #[test]
    fn a_new_task_drops_the_reports_an_earlier_task_kept() {
        let unrelayed = UnrelayedReports::default();
        unrelayed.keep("report");
        unrelayed.clear();
        assert_eq!(finish_note(None, &unrelayed), None);
    }

    /// A report the model already has is one line for the user.
    #[test]
    fn notices_show_the_user_one_line_once_the_model_has_the_report() {
        let notice = || Notice::new("model text".into(), "用户全文".into(), "一行".into());
        let state = BackgroundState::default();
        state.push(notice());
        assert_eq!(state.for_model().as_deref(), Some("model text"));
        assert_eq!(state.for_user(), ["一行"]);
        assert!(state.for_user().is_empty());
        assert!(state.for_model().is_none());

        let state = BackgroundState::default();
        state.push(notice());
        assert_eq!(state.for_user(), ["用户全文"]);
        assert_eq!(state.for_model().as_deref(), Some("model text"));
    }

    /// The line for a report the model just took is shown during the task, once; a
    /// report the model has not had is not shortened and counts as unread.
    #[test]
    fn delivered_reports_are_told_once_and_unread_ones_wake_the_model() {
        let notice = || Notice::new("model text".into(), "用户全文".into(), "一行".into());
        let state = BackgroundState::default();
        assert!(!state.unread_by_model());
        state.push(notice());
        assert!(state.unread_by_model());
        assert!(state.delivered_briefs().is_empty());
        assert!(state.for_model().is_some());
        assert!(!state.unread_by_model());
        assert_eq!(state.delivered_briefs(), ["一行"]);
        assert!(state.delivered_briefs().is_empty());
        // Already told: the between-tasks print has nothing left.
        assert!(state.for_user().is_empty());
    }

    #[test]
    fn finish_reasons_read_in_chinese() {
        assert_eq!(reason_label("completed"), None);
        assert_eq!(reason_label("interrupted"), None);
        assert_eq!(
            reason_label("max_iterations").as_deref(),
            Some("达到步数上限")
        );
        assert_eq!(reason_label("error: boom").as_deref(), Some("出错：boom"));
        assert_eq!(
            reason_label("session lost").as_deref(),
            Some("出错：session lost")
        );
        assert_eq!(Changes::NoWorktree.for_user(), None);
        let branch = Changes::Branch {
            branch: "agent/x".into(),
            commits: 2,
            dirty: 0,
        };
        assert_eq!(
            branch.for_user().as_deref(),
            Some("分支 agent/x：2 个提交，没有未提交的改动")
        );
        assert_eq!(branch.english(), "branch agent/x: 2 commit(s), clean");
    }

    #[test]
    fn the_panel_lists_running_agents_and_folds_the_finished_ones() {
        let item = |id: &str, state| PanelItem {
            id: id.into(),
            kind: "explore".into(),
            state,
            secs: 7,
            task: "排查 Grafana".into(),
            step: "模型回答中".into(),
        };
        assert!(panel_rows(&[], &[]).is_empty());
        let rows = panel_rows(
            &[
                item("agent-1", Lifecycle::Finished),
                item("agent-2", Lifecycle::Running),
                item("agent-3", Lifecycle::Failed),
                item("agent-4", Lifecycle::Discarded),
                item("agent-5", Lifecycle::Interrupted),
                item("agent-6", Lifecycle::Paused),
            ],
            &["写 a.txt".into()],
        );
        assert_eq!(
            rows,
            [
                "agent-2 explore 运行中 7秒 · 排查 Grafana · 模型回答中",
                "待确认：写 a.txt",
                "已结束 2 个，已停下可恢复 2 个（/status agents 查看）",
            ]
        );
        let only_ended = panel_rows(&[item("agent-1", Lifecycle::Finished)], &[]);
        assert_eq!(only_ended, ["已结束 1 个（/status agents 查看）"]);
        let only_stopped = panel_rows(&[item("agent-5", Lifecycle::Interrupted)], &[]);
        assert_eq!(only_stopped, ["已停下可恢复 1 个（/status agents 查看）"]);
    }

    #[test]
    fn spend_delta_is_what_was_not_reported() {
        use crate::session::{Accounting, ModelSpend};
        let model = |calls, cost| ModelSpend {
            calls,
            cost,
            usage: crate::domain::Usage {
                input: calls * 10,
                cache_write: calls * 3,
                cache_write_1h: calls * 2,
                ..Default::default()
            },
        };
        let before = Accounting {
            model_calls: 2,
            cost: Some(0.5),
            api_ms: 60,
            by_model: [("a".into(), model(2, Some(0.5)))].into(),
            usage: model(2, None).usage,
            ..Accounting::default()
        };
        let now = Accounting {
            model_calls: 5,
            cost: Some(0.75),
            api_ms: 90,
            by_model: [
                ("a".into(), model(3, Some(0.75))),
                ("b".into(), model(2, None)),
            ]
            .into(),
            usage: model(5, None).usage,
            lines_added: 3,
            ..Accounting::default()
        };
        let spent = now.spend_since(&before);
        assert_eq!(spent.model_calls, 3);
        assert_eq!(spent.cost, Some(0.25));
        assert_eq!(spent.api_ms, 30);
        assert_eq!(spent.by_model["a"], model(1, Some(0.25)));
        assert_eq!(Accounting::default().spend_since(&before).cost, None);
        let mut parent = before;
        parent.add_spend(&spent);
        parent.add_spend(&now.spend_since(&now));
        assert_eq!(parent.usage, now.usage);
        assert_eq!(parent.api_ms, now.api_ms);
        assert_eq!(parent.by_model, now.by_model);
        assert_eq!(parent.lines_added, 0);
    }
}
