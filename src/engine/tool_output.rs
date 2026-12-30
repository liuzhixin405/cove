//! Tool-output management: per-tool result caps scaled by the context window, and a masker
//! that moves old tool outputs to `<data_dir>/tool-outputs/` once they take a lot of context.

use std::{
    collections::HashMap,
    path::PathBuf,
    time::{Duration, SystemTime},
};

use sha2::{Digest, Sha256};

use crate::{
    domain::{Block, Message},
    engine::context::{text_tokens, tokens},
    session::History,
    text,
};

/// The window the fixed limits were tuned for.
const BASE_WINDOW: usize = 128_000;
const MAX_SCALE: f64 = 4.0;
/// Recent context never masked, whatever the window: scaled with a 1M window it
/// kept ~390K tokens of old output in every request (OpenCode keeps 40K, Gemini
/// CLI 50K).
const PROTECTED_TOKENS: usize = 50_000;
/// Old tool output worth a history rewrite.
const MIN_PRUNABLE_TOKENS: usize = 30_000;
/// Latest results dedupe never touches.
const PROTECT_RECENT_RESULTS: usize = 4;
const DEDUPE_MIN_BYTES: usize = 512;
const DEDUPE_MIN_SAVED_TOKENS: usize = 2_000;
const RETENTION: Duration = Duration::from_secs(7 * 24 * 3600);
const MASKED_PREFIX: &str = "[tool output masked:";
const DEDUPED_PREFIX: &str = "[same content as the later result of call";
/// What an old tool-call input field is replaced with (0110).
const INPUT_MASKED_PREFIX: &str = "[input masked:";
/// Tool-call input fields worth masking once old, with the size (bytes) from which
/// they are: what was written or edited is on disk, the command already ran. In
/// large sessions these were 16-39% of the context and never masked (0110).
const MASKABLE_INPUTS: [(&str, &str, usize); 4] = [
    ("write", "content", 512),
    ("edit", "old", 512),
    ("edit", "new", 512),
    ("shell", "command", 1024),
];

/// The fields of a `name` call's `input` to mask: large and not masked yet. A command
/// that commits or pushes stays: `handoff::facts` reads it to list the commits.
fn maskable_inputs<'a>(
    name: &'a str,
    input: &'a serde_json::Value,
) -> impl Iterator<Item = (&'static str, &'a str)> + 'a {
    MASKABLE_INPUTS
        .iter()
        .filter(move |(tool, _, _)| *tool == name)
        .filter_map(move |&(_, field, min_bytes)| {
            let value = input.get(field)?.as_str()?;
            let keep = value.starts_with(INPUT_MASKED_PREFIX)
                || (name == "shell" && crate::engine::handoff::is_commit_command(value));
            (value.len() > min_bytes && !keep).then_some((field, value))
        })
}

/// What the tools answer a call that passes the placeholder of a masked input; the
/// call did nothing.
pub const PLACEHOLDER_REFUSED: &str = "is the placeholder of an old call input that was moved out of the context, not real content; nothing was done.";

/// The field of a `name` call's `input` that holds the placeholder of a masked input:
/// a model copying it from the history would write it into a file or run it.
pub fn masked_input_field(name: &str, input: &serde_json::Value) -> Option<&'static str> {
    MASKABLE_INPUTS
        .iter()
        .filter(|(tool, _, _)| *tool == name)
        .map(|&(_, field, _)| field)
        .find(|field| {
            input
                .get(*field)
                .and_then(serde_json::Value::as_str)
                .is_some_and(|value| value.starts_with(INPUT_MASKED_PREFIX))
        })
}

/// The whole call input a masked input `field` was saved with, while the file is kept.
pub fn saved_input(field: &str) -> Option<serde_json::Value> {
    let file = field
        .strip_prefix(INPUT_MASKED_PREFIX)?
        .rsplit_once("saved to ")?
        .1
        .strip_suffix(']')?;
    serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()
}

