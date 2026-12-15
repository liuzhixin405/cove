//! Questions nobody may be there to answer.
//!
//! In `auto` and `bypass` the user lets the task run on its own, so a question that
//! has a sensible default (an approval, a stalled task, the model's own question)
//! takes that default once it has waited `ANSWER_TIMEOUT`, instead of holding the task
//! until someone comes back. `default` and `plan` keep waiting: there the user means
//! to decide.

use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use tokio_util::sync::CancellationToken;

use crate::domain::{Error, Prompt, Result, UserInput};
use crate::safety::permission::{Mode, ModeSource};

/// How long an unattended session waits for an answer before taking the default.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Whether the mode means nobody needs to be at the terminal.
pub fn unattended(mode: Mode) -> bool {
    matches!(mode, Mode::Auto | Mode::Bypass)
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
        wait_words(ANSWER_TIMEOUT)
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

/// The terminal's input, giving up on questions with a default when the session runs
/// unattended (`unattended`) and nobody answered within `timeout`.
pub struct Unattended {
    inner: Arc<dyn UserInput>,
    mode: ModeSource,
    timeout: Duration,
}

impl Unattended {
    pub fn new(inner: Arc<dyn UserInput>, mode: ModeSource) -> Self {
        Self {
            inner,
            mode,
            timeout: ANSWER_TIMEOUT,
        }
    }

    /// A shorter wait, for tests.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

impl UserInput for Unattended {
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
            if unattended((self.mode)()) {
                prompt.text = with_fallback(&prompt.text, &fallback, self.timeout);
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
                    () = tokio::time::sleep(self.timeout) => {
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

    #[tokio::test]
    async fn an_unattended_session_takes_the_default_when_nobody_answers() {
        let silent = Arc::new(Silent::default());
        let mode = Arc::new(Mutex::new(Mode::Auto));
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

        *mode.lock().unwrap() = Mode::Bypass;
        let answer = input
            .ask_or_fallback(Prompt::line("q"), "x".into(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(answer, None);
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
    async fn an_answer_or_a_cancellation_comes_through_unchanged() {
        let mode = Arc::new(Mutex::new(Mode::Auto));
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
