//! Questions nobody may be there to answer.
//!
//! In `auto` the user has left the task alone: a question with a sensible default (an
//! approval, a stalled task, the model's own question) takes it at once, without being
//! shown, and every new task tells the model not to ask (`AutoNote`). In `bypass` the
//! user lets the task run on its own but may be around: the question is shown and
//! takes its default once it has waited (`APPROVAL_TIMEOUT` for approvals,
//! `ANSWER_TIMEOUT` for the rest). `default` and `plan` keep waiting: there the user
//! means to decide.

use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use tokio_util::sync::CancellationToken;

use crate::domain::{Error, Prompt, PromptKind, Result, UserInput};
use crate::engine::turn::TurnHook;
use crate::safety::permission::{Mode, ModeSource};
use crate::session::Session;

/// How long an unattended session waits for an answer to a question (the model's
/// own, a stalled task, a plan) before taking the default. Long enough for a reply
/// that takes some reading: in the trace a quarter of the answers to the model's
/// questions came after 3 minutes (0098).
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// How long an unattended session waits for an approval before refusing it. Shorter
/// than `ANSWER_TIMEOUT`: refusing is the safe default, and the model goes on another
/// way, so a long wait only holds the task (0098).
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(3 * 60);

/// How long an unattended session waits for an answer to `kind` of prompt.
fn timeout_for(kind: PromptKind) -> Duration {
    match kind {
        PromptKind::Approval => APPROVAL_TIMEOUT,
        PromptKind::Line | PromptKind::Confirm => ANSWER_TIMEOUT,
    }
}

/// Whether the mode means nobody needs to be at the terminal.
pub fn unattended(mode: Mode) -> bool {
    matches!(mode, Mode::Auto | Mode::Bypass)
}

/// Whether the mode means nobody is at the terminal at all: every question with a
/// default takes it at once, without being shown.
pub fn asks_nobody(mode: Mode) -> bool {
    mode == Mode::Auto
}

/// What a new task in `auto` tells the model. It overrides instructions and
/// preferences that ask for a confirmation first: in a cove-lite task the model ended
/// its turn on acceptance criteria to confirm and stood still until the user came back
/// (0099).
pub const AUTO_NOTE: &str = "[auto mode] The user has left this task to run on its own and will not answer: questions to the user (the question tool, a plan to approve) get no reply. Do not ask for confirmation, a choice or more information, and do not end your turn waiting for one, also where instructions or preferences say to confirm first. Choose the most reasonable option yourself, note the assumptions in the final summary, and keep going until the task is done. Approvals are not needed in this mode; what is still refused (blocked commands, deny rules) is refused for good: go another way.";

/// Tells the model, at the start of each task the user left in `auto`, that nobody
/// will answer it (`AUTO_NOTE`).
pub struct AutoNote {
    mode: ModeSource,
}

impl AutoNote {
    pub fn new(mode: ModeSource) -> Self {
        Self { mode }
    }
}

impl TurnHook for AutoNote {
    fn task_note<'a>(&'a self, _session: &'a Session) -> BoxFuture<'a, Option<String>> {
        let note = asks_nobody((self.mode)()).then(|| AUTO_NOTE.to_owned());
        Box::pin(async move { note })
    }
}

/// The words for `timeout` in the notes: "10 分钟", or seconds below a minute.
pub fn wait_words(timeout: Duration) -> String {
    if timeout.as_secs() >= 60 {
        format!("{} 分钟", timeout.as_secs() / 60)
    } else {
        format!("{} 秒", timeout.as_secs())
    }
}

/// How a call that needed approval, and got no answer, is refused: the model hears it
/// and goes on another way.
pub fn denied(description: &str) -> Error {
    Error::Denied(format!(
        "{description}；{}没有人回应，按拒绝处理。换一种不需要批准的做法继续；做不到的，在最后的总结里写明需要用户做什么",
        wait_words(APPROVAL_TIMEOUT)
    ))
}