/// The file under `dir` an old output or input of tool `name` is saved to, named
/// by the hash of `bytes` (`prune` deletes `output_*` files after seven days).
fn saved_file(dir: &std::path::Path, name: &str, suffix: &str, bytes: &[u8]) -> PathBuf {
    let sum = Sha256::digest(bytes);
    let safe: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let hash: String = sum[..8].iter().map(|b| format!("{b:02x}")).collect();
    dir.join(format!("output_{hash}_{safe}{suffix}"))
}

const WITHDRAWN_PREFIX: &str = "[tool output withdrawn:";

/// After the model service refused a request (`stop_reason=refusal`), replaces the
/// latest batch of tool results not withdrawn yet with a note: the same context is
/// refused again on every resend, and what the service objects to is almost always
/// what a tool just returned (a captured agent request, a transcript; 0102).
/// Each refusal withdraws one batch further back. Returns how many results were
/// withdrawn; 0 when none is left, so only a new session helps.
pub fn withdraw_latest(history: &mut History) -> usize {
    let live = |block: &Block| matches!(block, Block::ToolResult { content, .. } if !content.starts_with(WITHDRAWN_PREFIX));
    let messages: &[Message] = history;
    let Some(index) = messages
        .iter()
        .rposition(|message| message.blocks.iter().any(live))
    else {
        return 0;
    };
    let messages = history.rewrite();
    let mut withdrawn = 0;
    for block in &mut messages[index].blocks {
        if let Block::ToolResult { content, .. } = block
            && !content.starts_with(WITHDRAWN_PREFIX)
        {
            *content = format!(
                "{WITHDRAWN_PREFIX} the model service refused a request containing this result ({} bytes), so it was taken out of the conversation. If it is still needed, get it again in a narrower form: structure, field names, counts, lengths, not raw captured prompts or tool-call markup]",
                content.len()
            );
            withdrawn += 1;
        }
    }
    // The thinking after the withdrawn results was bound to them (0104).
    crate::engine::context::drop_signed_thinking(messages, index);
    withdrawn
}

pub struct OutputPolicy {
    window: usize,
    dir: Option<PathBuf>,
}

impl Default for OutputPolicy {
    fn default() -> Self {
        Self::new(BASE_WINDOW, None)
    }
}

impl OutputPolicy {
    /// `dir` enables masking; `None` only caps results.
    pub fn new(window: usize, dir: Option<PathBuf>) -> Self {
        Self {
            window: window.max(8192),
            dir,
        }
    }

    fn scale(&self) -> f64 {
        (self.window as f64 / BASE_WINDOW as f64).max(1.0)
    }

    /// Token cap of one result of `name`.
    pub fn limit(&self, name: &str) -> usize {
        let base = match name {
            "read" | "grep" => 6000.0,
            "shell" | "web_fetch" | "web_search" => 3000.0,
            _ => 4000.0,
        };
        ((base * self.scale().min(MAX_SCALE)) as usize).min(self.window / 8)
    }

    /// `content` within the cap of `name`. Reads keep their head and a corrected
    /// `[next: offset=N]`; other output keeps head and tail.
    pub fn cap(&self, name: &str, content: String) -> String {
        let limit = self.limit(name);
        let estimate = text_tokens(&content);
        if estimate <= limit {
            return content;
        }
        let budget = ((content.len() as u128 * limit as u128 / estimate as u128) as usize)
            .saturating_sub(200)
            .max(256);
        let budget = text::head(&content, budget.min(content.len())).len();
        let notice = format!("[result cut to about {limit} tokens to fit the context]");
        if matches!(name, "read" | "grep" | "glob" | "repo_map") {
            let head = text::head(&content, budget);
            let head = &head[..head.rfind('\n').map_or(head.len(), |end| end + 1)];
            let mut out = format!("{head}... {notice}");
            if name == "read"
                && let Some(last) = head.lines().rev().find_map(|line| {
                    line.split_once(": ")
                        .and_then(|(n, _)| n.parse::<usize>().ok())
                })
            {
                out.push_str(&format!("\n[next: offset={}]", last + 1));
            }
            return out;
        }
        let head_end = text::head(&content, budget * 2 / 5).len();
        let head = text::head(&content, head_end);
        let head = &head[..head.rfind('\n').map_or(head.len(), |end| end + 1)];
        let tail = text::tail(&content, budget - head_end);
        let tail = tail.find('\n').map_or(tail, |start| &tail[start + 1..]);
        let omitted = content.len() - head.len() - tail.len();
        format!("{head}[... {omitted} bytes omitted; {notice} ...]\n{tail}")
    }

