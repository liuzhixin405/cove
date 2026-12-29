//! Model routing: a premium (main) model and an optional fast model on one
//! provider. Each task is scored once and routed; a struggling fast model is
//! escalated, an overloaded model falls back to the other once, and background
//! work (compaction, summaries) runs on the fast model.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, RwLock},
};

use futures_util::future::BoxFuture;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    domain::{Block, Event, ModelRequest, ModelResponse, Provider, Result, emit},
    model::models::{self, Prices},
    model::provider::{HttpProvider, RateLimits, http_status},
};

/// Why the agent makes a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    /// The task itself (and its wrap-up).
    Task,
    /// Compaction and other bookkeeping the user does not read directly.
    Background,
}

/// What the agent loop tells the router and asks of it.
pub trait ModelPolicy: Send + Sync {
    /// A new task starts.
    fn begin_task(&self, prompt: &str);
    /// A new task starts, knowing whether user image attachments are already present.
    fn begin_task_with_images(&self, prompt: &str, has_images: bool) {
        let _ = has_images;
        self.begin_task(prompt);
    }
    /// Model for the next request; `None` lets the provider use its default.
    fn model_for(&self, purpose: Purpose) -> Option<String>;
    /// The verification gate failed; returns a notice when the task moved models.
    fn verification_failed(&self) -> Option<String>;
    /// A tool batch finished; three all-failed batches in a row escalate.
    fn batch_finished(&self, all_failed: bool) -> Option<String>;
    fn end_task(&self, completed: bool);
    /// Prices of `model`; `None` when unknown.
    fn prices(&self, model: &str) -> Option<Prices>;
    /// The server named its real window in an overflow error.
    fn learn_window(&self, model: &str, window: usize);
}

const COMPLEX_KEYWORDS: &[&str] = &[
    "refactor",
    "architecture",
    "design",
    "migrate",
    "rewrite",
    "debug",
    "optimize",
    "performance",
    "security audit",
    "investigate",
    "root cause",
    "diagnose",
    "incident",
    "重构",
    "架构",
    "设计",
    "迁移",
    "重写",
    "调试",
    "优化",
    "性能",
    "安全审计",
    "排查",
    "分析",
    "定位",
    "为什么",
    "原因",
    "故障",
    "偶发",
    "对比",
    "审查",
    "实现",
    "跨仓",
    "修复",
];
const WEIGHT_KEYWORD: f64 = 0.45;
const WEIGHT_LENGTH: f64 = 0.20;
const WEIGHT_FILES: f64 = 0.15;
const WEIGHT_FAILURES: f64 = 0.10;
const THRESHOLD: f64 = 0.35;
const HARD_LENGTH: usize = 2000;
/// A follow-up this short stays on the premium model the previous task used.
const FOLLOW_UP_CHARS: usize = 40;
const FAILED_BATCHES: u32 = 3;
const OUTCOME_HISTORY: usize = 10;

/// Multi-factor score of a task prompt: whether it needs the premium model.
pub fn classify(prompt: &str, failure_rate: f64) -> bool {
    static FILES: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let length = prompt.chars().count();
    if length >= HARD_LENGTH {
        return true;
    }
    let lower = prompt.to_lowercase();
    let mut score = (length as f64 / 1000.0).min(1.0) * WEIGHT_LENGTH;
    if COMPLEX_KEYWORDS.iter().any(|word| lower.contains(*word)) {
        score += WEIGHT_KEYWORD;
    }
    let files = FILES
        .get_or_init(|| {
            regex::Regex::new(
                r"[\w./\\-]+\.(go|py|js|ts|tsx|jsx|java|rs|c|cpp|h|hpp|rb|php|json|yaml|yml|md|sql)\b",
            )
            .expect("valid file pattern")
        })
        .find_iter(prompt)
        .count();
    score += (files as f64 / 3.0).min(1.0) * WEIGHT_FILES;
    score += failure_rate.min(1.0) * WEIGHT_FAILURES;
    score >= THRESHOLD
}

#[derive(Default)]
struct State {
    main: String,
    fast: Option<String>,
    /// Explicit prices configured for the main model.
    configured_prices: Option<(f64, f64)>,
    task: Option<String>,
    /// `/model next` pins the next task's model, once; routing resumes after it.
    pin_next: Option<String>,
    pinned: bool,
    routed_fast: bool,
    last: Option<String>,
    /// The model already picked for requests carrying images; it stays until the
    /// provider or its models change (`replace`), so the switch notice is said once.
    vision: Option<String>,
    /// The task's conversation carries images. The session's latest request
    /// decides, so a task whose images were compacted away can escalate again.
    task_images: bool,
    /// The window the loopback server reported for the models it serves
    /// (`Settings::served_window`); sub-agents size their context by it.
    served_window: Option<usize>,
    fell_back: bool,
    /// The fast model the provider answered 404 for: every caller's requests for it go
    /// to the main model until the provider or its models change (`replace`).
    missing_fast: Option<String>,
    failed_batches: u32,
    fast_failures: VecDeque<bool>,
    announce: Option<String>,
}

