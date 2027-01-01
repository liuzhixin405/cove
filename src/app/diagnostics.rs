//! Diagnostics: the error log (`errors.log`), the interaction trace (`trace.jsonl`),
//! the error-code catalogue and the `/doctor` checks.
//!
//! Both logs are JSON lines under the data directory, size-capped and rotated once
//! (`<name>.1`). Failed tool and model records may include bounded, key-redacted
//! error text; these logs are not safe to share without inspection.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    config::Settings,
    diagnostics::{JsonLog, classify},
    domain::{Block, Event, ModelRequest, ModelResponse, Provider, Result},
    engine::turn::TurnHook,
    session::{Session, State},
    tools::ToolOutput,
};

pub const TRACE_FILE: &str = "trace.jsonl";
pub const ERROR_FILE: &str = "errors.log";
const TRACE_LIMIT: u64 = 4 * 1024 * 1024;
const ERROR_LIMIT: u64 = 1024 * 1024;
/// Longest error text kept in the error log; trace error heads are shorter.
const MESSAGE_LIMIT: usize = 400;
const HEAD_LIMIT: usize = 160;

/// A key for display: the first and last four characters at most.
pub fn redact_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 12 {
        return "****".into();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}****{tail}")
}

/// The "sk-xxxx" style keys example configs and old setup tools wrote.
pub fn placeholder_key(key: &str) -> bool {
    let key = key.trim().to_ascii_lowercase();
    if key.contains("****") || key.starts_with('<') || key.starts_with("your") {
        return true;
    }
    if matches!(
        key.as_str(),
        "changeme" | "todo" | "xxx" | "api_key" | "apikey"
    ) {
        return true;
    }
    key.strip_prefix("sk-")
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c == 'x' || c == '.'))
}

/// One entry of the diagnostic code catalogue.
pub struct Code {
    pub code: &'static str,
    pub category: &'static str,
    pub message: &'static str,
    pub recovery: &'static str,
}

const fn code(
    code: &'static str,
    category: &'static str,
    message: &'static str,
    recovery: &'static str,
) -> Code {
    Code {
        code,
        category,
        message,
        recovery,
    }
}

/// Stable numbers: a code keeps its meaning across releases.
fn codes() -> [Code; 32] {
    [
        code(
            "E1001",
            "config",
            crate::tr!("doctor.E1001"),
            crate::tr!("doctor.E1001_hint"),
        ),
        code(
            "E1002",
            "config",
            crate::tr!("doctor.E1002"),
            crate::tr!("doctor.E1002_hint"),
        ),
        code(
            "E1003",
            "config",
            crate::tr!("doctor.E1003"),
            crate::tr!("doctor.E1003_hint"),
        ),
        code(
            "E1005",
            "config",
            crate::tr!("doctor.E1005"),
            crate::tr!("doctor.E1005_hint"),
        ),
        code(
            "E1006",
            "config",
            crate::tr!("doctor.E1006"),
            crate::tr!("doctor.E1006_hint"),
        ),
        code(
            "E1007",
            "config",
            crate::tr!("doctor.E1007"),
            crate::tr!("doctor.E1007_hint"),
        ),
        code(
            "E2001",
            "network",
            crate::tr!("doctor.E2001"),
            crate::tr!("doctor.E2001_hint"),
        ),
        code(
            "E2002",
            "network",
            crate::tr!("doctor.E2002"),
            crate::tr!("doctor.E2002_hint"),
        ),
        code(
            "E2003",
            "api",
            crate::tr!("doctor.E2003"),
            crate::tr!("doctor.E2003_hint"),
        ),
        code(
            "E2004",
            "api",
            crate::tr!("doctor.E2004"),
            crate::tr!("doctor.E2004_hint"),
        ),
        code(
            "E2005",
            "api",
            crate::tr!("doctor.E2005"),
            crate::tr!("doctor.E2005_hint"),
        ),
        code(
            "E2006",
            "api",
            crate::tr!("doctor.E2006"),
            crate::tr!("doctor.E2006_hint"),
        ),
        code(
            "E2007",
            "api",
            crate::tr!("doctor.E2007"),
            crate::tr!("doctor.E2007_hint"),
        ),
        code(
            "E2008",
            "api",
            crate::tr!("doctor.E2008"),
            crate::tr!("doctor.E2008_hint"),
        ),
        code(
            "E3001",
            "permission",
            crate::tr!("doctor.E3001"),
            crate::tr!("doctor.E3001_hint"),
        ),
        code(
            "E3002",
            "permission",
            crate::tr!("doctor.E3002"),
            crate::tr!("doctor.E3002_hint"),
        ),
        code(
            "E3004",
            "permission",
            crate::tr!("doctor.E4001"),
            crate::tr!("doctor.E4001_hint"),
        ),
        code(
            "E4002",
            "tool",
            crate::tr!("doctor.E4002"),
            crate::tr!("doctor.E4002_hint"),
        ),
        code(
            "E4004",
            "tool",
            crate::tr!("doctor.E4004"),
            crate::tr!("doctor.E4004_hint"),
        ),
        code(
            "E4005",
            "tool",
            crate::tr!("doctor.E4005"),
            crate::tr!("doctor.E4005_hint"),
        ),
        code(
            "E4008",
            "tool",
            crate::tr!("doctor.E4006"),
            crate::tr!("doctor.E4006_hint"),
        ),
        code(
            "E5001",
            "engine",
            crate::tr!("doctor.E5001"),
            crate::tr!("doctor.E5001_hint"),
        ),
        code(
            "E5002",
            "engine",
            crate::tr!("doctor.E5002"),
            crate::tr!("doctor.E5002_hint"),
        ),
        code(
            "E5003",
            "engine",
            crate::tr!("doctor.E5003"),
            crate::tr!("doctor.E5003_hint"),
        ),
        code(
            "E5007",
            "engine",
            crate::tr!("doctor.E5007"),
            crate::tr!("doctor.E5007_hint"),
        ),
        code(
            "E5008",
            "engine",
            crate::tr!("doctor.E5008"),
            crate::tr!("doctor.E5008_hint"),
        ),
        code(
            "E5009",
            "engine",
            crate::tr!("doctor.E5009"),
            crate::tr!("doctor.E5009_hint"),
        ),
        code(
            "E5010",
            "engine",
            crate::tr!("doctor.E5010"),
            crate::tr!("doctor.E5010_hint"),
        ),
        code(
            "E6001",
            "session",
            crate::tr!("doctor.E6001"),
            crate::tr!("doctor.E6001_hint"),
        ),
        code(
            "E6002",
            "session",
            crate::tr!("doctor.E6002"),
            crate::tr!("doctor.E6002_hint"),
        ),
        code(
            "E6003",
            "filesystem",
            crate::tr!("doctor.E6003"),
            crate::tr!("doctor.E6003_hint"),
        ),
        code(
            "E6004",
            "filesystem",
            crate::tr!("doctor.E6004"),
            crate::tr!("doctor.E6004_hint"),
        ),
    ]
}