    /// Masks old tool outputs and collapses repeated identical results; `Some(notice)`
    /// when `messages` changed.
    /// The history is only rewritten (a new journal epoch) when something is masked.
    pub fn mask(&self, history: &mut History) -> Option<String> {
        let dir = self.dir.as_ref()?;
        let messages: &[Message] = history;
        let names: HashMap<String, String> = messages
            .iter()
            .flat_map(|message| &message.blocks)
            .filter_map(|block| match block {
                Block::ToolUse { id, name, .. } => Some((id.clone(), name.clone())),
                _ => None,
            })
            .collect();
        let name_of = |id: &str| names.get(id).map_or("tool", String::as_str).to_owned();
        let exempt = |name: &str| {
            crate::tools::meta::keep_in_context(name)
                || name.split("__").any(crate::tools::meta::keep_in_context)
        };
        let maskable = |content: &str| {
            content.len() > 100
                && !content.starts_with(MASKED_PREFIX)
                && !content.starts_with(DEDUPED_PREFIX)
        };
        // Where the protected recent window starts (message index).
        let threshold = PROTECTED_TOKENS;
        let mut protected = 0;
        let mut cutoff = 0;
        for (index, message) in messages.iter().enumerate().rev() {
            protected += tokens(std::slice::from_ref(message));
            if protected >= threshold {
                cutoff = index;
                break;
            }
        }
        let prunable_results: usize = messages[..cutoff]
            .iter()
            .flat_map(|message| &message.blocks)
            .filter_map(|block| match block {
                Block::ToolResult { id, content, .. }
                    if maskable(content) && !exempt(&name_of(id)) =>
                {
                    Some(text_tokens(content))
                }
                _ => None,
            })
            .sum();
        let prunable_inputs: usize = messages[..cutoff]
            .iter()
            .flat_map(|message| &message.blocks)
            .filter_map(|block| match block {
                Block::ToolUse { name, input, .. } => Some(
                    maskable_inputs(name, input)
                        .map(|(_, value)| text_tokens(value))
                        .sum::<usize>(),
                ),
                _ => None,
            })
            .sum();
        let disk = prunable_results + prunable_inputs >= MIN_PRUNABLE_TOKENS;

        // Repeated identical results: earlier copies point at the latest one, which
        // compaction keeps longest, so a stub never outlives its content.
        let positions: Vec<(usize, usize)> = messages
            .iter()
            .enumerate()
            .flat_map(|(m, message)| {
                message
                    .blocks
                    .iter()
                    .enumerate()
                    .filter(|(_, block)| matches!(block, Block::ToolResult { .. }))
                    .map(move |(b, _)| (m, b))
            })
            .collect();
        let protect_from = positions.len().saturating_sub(PROTECT_RECENT_RESULTS);
        let mut latest: HashMap<[u8; 32], String> = HashMap::new();
        let mut stubs = Vec::new();
        let mut dedupe_saved = 0;
        for (rank, &(m, b)) in positions.iter().enumerate().rev() {
            let Block::ToolResult { id, content, .. } = &messages[m].blocks[b] else {
                continue;
            };
            if content.len() < DEDUPE_MIN_BYTES || !maskable(content) || exempt(&name_of(id)) {
                continue;
            }
            let sum: [u8; 32] = Sha256::digest(content.as_bytes()).into();
            match latest.get(&sum) {
                None => {
                    latest.insert(sum, id.clone());
                }
                Some(_) if rank >= protect_from => {}
                Some(holder) => {
                    let stub = format!(
                        "{DEDUPED_PREFIX} {holder} ({} bytes); omitted here]",
                        content.len()
                    );
                    dedupe_saved += text_tokens(content).saturating_sub(text_tokens(&stub));
                    stubs.push((m, b, stub));
                }
            }
        }
        let dedupe = !stubs.is_empty() && (disk || dedupe_saved >= DEDUPE_MIN_SAVED_TOKENS);
        if !disk && !dedupe {
            return None;
        }
        let messages = history.rewrite();
        // The first message changed: the signed thinking after it is bound to what
        // was there before (0104).
        let mut first_changed: Option<usize> = None;
        let mut note_change = |index: usize| {
            first_changed = Some(first_changed.map_or(index, |first| first.min(index)));
        };
        let mut deduped = 0;
        if dedupe {
            for (m, b, stub) in stubs {
                if let Block::ToolResult { content, .. } = &mut messages[m].blocks[b] {
                    *content = stub;
                    deduped += 1;
                    note_change(m);
                }
            }
        }
        let (mut masked, mut saved, mut inputs) = (0, 0, 0);
        if disk && std::fs::create_dir_all(dir).is_ok() {
            for (index, message) in messages[..cutoff].iter_mut().enumerate() {
                for block in &mut message.blocks {
                    match block {
                        Block::ToolResult { id, content, .. } => {
                            let name = name_of(id);
                            if !maskable(content) || exempt(&name) {
                                continue;
                            }
                            let file = saved_file(dir, &name, ".txt", content.as_bytes());
                            let mut bytes = content.as_bytes().to_vec();
                            if !bytes.ends_with(b"\n") {
                                bytes.push(b'\n');
                            }
                            if std::fs::write(&file, &bytes).is_err() {
                                continue;
                            }
                            let estimate = text_tokens(content);
                            saved += estimate;
                            masked += 1;
                            note_change(index);
                            *content = format!(
                                "{MASKED_PREFIX} {name} result, ~{estimate} tokens, saved to {}; read it with the read tool (offset and limit) if it is needed again]",
                                crate::paths::display(&file)
                            );
                        }
                        Block::ToolUse { name, input, .. } => {
                            let fields: Vec<&'static str> = maskable_inputs(name, input)
                                .map(|(field, _)| field)
                                .collect();
                            if fields.is_empty() {
                                continue;
                            }
                            // The whole input, so the file shows the call as it was made.
                            let whole = serde_json::to_string_pretty(input).unwrap_or_default();
                            let file = saved_file(dir, name, "_input.json", whole.as_bytes());
                            if std::fs::write(&file, format!("{whole}\n")).is_err() {
                                continue;
                            }
                            for field in fields {
                                let Some(value) = input.get_mut(field) else {
                                    continue;
                                };
                                let bytes = value.as_str().map_or(0, str::len);
                                saved += value.as_str().map_or(0, text_tokens);
                                inputs += 1;
                                *value = serde_json::Value::String(format!(
                                    "{INPUT_MASKED_PREFIX} {bytes} bytes moved out of the context; the whole call input is saved to {}]",
                                    crate::paths::display(&file)
                                ));
                            }
                            note_change(index);
                        }
                        _ => {}
                    }
                }
            }
        }
        if let Some(first) = first_changed {
            crate::engine::context::drop_signed_thinking(messages, first);
        }
        (masked + inputs + deduped > 0).then(|| {
            format!(
                "Context: {masked} old tool outputs and {inputs} old tool inputs moved to disk (~{saved} tokens), {deduped} repeated results collapsed."
            )
        })
    }