impl State {
    /// The other configured model, if any.
    fn other(&self, model: &str) -> Option<String> {
        [self.fast.as_deref(), Some(self.main.as_str())]
            .into_iter()
            .flatten()
            .find(|candidate| *candidate != model)
            .map(str::to_owned)
    }

    fn fast_distinct(&self) -> Option<&str> {
        self.fast.as_deref().filter(|fast| *fast != self.main)
    }

    /// The fast model can see images and the main model cannot: a task carrying
    /// images belongs on the fast model.
    fn only_fast_sees_images(&self) -> bool {
        !models::vision_capable(&self.main)
            && self.fast_distinct().is_some_and(models::vision_capable)
    }

    fn record_fast(&mut self, failed: bool) {
        if self.fast_failures.len() == OUTCOME_HISTORY {
            self.fast_failures.pop_front();
        }
        self.fast_failures.push_back(failed);
    }

    fn escalate(&mut self, why: &str) -> Option<String> {
        let fast = self.fast_distinct()?.to_owned();
        if self.task.as_deref() != Some(fast.as_str()) {
            return None;
        }
        // The task's images can only be seen by the fast model: moving to the main
        // model would be undone by the next request's image fallback.
        if self.task_images && self.only_fast_sees_images() {
            return None;
        }
        if self.routed_fast {
            self.routed_fast = false;
            self.record_fast(true);
        }
        self.task = Some(self.main.clone());
        Some(format!(
            "{why}；本任务接下来改用 {}（不再用 {fast}）",
            self.main
        ))
    }
}

/// Routes requests between the main and fast model of one live-replaceable provider.
pub struct ModelRouter {
    inner: RwLock<Arc<HttpProvider>>,
    state: Mutex<State>,
    window_sink: Mutex<Option<WindowSink>>,
}

type WindowSink = Box<dyn Fn(&str, usize) + Send + Sync>;

/// Who sends a request through the router. Only the session's own requests steer
/// the task's model; sub-agents, detached work and background work share the
/// models but not the task's routing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Caller {
    /// The main agent's task.
    Session,
    /// A sub-agent (`ModelRouter::sub_agents`); its notices show as `[id] …` lines.
    SubAgent,
    /// Work whose notices are dropped (`ModelRouter::detached`): the built-in done
    /// review, and sub-agents' compaction.
    Detached,
    /// Compaction and other bookkeeping (`ModelRouter::background`); its notices
    /// are not shown to the user.
    Background,
}

impl Caller {
    /// Its notices reach the user, so a choice it announces can be remembered
    /// without the user missing the announcement.
    fn shows_notices(self) -> bool {
        matches!(self, Self::Session | Self::SubAgent)
    }
}

fn has_images(request: &ModelRequest) -> bool {
    request
        .messages
        .iter()
        .flat_map(|message| &message.blocks)
        .any(|block| matches!(block, Block::Image { .. }))
}

/// Replaces image parts with a note for a model that cannot see them.
fn downgrade_images(request: &mut ModelRequest, model: &str) {
    for message in &mut request.messages {
        for block in &mut message.blocks {
            if matches!(block, Block::Image { .. }) {
                *block = Block::Text(format!(
                    "[image omitted: model {model} may not accept images; switch to a vision model to include it]"
                ));
            }
        }
    }
}

impl ModelRouter {
    pub fn new(
        provider: Arc<HttpProvider>,
        fast: Option<String>,
        configured_prices: Option<(f64, f64)>,
    ) -> Self {
        let state = State {
            main: provider.model().to_owned(),
            fast: fast.filter(|fast| !fast.trim().is_empty()),
            configured_prices,
            ..State::default()
        };
        Self {
            inner: RwLock::new(provider),
            state: Mutex::new(state),
            window_sink: Mutex::new(None),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn provider(&self) -> Arc<HttpProvider> {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Live switch: a new provider (and main model), fast model and prices.
    pub fn replace(
        &self,
        provider: Arc<HttpProvider>,
        fast: Option<String>,
        configured_prices: Option<(f64, f64)>,
    ) {
        let main = provider.model().to_owned();
        *self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = provider;
        let mut state = self.state();
        state.main = main;
        state.fast = fast.filter(|fast| !fast.trim().is_empty());
        state.configured_prices = configured_prices;
        state.task = None;
        state.pinned = false;
        state.routed_fast = false;
        state.last = None;
        state.vision = None;
        state.task_images = false;
        // Another provider may be another server: its window is set again by the caller.
        state.served_window = None;
        state.missing_fast = None;
    }

    pub fn main_model(&self) -> String {
        self.state().main.clone()
    }

    pub fn fast_model(&self) -> Option<String> {
        self.state().fast.clone()
    }

    /// Model the current or last task ran on.
    pub fn current_model(&self) -> String {
        let state = self.state();
        state
            .task
            .clone()
            .or_else(|| state.last.clone())
            .unwrap_or_else(|| state.main.clone())
    }

    pub fn rate_limits(&self) -> Arc<RateLimits> {
        self.provider().rate_limits()
    }

    /// The window the loopback server reported (`Settings::served_window`).
    pub fn set_served_window(&self, window: Option<usize>) {
        self.state().served_window = window;
    }

    /// The window the loopback server reported for every model it serves; `None`
    /// when the server was not probed or is not local.
    pub fn served_window(&self) -> Option<usize> {
        self.state().served_window
    }

    /// Called with each learned window so it can be saved to the user config.
    pub fn on_window_learned(&self, sink: WindowSink) {
        *self
            .window_sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sink);
    }

    /// A provider for cheap background calls: the fast model when configured.
    pub fn background(self: &Arc<Self>) -> Arc<dyn Provider> {
        Arc::new(Background(self.clone()))
    }

    /// A provider for sub-agents: same models and fallbacks, but their requests
    /// do not move the task to another model.
    pub fn sub_agents(self: &Arc<Self>) -> Arc<dyn Provider> {
        Arc::new(SubAgents(self.clone()))
    }

    /// A provider for work whose notices are dropped: the built-in done review
    /// (run detached) and sub-agents' compaction (summaries written ahead are
    /// detached too). Like `sub_agents`, its requests do not move the task, and it
    /// leaves the image-model choice to callers whose notices are shown.
    pub fn detached(self: &Arc<Self>) -> Arc<dyn Provider> {
        Arc::new(Detached(self.clone()))
    }

    /// `/model next <main|fast|auto|<name>>`: pin the next task's model, once.
    pub fn pin_next_task(&self, which: &str) -> std::result::Result<String, String> {
        let mut state = self.state();
        let model = match which.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => {
                state.pin_next = None;
                return Ok("auto（恢复自动路由）".into());
            }
            "main" => state.main.clone(),
            "fast" => state
                .fast_distinct()
                .ok_or_else(|| "没有配置快速模型".to_owned())?
                .to_owned(),
            name => name.to_owned(),
        };
        state.pin_next = Some(model.clone());
        Ok(model)
    }
}

impl ModelPolicy for ModelRouter {
    fn begin_task(&self, prompt: &str) {
        self.begin_task_with_images(prompt, false);
    }