pub fn lookup(code: &str) -> Option<Code> {
    codes().into_iter().find(|entry| entry.code == code)
}

/// Shared handle on both logs.
pub struct Diagnostics {
    pub trace: JsonLog,
    pub errors: JsonLog,
    secrets: Vec<String>,
}

impl Diagnostics {
    pub fn set_debug(&self, enabled: bool) {
        self.trace.set_echo(
            enabled.then_some(|line| super::ui::print_text(&format!("[debug] {line}\n"), true)),
        );
    }

    pub fn new(data_dir: &Path) -> Self {
        Self {
            trace: JsonLog::new(data_dir.join(TRACE_FILE), TRACE_LIMIT),
            errors: JsonLog::new(data_dir.join(ERROR_FILE), ERROR_LIMIT),
            secrets: Vec::new(),
        }
    }

    /// Strings never written to either log (the API key).
    pub fn with_secret(mut self, secret: &str) -> Self {
        if secret.len() >= 4 {
            self.secrets.push(secret.to_owned());
        }
        self
    }

    fn scrub(&self, text: &str, limit: usize) -> String {
        let mut text = text.to_owned();
        for secret in &self.secrets {
            text = text.replace(secret.as_str(), "****");
        }
        crate::text::clip(&text, limit, "…")
    }

    /// Records a failure in `errors.log` with its diagnostic code.
    pub fn error(&self, source: &str, message: &str) {
        let code = classify(message);
        self.errors.write(
            "error",
            json!({"source": source, "code": code, "message": self.scrub(message, MESSAGE_LIMIT)}),
        );
    }
}

/// Provider decorator writing one trace line per model call (and per compaction).
pub struct Traced {
    pub inner: Arc<dyn Provider>,
    /// The model the router gives a request that names none; a failed request has no
    /// reply to read it from.
    pub unnamed_model: Arc<dyn Fn() -> String + Send + Sync>,
    pub diagnostics: Arc<Diagnostics>,
}

