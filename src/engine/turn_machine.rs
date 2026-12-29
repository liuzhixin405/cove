//! Pure state machine governing `Agent::run_loop`'s quota, retry, compaction and
//! completion-gate transitions (`0074 P6`).
//!
//! Keeping all transition counters and retry latches here eliminates scattered boolean
//! flags in `run_loop` and lets invariants be verified exhaustively over thousands of
//! generated event sequences without I/O.

use std::time::{Duration, Instant};

use crate::safety::verify::Outcome;

pub const TRUNCATED_RETRY: &str = "[automatic retry: your previous reply hit the output token limit and was discarded; no tools ran. Redo it with shorter output: split large file contents across several smaller write/edit calls.]";
pub const MALFORMED_RETRY: &str = "[automatic retry: your previous reply was discarded because it had no valid assistant content or its tool calls had missing, duplicate or non-object id/input; no tools ran. Reply again.]";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotaDecision {
    Proceed,
    Exhausted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamErrorDecision {
    RecoverOverflow,
    /// Send the request again after `wait`; `waited` is how long the requests have
    /// been failing so far, and `attempt` counts the retries since the last reply.
    RetryStream {
        attempt: u32,
        wait: Duration,
        waited: Duration,
    },
    Abort,
}

/// The longest pause between two retries of a failing request.
const RETRY_WAIT_CAP: Duration = Duration::from_secs(60);
/// The shortest pause after a rate limit (HTTP 429), whose server-named wait the
/// provider already kept: quick resends are what gets an account limited.
const RATE_LIMIT_WAIT: Duration = Duration::from_secs(60);

/// Unattended (auto mode) retries never give up; past this long of failing the
/// pause grows from 5 to 10 minutes.
const UNATTENDED_LONG: Duration = Duration::from_secs(60 * 60);
const UNATTENDED_WAIT: Duration = Duration::from_secs(5 * 60);
const UNATTENDED_LONG_WAIT: Duration = Duration::from_secs(10 * 60);

/// The pause before an unattended retry: the usual schedule inside `window`, then
/// `UNATTENDED_WAIT` until `UNATTENDED_LONG`, then `UNATTENDED_LONG_WAIT`. A rate
/// limit skips the short pauses: quick resends are what gets an account limited.
fn unattended_wait(
    attempt: u32,
    waited: Duration,
    window: Duration,
    rate_limited: bool,
) -> Duration {
    let usual = retry_wait(attempt);
    if !rate_limited && waited + usual <= window {
        usual
    } else if waited < UNATTENDED_LONG {
        UNATTENDED_WAIT
    } else {
        UNATTENDED_LONG_WAIT
    }
}

/// 2 s, 4 s, 8 s ... doubling up to `RETRY_WAIT_CAP`.
fn retry_wait(attempt: u32) -> Duration {
    Duration::from_secs(1_u64 << attempt.min(6)).min(RETRY_WAIT_CAP)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyProblem {
    Truncated,
    NotAssistant,
    InvalidToolCalls,
}

impl ReplyProblem {
    pub fn retry_note(self) -> &'static str {
        match self {
            Self::Truncated => TRUNCATED_RETRY,
            Self::NotAssistant | Self::InvalidToolCalls => MALFORMED_RETRY,
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Truncated => "模型输出被截断（truncated），本次回复中的工具都没有执行",
            Self::NotAssistant => "模型没有返回助手回复",
            Self::InvalidToolCalls => "工具调用的 ID 或输入无效或重复，没有执行任何工具",
        }
    }

    /// What the user can do once the retry also failed.
    pub fn next_step(self) -> &'static str {
        match self {
            Self::Truncated => {
                "可用 /config max_output_tokens <数值> 调大输出上限，再输入 /continue 重试"
            }
            Self::NotAssistant | Self::InvalidToolCalls => {
                "输入 /continue 重试；反复出现时用 /model <名称> 换一个模型"
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyDecision {
    Accept,
    RetryOnce(ReplyProblem),
    Fail(ReplyProblem),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleGate {
    AwaitBackgroundJobs,
    SendNudge,
    RunVerification,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifyDecision {
    /// Verification passed (or no verifier configured): run end-of-task review if any.
    ProceedToReview,
    /// Verification failed and retry budget remains: feed failure back to model.
    FeedBackFailure,
    /// Verification skipped (`Ctrl+S`), not run, or retry budget exhausted: finish without review.
    FinishWithoutReview,
}

#[derive(Clone, Debug)]
pub struct TurnMachine {
    max_turns: u32,
    /// How long requests may keep failing transiently before the task gives up.
    retry_window: Duration,
    /// Nobody is at the terminal (auto mode): transient failures are retried until
    /// the service answers or the task is cancelled, with growing pauses.
    unattended: bool,
    max_verify_rounds: u32,
    calls_used: u32,
    verify_failures: u32,
    overflow_retried: bool,
    malformed_retried: bool,
    stream_retries: u32,
    /// When the current run of transient failures began; cleared by a reply.
    failing_since: Option<Instant>,
    retry_note: Option<&'static str>,
}

impl TurnMachine {
    pub fn new(max_turns: u32, retry_window: Duration, max_verify_rounds: u32) -> Self {
        Self {
            max_turns,
            retry_window,
            unattended: false,
            max_verify_rounds,
            calls_used: 0,
            verify_failures: 0,
            overflow_retried: false,
            malformed_retried: false,
            stream_retries: 0,
            failing_since: None,
            retry_note: None,
        }
    }

    /// Whether transient failures are retried without end (auto mode). Set before
    /// each decision, so a mode switched mid-task applies from the next failure.
    pub fn set_unattended(&mut self, unattended: bool) {
        self.unattended = unattended;
    }

    pub fn calls_used(&self) -> u32 {
        self.calls_used
    }

    /// Whether the upcoming model request can proceed under the current quota.
    #[must_use]
    pub fn check_quota(&self) -> QuotaDecision {
        if self.calls_used >= self.max_turns {
            QuotaDecision::Exhausted
        } else {
            QuotaDecision::Proceed
        }
    }

    /// Resets `calls_used` after the user explicitly approves another `max_turns` batch.
    pub fn extend_quota(&mut self) {
        self.calls_used = 0;
    }

    /// Charges one model call for automatic compaction, which succeeded; returns
    /// whether quota is now full.
    #[must_use]
    pub fn note_compaction(&mut self) -> QuotaDecision {
        self.stream_retries = 0;
        self.failing_since = None;
        self.calls_used = self.calls_used.saturating_add(1);
        self.check_quota()
    }

    /// Consumes the one-shot retry note for the outgoing request, if any.
    pub fn take_retry_note(&mut self) -> Option<&'static str> {
        self.retry_note.take()
    }

    /// Decides how to handle a failed model request (a task call or an automatic
    /// compaction). `transient`: the failure may be gone when the request is sent
    /// again (`provider::transient`); `now` is when it failed.
    #[must_use]
    pub fn on_stream_error(
        &mut self,
        context_overflow: bool,
        transient: bool,
        now: Instant,
    ) -> StreamErrorDecision {
        self.on_request_error(context_overflow, transient, false, now)
    }

    /// As `on_stream_error`; `rate_limited`: the service answered HTTP 429, so the
    /// retry waits at least `RATE_LIMIT_WAIT`.
    #[must_use]
    pub fn on_request_error(
        &mut self,
        context_overflow: bool,
        transient: bool,
        rate_limited: bool,
        now: Instant,
    ) -> StreamErrorDecision {
        if context_overflow && !self.overflow_retried {
            self.overflow_retried = true;
            self.calls_used = self.calls_used.saturating_add(1);
            return StreamErrorDecision::RecoverOverflow;
        }
        if !transient {
            return StreamErrorDecision::Abort;
        }
        let since = *self.failing_since.get_or_insert(now);
        let waited = now.saturating_duration_since(since);
        let attempt = self.stream_retries + 1;
        let wait = if self.unattended {
            unattended_wait(attempt, waited, self.retry_window, rate_limited)
        } else if rate_limited {
            retry_wait(attempt).max(RATE_LIMIT_WAIT)
        } else {
            retry_wait(attempt)
        };
        if !self.unattended && waited + wait > self.retry_window {
            return StreamErrorDecision::Abort;
        }
        self.stream_retries = attempt;
        StreamErrorDecision::RetryStream {
            attempt,
            wait,
            waited,
        }
    }

    /// Evaluates a completed streaming response.
    #[must_use]
    pub fn on_response(
        &mut self,
        complete: bool,
        is_assistant: bool,
        valid_tools: bool,
    ) -> ReplyDecision {
        self.stream_retries = 0;
        self.failing_since = None;
        self.calls_used = self.calls_used.saturating_add(1);
        let problem = if !complete {
            Some(ReplyProblem::Truncated)
        } else if !is_assistant {
            Some(ReplyProblem::NotAssistant)
        } else if !valid_tools {
            Some(ReplyProblem::InvalidToolCalls)
        } else {
            None
        };
        match problem {
            None => {
                self.malformed_retried = false;
                ReplyDecision::Accept
            }
            Some(kind) if self.malformed_retried => ReplyDecision::Fail(kind),
            Some(kind) => {
                self.malformed_retried = true;
                self.retry_note = Some(kind.retry_note());
                ReplyDecision::RetryOnce(kind)
            }
        }
    }

    /// Evaluates a reply without tool calls before running verification.
    #[must_use]
    pub fn on_idle_reply(&self, awaited_jobs: bool, has_nudge: bool) -> IdleGate {
        if awaited_jobs {
            IdleGate::AwaitBackgroundJobs
        } else if has_nudge {
            IdleGate::SendNudge
        } else {
            IdleGate::RunVerification
        }
    }

    /// Evaluates the outcome of end-of-turn verification.
    #[must_use]
    pub fn on_verification(&mut self, outcome: Option<Outcome>, skipped: bool) -> VerifyDecision {
        if skipped {
            return VerifyDecision::FinishWithoutReview;
        }
        match outcome {
            None | Some(Outcome::Passed) => VerifyDecision::ProceedToReview,
            Some(Outcome::NotRun) => VerifyDecision::FinishWithoutReview,
            Some(Outcome::Failed) => {
                self.verify_failures = self.verify_failures.saturating_add(1);
                if self.verify_failures < self.max_verify_rounds {
                    VerifyDecision::FeedBackFailure
                } else {
                    VerifyDecision::FinishWithoutReview
                }
            }
        }
    }

    /// The checks failed, and since then nothing ran that could change their result
    /// (no tool call that may change files or the environment, no word from the user):
    /// running them again would fail the same way, so the task ends with the failure.
    #[must_use]
    pub fn on_unchanged_failure(&mut self) -> VerifyDecision {
        self.verify_failures = self.verify_failures.max(self.max_verify_rounds);
        VerifyDecision::FinishWithoutReview
    }

    /// Whether the final review should be warned that quota is nearly exhausted.
    pub fn near_quota(&self) -> bool {
        self.calls_used.saturating_add(2) > self.max_turns
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
    }

    #[test]
    fn ten_thousand_random_event_sequences_uphold_all_loop_invariants() {
        let mut rng = Rng(0xC07E_2026_0074_0006);
        for seq in 0..10_000 {
            let max_turns = ((rng.next() % 8) + 1) as u32;
            let window = Duration::from_secs((rng.next() % 600) + 1);
            let max_verify = ((rng.next() % 4) + 1) as u32;
            let mut machine = TurnMachine::new(max_turns, window, max_verify);
            // Simulated clock: each failure takes some time, each retry waits.
            let mut now = Instant::now();
            let mut failing_since: Option<Instant> = None;

            let mut overflow_recoveries = 0_u32;
            let mut consecutive_stream_retries = 0_u32;
            let mut consecutive_malformed_retries = 0_u32;
            let mut verify_feedbacks = 0_u32;

            for _step in 0..40 {
                if machine.check_quota() == QuotaDecision::Exhausted {
                    if rng.next().is_multiple_of(3) {
                        machine.extend_quota();
                        assert_eq!(machine.calls_used(), 0);
                    } else {
                        break;
                    }
                }
                assert!(
                    machine.calls_used() < max_turns,
                    "seq {seq}: proceeded past max_turns"
                );

                match rng.next() % 6 {
                    0 => {
                        // Compaction (succeeded)
                        consecutive_stream_retries = 0;
                        failing_since = None;
                        let _ = machine.note_compaction();
                    }
                    1 => {
                        // Stream error
                        let overflow = rng.next().is_multiple_of(2);
                        let transient = rng.next().is_multiple_of(2);
                        now += Duration::from_millis(rng.next() % 200_000);
                        match machine.on_stream_error(overflow, transient, now) {
                            StreamErrorDecision::RecoverOverflow => {
                                overflow_recoveries += 1;
                                assert!(
                                    overflow_recoveries <= 1,
                                    "seq {seq}: overflow recovered more than once"
                                );
                            }
                            StreamErrorDecision::RetryStream {
                                attempt,
                                wait,
                                waited,
                            } => {
                                assert!(transient, "seq {seq}: retried a lasting error");
                                consecutive_stream_retries += 1;
                                assert_eq!(attempt, consecutive_stream_retries);
                                let since = *failing_since.get_or_insert(now);
                                assert_eq!(waited, now - since);
                                assert!(
                                    waited + wait <= window,
                                    "seq {seq}: retried past the window"
                                );
                                assert!(wait <= RETRY_WAIT_CAP);
                                now += wait;
                            }
                            StreamErrorDecision::Abort => break,
                        }
                    }
                    2 => {
                        // Malformed / truncated response
                        consecutive_stream_retries = 0;
                        failing_since = None;
                        let complete = !rng.next().is_multiple_of(3);
                        let assistant = !rng.next().is_multiple_of(4);
                        let valid = complete && assistant && false;
                        match machine.on_response(complete, assistant, valid) {
                            ReplyDecision::RetryOnce(_) => {
                                consecutive_malformed_retries += 1;
                                assert_eq!(
                                    consecutive_malformed_retries, 1,
                                    "seq {seq}: retried malformed more than once consecutively"
                                );
                                assert!(machine.take_retry_note().is_some());
                            }
                            ReplyDecision::Fail(_) => {
                                assert_eq!(consecutive_malformed_retries, 1);
                                break;
                            }
                            ReplyDecision::Accept => unreachable!(),
                        }
                    }
                    3 => {
                        // Valid tool-calling response
                        consecutive_stream_retries = 0;
                        failing_since = None;
                        consecutive_malformed_retries = 0;
                        assert_eq!(machine.on_response(true, true, true), ReplyDecision::Accept);
                        assert!(machine.take_retry_note().is_none());
                    }
                    _ => {
                        // Valid idle response -> finish gates
                        consecutive_stream_retries = 0;
                        failing_since = None;
                        consecutive_malformed_retries = 0;
                        assert_eq!(machine.on_response(true, true, true), ReplyDecision::Accept);
                        let awaited = rng.next().is_multiple_of(4);
                        let nudge = rng.next().is_multiple_of(4);
                        match machine.on_idle_reply(awaited, nudge) {
                            IdleGate::AwaitBackgroundJobs => assert!(awaited),
                            IdleGate::SendNudge => assert!(!awaited && nudge),
                            IdleGate::RunVerification => {
                                assert!(!awaited && !nudge);
                                let skipped = rng.next().is_multiple_of(6);
                                let outcome = match rng.next() % 4 {
                                    0 => None,
                                    1 => Some(Outcome::Passed),
                                    2 => Some(Outcome::Failed),
                                    _ => Some(Outcome::NotRun),
                                };
                                match machine.on_verification(outcome, skipped) {
                                    VerifyDecision::FeedBackFailure => {
                                        assert!(!skipped && outcome == Some(Outcome::Failed));
                                        verify_feedbacks += 1;
                                        assert!(
                                            verify_feedbacks < max_verify,
                                            "seq {seq}: exceeded verify feedback rounds"
                                        );
                                    }
                                    VerifyDecision::ProceedToReview => {
                                        assert!(
                                            !skipped
                                                && matches!(outcome, None | Some(Outcome::Passed))
                                        );
                                        break;
                                    }
                                    VerifyDecision::FinishWithoutReview => {
                                        assert!(
                                            skipped
                                                || outcome == Some(Outcome::NotRun)
                                                || (outcome == Some(Outcome::Failed)
                                                    && verify_feedbacks + 1 >= max_verify)
                                        );
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn an_unchanged_failure_ends_the_task_and_feeds_back_no_more() {
        let mut machine = TurnMachine::new(50, Duration::from_secs(900), 3);
        assert_eq!(
            machine.on_verification(Some(Outcome::Failed), false),
            VerifyDecision::FeedBackFailure
        );
        assert_eq!(
            machine.on_unchanged_failure(),
            VerifyDecision::FinishWithoutReview
        );
        // Spent: a later failure in the same run is not handed back either.
        assert_eq!(
            machine.on_verification(Some(Outcome::Failed), false),
            VerifyDecision::FinishWithoutReview
        );
    }

    /// Retries every failure that took `failure` to happen, until the window would
    /// be passed; returns the waits handed out.
    fn waits_until_abort(machine: &mut TurnMachine, start: Instant, failure: Duration) -> Vec<u64> {
        let mut now = start;
        let mut waits = Vec::new();
        loop {
            now += failure;
            match machine.on_stream_error(false, true, now) {
                StreamErrorDecision::RetryStream { wait, .. } => {
                    waits.push(wait.as_secs());
                    now += wait;
                }
                StreamErrorDecision::Abort => return waits,
                StreamErrorDecision::RecoverOverflow => unreachable!(),
            }
        }
    }

    #[test]
    fn unattended_retries_never_end_and_pause_longer() {
        let window = Duration::from_secs(15 * 60);
        let mut machine = TurnMachine::new(50, window, 3);
        machine.set_unattended(true);
        let start = Instant::now();
        let mut now = start;
        let mut waits = Vec::new();
        // Ten hours of an unreachable service.
        while now.duration_since(start) < Duration::from_secs(10 * 3600) {
            match machine.on_request_error(false, true, false, now) {
                StreamErrorDecision::RetryStream { wait, .. } => {
                    waits.push(wait);
                    now += wait;
                }
                other => panic!("gave up after {:?}: {other:?}", now.duration_since(start)),
            }
        }
        // The usual schedule first, unchanged.
        assert_eq!(waits[0], Duration::from_secs(2));
        let usual: Duration = waits
            .iter()
            .take_while(|wait| **wait <= RETRY_WAIT_CAP)
            .sum();
        assert!(
            usual <= window && usual + RETRY_WAIT_CAP > window,
            "{usual:?}"
        );
        assert!(waits.contains(&UNATTENDED_WAIT));
        assert_eq!(*waits.last().unwrap(), UNATTENDED_LONG_WAIT);
        assert!(waits.windows(2).all(|pair| pair[0] <= pair[1]));
        // Switched to an attended mode, the window applies again.
        machine.set_unattended(false);
        assert_eq!(
            machine.on_request_error(false, true, false, now),
            StreamErrorDecision::Abort
        );
        // A reply starts the usual schedule over.
        machine.set_unattended(true);
        let _ = machine.on_response(true, true, true);
        match machine.on_request_error(false, true, false, now) {
            StreamErrorDecision::RetryStream { wait, .. } => {
                assert_eq!(wait, Duration::from_secs(2));
            }
            other => panic!("{other:?}"),
        }
        // What a resend cannot cure still ends the task.
        assert_eq!(
            machine.on_request_error(false, false, false, now),
            StreamErrorDecision::Abort
        );
    }

    #[test]
    fn an_unattended_rate_limit_waits_minutes_from_the_start() {
        let mut machine = TurnMachine::new(50, Duration::from_secs(15 * 60), 3);
        machine.set_unattended(true);
        let start = Instant::now();
        let mut now = start;
        for _ in 0..30 {
            match machine.on_request_error(false, true, true, now) {
                StreamErrorDecision::RetryStream { wait, .. } => {
                    let expected = if now.duration_since(start) < UNATTENDED_LONG {
                        UNATTENDED_WAIT
                    } else {
                        UNATTENDED_LONG_WAIT
                    };
                    assert_eq!(wait, expected);
                    now += wait;
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn a_rate_limit_waits_at_least_a_minute_within_the_window() {
        let window = Duration::from_secs(15 * 60);
        let mut machine = TurnMachine::new(50, window, 3);
        let start = Instant::now();
        let mut now = start;
        let mut tries = 0;
        loop {
            match machine.on_request_error(false, true, true, now) {
                StreamErrorDecision::RetryStream { wait, .. } => {
                    assert!(wait >= RATE_LIMIT_WAIT, "{wait:?}");
                    tries += 1;
                    now += wait;
                }
                StreamErrorDecision::Abort => break,
                other => panic!("{other:?}"),
            }
        }
        assert!(now.duration_since(start) <= window);
        assert!((10..=15).contains(&tries), "{tries}");
    }

    #[test]
    fn transient_failures_are_retried_for_the_whole_window_then_the_task_ends() {
        let window = Duration::from_secs(15 * 60);
        let mut machine = TurnMachine::new(50, window, 3);
        let start = Instant::now();
        // Failures that happen at once (a reset connection): the window is all waiting.
        let waits = waits_until_abort(&mut machine, start, Duration::ZERO);
        assert_eq!(waits[..7], [2, 4, 8, 16, 32, 60, 60]);
        assert!(waits[6..].iter().all(|&wait| wait == 60));
        let total: u64 = waits.iter().sum();
        assert!(
            total <= window.as_secs() && total + 60 > window.as_secs(),
            "{total}"
        );

        // A reply starts the count again from the first, shortest wait.
        assert_eq!(machine.on_response(true, true, true), ReplyDecision::Accept);
        let later = start + Duration::from_secs(3600);
        assert_eq!(
            machine.on_stream_error(false, true, later),
            StreamErrorDecision::RetryStream {
                attempt: 1,
                wait: Duration::from_secs(2),
                waited: Duration::ZERO,
            }
        );

        // Slow failures (no headers for 180 s) use up the window in fewer tries.
        let mut slow = TurnMachine::new(50, window, 3);
        let waits = waits_until_abort(&mut slow, start, Duration::from_secs(180));
        assert_eq!(waits, [2, 4, 8, 16, 32]);
    }

    #[test]
    fn a_lasting_error_ends_the_task_at_once() {
        let mut machine = TurnMachine::new(50, Duration::from_secs(900), 3);
        assert_eq!(
            machine.on_stream_error(false, false, Instant::now()),
            StreamErrorDecision::Abort
        );
    }

    #[test]
    fn a_failed_reply_names_what_the_user_can_do() {
        assert!(
            ReplyProblem::Truncated
                .next_step()
                .contains("/config max_output_tokens")
        );
        for problem in [ReplyProblem::NotAssistant, ReplyProblem::InvalidToolCalls] {
            let step = problem.next_step();
            assert!(
                step.contains("/continue") && step.contains("/model"),
                "{step}"
            );
        }
    }
}