    fn begin_task_with_images(&self, prompt: &str, has_images: bool) {
        let mut state = self.state();
        state.fell_back = false;
        state.failed_batches = 0;
        state.pinned = false;
        state.routed_fast = false;
        state.task_images = has_images;
        if let Some(pinned) = state.pin_next.take() {
            state.pinned = true;
            state.routed_fast = state.fast_distinct() == Some(pinned.as_str());
            state.announce = Some(format!("本任务用 {pinned}（/model next 指定）"));
            state.task = Some(pinned);
            return;
        }
        // The main model cannot see the attached images and an earlier request
        // already found the model that can: start there, without another notice.
        // The task is on it for its images, not routed there, so `routed_fast`
        // stays false and the fast model's record is not touched.
        let known_vision = state
            .vision
            .clone()
            .filter(|vision| models::vision_capable(vision));
        if has_images
            && !models::vision_capable(&state.main)
            && let Some(vision) = known_vision
        {
            state.announce = None;
            state.task = Some(vision);
            return;
        }
        let Some(fast) = state.fast_distinct().map(str::to_owned) else {
            state.task = Some(state.main.clone());
            return;
        };
        let failure_rate = if state.fast_failures.is_empty() {
            0.0
        } else {
            state.fast_failures.iter().filter(|failed| **failed).count() as f64
                / state.fast_failures.len() as f64
        };
        let premium = has_images || classify(prompt, failure_rate);
        let mut model = if premium {
            state.main.clone()
        } else {
            fast.clone()
        };
        if model == fast
            && state.last.as_deref() == Some(state.main.as_str())
            && prompt.trim().chars().count() <= FOLLOW_UP_CHARS
        {
            // A short follow-up stays on the premium model the previous task used.
            model = state.main.clone();
        }
        state.routed_fast = model == fast;
        // Only a switch away from the main model is worth a line.
        state.announce = state
            .routed_fast
            .then(|| format!("简单任务，交给快速模型 {model}"));
        state.task = Some(model);
    }

    fn model_for(&self, purpose: Purpose) -> Option<String> {
        let state = self.state();
        Some(match purpose {
            Purpose::Task => state.task.clone().unwrap_or_else(|| state.main.clone()),
            Purpose::Background => state.fast.clone().unwrap_or_else(|| state.main.clone()),
        })
    }

    fn verification_failed(&self) -> Option<String> {
        self.state().escalate("验证失败")
    }

    fn batch_finished(&self, all_failed: bool) -> Option<String> {
        let mut state = self.state();
        if !all_failed {
            state.failed_batches = 0;
            return None;
        }
        state.failed_batches += 1;
        if state.failed_batches < FAILED_BATCHES {
            return None;
        }
        state.failed_batches = 0;
        state.escalate("连续三批工具调用失败")
    }

    fn end_task(&self, completed: bool) {
        let mut state = self.state();
        if state.routed_fast {
            state.record_fast(!completed);
        }
        state.routed_fast = false;
        state.last = state.task.take();
    }

    fn prices(&self, model: &str) -> Option<Prices> {
        let reported_cost = self.provider().reports_cost();
        let state = self.state();
        if reported_cost && state.configured_prices.is_none() {
            return None;
        }
        let main = models::prices_for(&state.main, state.configured_prices);
        if model == state.main {
            return main;
        }
        // An unknown fast model is billed like the main one: overstate the cost rather than understate it.
        models::price_card(model).or(main)
    }