impl Provider for Traced {
    fn stream(
        &self,
        request: ModelRequest,
        events: mpsc::Sender<Event>,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<ModelResponse>> {
        Box::pin(async move {
            let compaction = crate::engine::agent::compaction_mode(&request);
            let messages = request.messages.len();
            let est_tokens = request
                .estimated_tokens
                .unwrap_or_else(|| crate::engine::context::tokens(&request.messages));
            let tools = request.tools.len();
            let requested = request.model.clone();
            let started = Instant::now();
            let result = self.inner.stream(request, events, cancel.clone()).await;
            let ms = started.elapsed().as_millis() as u64;
            // The model that answered (the fast one, a fallback), else the one asked for.
            let model = result
                .as_ref()
                .ok()
                .and_then(|response| response.model.clone())
                .or(requested)
                .filter(|model| !model.is_empty())
                .unwrap_or_else(|| (self.unnamed_model)());
            let mut fields = json!({
                "model": model, "messages": messages, "est_tokens": est_tokens,
                "tools": tools, "ms": ms,
            });
            if let Ok(agent) = crate::agents::subagent::CURRENT_AGENT.try_with(Clone::clone) {
                merge(&mut fields, json!({ "agent": agent }));
            }
            if let Some(mode) = compaction {
                merge(&mut fields, json!({ "mode": mode.name() }));
                if let Ok(origin) =
                    crate::engine::agent::COMPACT_ORIGIN.try_with(|(trigger, session, task)| {
                        json!({
                            "trigger": trigger, "session_id": session, "task_id": task
                        })
                    })
                {
                    merge(&mut fields, origin);
                }
            }
            match &result {
                Ok(response) => {
                    let (calls, text) =
                        response
                            .message
                            .blocks
                            .iter()
                            .fold((0, 0), |(calls, text), block| match block {
                                Block::ToolUse { .. } => (calls + 1, text),
                                Block::Text(body) => (calls, text + body.len()),
                                _ => (calls, text),
                            });
                    let extra = json!({
                        "complete": response.complete, "in": response.usage.input,
                        "cache_read": response.usage.cache_read, "out": response.usage.output,
                        "tool_calls": calls, "content_bytes": text,
                    });
                    merge(&mut fields, extra);
                }
                Err(err) => {
                    let message = err.to_string();
                    let extra = json!({
                        "error": self.diagnostics.scrub(&message, HEAD_LIMIT),
                        "error_kind": classify(&message),
                        "cancelled": cancel.is_cancelled(),
                    });
                    merge(&mut fields, extra);
                    let retry = crate::model::provider::thinking_bound_elsewhere(err)
                        && crate::engine::agent::RETRY_SIGNED_THINKING
                            .try_with(|enabled| *enabled)
                            .unwrap_or(false);
                    if retry {
                        merge(&mut fields, json!({"retry":"drop_signed_thinking"}));
                    } else if !cancel.is_cancelled() {
                        self.diagnostics.error("model", &message);
                    }
                }
            }
            let kind = if compaction.is_some() {
                "compact"
            } else {
                "model"
            };
            self.diagnostics.trace.write(kind, fields);
            result
        })
    }
}

fn merge(target: &mut Value, extra: Value) {
    if let (Value::Object(target), Value::Object(extra)) = (target, extra) {
        target.extend(extra);
    }
}

/// Turn hook writing tool and task trace lines and recording failed tasks.
pub struct TraceHook {
    diagnostics: Arc<Diagnostics>,
    tool_started: Mutex<Option<Instant>>,
    task_started: Mutex<Option<Instant>>,
    stats: Mutex<Option<crate::engine::turn::TaskStats>>,
}

impl TraceHook {
    pub fn new(diagnostics: Arc<Diagnostics>) -> Self {
        Self {
            diagnostics,
            tool_started: Mutex::new(None),
            task_started: Mutex::new(None),
            stats: Mutex::new(None),
        }
    }

    fn elapsed(slot: &Mutex<Option<Instant>>) -> Option<u64> {
        slot.lock()
            .ok()?
            .take()
            .map(|started| started.elapsed().as_millis() as u64)
    }
}

impl TurnHook for TraceHook {
    fn compact_result(
        &self,
        session: &Session,
        trigger: &str,
        status: &str,
        before: usize,
        after: usize,
    ) {
        self.diagnostics.trace.write(
            "compact_result",
            json!({
                "session_id": session.id, "task_id": session.task_id,
                "trigger": trigger, "status": status,
                "before_tokens": before, "after_tokens": after,
            }),
        );
    }

    fn task_note<'a>(&'a self, _session: &'a Session) -> BoxFuture<'a, Option<String>> {
        if let Ok(mut slot) = self.task_started.lock() {
            *slot = Some(Instant::now());
        }
        Box::pin(async { None })
    }

    fn before_tool(&self, _name: &str, _input: &Value) -> Option<String> {
        if let Ok(mut slot) = self.tool_started.lock() {
            *slot = Some(Instant::now());
        }
        None
    }

    fn tool_note(&self, name: &str, _input: &Value, output: &ToolOutput) -> Option<String> {
        let mut fields = json!({
            "name": name,
            "ms": Self::elapsed(&self.tool_started).unwrap_or(0),
            "result_bytes": output.content.len(),
            "error": output.failed,
        });
        if output.failed {
            let head = output.content.lines().next().unwrap_or_default();
            merge(
                &mut fields,
                json!({"head": self.diagnostics.scrub(head, HEAD_LIMIT)}),
            );
        }
        self.diagnostics.trace.write("tool", fields);
        None
    }

    fn task_stats(&self, stats: &crate::engine::turn::TaskStats) {
        if let Ok(mut slot) = self.stats.lock() {
            *slot = Some(*stats);
        }
    }

    fn task_end<'a>(&'a self, session: &'a Session, completed: bool) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let reason = match &session.state {
                State::Interrupted(reason) if !completed => Some(reason.clone()),
                _ => None,
            };
            let mut fields = json!({
                // Joins the line to the session and to the task ledger (0089).
                "session_id": session.id,
                "task_id": session.task_id,
                "completed": completed,
                "messages": session.messages.len(),
                "est_tokens": crate::engine::context::tokens(&session.messages),
                "failures": session.task_failures,
                // The session's running total; `task_calls` is this run's.
                "model_calls": session.accounting.model_calls,
            });
            if let Some(stats) = self.stats.lock().ok().and_then(|mut slot| slot.take()) {
                merge(
                    &mut fields,
                    json!({
                        "task_calls": stats.model_calls,
                        "idle_max": stats.idle_max,
                        "stalled": stats.stalled,
                        "system_reused": stats.system_reused,
                    }),
                );
            }
            if let Some(ms) = Self::elapsed(&self.task_started) {
                merge(&mut fields, json!({"ms": ms}));
            }
            if let Some(reason) = &reason {
                merge(&mut fields, json!({"error_kind": classify(reason)}));
                self.diagnostics.error("task", reason);
            }
            self.diagnostics.trace.write("task", fields);
        })
    }
}