/// The question with what happens if nobody answers, on the line above the one the
/// answer is typed on (inside an approval's frame).
fn with_fallback(text: &str, fallback: &str, timeout: Duration) -> String {
    let note = format!("（{}内没有回答将{fallback}）", wait_words(timeout));
    match text.rsplit_once('\n') {
        Some((head, last)) => format!("{head}\n{note}\n{last}"),
        None => format!("{note}\n{text}"),
    }
}

/// The terminal's input, giving up on questions with a default: at once when nobody is
/// there (`asks_nobody`), or when the session runs unattended (`unattended`) and nobody
/// answered in time (`timeout_for`).
pub struct Unattended {
    inner: Arc<dyn UserInput>,
    mode: ModeSource,
    /// One wait for every kind of prompt instead of `timeout_for`, for tests.
    timeout_override: Option<Duration>,
}

impl Unattended {
    pub fn new(inner: Arc<dyn UserInput>, mode: ModeSource) -> Self {
        Self {
            inner,
            mode,
            timeout_override: None,
        }
    }

    /// A shorter wait for every kind of prompt, for tests.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout_override = Some(timeout);
        self
    }
}

impl UserInput for Unattended {
    fn allows_questions(&self) -> bool {
        self.inner.allows_questions()
    }

    fn tool_call_started(&self, id: &str, name: &str, input: &serde_json::Value) {
        self.inner.tool_call_started(id, name, input);
    }

    fn tool_call_finished(&self, id: &str) {
        self.inner.tool_call_finished(id);
    }

    fn ask_prompt(
        &self,
        prompt: Prompt,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<String>> {
        self.inner.ask_prompt(prompt, cancel)
    }

    fn answer(&self, prompt: String, cancel: CancellationToken) -> BoxFuture<'_, Result<String>> {
        self.inner.answer(prompt, cancel)
    }

