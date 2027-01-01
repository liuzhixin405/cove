//! One-off model calls: a tool-free request, a bounded wait, the text of the reply.
//! Memory extraction, session titles, web page answers, `/init`, the setup probe,
//! compaction and the like all go through here instead of each re-implementing it.

use std::{collections::HashSet, future::Future, sync::Mutex, time::Duration};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::domain::{Block, Error, Message, ModelRequest, ModelResponse, Provider, Result};

/// A tool-free request with one user message.
pub fn text_request(
    system: impl Into<String>,
    user: impl Into<String>,
    max_output_tokens: u32,
) -> ModelRequest {
    ModelRequest {
        system: system.into(),
        messages: vec![Message::user(user)],
        tools: Vec::new(),
        max_output_tokens,
        estimated_tokens: None,
        model: None,
        cache: crate::domain::Cache::Short,
        receipt: Default::default(),
    }
}

/// The text blocks of a reply, joined.
pub fn response_text(message: &Message) -> String {
    message
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// Why a reply cannot be used as text.
#[derive(Debug, PartialEq, Eq)]
pub enum Incomplete {
    /// Cut off (the output limit, a dropped stream).
    Truncated,
    /// It asked for a tool, which a tool-free call cannot run.
    ToolUse,
    Empty,
}

impl std::fmt::Display for Incomplete {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Truncated => crate::tr!("engine.reply_truncated"),
            Self::ToolUse => crate::tr!("engine.reply_tools"),
            Self::Empty => crate::tr!("engine.reply_empty"),
        })
    }
}

/// The reply's text when it is complete, has no tool call and is not blank.
pub fn require_text(response: &ModelResponse) -> std::result::Result<String, Incomplete> {
    if !response.complete {
        return Err(Incomplete::Truncated);
    }
    if response
        .message
        .blocks
        .iter()
        .any(|block| matches!(block, Block::ToolUse { .. }))
    {
        return Err(Incomplete::ToolUse);
    }
    let text = response_text(&response.message);
    if text.trim().is_empty() {
        return Err(Incomplete::Empty);
    }
    Ok(text)
}