fn number(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn time_of(value: &Value) -> String {
    let stamp = text(value, "t");
    chrono::DateTime::parse_from_rfc3339(stamp)
        .map(|time| time.format("%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|_| stamp.to_owned())
}

pub fn duration(ms: u64) -> String {
    match ms {
        60_000.. => format!("{}m{:02}s", ms / 60_000, (ms % 60_000) / 1000),
        1000.. => format!("{:.1}s", ms as f64 / 1000.0),
        _ => format!("{ms}ms"),
    }
}

pub fn bytes(n: u64) -> String {
    match n {
        1_048_576.. => format!("{:.1} MB", n as f64 / 1_048_576.0),
        1024.. => format!("{:.1} KB", n as f64 / 1024.0),
        _ => format!("{n} B"),
    }
}

/// One trace entry as a compact display line.
pub fn format_trace(entry: &Value) -> String {
    let time = time_of(entry);
    let ms = duration(number(entry, "ms"));
    match text(entry, "kind") {
        kind @ ("model" | "compact") => {
            let line = crate::trf!(
                "doctor.trace_request",
                text(entry, "model"),
                number(entry, "messages"),
                number(entry, "est_tokens")
            );
            if entry.get("error").is_some() {
                let kind = if entry.get("cancelled") == Some(&Value::Bool(true)) {
                    crate::tr!("doctor.cancelled")
                } else {
                    text(entry, "error_kind")
                };
                crate::trf!("doctor.trace_failure", text(entry, "error"))
            } else {
                crate::trf!(
                    "doctor.trace_usage",
                    number(entry, "in"),
                    number(entry, "out"),
                    number(entry, "tool_calls"),
                    bytes(number(entry, "content_bytes")),
                    if entry.get("complete") == Some(&Value::Bool(false)) {
                        crate::tr!("doctor.truncated")
                    } else {
                        ""
                    }
                )
            }
        }
        "compact_result" => crate::trf!(
            "doctor.trace_compact",
            match text(entry, "trigger") {
                "manual" => crate::tr!("doctor.manual"),
                "auto" => crate::tr!("doctor.auto"),
                "boundary" => crate::tr!("doctor.boundary"),
                "overflow" => crate::tr!("doctor.overflow"),
                _ => crate::tr!("doctor.unknown"),
            },
            match text(entry, "status") {
                "applied" => crate::tr!("doctor.applied"),
                "cancelled" => crate::tr!("doctor.cancelled"),
                _ => crate::tr!("doctor.unused"),
            },
            number(entry, "before_tokens"),
            number(entry, "after_tokens"),
        ),
        "tool" => {
            let line = format!(
                "{time} tool    {}  {ms}  {}",
                text(entry, "name"),
                bytes(number(entry, "result_bytes"))
            );
            if entry.get("error") == Some(&Value::Bool(true)) {
                crate::trf!("doctor.tool_failed", text(entry, "head"))
            } else {
                line
            }
        }
        "task" => crate::trf!(
            "doctor.task",
            if entry.get("completed") == Some(&Value::Bool(true)) {
                crate::tr!("doctor.complete")
            } else if entry.get("stalled") == Some(&Value::Bool(true)) {
                crate::tr!("doctor.stalled")
            } else {
                crate::tr!("doctor.interrupted")
            },
            entry
                .get("task_calls")
                .and_then(Value::as_u64)
                .map(|calls| crate::trf!("doctor.calls"))
                .unwrap_or_default(),
            number(entry, "messages"),
            number(entry, "est_tokens"),
            number(entry, "failures"),
            entry
                .get("ms")
                .and_then(Value::as_u64)
                .map(|ms| format!("  {}", duration(ms)))
                .unwrap_or_default()
        ),
        other => format!("{time} {other} {entry}"),
    }
}

/// `/doctor trace [N]`.
pub fn trace_report(diagnostics: &Diagnostics, n: usize) -> String {
    let entries = diagnostics.trace.tail(n);
    if entries.is_empty() {
        return crate::trf!(
            "doctor.no_trace",
            crate::paths::display(diagnostics.trace.path())
        );
    }
    let mut out = crate::trf!(
        "doctor.trace",
        entries.len(),
        crate::paths::display(diagnostics.trace.path())
    );
    for entry in &entries {
        out.push_str(&format_trace(entry));
        out.push('\n');
    }
    out
}

pub fn support_report(diagnostics: &Diagnostics) -> String {
    let entries = diagnostics.errors.tail(2000);
    let mut groups = std::collections::BTreeMap::<&str, usize>::new();
    for entry in &entries {
        let code = lookup(text(entry, "code")).map_or("unknown", |known| known.code);
        *groups.entry(code).or_default() += 1;
    }
    let compact_truncated = diagnostics
        .trace
        .tail(2000)
        .iter()
        .filter(|entry| {
            entry.get("kind").and_then(Value::as_str) == Some("compact")
                && entry.get("complete").and_then(Value::as_bool) == Some(false)
        })
        .count();
    let mut report = crate::trf!(
        "doctor.support",
        crate::build_id::label(),
        std::env::consts::OS,
        std::env::consts::ARCH,
        entries.len(),
        compact_truncated
    );
    if groups.is_empty() {
        report.push_str(crate::tr!("doctor.empty"));
    }
    for (code, count) in groups {
        if let Some(known) = lookup(code) {
            report.push_str(&crate::trf!(
                "doctor.known",
                known.code,
                count,
                known.message,
                known.recovery
            ));
        } else {
            report.push_str(&crate::trf!("doctor.unclassified"));
        }
    }
    if compact_truncated > 0 {
        report.push_str(crate::tr!("doctor.cut"));
    }
    report.push_str(crate::tr!("doctor.privacy"));
    report
}

/// `/doctor errors`: recorded failures grouped by code and message.
pub fn errors_report(diagnostics: &Diagnostics) -> String {
    let entries = diagnostics.errors.tail(2000);
    if entries.is_empty() {
        return crate::trf!(
            "doctor.no_errors",
            crate::paths::display(diagnostics.errors.path())
        );
    }
    // (code, message) -> (count, last time, source)
    let mut groups: Vec<(String, String, usize, String, String)> = Vec::new();
    for entry in &entries {
        let code = text(entry, "code").to_owned();
        let message = text(entry, "message").to_owned();
        let time = time_of(entry);
        let source = text(entry, "source").to_owned();
        match groups
            .iter_mut()
            .find(|group| group.0 == code && group.1 == message)
        {
            Some(group) => {
                group.2 += 1;
                group.3 = time;
            }
            None => groups.push((code, message, 1, time, source)),
        }
    }
    groups.sort_by(|a, b| b.3.cmp(&a.3));
    let mut out = crate::trf!(
        "doctor.errors",
        entries.len(),
        groups.len(),
        crate::paths::display(diagnostics.errors.path())
    );
    for (code, message, count, time, source) in groups.iter().take(30) {
        out.push_str(&format!(
            "  {time} [{source}] {}{}{}\n",
            if code.is_empty() {
                String::new()
            } else {
                format!("{code} ")
            },
            message,
            if *count > 1 {
                format!("  x{count}")
            } else {
                String::new()
            }
        ));
        if let Some(entry) = lookup(code) {
            out.push_str(&format!("      {}: {}\n", entry.message, entry.recovery));
        }
    }
    out
}

/// `/doctor codes`.
pub fn codes_report() -> String {
    let mut out = String::from(crate::tr!("doctor.codes"));
    let mut category = "";
    for entry in codes() {
        if entry.category != category {
            category = entry.category;
            out.push_str(&format!("  [{category}]\n"));
        }
        out.push_str(&format!(
            "    {}  {} - {}\n",
            entry.code, entry.message, entry.recovery
        ));
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Ok,
    Warn,
    Fail,
    Skip,
}

pub struct Check {
    pub status: Status,
    pub name: &'static str,
    pub detail: String,
    pub code: &'static str,
}

fn check(status: Status, name: &'static str, detail: impl Into<String>) -> Check {
    Check {
        status,
        name,
        detail: detail.into(),
        code: "",
    }
}

impl Check {
    fn code(mut self, code: &'static str) -> Self {
        self.code = code;
        self
    }
}

/// What `/doctor` and `--doctor` know about the run.
pub struct DoctorInput<'a> {
    pub data_dir: &'a Path,
    pub config_path: Option<PathBuf>,
    pub settings: Option<&'a Settings>,
    /// Why the settings could not be loaded (`--doctor` only).
    pub load_error: Option<String>,
    /// Extension catalogue summary or its load error.
    pub extensions: std::result::Result<String, String>,
    pub quick: bool,
}

/// Finds an executable on PATH (with Windows extensions).
pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let extensions: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".into())
            .split(';')
            .map(str::to_owned)
            .chain([String::new()])
            .collect()
    } else {
        vec![String::new()]
    };
    std::env::split_paths(&path).find_map(|dir| {
        extensions.iter().find_map(|extension| {
            let candidate = dir.join(format!("{name}{extension}"));
            candidate.is_file().then_some(candidate)
        })
    })
}

fn version(program: &str) -> Option<String> {
    let output = std::process::Command::new(program)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    output.status.success().then(|| {
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned()
    })
}

fn config_checks(input: &DoctorInput<'_>, checks: &mut Vec<Check>) {
    match (&input.config_path, &input.load_error) {
        (_, Some(error)) => {
            let code = match classify_setup(error) {
                "" => "E1002",
                code => code,
            };
            checks.push(
                check(
                    Status::Fail,
                    "config",
                    crate::text::clip(error, MESSAGE_LIMIT, "…"),
                )
                .code(code),
            );
        }
        (Some(path), None) => checks.push(check(
            Status::Ok,
            "config",
            crate::trf!("doctor.loaded", crate::paths::display(path)),
        )),
        (None, None) => checks.push(
            check(
                Status::Warn,
                "config",
                crate::trf!(
                    "doctor.missing",
                    crate::paths::display(&input.data_dir.join("config.json"))
                ),
            )
            .code("E1001"),
        ),
    }
    if let Some(settings) = input.settings {
        for warning in &settings.warnings {
            checks.push(check(Status::Warn, "config", warning.clone()));
        }
    }
    // Placeholder keys in the file, also when loading failed.
    let raw: Option<Value> = match input.settings {
        Some(settings) => Some(settings.file.clone()),
        None => input
            .config_path
            .as_ref()
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|data| {
                let data = data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&data).to_vec();
                serde_json::from_slice(&data).ok()
            }),
    };
    if let Some(raw) = raw {
        let mut keys = vec![raw.pointer("/provider/api_key").cloned()];
        if let Some(profiles) = raw.get("profiles").and_then(Value::as_object) {
            keys.extend(
                profiles
                    .values()
                    .map(|profile| profile.pointer("/provider/api_key").cloned()),
            );
        }
        if keys
            .iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(placeholder_key)
        {
            checks.push(check(Status::Warn, "api_key", crate::tr!("doctor.masked")).code("E1007"));
        }
    }
}