    fn learn_window(&self, model: &str, window: usize) {
        if let Some(sink) = self
            .window_sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            sink(model, window);
        }
    }
}

impl ModelRouter {
    /// The model to send a request carrying images to when `model` cannot see
    /// them, and the notice to show; `None` when no configured model can see them.
    ///
    /// The choice is remembered, so later requests switch without repeating the
    /// notice; a caller whose notices never reach the user (detached work,
    /// background work) does not remember it. Only the session's requests move
    /// the task to the chosen model. Choosing and remembering happen under one
    /// lock, so a concurrent `replace` cannot leave a model of the previous
    /// provider behind.
    fn vision_fallback(&self, model: &str, caller: Caller) -> Option<(String, Option<String>)> {
        let mut state = self.state();
        let known = state
            .vision
            .clone()
            .filter(|vision| models::vision_capable(vision));
        let first_choice = known.is_none();
        let vision = match known {
            Some(vision) => vision,
            None => [state.fast.as_deref(), Some(state.main.as_str())]
                .into_iter()
                .flatten()
                .find(|candidate| models::vision_capable(candidate))?
                .to_owned(),
        };
        if !caller.shows_notices() {
            let notice = format!("{model} 可能不支持图片；本次请求改用 {vision}");
            return Some((vision, Some(notice)));
        }
        state.vision = Some(vision.clone());
        let moves_task = caller == Caller::Session && state.task.as_deref() == Some(model);
        if moves_task {
            // The task is on `vision` for its images, not routed there by its
            // content, so it does not count as a fast-model outcome.
            state.task = Some(vision.clone());
            state.routed_fast = false;
            state.announce = None;
            if state.pinned {
                // A model chosen with `/model next` is never replaced silently.
                let mut notice =
                    format!("{model}（/model next 指定）可能不支持图片；本任务改用 {vision}");
                if first_choice {
                    notice.push_str("，之后带图片的请求也都用它（切换模型前不再提示）");
                }
                return Some((vision, Some(notice)));
            }
        }
        let notice = first_choice.then(|| {
            format!("{model} 可能不支持图片；之后带图片的请求都改用 {vision}（切换模型前不再提示）")
        });
        Some((vision, notice))
    }

    fn stream_inner(
        &self,
        mut request: ModelRequest,
        events: mpsc::Sender<Event>,
        cancel: CancellationToken,
        caller: Caller,
    ) -> BoxFuture<'_, Result<ModelResponse>> {
        Box::pin(async move {
            let images = has_images(&request);
            let (mut model, announce) = {
                let mut state = self.state();
                if caller == Caller::Session {
                    state.task_images = images;
                    // Images take a task routed to the fast model to the main
                    // model, unless only the fast model can see them.
                    let leave_fast = images
                        && state.routed_fast
                        && !state.pinned
                        && !state.only_fast_sees_images();
                    if leave_fast {
                        if state.fast_distinct() == request.model.as_deref() {
                            request.model = Some(state.main.clone());
                        }
                        state.routed_fast = false;
                        state.task = Some(state.main.clone());
                        state.announce = None;
                    }
                }
                let model = request
                    .model
                    .clone()
                    .or_else(|| state.task.clone())
                    .unwrap_or_else(|| state.main.clone());
                // Known not to exist: said once, then not asked again by anyone.
                let model = if state.missing_fast.as_deref() == Some(model.as_str()) {
                    state.main.clone()
                } else {
                    model
                };
                // The routing notice belongs to the session's task.
                let announce = if caller == Caller::Session {
                    state.announce.take()
                } else {
                    None
                };
                (model, announce)
            };
            if let Some(announce) = announce {
                emit(&events, &cancel, Event::Notice(announce)).await?;
            }
            if images && !models::vision_capable(&model) {
                match self.vision_fallback(&model, caller) {
                    Some((vision, notice)) => {
                        if let Some(notice) = notice {
                            emit(&events, &cancel, Event::Notice(notice)).await?;
                        }
                        model = vision;
                    }
                    None => {
                        emit(
                            &events,
                            &cancel,
                            Event::Notice(format!(
                                "{model} 可能不支持图片，且没有配置视觉模型；图片已替换为文字说明"
                            )),
                        )
                        .await?;
                        downgrade_images(&mut request, &model);
                    }
                }
            }
            request.model = Some(model.clone());
            let provider = self.provider();
            let error = match provider
                .stream(request.clone(), events.clone(), cancel.clone())
                .await
            {
                Ok(response) => return Ok(response),
                Err(err) => err,
            };
            let fallback = {
                let mut state = self.state();
                let status = http_status(&error);
                // The session falls back once per task, and the task stays on the
                // model it fell back to. Other callers switch only this request:
                // they keep no state between requests, so they cannot flip-flop.
                let session = caller == Caller::Session;
                let alternative = match status {
                    Some(404) if state.fast_distinct() == Some(model.as_str()) => {
                        Some((state.main.clone(), "不存在（请检查 model_fast）"))
                    }
                    Some(429 | 500..=599) if !session || !state.fell_back => {
                        state.other(&model).map(|other| (other, "过载或被限流"))
                    }
                    _ => None,
                }
                .filter(|(other, _)| !images || models::vision_capable(other));
                if status == Some(404) && alternative.is_some() {
                    state.missing_fast = Some(model.clone());
                }
                if session && let Some((other, _)) = &alternative {
                    state.fell_back = true;
                    if state.task.as_deref() == Some(model.as_str()) {
                        state.task = Some(other.clone());
                    }
                }
                alternative
            };
            let Some((other, why)) = fallback else {
                return Err(error);
            };
            let notice = if caller == Caller::Session {
                format!("模型 {model} {why}；改用 {other} 继续")
            } else {
                format!("模型 {model} {why}；本次请求改用 {other}")
            };
            emit(&events, &cancel, Event::Notice(notice)).await?;
            request.model = Some(other);
            provider.stream(request, events, cancel).await
        })
    }
}

