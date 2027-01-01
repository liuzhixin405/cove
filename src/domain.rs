use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{}", crate::tr!("core.closed"))]
    InputClosed,
    #[error("{}", crate::tr!("core.cancelled"))]
    Cancelled,
    #[error("{}", crate::trf!("core.limit", _0))]
    Limit(String),
    /// cove ended the task itself (call quota used up, no progress) after a closing
    /// summary; the report says what was done.
    #[error("{}", .0.stop.message())]
    Stopped(Box<crate::engine::agent::Stopped>),
    #[error("{}", crate::trf!("core.verify", checks))]
    Verification {
        report: Box<crate::engine::agent::TaskReport>,
        checks: String,
    },
    #[error("{}", crate::trf!("core.approval", _0))]
    Approval(String),
    /// The user said no to a call; the model hears it and goes on.
    #[error("{}", crate::trf!("core.denied", _0))]
    Denied(String),
    /// A call needed approval with nobody to ask (`-p`, a pipe, a background agent):
    /// it was not run; the model hears it and goes on.
    #[error("{}", crate::trf!("core.unattended", _0))]
    Unattended(String),
    #[error("{}", crate::trf!("core.provider", _0))]
    Provider(String),
    #[error("{0}")]
    Tool(String),
    #[error("{}", crate::tr!("core.consumer"))]
    ConsumerClosed,
    #[error("{0}")]
    Session(String),
    #[error("{}", crate::trf!("core.workspace", _0))]
    Workspace(String),
    #[error("{}", crate::trf!("core.uncertain", _0))]
    Uncertain(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Block {
    Text(String),
    Reasoning(String),
    Thinking(Value),
    ToolUse {
        id: String,
        name: String,
        input: Value,
        extra: Option<Value>,
    },
    ToolResult {
        id: String,
        content: String,
        is_error: bool,
    },
    /// Base64 image data; providers encode it natively or downgrade it to a note.
    Image {
        media_type: String,
        data_base64: String,
    },
}

/// An image prepared for a model request (already resized, base64 encoded).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagePart {
    pub media_type: String,
    pub data_base64: String,
}

impl From<ImagePart> for Block {
    fn from(part: ImagePart) -> Self {
        Block::Image {
            media_type: part.media_type,
            data_base64: part.data_base64,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    User,
    Assistant,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub blocks: Vec<Block>,
    /// Who wrote a user-role message, recorded when it is written so history views
    /// need not guess from the text. Never sent to the model.
    #[serde(default, skip_serializing_if = "Origin::is_unknown")]
    pub origin: Origin,
}

/// Where a user-role message came from. Sessions written before this was recorded
/// load as `Unknown`, which history views classify by the text instead.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    #[default]
    Unknown,
    /// A request the user typed (its first block); later blocks may be injected context.
    Human,
    /// Text the user typed while a task ran, delivered mid-task.
    Steer,
    /// The summary that replaced earlier messages at compaction.
    Summary,
    /// A notice the program added (verification failed, operator actions, limits).
    Notice,
}

impl Origin {
    pub fn is_unknown(&self) -> bool {
        *self == Self::Unknown
    }
}

impl Message {
    /// A user-role text message of unknown origin (one-off requests, tests).
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            blocks: vec![Block::Text(text.into())],
            origin: Origin::Unknown,
        }
    }

    pub fn human(text: impl Into<String>) -> Self {
        Self::user(text).with_origin(Origin::Human)
    }

    pub fn steer(text: impl Into<String>) -> Self {
        Self::user(text).with_origin(Origin::Steer)
    }

    pub fn notice(text: impl Into<String>) -> Self {
        Self::user(text).with_origin(Origin::Notice)
    }

    pub fn with_origin(mut self, origin: Origin) -> Self {
        self.origin = origin;
        self
    }
}

#[derive(Clone, Debug)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub schema: Value,
}