fn classify_setup(error: &str) -> &'static str {
    let text = error.to_ascii_lowercase();
    if text.contains("api_key") || text.contains("api key") {
        "E1005"
    } else if text.contains("--model") {
        "E1003"
    } else if text.contains("permission_mode") {
        "E1006"
    } else {
        ""
    }
}

async fn network_check(settings: &Settings) -> Check {
    let client = match crate::model::net::apply(reqwest::Client::builder())
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(8))
        .build()
    {
        Ok(client) => client,
        Err(err) => return check(Status::Fail, "network", err.to_string()),
    };
    let started = Instant::now();
    match client.head(&settings.base_url).send().await {
        // Any HTTP answer (even 401/404) proves the endpoint is reachable.
        Ok(response) => check(
            Status::Ok,
            "network",
            crate::trf!(
                "doctor.http",
                settings.base_url,
                response.status().as_u16(),
                duration(started.elapsed().as_millis() as u64)
            ),
        ),
        Err(err) if err.is_timeout() => check(
            Status::Fail,
            "network",
            crate::trf!("doctor.timeout", settings.base_url),
        )
        .code("E2002"),
        Err(_) => check(
            Status::Fail,
            "network",
            crate::trf!("doctor.connection", settings.base_url),
        )
        .code("E2001"),
    }
}