impl Provider for ModelRouter {
    fn stream(
        &self,
        request: ModelRequest,
        events: mpsc::Sender<Event>,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<ModelResponse>> {
        self.stream_inner(request, events, cancel, Caller::Session)
    }
}

/// `ModelRouter::background`: requests without a model go to the fast model.
struct Background(Arc<ModelRouter>);

impl Provider for Background {
    fn stream(
        &self,
        mut request: ModelRequest,
        events: mpsc::Sender<Event>,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<ModelResponse>> {
        if request.model.is_none() {
            request.model = self.0.model_for(Purpose::Background);
        }
        self.0
            .stream_inner(request, events, cancel, Caller::Background)
    }
}

/// `ModelRouter::sub_agents`: requests without a model still use the task's model.
struct SubAgents(Arc<ModelRouter>);

impl Provider for SubAgents {
    fn stream(
        &self,
        request: ModelRequest,
        events: mpsc::Sender<Event>,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<ModelResponse>> {
        self.0
            .stream_inner(request, events, cancel, Caller::SubAgent)
    }
}

/// `ModelRouter::detached`: requests without a model still use the task's model.
struct Detached(Arc<ModelRouter>);

impl Provider for Detached {
    fn stream(
        &self,
        request: ModelRequest,
        events: mpsc::Sender<Event>,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<ModelResponse>> {
        self.0
            .stream_inner(request, events, cancel, Caller::Detached)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Protocol;

    fn router(fast: Option<&str>) -> ModelRouter {
        let provider = HttpProvider::new(
            Protocol::Openai,
            "http://127.0.0.1:9/v1",
            "premium".into(),
            "key",
        )
        .unwrap();
        ModelRouter::new(Arc::new(provider), fast.map(str::to_owned), None)
    }

    #[test]
    fn classifier_weighs_keywords_length_files_and_failures() {
        assert!(!classify("list the files", 0.0));
        assert!(classify("refactor the parser", 0.0));
        assert!(classify("重构解析器", 0.0));
        assert!(classify(&"x".repeat(2000), 0.0));
        // Three files (0.15) and a 1000-char message (0.20) together cross 0.35.
        let long = format!("touch a.rs b.rs c.rs {}", "y".repeat(1000));
        assert!(classify(&long, 0.0));
        // Recent fast-model failures add to the score: 0.15 + 0.10 + 0.10 (keyword-free).
        assert!(!classify("update a.rs b.rs c.rs", 1.0));
        assert!(classify(
            &format!("update a.rs b.rs c.rs {}", "z".repeat(500)),
            1.0
        ));
    }

    #[test]
    fn routing_escalation_and_follow_ups() {
        let router = router(Some("fast"));
        router.begin_task("rename a variable");
        assert_eq!(router.model_for(Purpose::Task).as_deref(), Some("fast"));
        assert_eq!(
            router.model_for(Purpose::Background).as_deref(),
            Some("fast")
        );
        assert!(router.batch_finished(true).is_none());
        assert!(router.batch_finished(true).is_none());
        assert!(router.batch_finished(true).is_some());
        assert_eq!(router.model_for(Purpose::Task).as_deref(), Some("premium"));
        router.end_task(false);
        // The previous task ended on premium, so a terse follow-up stays there.
        router.begin_task("continue");
        assert_eq!(router.model_for(Purpose::Task).as_deref(), Some("premium"));
        router.end_task(true);
        router.begin_task("refactor everything");
        assert_eq!(router.model_for(Purpose::Task).as_deref(), Some("premium"));
        assert!(router.verification_failed().is_none());

        let single = self::router(None);
        single.begin_task("anything");
        assert_eq!(single.model_for(Purpose::Task).as_deref(), Some("premium"));
        assert_eq!(
            single.model_for(Purpose::Background).as_deref(),
            Some("premium")
        );
    }

    /// A local server that answers every request with HTTP 400: a request sent
    /// through the router ends right after its routing and notices, without
    /// retries or fallbacks.
    async fn rejecting_server() -> String {
        answering_server(
            b"HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        )
        .await
    }

    /// A local server that answers every request with HTTP 503 and no wait before
    /// a retry: the provider's retries end at once, and the router falls back to
    /// the other model, which is overloaded too.
    async fn overloaded_server() -> String {
        answering_server(b"HTTP/1.1 503 Service Unavailable\r\nretry-after-ms: 0\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await
    }

    /// A local server that sends `answer` to every request.
    async fn answering_server(answer: &'static [u8]) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    // The whole request is read before the answer, so the client
                    // never sees its upload cut off.
                    let mut received = Vec::new();
                    let mut chunk = [0_u8; 8192];
                    while !http_request_complete(&received) {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => received.extend_from_slice(&chunk[..read]),
                        }
                    }
                    let _ = socket.write_all(answer).await;
                });
            }
        });
        format!("http://{address}/v1")
    }