#[derive(Clone)]
pub struct ModelRequest {
    pub system: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDefinition>,
    pub max_output_tokens: u32,
    /// Reuses an estimate already computed by the agent loop for limit checks.
    pub estimated_tokens: Option<usize>,
    /// Model for this request; `None` lets the provider (or router) choose.
    pub model: Option<String>,
    /// The prompt-cache marks the request carries (providers that cache on their own,
    /// such as OpenAI-compatible ones, ignore them).
    pub cache: Cache,
    /// Usage the provider reported for attempts that never produced a response; see
    /// [`Receipt`]. A clone of the request (a fallback attempt) shares it, so a request
    /// sent again as a new call needs a fresh one (the agent gives each call its own).
    pub receipt: Receipt,
}

/// One attempt of a request that the provider billed but that ended without a
/// response: failed mid-stream, cancelled, or dropped while streaming.
#[derive(Clone, Debug, PartialEq)]
pub struct Unanswered {
    pub model: String,
    pub usage: Usage,
}

impl Unanswered {
    /// As a response without content, so the usual pricing and accounting apply.
    pub fn as_response(&self) -> ModelResponse {
        ModelResponse {
            message: Message {
                role: Role::Assistant,
                blocks: Vec::new(),
                origin: Origin::Unknown,
            },
            usage: self.usage,
            complete: false,
            usage_reported: true,
            reported_cost: None,
            model: Some(self.model.clone()),
        }
    }
}

/// The usage reported while a request streams, for the attempts that end without a
/// response. Anthropic and Bedrock report the input at the start of a stream, so a
/// stream that fails, is cancelled or is dropped afterwards has still been billed;
/// without this the error would carry that usage away.
///
/// The provider records the usage of the attempt in flight (`reported`); a finished
/// response takes it back (`answered`), since the response carries its own usage.
/// Whatever remains is `unanswered`, read once by each bookkeeper (the usage ledger and
/// the session accounting) after the request ends.
#[derive(Clone, Default)]
pub struct Receipt(std::sync::Arc<std::sync::Mutex<ReceiptState>>);

#[derive(Default)]
struct ReceiptState {
    /// Attempts that ended with an error.
    failed: Vec<Unanswered>,
    /// The attempt still streaming (or dropped while it streamed).
    current: Option<Unanswered>,
}

impl Receipt {
    /// The usage reported so far by the attempt in flight (it grows as the stream goes).
    pub fn reported(&self, model: &str, usage: Usage) {
        if let Ok(mut state) = self.0.lock() {
            state.current = Some(Unanswered {
                model: model.to_owned(),
                usage,
            });
        }
    }

    /// The attempt in flight produced a response, which carries its usage.
    pub fn answered(&self) {
        if let Ok(mut state) = self.0.lock() {
            state.current = None;
        }
    }

    /// The attempt in flight ended with an error.
    pub fn failed(&self) {
        if let Ok(mut state) = self.0.lock()
            && let Some(current) = state.current.take()
        {
            state.failed.push(current);
        }
    }

    /// Every billed attempt that produced no response, including one dropped while
    /// streaming.
    pub fn unanswered(&self) -> Vec<Unanswered> {
        self.0.lock().map_or(Vec::new(), |state| {
            state
                .failed
                .iter()
                .chain(state.current.iter())
                .cloned()
                .collect()
        })
    }
}

/// Prompt-cache marks of a request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Cache {
    /// No marks: a one-off prompt nothing reads again (a standalone compaction), so
    /// writing it to the cache would only cost more than plain input.
    Off,
    /// The provider's default lifetime (five minutes).
    #[default]
    Short,
    /// An hour where the model supports it: a conversation turn the user may pause after.
    Hour,
}

impl Cache {
    /// A conversation turn's marks: an hour when `long`, else the default.
    pub fn turn(long: bool) -> Self {
        if long { Self::Hour } else { Self::Short }
    }
}

/// `input` counts every prompt token; `cache_read` and `cache_write` are the parts
/// of it served from or written to the provider's prompt cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    #[serde(default)]
    pub cache_read: u64,
    #[serde(default)]
    pub cache_write: u64,
    /// The part of `cache_write` kept an hour (billed higher).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_write_1h: u64,
}