/// Sends `request` and waits at most `timeout`; streamed events are discarded. On timeout
/// or when `cancel` fires, the request is cancelled.
pub async fn call(
    provider: &dyn Provider,
    request: ModelRequest,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<ModelResponse> {
    let (events, mut receiver) = mpsc::channel(64);
    let drain = async move { while receiver.recv().await.is_some() {} };
    let stream = provider.stream(request, events, cancel.clone());
    let outcome = tokio::select! {
        (response, ()) = async { tokio::join!(stream, drain) } => response,
        () = tokio::time::sleep(timeout) => {
            cancel.cancel();
            Err(Error::Provider(crate::trf!("engine.timeout", timeout.as_secs())))
        }
        () = cancel.cancelled() => Err(Error::Cancelled),
    };
    outcome
}

/// Background one-off work started from hooks: each key runs once per process, and
/// shutdown waits for what is still running.
#[derive(Default)]
pub struct Background {
    claimed: Mutex<HashSet<String>>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    cancel: CancellationToken,
}

impl Background {
    /// True the first time `key` is claimed in this process.
    pub fn claim(&self, key: impl Into<String>) -> bool {
        self.claimed
            .lock()
            .is_ok_and(|mut claimed| claimed.insert(key.into()))
    }

    /// The token work spawned here should stop on: [`Background::wait`] cancels it when
    /// the work outlives its limit.
    pub fn token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Runs `work` in the background.
    pub fn spawn(&self, work: impl Future<Output = ()> + Send + 'static) {
        let handle = tokio::spawn(work);
        if let Ok(mut tasks) = self.tasks.lock() {
            tasks.retain(|task| !task.is_finished());
            tasks.push(handle);
        }
    }

    /// Lets running work finish, waiting at most `limit`; then cancels what remains (the
    /// request stops at the provider and the work ends in order) and aborts whatever has
    /// not ended 2 seconds later. A request cancelled before its reply finished reports no
    /// usage, so its spend is not in the ledger.
    pub async fn wait(&self, limit: Duration) {
        let tasks: Vec<_> = self
            .tasks
            .lock()
            .map(|mut tasks| tasks.drain(..).collect())
            .unwrap_or_default();
        if tasks.is_empty() {
            return;
        }
        let abort_handles: Vec<_> = tasks
            .iter()
            .map(tokio::task::JoinHandle::abort_handle)
            .collect();
        let mut all = futures_util::future::join_all(tasks);
        if tokio::time::timeout(limit, &mut all).await.is_err() {
            self.cancel.cancel();
            if tokio::time::timeout(Duration::from_secs(2), &mut all)
                .await
                .is_err()
            {
                for handle in abort_handles {
                    handle.abort();
                }
                let _ = all.await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::future::BoxFuture;

    fn response(blocks: Vec<Block>, complete: bool) -> ModelResponse {
        ModelResponse {
            message: Message {
                role: crate::domain::Role::Assistant,
                blocks,
                origin: crate::domain::Origin::Unknown,
            },
            usage: Default::default(),
            complete,
            usage_reported: false,
            reported_cost: None,
            model: None,
        }
    }

    #[test]
    fn only_complete_tool_free_non_blank_replies_are_text() {
        let text = |t: &str| Block::Text(t.into());
        assert_eq!(
            require_text(&response(vec![text("a"), text("b")], true)),
            Ok("ab".into())
        );
        assert_eq!(
            require_text(&response(vec![text("a")], false)),
            Err(Incomplete::Truncated)
        );
        assert_eq!(
            require_text(&response(vec![text("  ")], true)),
            Err(Incomplete::Empty)
        );
        let tool = Block::ToolUse {
            id: "1".into(),
            name: "read".into(),
            input: serde_json::json!({}),
            extra: None,
        };
        assert_eq!(
            require_text(&response(vec![text("a"), tool], true)),
            Err(Incomplete::ToolUse)
        );
    }

    struct Slow;

    impl Provider for Slow {
        fn stream(
            &self,
            _request: ModelRequest,
            events: mpsc::Sender<crate::domain::Event>,
            cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<ModelResponse>> {
            Box::pin(async move {
                let _ = events.send(crate::domain::Event::Notice("x".into())).await;
                cancel.cancelled().await;
                Err(Error::Cancelled)
            })
        }
    }

    #[tokio::test]
    async fn a_call_times_out_and_cancels_the_request() {
        let cancel = CancellationToken::new();
        let outcome = call(
            &Slow,
            text_request("s", "u", 10),
            Duration::from_millis(50),
            cancel.clone(),
        )
        .await;
        let Err(error) = outcome else {
            panic!("a slow call must time out");
        };
        assert!(error.to_string().contains("超时"), "{error}");
        assert!(cancel.is_cancelled());
    }

    #[tokio::test]
    async fn background_work_runs_once_per_key_and_is_waited_for() {
        let background = Background::default();
        assert!(background.claim("a"));
        assert!(!background.claim("a"));
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = done.clone();
        background.spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        background.wait(Duration::from_secs(5)).await;
        assert!(done.load(std::sync::atomic::Ordering::SeqCst));
        // A limit bounds the wait even when one task finishes quickly and another hangs
        // (regression test: must never double-poll a completed JoinHandle). Work that
        // listens to the token is cancelled first; work that ignores it is aborted.
        background.spawn(async {
            tokio::time::sleep(Duration::from_millis(5)).await;
        });
        let token = background.token();
        let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = stopped.clone();
        background.spawn(async move {
            token.cancelled().await;
            seen.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        background.spawn(std::future::pending());
        let started = std::time::Instant::now();
        background.wait(Duration::from_millis(50)).await;
        assert!(stopped.load(std::sync::atomic::Ordering::SeqCst));
        assert!(started.elapsed() < Duration::from_secs(4));
    }
}