    /// Deletes masked outputs older than seven days.
    pub fn prune(&self) {
        let Some(dir) = &self.dir else { return };
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let now = SystemTime::now();
        for entry in entries.flatten() {
            let old = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age > RETENTION);
            if old && entry.file_name().to_string_lossy().starts_with("output_") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        // Full output of background shell commands: `shell/<session>/<id>.log`.
        let Ok(scopes) = std::fs::read_dir(dir.join("shell")) else {
            return;
        };
        for scope in scopes.flatten() {
            let Ok(logs) = std::fs::read_dir(scope.path()) else {
                continue;
            };
            for log in logs.flatten() {
                let old = log
                    .metadata()
                    .and_then(|meta| meta.modified())
                    .ok()
                    .and_then(|modified| now.duration_since(modified).ok())
                    .is_some_and(|age| age > RETENTION);
                if old && log.path().extension().is_some_and(|ext| ext == "log") {
                    let _ = std::fs::remove_file(log.path());
                }
            }
            // Only once it is empty.
            let _ = std::fs::remove_dir(scope.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::Role;
    use serde_json::json;

    fn call(id: &str, name: &str) -> Message {
        call_with(id, name, json!({}))
    }

    fn call_with(id: &str, name: &str, input: serde_json::Value) -> Message {
        Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolUse {
                id: id.into(),
                name: name.into(),
                input,
                extra: None,
            }],
            origin: crate::domain::Origin::Unknown,
        }
    }

    fn result(id: &str, content: String) -> Message {
        Message {
            role: Role::User,
            blocks: vec![Block::ToolResult {
                id: id.into(),
                content,
                is_error: false,
            }],
            origin: crate::domain::Origin::Unknown,
        }
    }

    fn content(message: &Message) -> &str {
        match &message.blocks[0] {
            Block::ToolResult { content, .. } => content,
            _ => unreachable!(),
        }
    }

    #[test]
    fn limits_scale_with_the_window() {
        let base = OutputPolicy::default();
        assert_eq!(base.limit("read"), 6000);
        assert_eq!(base.limit("shell"), 3000);
        assert_eq!(base.limit("edit"), 4000);
        assert_eq!(OutputPolicy::new(1_000_000, None).limit("read"), 24_000);
        assert_eq!(OutputPolicy::new(16_000, None).limit("read"), 2000);
    }

    #[test]
    fn capped_reads_name_the_real_next_line() {
        let policy = OutputPolicy::new(16_000, None);
        let text: String = (1..=3000)
            .map(|n| format!("{n}: some line of code\n"))
            .collect();
        let out = policy.cap("read", format!("File: a.rs (3000 lines total)\n\n{text}"));
        assert!(text_tokens(&out) <= 2000, "{}", text_tokens(&out));
        let last = out.lines().rev().nth(2).unwrap();
        let shown: usize = last.split(':').next().unwrap().parse().unwrap();
        assert!(
            out.ends_with(&format!("[next: offset={}]", shown + 1)),
            "{out}"
        );
        let shell = policy.cap("shell", "x\n".repeat(20_000));
        assert!(shell.contains("bytes omitted") && shell.ends_with("x\n"));
    }

    #[test]
    fn old_outputs_go_to_disk_and_duplicates_point_at_the_latest() {
        let dir = tempfile::tempdir().unwrap();
        let policy = OutputPolicy::new(BASE_WINDOW, Some(dir.path().join("tool-outputs")));
        let big = |n: usize| format!("{n}{}", "data ".repeat(30_000));
        let mut messages = History::new();
        for n in 0..4 {
            messages.push(call(&format!("r{n}"), "read"));
            messages.push(result(&format!("r{n}"), big(n)));
        }
        messages.push(call("q", "question"));
        messages.push(result("q", "answer ".repeat(100)));
        for n in 0..6 {
            messages.push(call(&format!("g{n}"), "grep"));
            messages.push(result(&format!("g{n}"), "same ".repeat(200)));
        }
        let notice = policy.mask(&mut messages).unwrap();
        assert!(notice.contains("moved to disk"), "{notice}");
        assert!(content(&messages[1]).starts_with(MASKED_PREFIX));
        let file = content(&messages[1]).split("saved to ").nth(1).unwrap();
        let file = file.split("; ").next().unwrap();
        assert!(std::fs::read_to_string(file).unwrap().starts_with("0data"));
        assert_eq!(content(&messages[9]), "answer ".repeat(100));
        assert!(
            content(&messages[11]).starts_with(DEDUPED_PREFIX),
            "{}",
            content(&messages[11])
        );
        assert!(content(&messages[11]).contains("g5"));
        assert_eq!(content(&messages[21]), "same ".repeat(200));
        assert!(policy.mask(&mut messages).is_none());
    }

    #[test]
    fn a_large_window_protects_no_more_recent_output() {
        let dir = tempfile::tempdir().unwrap();
        let policy = OutputPolicy::new(1_000_000, Some(dir.path().join("tool-outputs")));
        // About 40K tokens each: with the protected window scaled to the 1M window
        // (~390K) none of these would ever leave the context.
        let big = |n: usize| format!("{n}{}", "data ".repeat(25_000));
        let mut messages = History::new();
        for n in 0..5 {
            messages.push(call(&format!("r{n}"), "read"));
            messages.push(result(&format!("r{n}"), big(n)));
        }
        assert!(policy.mask(&mut messages).is_some());
        assert!(content(&messages[1]).starts_with(MASKED_PREFIX));
        assert!(
            !content(&messages[9]).starts_with(MASKED_PREFIX),
            "the latest stays"
        );
    }

    /// AC-4 (0110).
    #[test]
    fn old_write_edit_and_long_shell_inputs_are_masked_keeping_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let policy = OutputPolicy::new(BASE_WINDOW, Some(dir.path().join("tool-outputs")));
        let input = |message: &Message| match &message.blocks[0] {
            Block::ToolUse { input, .. } => input.clone(),
            _ => unreachable!(),
        };
        let written = "a".repeat(40_000);
        let mut messages = History::new();
        messages.push(Message::user("task"));
        messages.push(call_with(
            "w",
            "write",
            json!({"path": "src/a.rs", "content": written}),
        ));
        messages.push(result("w", "ok".into()));
        messages.push(call_with(
            "e",
            "edit",
            json!({"path": "src/b.rs", "old": "o".repeat(40_000), "new": "n".repeat(40_000)}),
        ));
        messages.push(result("e", "ok".into()));
        messages.push(call_with(
            "s",
            "shell",
            json!({"command": "x".repeat(2_000)}),
        ));
        messages.push(result("s", "ok".into()));
        messages.push(call_with("t", "shell", json!({"command": "cargo test"})));
        messages.push(result("t", "ok".into()));
        // A long commit command stays: the facts list the commits from it.
        let commit = format!("git commit -m \"{}\"", "m".repeat(2_000));
        messages.push(call_with("g", "shell", json!({"command": commit})));
        messages.push(result("g", "ok".into()));
        // About 53K tokens: the protected recent window starts here.
        let recent = "c".repeat(160_000);
        messages.push(call_with(
            "r",
            "write",
            json!({"path": "src/c.rs", "content": recent}),
        ));
        messages.push(result("r", "ok".into()));

        assert!(policy.mask(&mut messages).is_some());
        // The written content is masked, the path stays, the whole input is on disk.
        let write = input(&messages[1]);
        assert_eq!(write["path"], "src/a.rs");
        let stub = write["content"].as_str().unwrap();
        assert!(stub.starts_with(INPUT_MASKED_PREFIX), "{stub}");
        let file = stub
            .split("saved to ")
            .nth(1)
            .unwrap()
            .trim_end_matches(']');
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
        assert_eq!(saved["content"], written);
        let edit = input(&messages[3]);
        assert_eq!(edit["path"], "src/b.rs");
        assert!(
            edit["old"]
                .as_str()
                .unwrap()
                .starts_with(INPUT_MASKED_PREFIX)
        );
        assert!(
            edit["new"]
                .as_str()
                .unwrap()
                .starts_with(INPUT_MASKED_PREFIX)
        );
        assert!(
            input(&messages[5])["command"]
                .as_str()
                .unwrap()
                .starts_with(INPUT_MASKED_PREFIX)
        );
        // A short command and the recent write stay as they were.
        assert_eq!(input(&messages[7])["command"], "cargo test");
        assert_eq!(input(&messages[9])["command"], commit);
        assert_eq!(input(&messages[11])["content"], recent);
        // What cove reports about the work still lists every file and the commit.
        let facts = crate::engine::handoff::facts(&messages, std::path::Path::new("/w"));
        assert_eq!(facts.files, ["src/a.rs", "src/b.rs", "src/c.rs"]);
        assert_eq!(facts.commits.len(), 1);
        // The placeholder is recognised in a new call, and leads back to the input.
        assert_eq!(masked_input_field("write", &write), Some("content"));
        assert_eq!(masked_input_field("edit", &edit), Some("old"));
        assert_eq!(masked_input_field("write", &input(&messages[11])), None);
        assert_eq!(saved_input(stub).unwrap()["content"], written);
        assert_eq!(saved_input("plain text"), None);
        // Nothing left to mask.
        assert!(policy.mask(&mut messages).is_none());
    }