impl Usage {
    pub fn saturating_add(self, other: Self) -> Self {
        self.combine(other, u64::saturating_add)
    }

    pub fn saturating_sub(self, other: Self) -> Self {
        self.combine(other, u64::saturating_sub)
    }

    fn combine(self, other: Self, op: fn(u64, u64) -> u64) -> Self {
        Self {
            input: op(self.input, other.input),
            output: op(self.output, other.output),
            cache_read: op(self.cache_read, other.cache_read),
            cache_write: op(self.cache_write, other.cache_write),
            cache_write_1h: op(self.cache_write_1h, other.cache_write_1h),
        }
    }
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

pub struct ModelResponse {
    pub message: Message,
    pub usage: Usage,
    pub complete: bool,
    pub usage_reported: bool,
    pub reported_cost: Option<f64>,
    /// Model that actually served the request, when the provider knows it.
    pub model: Option<String>,
}

pub trait Provider: Send + Sync {
    fn stream(
        &self,
        request: ModelRequest,
        events: mpsc::Sender<Event>,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<ModelResponse>>;
}

/// Framing and single-key behavior of an interactive terminal prompt.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PromptKind {
    /// Free-text line input; always waits for Enter and never intercepts single keys.
    #[default]
    Line,
    /// Choice or confirmation prompt with explicit `single_keys` / `options`.
    Confirm,
    /// Yellow-framed permission approval box.
    Approval,
}

#[derive(Clone, Debug)]
pub struct Prompt {
    pub text: String,
    pub kind: PromptKind,
    /// Lowercase ASCII keys that submit immediately on an empty input line.
    pub single_keys: Vec<char>,
    /// Numbered options `(number, label)` walked by Up/Down.
    pub options: Vec<(String, String)>,
    /// Semantic types for approval choices; empty for ordinary text/choice prompts.
    pub option_kinds: Vec<ApprovalOptionKind>,
    pub masked: bool,
    /// Set by a caller that asks again after an answer to the same question (`v`, a
    /// typo): the user is looking at it, so `auto` waits its grace period.
    pub asked_again: bool,
    /// Set when the question may take its default without an answer.
    pub countdown: Option<Countdown>,
}

/// How long a question waits before it takes its default, for the countdown shown
/// while it waits.
#[derive(Clone, Debug)]
pub struct Countdown {
    /// When the wait started.
    pub since: std::time::Instant,
    /// One whole wait. Whether to give up is checked at the end of each.
    pub wait: std::time::Duration,
    /// What happens then, as words: `按拒绝处理`.
    pub fallback: String,
    /// What happens when `auto` takes the question over: `按允许处理`.
    pub auto_fallback: String,
    /// The shorter wait that runs while the mode is `auto`.
    pub auto: AutoTakeover,
}

/// How long `auto` waits before it takes over a question already being asked. Not at
/// once: Shift+Tab goes from `default` to `bypass` by way of `auto`, and a command
/// waiting for approval must not run just because the user passed through.
pub const AUTO_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// The grace period of one question after the mode became `auto`. Shared by the clones:
/// the wait starts and ends it, and the terminal counts it down.
#[derive(Clone, Debug)]
pub struct AutoTakeover {
    pub grace: std::time::Duration,
    /// Since when the mode has been `auto` without a break.
    since: std::sync::Arc<std::sync::Mutex<Option<std::time::Instant>>>,
}

impl Default for AutoTakeover {
    fn default() -> Self {
        Self::new(AUTO_GRACE)
    }
}

impl AutoTakeover {
    pub fn new(grace: std::time::Duration) -> Self {
        Self {
            grace,
            since: std::sync::Arc::default(),
        }
    }

    /// Records whether the mode is `auto` at `now`; true once it has been for the whole
    /// grace period. Leaving `auto` starts it over.
    pub fn observe(&self, in_auto: bool, now: std::time::Instant) -> bool {
        let mut since = self.since();
        if !in_auto {
            *since = None;
            return false;
        }
        now.saturating_duration_since(*since.get_or_insert(now)) >= self.grace
    }