    /// The headers and the `content-length` bytes of body have all arrived.
    fn http_request_complete(received: &[u8]) -> bool {
        let Some(header_end) = received.windows(4).position(|window| window == b"\r\n\r\n") else {
            return false;
        };
        let headers = String::from_utf8_lossy(&received[..header_end]).to_ascii_lowercase();
        let body_length = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        received.len() >= header_end + 4 + body_length
    }

    fn router_at(url: &str, main: &str, fast: &str) -> Arc<ModelRouter> {
        let provider = HttpProvider::new(Protocol::Openai, url, main.into(), "key").unwrap();
        Arc::new(ModelRouter::new(
            Arc::new(provider),
            Some(fast.into()),
            None,
        ))
    }

    fn request(model: Option<String>, with_image: bool) -> ModelRequest {
        let mut message = crate::domain::Message::human("look at this");
        if with_image {
            message.blocks.push(Block::Image {
                media_type: "image/png".into(),
                data_base64: String::new(),
            });
        }
        ModelRequest {
            system: String::new(),
            messages: vec![message],
            tools: Vec::new(),
            max_output_tokens: 1024,
            estimated_tokens: None,
            model,
            cache: crate::domain::Cache::Short,
            receipt: Default::default(),
        }
    }

    /// Sends `request` through `provider` (to a test server that refuses every
    /// request) and returns the notices shown on the way.
    async fn notices_of(provider: &dyn Provider, request: ModelRequest) -> Vec<String> {
        let (events, mut received) = mpsc::channel(32);
        let result = provider
            .stream(request, events, CancellationToken::new())
            .await;
        assert!(result.is_err(), "the test server rejects every request");
        let mut notices = Vec::new();
        while let Ok(event) = received.try_recv() {
            if let Event::Notice(text) = event {
                notices.push(text);
            }
        }
        notices
    }

    #[tokio::test]
    async fn vision_choice_is_announced_once_and_kept() {
        let url = rejecting_server().await;
        let router = router_at(&url, "deepseek-v4-pro", "deepseek-v4-flash");
        router.begin_task_with_images("look at this", true);
        assert_eq!(
            router.model_for(Purpose::Task).as_deref(),
            Some("deepseek-v4-pro")
        );

        // The first request carrying images says which model it picked ...
        let task_model = router.model_for(Purpose::Task);
        assert_eq!(
            notices_of(&*router, request(task_model, true)).await,
            [
                "deepseek-v4-pro 可能不支持图片；之后带图片的请求都改用 deepseek-v4-flash（切换模型前不再提示）"
            ]
        );
        assert_eq!(
            router.model_for(Purpose::Task).as_deref(),
            Some("deepseek-v4-flash")
        );
        // ... later requests stay there without a notice ...
        let task_model = router.model_for(Purpose::Task);
        assert!(
            notices_of(&*router, request(task_model, true))
                .await
                .is_empty()
        );
        // ... and the task is there for its images: the fast model was not chosen
        // for the task's content, so its outcome is not counted, and the task does
        // not escalate to the main model that cannot see the images.
        assert!(!router.state().routed_fast);
        assert!(router.verification_failed().is_none());
        assert!(router.batch_finished(true).is_none());
        assert!(router.batch_finished(true).is_none());
        assert!(router.batch_finished(true).is_none());
        assert_eq!(
            router.model_for(Purpose::Task).as_deref(),
            Some("deepseek-v4-flash")
        );

        // A later task that opens with an image goes straight to that model, silently.
        router.end_task(true);
        router.begin_task_with_images("look at this", true);
        assert_eq!(
            router.model_for(Purpose::Task).as_deref(),
            Some("deepseek-v4-flash")
        );
        assert!(!router.state().routed_fast);
        let task_model = router.model_for(Purpose::Task);
        assert!(
            notices_of(&*router, request(task_model, true))
                .await
                .is_empty()
        );
        // A complex task without images still routes by its own content.
        router.end_task(true);
        router.begin_task("refactor the parser in a.rs b.rs");
        assert_eq!(
            router.model_for(Purpose::Task).as_deref(),
            Some("deepseek-v4-pro")
        );
    }

