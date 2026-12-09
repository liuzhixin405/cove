//! Pure state machine governing `Agent::run_loop`'s quota, retry, compaction and
//! completion-gate transitions (`0074 P6`).
//!
//! Keeping all transition counters and retry latches here eliminates scattered boolean
//! flags in `run_loop` and lets invariants be verified exhaustively over thousands of
//! generated event sequences without I/O.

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
    RetryStream { attempt: u32 },
    Abort,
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
    max_stream_retries: u32,
    max_verify_rounds: u32,
    calls_used: u32,
    verify_failures: u32,
    overflow_retried: bool,
    malformed_retried: bool,
    stream_retries: u32,
    retry_note: Option<&'static str>,
}

impl TurnMachine {
    pub fn new(max_turns: u32, max_stream_retries: u32, max_verify_rounds: u32) -> Self {
        Self {
            max_turns,
            max_stream_retries,
            max_verify_rounds,
            calls_used: 0,
            verify_failures: 0,
            overflow_retried: false,
            malformed_retried: false,
            stream_retries: 0,
            retry_note: None,
        }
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

    /// Charges one model call for automatic compaction; returns whether quota is now full.
    #[must_use]
    pub fn note_compaction(&mut self) -> QuotaDecision {
        self.calls_used = self.calls_used.saturating_add(1);
        self.check_quota()
    }

    /// Consumes the one-shot retry note for the outgoing request, if any.
    pub fn take_retry_note(&mut self) -> Option<&'static str> {
        self.retry_note.take()
    }

    /// Decides how to handle a failed streaming call.
    #[must_use]
    pub fn on_stream_error(
        &mut self,
        context_overflow: bool,
        interrupted_stream: bool,
    ) -> StreamErrorDecision {
        if context_overflow && !self.overflow_retried {
            self.overflow_retried = true;
            self.calls_used = self.calls_used.saturating_add(1);
            return StreamErrorDecision::RecoverOverflow;
        }
        if interrupted_stream && self.stream_retries < self.max_stream_retries {
            self.stream_retries += 1;
            return StreamErrorDecision::RetryStream {
                attempt: self.stream_retries,
            };
        }
        StreamErrorDecision::Abort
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
            let max_stream = ((rng.next() % 4) + 1) as u32;
            let max_verify = ((rng.next() % 4) + 1) as u32;
            let mut machine = TurnMachine::new(max_turns, max_stream, max_verify);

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
                        // Compaction
                        let _ = machine.note_compaction();
                    }
                    1 => {
                        // Stream error
                        let overflow = rng.next().is_multiple_of(2);
                        let interrupted = rng.next().is_multiple_of(2);
                        match machine.on_stream_error(overflow, interrupted) {
                            StreamErrorDecision::RecoverOverflow => {
                                overflow_recoveries += 1;
                                assert!(
                                    overflow_recoveries <= 1,
                                    "seq {seq}: overflow recovered more than once"
                                );
                            }
                            StreamErrorDecision::RetryStream { attempt } => {
                                consecutive_stream_retries += 1;
                                assert_eq!(attempt, consecutive_stream_retries);
                                assert!(
                                    consecutive_stream_retries <= max_stream,
                                    "seq {seq}: exceeded stream retry cap"
                                );
                            }
                            StreamErrorDecision::Abort => break,
                        }
                    }
                    2 => {
                        // Malformed / truncated response
                        consecutive_stream_retries = 0;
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
                        consecutive_malformed_retries = 0;
                        assert_eq!(machine.on_response(true, true, true), ReplyDecision::Accept);
                        assert!(machine.take_retry_note().is_none());
                    }
                    _ => {
                        // Valid idle response -> finish gates
                        consecutive_stream_retries = 0;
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
        let mut machine = TurnMachine::new(50, 3, 3);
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
}