fn data_dir_check(data_dir: &Path, workspace: Option<&Path>) -> Check {
    if !data_dir.is_dir() {
        return check(
            Status::Warn,
            "data_dir",
            crate::trf!("doctor.first", crate::paths::display(data_dir)),
        );
    }
    let probe = tempfile::NamedTempFile::new_in(data_dir);
    if probe.is_err() {
        return check(
            Status::Fail,
            "data_dir",
            crate::trf!("doctor.readonly", crate::paths::display(data_dir)),
        )
        .code("E6003");
    }
    if let (Ok(data), Some(workspace)) = (data_dir.canonicalize(), workspace)
        && data.starts_with(workspace)
    {
        return check(Status::Fail, "data_dir", crate::tr!("doctor.inside"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(data_dir).is_ok_and(|meta| meta.permissions().mode() & 0o077 != 0) {
            return check(
                Status::Warn,
                "data_dir",
                crate::trf!("doctor.private", crate::paths::display(&data_dir)),
            );
        }
    }
    check(
        Status::Ok,
        "data_dir",
        crate::trf!("doctor.writable", crate::paths::display(data_dir)),
    )
}

fn policy_check(data_dir: &Path) -> Option<Check> {
    let path = data_dir.join("policies.json");
    let data = std::fs::read(&path).ok()?;
    Some(match serde_json::from_slice::<Value>(&data) {
        Ok(_) => check(
            Status::Ok,
            "policies",
            crate::trf!("doctor.valid", crate::paths::display(&path)),
        ),
        Err(err) => check(
            Status::Fail,
            "policies",
            crate::trf!("doctor.policy", crate::paths::display(&path)),
        )
        .code("E3004"),
    })
}

/// Runs the checks; the network check is skipped when `quick`.
pub async fn doctor(input: DoctorInput<'_>) -> Vec<Check> {
    let mut checks = Vec::new();
    config_checks(&input, &mut checks);
    match input.settings {
        Some(settings) => {
            checks.push(if placeholder_key(&settings.api_key) {
                check(Status::Fail, "api_key", crate::tr!("doctor.placeholder")).code("E1007")
            } else {
                check(
                    Status::Ok,
                    "api_key",
                    crate::trf!("doctor.configured", redact_key(&settings.api_key)),
                )
            });
            checks.push(check(
                Status::Ok,
                "model",
                format!(
                    "provider={} protocol={:?} model={} base_url={} window={} profile={} permission={:?}",
                    settings.provider,
                    settings.protocol,
                    settings.model,
                    settings.base_url,
                    settings.context_window,
                    settings.profile.as_deref().unwrap_or("-"),
                    settings.permission
                ),
            ));
            if input.quick {
                checks.push(check(Status::Skip, "network", crate::tr!("doctor.quick")));
            } else {
                checks.push(network_check(settings).await);
            }
        }
        None => checks.push(check(Status::Skip, "model", crate::tr!("doctor.skipped"))),
    }
    checks.push(match version("git") {
        Some(version) => check(Status::Ok, "git", version),
        None => check(Status::Warn, "git", crate::tr!("doctor.git")).code("E4008"),
    });
    checks.push(match which("rg") {
        Some(path) => check(Status::Ok, "ripgrep", crate::paths::display(&path)),
        None => check(Status::Warn, "ripgrep", crate::tr!("doctor.rg")),
    });
    let shell = if cfg!(windows) {
        "powershell.exe"
    } else {
        "sh"
    };
    checks.push(match which(shell.trim_end_matches(".exe")) {
        Some(path) => check(
            Status::Ok,
            "shell",
            format!("{shell}：{}", crate::paths::display(&path)),
        ),
        None => check(Status::Fail, "shell", crate::trf!("doctor.shell")).code("E4005"),
    });
    checks.push(data_dir_check(
        input.data_dir,
        input.settings.map(|settings| settings.cwd.as_path()),
    ));
    checks.extend(policy_check(input.data_dir));
    checks.push(match &input.extensions {
        Ok(summary) => check(Status::Ok, "extensions", summary.clone()),
        Err(error) => check(Status::Fail, "extensions", error.clone()).code("E3004"),
    });
    checks
}

pub fn catalog_summary(catalog: &crate::extensions::Catalog, trust: bool) -> String {
    crate::trf!(
        "doctor.catalog",
        catalog.skills.len(),
        catalog.servers.len(),
        catalog.hooks.len(),
        catalog.plugins.len()
    )
}

/// `--doctor`: runs without a working configuration (that is what it diagnoses).
/// Returns false when a check failed.
pub async fn cli_doctor(cli: crate::config::Cli) -> anyhow::Result<bool> {
    let data_dir = crate::config::data_dir(&cli)?;
    let config_path = cli
        .config
        .clone()
        .or_else(|| Some(data_dir.join("config.json")).filter(|path| path.is_file()));
    let (settings, load_error) = match Settings::load(cli) {
        Ok(settings) => (Some(settings), None),
        Err(err) => (None, Some(format!("{err:#}"))),
    };
    let extensions = match &settings {
        Some(settings) => crate::extensions::Registry::open(&data_dir)
            .and_then(|registry| {
                crate::extensions::Catalog::load(
                    settings.extensions.clone(),
                    &settings.extension_base,
                    &registry,
                )
            })
            .map(|catalog| catalog_summary(&catalog, settings.trust_extensions))
            .map_err(|err| err.to_string()),
        None => Ok(crate::tr!("doctor.unchecked").into()),
    };
    let diagnostics = Diagnostics::new(&data_dir);
    let checks = doctor(DoctorInput {
        data_dir: &data_dir,
        config_path,
        settings: settings.as_ref(),
        load_error,
        extensions,
        quick: false,
    })
    .await;
    print!(
        "{}",
        crate::text::visible(&format_checks(&checks, Some(&diagnostics)))
    );
    Ok(checks.iter().all(|item| item.status != Status::Fail))
}

/// Plain-text report: one line per check, hints for failures, the last errors.
pub fn format_checks(checks: &[Check], diagnostics: Option<&Diagnostics>) -> String {
    let mut out = String::from(crate::tr!("doctor.title"));
    for item in checks {
        let tag = match item.status {
            Status::Ok => "ok",
            Status::Warn => "warn",
            Status::Fail => "FAIL",
            Status::Skip => "skip",
        };
        out.push_str(&format!(
            "  [{tag:<4}] {:<10} {}{}\n",
            item.name,
            if item.code.is_empty() {
                String::new()
            } else {
                format!("{} ", item.code)
            },
            item.detail
        ));
        if matches!(item.status, Status::Warn | Status::Fail)
            && let Some(entry) = lookup(item.code)
        {
            out.push_str(&crate::trf!("doctor.hint", entry.recovery));
        }
    }
    let failed = checks
        .iter()
        .filter(|item| item.status == Status::Fail)
        .count();
    out.push_str(&crate::trf!("doctor.total", checks.len()));
    if let Some(diagnostics) = diagnostics {
        let recent = diagnostics.errors.tail(5);
        if !recent.is_empty() {
            out.push_str(crate::tr!("doctor.recent"));
            for entry in &recent {
                out.push_str(&format!(
                    "  {} {} {}\n",
                    time_of(entry),
                    text(entry, "code"),
                    text(entry, "message")
                ));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Failing;

    impl Provider for Failing {
        fn stream(
            &self,
            _: ModelRequest,
            _: mpsc::Sender<Event>,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<ModelResponse>> {
            Box::pin(async { Err(crate::domain::Error::Tool("boom".into())) })
        }
    }

    #[tokio::test]
    async fn a_failed_request_without_a_model_is_traced_as_the_routers_choice() {
        let dir = tempfile::tempdir().unwrap();
        let diagnostics = Arc::new(Diagnostics::new(dir.path()));
        let traced = Traced {
            inner: Arc::new(Failing),
            unnamed_model: Arc::new(|| "fast-model".to_owned()),
            diagnostics: diagnostics.clone(),
        };
        let request = crate::model::oneshot::text_request("system", "prompt".to_owned(), 16);
        let (events, _receiver) = mpsc::channel(1);

        let result = traced
            .stream(request, events, CancellationToken::new())
            .await;

        assert!(result.is_err());
        let lines = JsonLog::new(dir.path().join("trace.jsonl"), u64::MAX).tail(1);
        assert_eq!(lines[0]["model"], "fast-model");
    }

    #[test]
    fn logs_rotate_once_and_tail_spans_both_files() {
        let dir = tempfile::tempdir().unwrap();
        let log = JsonLog::new(dir.path().join("trace.jsonl"), 200);
        for index in 0..10 {
            log.write("tool", json!({"name": format!("t{index}")}));
        }
        assert!(dir.path().join("trace.jsonl.1").is_file());
        let all = std::fs::metadata(dir.path().join("trace.jsonl"))
            .unwrap()
            .len();
        assert!(all <= 200);
        let tail = log.tail(3);
        assert_eq!(tail.len(), 3);
        assert_eq!(tail[2]["name"], "t9");
        assert_eq!(tail[0]["name"], "t7");
        assert!(log.tail(100).len() < 10, "only one rotation is kept");
    }

    #[test]
    fn every_line_names_its_build_and_old_lines_still_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace.jsonl");
        std::fs::write(
            &path,
            "{\"t\":\"2026-11-01T10:00:00.000+08:00\",\"kind\":\"tool\"}\n",
        )
        .unwrap();
        let log = JsonLog::new(path, TRACE_LIMIT);
        log.write("model", json!({"input": 1}));
        log.write("tool", Value::Null);
        let tail = log.tail(10);
        assert_eq!(tail.len(), 3);
        assert!(tail[0].get("build").is_none());
        assert_eq!(tail[1]["build"], crate::build_id::BUILD);
        assert_eq!(tail[2]["build"], crate::build_id::BUILD);
        assert!(!format_trace(&tail[0]).is_empty());
    }

    #[test]
    fn classification_and_placeholders() {
        assert_eq!(
            classify("provider: HTTP 401 Unauthorized: bad key"),
            "E2004"
        );
        assert_eq!(classify("provider: HTTP 429 Too Many Requests"), "E2003");
        assert_eq!(classify("provider: HTTP 503 Service Unavailable"), "E2006");
        assert_eq!(
            classify("provider: HTTP request failed (check endpoint, proxy)"),
            "E2001"
        );
        assert_eq!(classify("limit reached: task deadline exceeded"), "E5007");
        assert_eq!(classify("something odd"), "");
        assert!(placeholder_key("sk-xxxxxxxx"));
        assert!(placeholder_key("sk-1****abcd"));
        assert!(!placeholder_key("sk-real1234567890"));
        assert_eq!(redact_key("sk-abcdefghijklmnop"), "sk-a****mnop");
        assert_eq!(redact_key("short"), "****");
        assert!(
            codes()
                .into_iter()
                .all(|entry| lookup(entry.code).is_some())
        );
    }

    #[test]
    fn errors_are_redacted_bounded_and_grouped() {
        let dir = tempfile::tempdir().unwrap();
        let diagnostics = Diagnostics::new(dir.path()).with_secret("secret-key-123");
        diagnostics.error("model", "HTTP 401 Unauthorized: secret-key-123 rejected");
        diagnostics.error("model", "HTTP 401 Unauthorized: secret-key-123 rejected");
        diagnostics.error("task", &"x".repeat(2000));
        let raw = std::fs::read_to_string(dir.path().join(ERROR_FILE)).unwrap();
        assert!(!raw.contains("secret-key-123"));
        assert!(raw.lines().all(|line| line.len() < 1000));
        let report = errors_report(&diagnostics);
        assert!(
            report.contains("E2004") && report.contains("x2"),
            "{report}"
        );
        assert!(report.contains("认证失败"));
    }

    #[test]
    fn support_report_only_uses_known_codes_and_aggregate_counts() {
        let dir = tempfile::tempdir().unwrap();
        let diagnostics = Diagnostics::new(dir.path());
        diagnostics.error(
            "sensitive-source",
            "HTTP 401 Unauthorized: secret-value C:\\private\\file",
        );
        diagnostics.error("sensitive-source", "HTTP 401 Unauthorized: another secret");
        diagnostics.errors.write(
            "error",
            json!({"code":"secret-value", "message":"private contents"}),
        );
        diagnostics.trace.write(
            "compact",
            json!({"complete":false, "model":"secret-value", "error":"private contents"}),
        );
        let report = support_report(&diagnostics);
        assert!(report.contains("E2004: 2 次"), "{report}");
        assert!(report.contains("未分类: 1 次"), "{report}");
        assert!(report.contains("压缩截断: 1"), "{report}");
        assert!(report.contains("压缩输出最多 8192 tokens"), "{report}");
        for secret in [
            "secret-value",
            "private",
            "sensitive-source",
            "another secret",
        ] {
            assert!(!report.contains(secret));
        }
    }

    #[test]
    fn trace_lines_format_without_text() {
        let line = format_trace(&json!({"t":"2026-10-27T10:00:00.000+08:00","kind":"model",
            "model":"m","messages":3,"est_tokens":900,"ms":1500,"in":10,"out":5,"tool_calls":1,"content_bytes":20}));
        assert!(line.contains("model") && line.contains("1.5s") && line.contains("1 次工具调用"));
        let line = format_trace(
            &json!({"kind":"tool","name":"shell","ms":5,"result_bytes":2048,"error":true,"head":"exit 1"}),
        );
        assert!(line.contains("2.0 KB") && line.contains("失败 exit 1"));
    }
}