    #[tokio::test]
    async fn an_image_keeps_a_fast_task_on_the_only_model_that_sees_it() {
        let url = rejecting_server().await;
        let router = router_at(&url, "deepseek-v4-pro", "deepseek-v4-flash");
        router.begin_task("rename a variable");

        // A screenshot read mid-task: the task stays on flash, with only its routing notice.
        let task_model = router.model_for(Purpose::Task);
        assert_eq!(
            notices_of(&*router, request(task_model, true)).await,
            ["简单任务，交给快速模型 deepseek-v4-flash"]
        );
        assert_eq!(
            router.model_for(Purpose::Task).as_deref(),
            Some("deepseek-v4-flash")
        );
        assert!(router.state().routed_fast);
        assert!(router.verification_failed().is_none());

        // Once compaction has replaced the image, a failure escalates as usual.
        let task_model = router.model_for(Purpose::Task);
        assert!(
            notices_of(&*router, request(task_model, false))
                .await
                .is_empty()
        );
        assert!(router.verification_failed().is_some());
        assert_eq!(
            router.model_for(Purpose::Task).as_deref(),
            Some("deepseek-v4-pro")
        );
    }

    #[test]
    fn sub_agents_and_background_work_leave_the_task_and_its_notice() {
        let router = self::router(Some("deepseek-v4-flash"));
        router.begin_task_with_images("look at this", true);

        // Background work switches this one request; its notice is never shown,
        // so the choice is not remembered either.
        let (vision, notice) = router
            .vision_fallback("premium", Caller::Background)
            .unwrap();
        assert_eq!(vision, "deepseek-v4-flash");
        assert!(notice.unwrap().contains("本次请求改用 deepseek-v4-flash"));
        assert_eq!(router.model_for(Purpose::Task).as_deref(), Some("premium"));

        // A sub-agent's notice is shown (as its `[id] …` line) and remembered, but
        // the main task stays on its model.
        let (_, notice) = router.vision_fallback("premium", Caller::SubAgent).unwrap();
        assert!(notice.unwrap().contains("之后带图片的请求都改用"));
        assert_eq!(router.model_for(Purpose::Task).as_deref(), Some("premium"));

        // The session's own request moves the task, without a second notice.
        assert_eq!(
            router.vision_fallback("premium", Caller::Session),
            Some(("deepseek-v4-flash".to_owned(), None))
        );
        assert_eq!(
            router.model_for(Purpose::Task).as_deref(),
            Some("deepseek-v4-flash")
        );
    }

    #[test]
    fn a_pinned_model_is_never_replaced_silently() {
        let router = self::router(Some("deepseek-v4-flash"));
        router.pin_next_task("main").unwrap();
        router.begin_task_with_images("look at this", true);
        assert_eq!(router.model_for(Purpose::Task).as_deref(), Some("premium"));

        // The first choice also says it is kept for later requests ...
        let (vision, notice) = router.vision_fallback("premium", Caller::Session).unwrap();
        assert_eq!(vision, "deepseek-v4-flash");
        assert_eq!(
            notice.as_deref(),
            Some(
                "premium（/model next 指定）可能不支持图片；本任务改用 deepseek-v4-flash，之后带图片的请求也都用它（切换模型前不再提示）"
            )
        );
        assert_eq!(
            router.model_for(Purpose::Task).as_deref(),
            Some("deepseek-v4-flash")
        );

        // ... and a later pinned task still hears about its replacement.
        router.end_task(true);
        router.pin_next_task("main").unwrap();
        router.begin_task_with_images("look again", true);
        let (_, notice) = router.vision_fallback("premium", Caller::Session).unwrap();
        assert_eq!(
            notice.as_deref(),
            Some("premium（/model next 指定）可能不支持图片；本任务改用 deepseek-v4-flash")
        );
    }

    #[tokio::test]
    async fn sub_agent_images_do_not_move_the_task_off_the_fast_model() {
        // The main model can see images, the fast model cannot.
        let url = rejecting_server().await;
        let router = router_at(&url, "claude-sonnet-4-5", "deepseek-v4-pro");
        router.begin_task("rename a variable");
        assert_eq!(
            router.model_for(Purpose::Task).as_deref(),
            Some("deepseek-v4-pro")
        );

        // A sub-agent reading a screenshot, on the task's model: its own request
        // switches, the task does not.
        let notices = notices_of(&*router.sub_agents(), request(None, true)).await;
        assert_eq!(
            notices,
            [
                "deepseek-v4-pro 可能不支持图片；之后带图片的请求都改用 claude-sonnet-4-5（切换模型前不再提示）"
            ]
        );
        assert_eq!(
            router.model_for(Purpose::Task).as_deref(),
            Some("deepseek-v4-pro")
        );
        assert!(!router.state().task_images);

        // The session's own image moves the task to the main model.
        let task_model = router.model_for(Purpose::Task);
        assert!(
            notices_of(&*router, request(task_model, true))
                .await
                .is_empty()
        );
        assert_eq!(
            router.model_for(Purpose::Task).as_deref(),
            Some("claude-sonnet-4-5")
        );
        assert!(router.state().task_images);
    }