    /// Whole seconds of the grace period left, rounded up.
    pub fn seconds_left(&self, now: std::time::Instant) -> u64 {
        let elapsed = self.since().map_or_else(Default::default, |since| {
            now.saturating_duration_since(since)
        });
        let left = self.grace.saturating_sub(elapsed).as_millis();
        u64::try_from(left.div_ceil(1000)).unwrap_or(u64::MAX)
    }

    fn since(&self) -> std::sync::MutexGuard<'_, Option<std::time::Instant>> {
        // An instant cannot be left half written, so a poisoned lock is still good.
        self.since
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Countdown {
    /// Whole seconds, rounded up, from `now` to the end of the current wait. A question
    /// that was asked while the user was expected to answer starts another wait when
    /// one ends, so this starts over too.
    pub fn seconds_left(&self, now: std::time::Instant) -> u64 {
        let wait = self.wait.as_millis().max(1);
        let elapsed = now.saturating_duration_since(self.since).as_millis();
        let left = wait - elapsed % wait;
        u64::try_from(left.div_ceil(1000)).unwrap_or(u64::MAX)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalOptionKind {
    AllowOnce,
    AllowSession,
    AllowProject,
    Reject,
}

impl Prompt {
    pub fn line(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: PromptKind::Line,
            single_keys: Vec::new(),
            options: Vec::new(),
            option_kinds: Vec::new(),
            masked: false,
            countdown: None,
            asked_again: false,
        }
    }

    pub fn masked(text: impl Into<String>) -> Self {
        Self {
            masked: true,
            ..Self::line(text)
        }
    }

    pub fn confirm(text: impl Into<String>, single_keys: &[char]) -> Self {
        Self {
            text: text.into(),
            kind: PromptKind::Confirm,
            single_keys: single_keys.iter().map(char::to_ascii_lowercase).collect(),
            options: Vec::new(),
            option_kinds: Vec::new(),
            masked: false,
            countdown: None,
            asked_again: false,
        }
    }

    pub fn choice(
        text: impl Into<String>,
        single_keys: Vec<char>,
        options: Vec<(String, String)>,
    ) -> Self {
        Self {
            text: text.into(),
            kind: PromptKind::Confirm,
            single_keys: single_keys
                .into_iter()
                .map(|c| c.to_ascii_lowercase())
                .collect(),
            options,
            option_kinds: Vec::new(),
            masked: false,
            countdown: None,
            asked_again: false,
        }
    }

    pub fn approval(
        text: impl Into<String>,
        single_keys: Vec<char>,
        options: Vec<(String, String)>,
    ) -> Self {
        Self {
            text: text.into(),
            kind: PromptKind::Approval,
            single_keys: single_keys
                .into_iter()
                .map(|c| c.to_ascii_lowercase())
                .collect(),
            options,
            option_kinds: Vec::new(),
            masked: false,
            countdown: None,
            asked_again: false,
        }
    }
}

tokio::task_local! {
    static TOOL_CALL: String;
}

/// Runs `call` as the execution of tool call `id`, so an approval it asks for can
/// name the call. A call nested in another (a sub-agent's tools) keeps the outer id:
/// that is the call the front end has shown.
pub async fn with_tool_call<F: std::future::Future>(id: String, call: F) -> F::Output {
    if TOOL_CALL.try_with(|_| ()).is_ok() {
        call.await
    } else {
        TOOL_CALL.scope(id, call).await
    }
}

/// The id of the tool call whose execution is running on this task, if any.
pub fn current_tool_call() -> Option<String> {
    TOOL_CALL.try_with(Clone::clone).ok()
}

pub trait UserInput: Send + Sync {
    fn allows_questions(&self) -> bool {
        true
    }

    /// Whether this front end can answer an approval at any moment, even while no
    /// task runs (an editor over ACP). A terminal cannot: background agents queue
    /// their approvals until the prompt between tasks asks them.
    fn answers_anytime(&self) -> bool {
        false
    }

    fn tool_call_started(&self, _id: &str, _name: &str, _input: &Value) {}

    fn tool_call_finished(&self, _id: &str) {}

    fn ask_prompt(
        &self,
        prompt: Prompt,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<String>> {
        self.answer(prompt.text, cancel)
    }

    fn answer(&self, prompt: String, cancel: CancellationToken) -> BoxFuture<'_, Result<String>>;

    /// Asks a question that has a default: `fallback` says what happens when nobody
    /// answers. `Ok(None)` means nobody did while the session ran unattended
    /// (`safety::unattended`); this plain version always waits for the answer.
    fn ask_or_fallback(
        &self,
        prompt: Prompt,
        fallback: String,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Option<String>>> {
        let _ = fallback;
        let answer = self.ask_prompt(prompt, cancel);
        Box::pin(async move { answer.await.map(Some) })
    }
}

/// Shared signal allowing `Ctrl+S` in the console to skip end-of-turn checks (`verifier`
/// and `DoneReview`) only while one is actively running, without race windows.
#[derive(Default)]
pub struct SkipChecks {
    active: std::sync::atomic::AtomicBool,
    notify: tokio::sync::Notify,
}

impl SkipChecks {
    pub fn is_active(&self) -> bool {
        self.active.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn trigger(&self) -> bool {
        if self.is_active() {
            self.notify.notify_waiters();
            true
        } else {
            false
        }
    }

    /// Runs `fut` while marking finish checks active so `Ctrl+S` may skip them.
    /// On skip, cancels `child_cancel` and awaits `fut` to completion (`AGENTS.md` §一) so
    /// sub-agent spend is recorded in `Ledger` and child processes clean up deterministically.
    pub async fn run<T, F: std::future::Future<Output = T>>(
        &self,
        fut: F,
        child_cancel: &CancellationToken,
    ) -> Option<T> {
        struct Guard<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.store(false, std::sync::atomic::Ordering::Release);
            }
        }
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        tokio::pin!(fut);
        self.active
            .store(true, std::sync::atomic::Ordering::Release);
        let _guard = Guard(&self.active);
        tokio::select! {
            biased;
            res = &mut fut => Some(res),
            () = &mut notified => {
                child_cancel.cancel();
                let _ = fut.await;
                None
            }
        }
    }
}

/// Guidance typed while a task runs. The agent waits on it during a model call; when
/// it fires, the in-flight call is aborted and the text is answered at once, instead
/// of waiting for the next call boundary.
pub trait SteerSource: Send + Sync {
    /// Resolves when steering text may be waiting; must not fire spuriously in a loop.
    fn wake(&self) -> BoxFuture<'_, ()>;
    /// Drains what is waiting as one steering message, its text (already prefixed for
    /// the model) in the first block and any attachments after it; `None` on a lost race.
    fn take(&self) -> Option<Message>;
    /// Whether something waiting carries attachments. Those cannot ride on a tool
    /// result or a nudge, so the agent takes them as a message of their own.
    fn has_attachments(&self) -> bool {
        false
    }
}

#[derive(Debug)]
pub enum Event {
    Notice(String),
    Text(String),
    Reasoning(String),
    ToolStarted {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    /// What the task does now, for the status row, while neither a reply nor a tool
    /// call shows it (the checks after a reply).
    Activity(String),
    /// One line of live command output; the final result still arrives in `ToolFinished`.
    Output {
        line: String,
        stderr: bool,
    },
    ToolFinished {
        id: String,
        name: String,
        failed: bool,
        output: String,
    },
    Usage {
        tokens: Usage,
        cost: Option<f64>,
    },
}

/// Forwards live tool output to the running task's event stream, when one is attached.
#[derive(Default)]
pub struct Progress {
    sender: std::sync::Mutex<Option<mpsc::Sender<Event>>>,
    diagnostic: Option<crate::diagnostics::Diagnostic>,
}

impl Progress {
    pub fn with_diagnostic(diagnostic: crate::diagnostics::Diagnostic) -> Self {
        Self {
            diagnostic: Some(diagnostic),
            ..Self::default()
        }
    }

    /// Detached tasks must not send diagnostics into a later task's event stream.
    pub fn diagnostic(&self, text: &str) -> Result<()> {
        if let Some(diagnostic) = self.diagnostic {
            diagnostic(text)?;
        }
        Ok(())
    }

    /// Attach for the duration of a task; detach before awaiting the consumer, or it never ends.
    pub fn attach(&self, sender: Option<mpsc::Sender<Event>>) {
        if let Ok(mut current) = self.sender.lock() {
            *current = sender;
        }
    }

    pub async fn line(&self, line: String, stderr: bool) {
        let sender = self.sender.lock().ok().and_then(|current| current.clone());
        if let Some(sender) = sender {
            // A closed display must not fail the command itself.
            let _ = sender.send(Event::Output { line, stderr }).await;
        }
    }

    /// The status-row text (shown even when live tool output is off).
    pub async fn activity(&self, text: String) {
        let sender = self.sender.lock().ok().and_then(|current| current.clone());
        if let Some(sender) = sender {
            let _ = sender.send(Event::Activity(text)).await;
        }
    }

    /// A notice for the user (shown even when live tool output is off).
    pub async fn notice(&self, text: String) {
        let _ = self.send_notice(text, false).await;
    }

    /// A user-facing warning that must also be reported outside an active task.
    pub async fn warn(&self, text: String) -> Result<()> {
        self.send_notice(text, true).await
    }

    async fn send_notice(&self, text: String, outside_task: bool) -> Result<()> {
        let sender = self.sender.lock().ok().and_then(|current| current.clone());
        if let Some(sender) = sender {
            sender
                .send(Event::Notice(text))
                .await
                .map_err(|_| Error::ConsumerClosed)?;
        } else if outside_task {
            self.diagnostic(&text)?;
        }
        Ok(())
    }
}

pub async fn emit(
    events: &mpsc::Sender<Event>,
    cancel: &CancellationToken,
    event: Event,
) -> Result<()> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(Error::Cancelled),
        result = events.send(event) => result.map_err(|_| Error::ConsumerClosed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn warnings_follow_the_task_and_propagate_output_failures() {
        let progress = Progress::with_diagnostic(|_| Err(std::io::ErrorKind::BrokenPipe.into()));
        let (tx, mut rx) = mpsc::channel(1);
        progress.attach(Some(tx));
        assert!(matches!(progress.diagnostic("异步输出"), Err(Error::Io(_))));
        assert!(rx.is_empty());
        progress.warn("提示".into()).await.unwrap();
        assert!(matches!(rx.recv().await, Some(Event::Notice(s)) if s == "提示"));
        drop(rx);
        assert!(matches!(
            progress.warn("提示".into()).await,
            Err(Error::ConsumerClosed)
        ));
        progress.attach(None);
        assert!(matches!(
            progress.warn("提示".into()).await,
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::BrokenPipe
        ));
    }

    fn input(tokens: u64) -> Usage {
        Usage {
            input: tokens,
            ..Usage::default()
        }
    }

    /// A failed attempt stays billed, an answered one is taken back (its response
    /// carries the usage), and one still streaming when dropped counts too.
    #[test]
    fn a_receipt_keeps_what_no_response_carries() {
        let receipt = Receipt::default();
        receipt.reported("main", input(10));
        receipt.reported("main", input(30));
        receipt.failed();
        receipt.reported("fallback", input(20));
        receipt.answered();
        assert_eq!(
            receipt.unanswered(),
            [Unanswered {
                model: "main".into(),
                usage: input(30)
            }]
        );
        let shared = receipt.clone();
        shared.reported("main", input(5));
        assert_eq!(receipt.unanswered().len(), 2);
        let response = receipt.unanswered()[1].as_response();
        assert!(response.usage_reported && !response.complete);
        assert_eq!(response.model.as_deref(), Some("main"));
        assert_eq!(response.usage, input(5));
        // Failing with nothing reported (refused before generation) bills nothing.
        let refused = Receipt::default();
        refused.failed();
        assert!(refused.unanswered().is_empty());
    }
}