    fn signed_call(id: &str) -> Message {
        let mut message = call(id, "read");
        message.blocks.insert(
            0,
            Block::Thinking(json!({"type": "thinking", "thinking": "t", "signature": "s"})),
        );
        message
    }

    /// Signed thinking blocks per message.
    fn signed_counts(messages: &[Message]) -> Vec<usize> {
        messages
            .iter()
            .map(|message| {
                message
                    .blocks
                    .iter()
                    .filter(|block| matches!(block, Block::Thinking(value) if value["signature"] == "s"))
                    .count()
            })
            .collect()
    }

    /// AC-1 (0104).
    #[test]
    fn rewriting_a_result_drops_the_signed_thinking_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let policy = OutputPolicy::new(BASE_WINDOW, Some(dir.path().join("tool-outputs")));
        let big = |n: usize| format!("{n}{}", "data ".repeat(30_000));
        let mut messages = History::new();
        messages.push(Message::user("task"));
        for n in 0..4 {
            messages.push(signed_call(&format!("r{n}")));
            messages.push(result(&format!("r{n}"), big(n)));
        }
        // The first result is masked: every signed thinking after it goes, the one
        // before it (in the call that asked for it) stays.
        assert!(policy.mask(&mut messages).is_some());
        assert!(content(&messages[2]).starts_with(MASKED_PREFIX));
        assert_eq!(signed_counts(&messages), [0, 1, 0, 0, 0, 0, 0, 0, 0]);
        // Without a rewrite nothing changes.
        let mut small = History::new();
        small.push(Message::user("task"));
        small.push(signed_call("a"));
        small.push(result("a", "short".into()));
        assert!(policy.mask(&mut small).is_none());
        assert_eq!(signed_counts(&small), [0, 1, 0]);
    }

    /// AC-2 (0104).
    #[test]
    fn withdrawing_drops_the_signed_thinking_after_it() {
        let mut messages = History::new();
        messages.push(Message::user("task"));
        messages.push(signed_call("a"));
        messages.push(result("a", "first".into()));
        messages.push(signed_call("b"));
        messages.push(result("b", "second".into()));
        let mut answer = signed_call("c");
        answer.blocks.truncate(1);
        messages.push(answer);
        assert_eq!(withdraw_latest(&mut messages), 1);
        assert!(content(&messages[4]).starts_with(WITHDRAWN_PREFIX));
        assert_eq!(signed_counts(&messages), [0, 1, 0, 1, 0, 0]);
        // The answer held thinking alone: a placeholder keeps it non-empty.
        assert!(
            matches!(&messages[5].blocks[..], [Block::Text(text)] if text == crate::engine::context::THINKING_OMITTED)
        );
    }
}