    #[tokio::test]
    async fn a_missing_fast_model_is_asked_for_once_by_any_caller() {
        let url = answering_server(
            b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        )
        .await;
        let router = router_at(&url, "deepseek-v4-pro", "deepseek-v4-flash");
        router.begin_task("rename a variable");
        let missing =
            "模型 deepseek-v4-flash 不存在（请检查 model_fast）；本次请求改用 deepseek-v4-pro";
        let fast = || request(Some("deepseek-v4-flash".into()), false);
        let notices = notices_of(&*router.sub_agents(), fast()).await;
        assert!(notices.contains(&missing.to_owned()), "{notices:?}");
        assert_eq!(
            router.state().missing_fast.as_deref(),
            Some("deepseek-v4-flash")
        );
        // The task stays where it was: only the session moves it.
        assert_eq!(
            router.model_for(Purpose::Task).as_deref(),
            Some("deepseek-v4-flash")
        );
        // Later requests for it, from any caller, go straight to the main model: a
        // request that reached the fast model would 404 and say so again.
        for caller in [router.sub_agents(), router.background()] {
            let notices = notices_of(&*caller, fast()).await;
            assert!(
                !notices.iter().any(|notice| notice.contains("不存在")),
                "{notices:?}"
            );
        }
    }

    #[tokio::test]
    async fn only_the_session_falls_back_for_the_task() {
        let url = overloaded_server().await;
        let router = router_at(&url, "deepseek-v4-pro", "deepseek-v4-flash");
        router.begin_task("rename a variable");
        let this_request_only =
            "模型 deepseek-v4-flash 过载或被限流；本次请求改用 deepseek-v4-pro".to_owned();

        // A sub-agent on the task's model, background work on the fast model (the
        // task's model too) and detached work each switch only their own request.
        let callers = [router.sub_agents(), router.background(), router.detached()];
        for caller in &callers {
            let notices = notices_of(&**caller, request(None, false)).await;
            assert!(notices.contains(&this_request_only), "{notices:?}");
            assert_eq!(
                router.model_for(Purpose::Task).as_deref(),
                Some("deepseek-v4-flash")
            );
            assert!(!router.state().fell_back);
        }

        // The session's own request falls back for the rest of the task.
        let task_model = router.model_for(Purpose::Task);
        let notices = notices_of(&*router, request(task_model, false)).await;
        assert!(
            notices.contains(
                &"模型 deepseek-v4-flash 过载或被限流；改用 deepseek-v4-pro 继续".to_owned()
            ),
            "{notices:?}"
        );
        assert_eq!(
            router.model_for(Purpose::Task).as_deref(),
            Some("deepseek-v4-pro")
        );
        assert!(router.state().fell_back);

        // The task's one fallback is used up, but a sub-agent on the task's model
        // still switches its own request, and the task stays where it is.
        let notices = notices_of(&*router.sub_agents(), request(None, false)).await;
        assert!(
            notices.contains(
                &"模型 deepseek-v4-pro 过载或被限流；本次请求改用 deepseek-v4-flash".to_owned()
            ),
            "{notices:?}"
        );
        assert_eq!(
            router.model_for(Purpose::Task).as_deref(),
            Some("deepseek-v4-pro")
        );
    }

    #[tokio::test]
    async fn detached_work_leaves_the_image_notice_to_the_session() {
        let url = rejecting_server().await;
        let router = router_at(&url, "deepseek-v4-pro", "deepseek-v4-flash");
        router.begin_task("refactor the parser");

        // Detached work (the done review, a sub-agent's compaction) has its
        // notices dropped: it switches this request only and does not remember
        // the choice.
        let notices = notices_of(&*router.detached(), request(None, true)).await;
        assert_eq!(
            notices,
            ["deepseek-v4-pro 可能不支持图片；本次请求改用 deepseek-v4-flash"]
        );
        assert!(router.state().vision.is_none());
        assert_eq!(
            router.model_for(Purpose::Task).as_deref(),
            Some("deepseek-v4-pro")
        );

        // So the session's first switch is still announced.
        let task_model = router.model_for(Purpose::Task);
        assert_eq!(
            notices_of(&*router, request(task_model, true)).await,
            [
                "deepseek-v4-pro 可能不支持图片；之后带图片的请求都改用 deepseek-v4-flash（切换模型前不再提示）"
            ]
        );
    }

    #[test]
    fn unknown_fast_model_is_billed_like_the_main_model() {
        let provider = HttpProvider::new(
            Protocol::Openai,
            "http://127.0.0.1:9/v1",
            "claude-sonnet-4-5".into(),
            "key",
        )
        .unwrap();
        let router = ModelRouter::new(Arc::new(provider), Some("local-fast".into()), None);
        assert_eq!(
            router.prices("local-fast"),
            router.prices("claude-sonnet-4-5")
        );
        assert_eq!(
            router.prices("claude-haiku-4-5").map(|p| p.input),
            Some(1.0)
        );
    }

    #[test]
    fn reported_cost_provider_does_not_use_builtin_prices() {
        let provider = HttpProvider::new(
            Protocol::Openai,
            "https://openrouter.ai/api/v1",
            "gpt-4o".into(),
            "key",
        )
        .unwrap();
        let router = ModelRouter::new(Arc::new(provider), Some("claude-sonnet-4-5".into()), None);
        assert!(router.prices("gpt-4o").is_none());
        assert!(router.prices("claude-sonnet-4-5").is_none());
    }
}