    fn ask_or_fallback(
        &self,
        mut prompt: Prompt,
        fallback: String,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Option<String>>> {
        Box::pin(async move {
            if asks_nobody((self.mode)()) {
                return if cancel.is_cancelled() {
                    Err(Error::Cancelled)
                } else {
                    Ok(None)
                };
            }
            if prompt.kind != PromptKind::Approval && !self.inner.allows_questions() {
                return if cancel.is_cancelled() {
                    Err(Error::Cancelled)
                } else {
                    Ok(None)
                };
            }
            let timeout = self
                .timeout_override
                .unwrap_or_else(|| timeout_for(prompt.kind));
            if unattended((self.mode)()) {
                prompt.text = with_fallback(&prompt.text, &fallback, timeout);
            }
            // Its own token, so that giving up withdraws the question from the
            // terminal the way a cancellation does.
            let asking = cancel.child_token();
            let answer = self.inner.ask_prompt(prompt, asking.clone());
            tokio::pin!(answer);
            loop {
                tokio::select! {
                    answer = &mut answer => {
                        // The plain terminal reader cancels the token it was given on
                        // Esc or Ctrl+C, meaning the whole call: pass that on.
                        if matches!(answer, Err(Error::Cancelled)) && asking.is_cancelled() {
                            cancel.cancel();
                        }
                        return answer.map(Some);
                    }
                    () = tokio::time::sleep(timeout) => {
                        // The user may have switched modes while the question waited:
                        // only a session that is unattended now gives up.
                        if !unattended((self.mode)()) {
                            continue;
                        }
                        asking.cancel();
                        // An answer given just as the wait ran out still counts.
                        if let Ok(given) = answer.await {
                            return Ok(Some(given));
                        }
                        return if cancel.is_cancelled() {
                            Err(Error::Cancelled)
                        } else {
                            Ok(None)
                        };
                    }
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// Never answers; keeps the prompts it was shown.
    #[derive(Default)]
    struct Silent(Mutex<Vec<String>>);

    impl UserInput for Silent {
        fn answer(
            &self,
            prompt: String,
            cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<String>> {
            self.0.lock().unwrap().push(prompt);
            Box::pin(async move {
                cancel.cancelled().await;
                Err(Error::Cancelled)
            })
        }
    }

    struct NoQuestions;

    impl UserInput for NoQuestions {
        fn allows_questions(&self) -> bool {
            false
        }

        fn answer(&self, _: String, _: CancellationToken) -> BoxFuture<'_, Result<String>> {
            Box::pin(async { Err(Error::InputClosed) })
        }
    }

    struct Replies(&'static str);

    impl UserInput for Replies {
        fn answer(&self, _: String, _: CancellationToken) -> BoxFuture<'_, Result<String>> {
            let reply = self.0.to_owned();
            Box::pin(async move { Ok(reply) })
        }
    }

    fn source(mode: &Arc<Mutex<Mode>>) -> ModeSource {
        let mode = mode.clone();
        Arc::new(move || *mode.lock().unwrap())
    }

    const SHORT: Duration = Duration::from_millis(50);

    #[test]
    fn approvals_wait_three_minutes_and_other_questions_ten() {
        assert_eq!(timeout_for(PromptKind::Approval), Duration::from_secs(180));
        assert_eq!(timeout_for(PromptKind::Confirm), Duration::from_secs(600));
        assert_eq!(timeout_for(PromptKind::Line), Duration::from_secs(600));
        match denied("write x") {
            Error::Denied(message) => assert!(message.contains("3 分钟没有人回应"), "{message}"),
            other => panic!("{other:?}"),
        }
    }

    /// Answers at once; keeps the prompts it was shown.
    #[derive(Default)]
    struct Recorder(Mutex<Vec<String>>);

    impl UserInput for Recorder {
        fn answer(&self, prompt: String, _: CancellationToken) -> BoxFuture<'_, Result<String>> {
            self.0.lock().unwrap().push(prompt);
            Box::pin(async { Ok("y".to_owned()) })
        }
    }

    #[tokio::test]
    async fn an_unattended_session_names_the_wait_of_each_kind_of_prompt() {
        let recorder = Arc::new(Recorder::default());
        let mode = Arc::new(Mutex::new(Mode::Bypass));
        let input = Unattended::new(recorder.clone(), source(&mode));
        let approval =
            Prompt::approval("需要批准\nwrite x\n是否允许？[y/N] ", vec!['y'], Vec::new());
        input
            .ask_or_fallback(approval, "按拒绝处理".into(), CancellationToken::new())
            .await
            .unwrap();
        input
            .ask_or_fallback(
                Prompt::line("q"),
                "让模型自行决定".into(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let shown = recorder.0.lock().unwrap().clone();
        assert!(
            shown[0].contains("（3 分钟内没有回答将按拒绝处理）"),
            "{:?}",
            shown[0]
        );
        assert!(
            shown[1].contains("（10 分钟内没有回答将让模型自行决定）"),
            "{:?}",
            shown[1]
        );
    }

    #[tokio::test]
    async fn an_unattended_session_takes_the_default_when_nobody_answers() {
        let silent = Arc::new(Silent::default());
        let mode = Arc::new(Mutex::new(Mode::Bypass));
        let input = Unattended::new(silent.clone(), source(&mode)).with_timeout(SHORT);
        let prompt = Prompt::approval("需要批准\nwrite x\n是否允许？[y/N] ", vec!['y'], Vec::new());
        let answer = input
            .ask_or_fallback(prompt, "按拒绝处理".into(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(answer, None);
        // The note sits above the line the answer is typed on.
        let shown = silent.0.lock().unwrap()[0].clone();
        assert!(
            shown.ends_with("write x\n（0 秒内没有回答将按拒绝处理）\n是否允许？[y/N] "),
            "{shown:?}"
        );
    }

    /// Auto: nobody is there, so the question is not even shown, and nothing waits.
    #[tokio::test]
    async fn auto_takes_the_default_at_once_without_showing_the_question() {
        let recorder = Arc::new(Recorder::default());
        let mode = Arc::new(Mutex::new(Mode::Auto));
        // A wait far longer than the test may take: answering at once is the point.
        let input = Unattended::new(recorder.clone(), source(&mode))
            .with_timeout(Duration::from_secs(3600));
        let approval =
            Prompt::approval("需要批准\nwrite x\n是否允许？[y/N] ", vec!['y'], Vec::new());
        for prompt in [approval, Prompt::line("q"), Prompt::confirm("ok?", &['y'])] {
            let answer = tokio::time::timeout(
                SHORT * 6,
                input.ask_or_fallback(prompt, "x".into(), CancellationToken::new()),
            )
            .await
            .expect("auto waited for an answer")
            .unwrap();
            assert_eq!(answer, None);
        }
        assert!(recorder.0.lock().unwrap().is_empty());
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(matches!(
            input
                .ask_or_fallback(Prompt::line("q"), "x".into(), cancel)
                .await,
            Err(Error::Cancelled)
        ));
    }

    #[tokio::test]
    async fn only_auto_tells_the_model_nobody_will_answer() {
        let session = Session::new(".".into(), "anthropic".into(), "m".into(), None);
        for (mode, told) in [
            (Mode::Auto, true),
            (Mode::Bypass, false),
            (Mode::Default, false),
            (Mode::Plan, false),
        ] {
            let note = AutoNote::new(crate::safety::permission::fixed(mode))
                .task_note(&session)
                .await;
            assert_eq!(note.is_some(), told, "{mode:?}");
        }
        assert!(AUTO_NOTE.contains("Do not ask for confirmation"));
    }

    #[tokio::test]
    async fn an_attended_session_keeps_waiting() {
        let mode = Arc::new(Mutex::new(Mode::Default));
        let input = Unattended::new(Arc::new(Silent::default()), source(&mode)).with_timeout(SHORT);
        let waiting =
            input.ask_or_fallback(Prompt::line("q"), "x".into(), CancellationToken::new());
        assert!(
            tokio::time::timeout(SHORT * 6, waiting).await.is_err(),
            "default mode gave up on the question"
        );
        // A question asked without a default never gives up either.
        *mode.lock().unwrap() = Mode::Auto;
        let plain = input.ask_prompt(Prompt::line("q"), CancellationToken::new());
        assert!(tokio::time::timeout(SHORT * 6, plain).await.is_err());
    }

    #[tokio::test]
    async fn a_session_switched_to_auto_while_waiting_gives_up_at_the_next_check() {
        let mode = Arc::new(Mutex::new(Mode::Default));
        let input = Unattended::new(Arc::new(Silent::default()), source(&mode)).with_timeout(SHORT);
        let switch = {
            let mode = mode.clone();
            async move {
                tokio::time::sleep(SHORT * 2).await;
                *mode.lock().unwrap() = Mode::Auto;
            }
        };
        let (answer, ()) = tokio::join!(
            input.ask_or_fallback(Prompt::line("q"), "x".into(), CancellationToken::new()),
            switch
        );
        assert_eq!(answer.unwrap(), None);
    }

    #[tokio::test]
    async fn a_frontend_without_questions_takes_nonapproval_fallbacks_immediately() {
        let input = Unattended::new(Arc::new(NoQuestions), Arc::new(|| Mode::Default));
        assert_eq!(
            input
                .ask_or_fallback(
                    Prompt::line("continue?"),
                    "let the model decide".into(),
                    CancellationToken::new()
                )
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn an_answer_or_a_cancellation_comes_through_unchanged() {
        let mode = Arc::new(Mutex::new(Mode::Bypass));
        let input = Unattended::new(Arc::new(Replies("y")), source(&mode)).with_timeout(SHORT);
        let answer = input
            .ask_or_fallback(Prompt::line("q"), "x".into(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(answer.as_deref(), Some("y"));

        let input = Unattended::new(Arc::new(Silent::default()), source(&mode))
            .with_timeout(Duration::from_secs(3600));
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(matches!(
            input
                .ask_or_fallback(Prompt::line("q"), "x".into(), cancel)
                .await,
            Err(Error::Cancelled)
        ));
    }
}
