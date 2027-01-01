//! Terminal presentation for the interactive console: one titled row per tool call
//! with a short result under it, and model text with its markdown styled. Plain
//! (`-p`, piped) output keeps the machine-readable lines in `ui`.

pub use crate::text::usd;
use serde_json::Value;
use std::path::Path;

const RESET: &str = "\x1b[0m";
const DIM: &str = "\x1b[2m";
const BOLD: &str = "\x1b[1m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const CYAN: &str = "\x1b[36m";
const CODE: &str = "\x1b[38;5;180m";
const HEADING: &str = "\x1b[1;4m";

/// Longest tool detail shown in a title, in characters.
const DETAIL: usize = 90;

/// The first line in at most `max` columns; `…` marks a cut or further lines.
fn clip(text: &str, max: usize) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    if text.trim().contains('\n') {
        crate::text::clip_width(&format!("{line}…"), max)
    } else {
        crate::text::clip_width(line, max)
    }
}

fn field<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| input.get(*key).and_then(Value::as_str))
        .filter(|value| !value.trim().is_empty())
}

/// The verb and the key argument of a tool call, e.g. `读取 src/main.rs`.
pub fn tool_title(name: &str, input: &Value) -> String {
    let path = || field(input, &["path", "file_path", "filePath"]);
    let (verb, detail) = match name {
        "read" => {
            let mut detail = path().unwrap_or_default().to_owned();
            let offset = input.get("offset").or(input.get("start_line"));
            if let Some(offset) = offset.and_then(Value::as_u64) {
                detail.push_str(&format!(":{offset}"));
            }
            (crate::tr!("app.read"), detail)
        }
        "write" => (
            crate::tr!("app.write"),
            path().unwrap_or_default().to_owned(),
        ),
        "edit" => (
            crate::tr!("app.edit"),
            path().unwrap_or_default().to_owned(),
        ),
        "glob" => {
            let mut detail = field(input, &["pattern"]).unwrap_or_default().to_owned();
            if input["include_ignored"] == true {
                detail.push_str(crate::tr!("app.ignored"));
            }
            (crate::tr!("app.glob"), detail)
        }
        "grep" => {
            let mut detail = format!("\"{}\"", field(input, &["pattern"]).unwrap_or_default());
            if let Some(scope) = field(input, &["path", "include"]) {
                detail.push_str(&format!(" · {scope}"));
            }
            if input["include_ignored"] == true {
                detail.push_str(crate::tr!("app.ignored"));
            }
            (crate::tr!("app.search"), detail)
        }
        "repo_map" => (
            crate::tr!("app.structure"),
            field(input, &["query", "path"])
                .unwrap_or_default()
                .to_owned(),
        ),
        "shell" => (
            crate::tr!("app.run"),
            field(input, &["command"]).unwrap_or_default().to_owned(),
        ),
        "shell_task" => (
            crate::tr!("app.background"),
            format!(
                "{} {}",
                field(input, &["action"]).unwrap_or_default(),
                input
                    .get("id")
                    .map(|id| format!("#{id}"))
                    .unwrap_or_default()
            )
            .trim()
            .to_owned(),
        ),
        "question" | "ask_user" => (crate::tr!("app.question"), String::new()),
        "todo" => (crate::tr!("app.todo"), String::new()),
        "web_fetch" | "fetch" => (
            crate::tr!("app.fetch"),
            field(input, &["url"]).unwrap_or_default().to_owned(),
        ),
        "web_search" => (
            crate::tr!("app.web_search"),
            field(input, &["query"]).unwrap_or_default().to_owned(),
        ),
        "browser" => {
            let action = field(input, &["action"]).unwrap_or("navigate");
            let target = field(input, &["url", "ref", "selector", "key", "page"])
                .unwrap_or_default()
                .to_owned();
            match action {
                "open" | "navigate" => (crate::tr!("app.browser_open"), target),
                "snapshot" => (crate::tr!("app.browser_read"), target),
                "click" => (crate::tr!("app.browser_click"), target),
                "type" => {
                    let text = field(input, &["text", "value"]).unwrap_or_default();
                    let detail = if text.is_empty() {
                        target
                    } else {
                        format!("{target} · {text}")
                            .trim_start_matches(" · ")
                            .to_owned()
                    };
                    (crate::tr!("app.browser_type"), detail)
                }
                "press" => (crate::tr!("app.browser_press"), target),
                "select" => {
                    let choice = field(input, &["value", "text"]).unwrap_or_default();
                    (
                        crate::tr!("app.browser_select"),
                        format!("{target} {choice}").trim().to_owned(),
                    )
                }
                "hover" => (crate::tr!("app.browser_hover"), target),
                "scroll" => (
                    crate::tr!("app.browser_scroll"),
                    if target.is_empty() {
                        field(input, &["direction"]).unwrap_or("down").to_owned()
                    } else {
                        target
                    },
                ),
                "upload" => {
                    let files = input
                        .get("files")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .unwrap_or_default();
                    (crate::tr!("app.upload"), files)
                }
                "screenshot" => (
                    crate::tr!("app.screenshot"),
                    field(input, &["output", "url", "page"])
                        .unwrap_or("browser-screenshot.png")
                        .to_owned(),
                ),
                "tabs" => (crate::tr!("app.tabs"), target),
                "back" => (crate::tr!("app.browser_back"), target),
                "reload" => (crate::tr!("app.browser_reload"), target),
                "close" => (crate::tr!("app.browser_close"), target),
                _ => (
                    crate::tr!("app.browser"),
                    format!("{action} {target}").trim().to_owned(),
                ),
            }
        }
        "task" | "agent" | "subagent" => (
            crate::tr!("app.agent"),
            field(input, &["description", "prompt", "task"])
                .unwrap_or_default()
                .to_owned(),
        ),
        "mcp" => {
            let action = field(input, &["action"]).unwrap_or("call");
            let server = field(input, &["server"]).unwrap_or_default();
            let detail = match action {
                "servers" => crate::tr!("app.servers").to_owned(),
                "tools" => crate::trf!("app.tools").trim().to_owned(),
                "resources" => crate::trf!("app.resources").trim().to_owned(),
                "read" => {
                    let uri = field(input, &["uri"]).unwrap_or_default();
                    format!("{server} {uri}").trim().to_owned()
                }
                _ => {
                    let tool = field(input, &["tool"]).unwrap_or_default();
                    let target = match (server.is_empty(), tool.is_empty()) {
                        (false, false) => format!("{server}/{tool}"),
                        (false, true) => server.to_owned(),
                        (true, false) => tool.to_owned(),
                        (true, true) => action.to_owned(),
                    };
                    let args = mcp_arg_preview(input.get("arguments"));
                    if args.is_empty() {
                        target
                    } else {
                        format!("{target} {args}")
                    }
                }
            };
            ("MCP", detail)
        }
        _ => {
            // Other tools (MCP, extensions): the first short string argument.
            let detail = input
                .as_object()
                .and_then(|map| map.values().find_map(Value::as_str))
                .unwrap_or_default()
                .to_owned();
            return format!("{name} {}", clip(&detail, DETAIL))
                .trim_end()
                .to_owned();
        }
    };
    format!("{verb} {}", clip(&detail, DETAIL))
        .trim_end()
        .to_owned()
}

fn mcp_arg_preview(arguments: Option<&Value>) -> String {
    let Some(map) = arguments.and_then(Value::as_object) else {
        return String::new();
    };
    let mut parts = Vec::new();
    for (key, value) in map.iter().take(2) {
        let shown = match value {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            _ => continue,
        };
        if !shown.trim().is_empty() {
            parts.push(format!("{key}={shown}"));
        }
    }
    parts.join(" ")
}

/// Lines of an edit's change shown under its row: removed ones red, added ones green,
/// the lines both sides share left out.
pub fn edit_preview(input: &Value) -> Vec<String> {
    const SHOWN: usize = 8;
    let (Some(old), Some(new)) = (
        field(input, &["old", "old_string"]),
        field(input, &["new", "new_string"]),
    ) else {
        return Vec::new();
    };
    let old: Vec<&str> = old.lines().collect();
    let new: Vec<&str> = new.lines().collect();
    let head = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let tail = old[head..]
        .iter()
        .rev()
        .zip(new[head..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let removed = &old[head..old.len() - tail];
    let added = &new[head..new.len() - tail];
    let line = |sign: char, color: &str, text: &str| {
        let text = crate::text::clip_width(&crate::text::visible_row(text), 100);
        format!("  {DIM}│{RESET} {color}{sign} {text}{RESET}")
    };
    let mut rows: Vec<String> = removed
        .iter()
        .map(|text| line('-', RED, text))
        .chain(added.iter().map(|text| line('+', GREEN, text)))
        .collect();
    if rows.len() > SHOWN {
        rows.truncate(SHOWN - 2);
        rows.push(crate::trf!("app.diff_total", added.len(), removed.len()));
    }
    rows
}

/// The `●` row that opens a tool call.
pub fn tool_started(title: &str) -> String {
    format!("{CYAN}●{RESET} {BOLD}{title}{RESET}\n")
}

/// A helper script the model writes, reads or runs for itself (a one-off Python check,
/// a file under `target/` or the temp directory) rather than project code.
pub fn scratch_call(name: &str, input: &Value, root: &Path) -> bool {
    match name {
        "read" | "write" | "edit" => field(input, &["path", "file_path", "filePath"])
            .is_some_and(|path| scratch_script(path, root)),
        "shell" => field(input, &["command"]).is_some_and(|command| scratch_command(command, root)),
        _ => false,
    }
}

/// Interpreters whose one-off scripts are hidden, and the flags that pass code inline.
const INTERPRETERS: &[(&str, &[&str])] = &[
    ("python", &["-c"]),
    ("py", &["-c"]),
    ("node", &["-e", "-p", "--eval", "--print"]),
    ("ruby", &["-e"]),
    ("perl", &["-e", "-E"]),
    ("php", &["-r"]),
    ("deno", &["eval"]),
    ("bun", &["-e", "--eval"]),
];

fn scratch_command(command: &str, root: &Path) -> bool {
    // `@'...'@ | python -`, `cat x.py | python`: code piped into an interpreter.
    let piped = command.split('|').skip(1).any(|part| {
        let mut words = part.split_whitespace();
        words.next().is_some_and(|word| interpreter(word).is_some())
            && words.all(|word| word == "-" || word.starts_with('-'))
    });
    if piped {
        return true;
    }
    // The first command after any `cd` decides: an interpreter on inline code or a scratch script.
    let Some(words) = command
        .lines()
        .next()
        .unwrap_or_default()
        .split(['&', ';'])
        .map(|part| part.split_whitespace().collect::<Vec<_>>())
        .find(|words| {
            !words.first().is_none_or(|word| {
                matches!(
                    word.to_ascii_lowercase().as_str(),
                    "cd" | "pushd" | "set-location" | "sl"
                )
            })
        })
    else {
        return false;
    };
    let Some(inline) = words.first().and_then(|word| interpreter(word)) else {
        return false;
    };
    for word in words
        .iter()
        .skip(1)
        .map(|word| word.trim_matches(['"', '\'']))
    {
        if word == "-" || word.starts_with("<<") || inline.contains(&word) {
            return true;
        }
        if word == "-m" {
            return false;
        }
        if word == "run" || word.starts_with('-') {
            continue;
        }
        return scratch_script(word, root);
    }
    false
}

/// The interpreter a program word names (`python3.exe`, `/usr/bin/node`) with its inline flags.
fn interpreter(word: &str) -> Option<&'static [&'static str]> {
    let word = word.trim_matches(['"', '\'', '&', ' ']);
    let name = word
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(word)
        .to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    let base = name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    INTERPRETERS
        .iter()
        .find(|(interpreter, _)| *interpreter == base)
        .map(|(_, inline)| *inline)
}

/// A script file that is not project code: in a scratch location, or in a language the
/// project does not use (a `.py` file in a project without Python packaging, unless it
/// sits in a package directory).
fn scratch_script(path: &str, root: &Path) -> bool {
    let extension = Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    // A module of a Python package is project code, packaging files or not.
    if extension == "py" && !scratch_location(path, root) {
        let full = root.join(path);
        if full
            .parent()
            .is_some_and(|dir| dir.join("__init__.py").is_file())
        {
            return false;
        }
    }
    let markers: &[&str] = match extension.as_str() {
        "py" => &[
            "pyproject.toml",
            "setup.py",
            "setup.cfg",
            "requirements.txt",
            "Pipfile",
        ],
        "js" | "mjs" | "cjs" => &["package.json"],
        "rb" => &["Gemfile"],
        "pl" => &["Makefile.PL", "cpanfile"],
        "php" => &["composer.json"],
        "ps1" | "sh" | "bash" | "bat" | "cmd" => &[],
        _ => return false,
    };
    (!markers.is_empty() && !markers.iter().any(|marker| root.join(marker).exists()))
        || scratch_location(path, root)
}

/// Outside the project, in the temp directory, or under a build/scratch directory.
fn scratch_location(path: &str, root: &Path) -> bool {
    let plain = crate::paths::plain;
    let path = Path::new(path);
    let full = if path.is_absolute() {
        plain(path)
    } else {
        plain(root).join(path)
    };
    if full.starts_with(plain(&std::env::temp_dir())) {
        return true;
    }
    let Ok(relative) = full.strip_prefix(plain(root)) else {
        return true;
    };
    relative.components().any(|component| {
        matches!(
            component
                .as_os_str()
                .to_string_lossy()
                .to_ascii_lowercase()
                .as_str(),
            "target"
                | "tmp"
                | "temp"
                | ".tmp"
                | "scratch"
                | ".cove"
                | "node_modules"
                | "__pycache__"
        )
    })
}

/// One dim live-output row of a running command.
pub fn output_line(line: &str, stderr: bool) -> String {
    let color = if stderr { RED } else { DIM };
    format!("  {DIM}│{RESET} {color}{line}{RESET}\n")
}

/// Rows under a finished tool: what it found or did, then `#id` for `/expand`.
/// `streamed`: the command's output was already shown live.
pub fn tool_finished(name: &str, failed: bool, output: &str, id: u64, streamed: bool) -> String {
    let mut rows = summary(name, failed, output, streamed);
    if rows.is_empty() {
        rows.push(if failed {
            crate::tr!("app.tool_failed").into()
        } else {
            crate::tr!("app.tool_done").into()
        });
    }
    let last = rows.len() - 1;
    let mut out = String::new();
    for (index, row) in rows.iter().enumerate() {
        let branch = if index == last { "└" } else { "│" };
        let color = if failed { RED } else { "" };
        out.push_str(&format!("  {DIM}{branch}{RESET} {color}{row}{RESET}"));
        if index == last {
            out.push_str(&format!(" {DIM}#{id}{RESET}"));
        }
        out.push('\n');
    }
    out
}

fn lines_of(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .collect()
}

/// Up to `count` lines from the end of `text`.
fn tail(text: &str, count: usize) -> Vec<String> {
    let lines = lines_of(text);
    let skip = lines.len().saturating_sub(count);
    let mut out = Vec::new();
    if skip > 0 {
        out.push(crate::trf!("app.lines_skipped"));
    }
    out.extend(lines[skip..].iter().map(|line| clip(line, 160)));
    out
}

/// `N` of the edit tool's "Edited <file>: N replacement(s)".
fn edit_count(output: &str) -> Option<usize> {
    let first = output.lines().next()?.strip_prefix("Edited ")?;
    let (_, rest) = first.rsplit_once(": ")?;
    rest.split_whitespace().next()?.parse().ok()
}

fn summary(name: &str, failed: bool, output: &str, streamed: bool) -> Vec<String> {
    // The refusal the model is told about (engine::agent::denied), in the user's words.
    if let Some(rest) = output.strip_prefix("The user denied this call (") {
        let reason = rest
            .split_once("; user reply: ")
            .and_then(|(_, reason)| reason.rsplit_once("). Do not retry"))
            .map(|(reason, _)| reason.trim());
        return vec![match reason {
            Some(reason) if !reason.is_empty() => crate::trf!("app.denied_reason"),
            _ => crate::tr!("app.denied").into(),
        }];
    }
    // engine::agent::unattended: approval was needed and nobody could be asked.
    if output.starts_with("This call needs approval, but nobody can be asked") {
        return vec![crate::tr!("app.unattended").into()];
    }
    let display_output = crate::tools::external::unwrap_display(output);
    if failed && name != "shell" {
        return tail(display_output, 4);
    }
    match name {
        "read" => {
            if let Some(range) = output
                .lines()
                .rev()
                .find_map(|line| line.split_once("[showing lines ").map(|(_, rest)| rest))
            {
                let range = range
                    .trim_end_matches(']')
                    .replace(" of ", crate::tr!("app.of"));
                return vec![crate::trf!("app.range")];
            }
            vec![crate::trf!("app.lines", output.lines().count())]
        }
        "grep" => {
            if output.starts_with("No matches found") {
                return vec![crate::tr!("app.no_matches").into()];
            }
            let rows: Vec<&str> = output
                .lines()
                .filter(|line| !line.starts_with("... ") && !line.trim().is_empty())
                .collect();
            let mut files: Vec<&str> = rows
                .iter()
                .filter_map(|row| row.split(':').next())
                .collect();
            files.sort_unstable();
            files.dedup();
            let more = if output.contains("\n... ") { "+" } else { "" };
            vec![crate::trf!("app.matches", rows.len(), files.len())]
        }
        "glob" => {
            let rows = lines_of(output);
            if rows.is_empty() || output.starts_with("No files found") {
                return vec![crate::tr!("app.no_files").into()];
            }
            // `... and N more` and `... search stopped` are notes, not files.
            let files = rows.iter().filter(|row| !row.starts_with("... ")).count();
            let more = if files < rows.len() { "+" } else { "" };
            vec![crate::trf!("app.files")]
        }
        "shell" => shell_summary(failed, output, streamed),
        "edit" => match edit_count(output) {
            Some(count) => vec![crate::trf!("app.replacements")],
            None => vec![clip(output, 160)],
        },
        "write" | "todo" => vec![clip(output, 160)],
        // `[Qn] question\nUser reply: choice` per question: the answers are what the user
        // wants to see confirmed, not the question again.
        "question" | "ask_user"
            if output
                .lines()
                .any(|line| line.starts_with("User reply: ") || line.starts_with("Answer: ")) =>
        {
            let answers: Vec<&str> = output
                .lines()
                .filter_map(|line| {
                    line.strip_prefix("User reply: ")
                        .or_else(|| line.strip_prefix("Answer: "))
                })
                .collect();
            vec![match answers.as_slice() {
                [one] => clip(&crate::trf!("app.answer"), 160),
                many => clip(
                    &crate::trf!(
                        "app.answers",
                        many.len(),
                        many.join(crate::tr!("app.answers_separator"))
                    ),
                    160,
                ),
            }]
        }
        "browser" if !failed && display_output.starts_with("page=") => {
            let first = display_output.lines().next().unwrap_or_default();
            let page = first
                .split_whitespace()
                .find_map(|w| w.strip_prefix("page="))
                .unwrap_or("p1");
            let refs = first
                .split_whitespace()
                .find_map(|w| w.strip_prefix("refs="))
                .unwrap_or("0");
            let title = display_output
                .lines()
                .find_map(|l| l.strip_prefix("title: "))
                .filter(|t| !t.trim().is_empty())
                .or_else(|| display_output.lines().find_map(|l| l.strip_prefix("url: ")))
                .unwrap_or_default();
            vec![clip(&crate::trf!("app.elements"), 160)]
        }
        _ => {
            let rows = lines_of(display_output);
            match rows.len() {
                0 => Vec::new(),
                1 => vec![clip(rows[0], 160)],
                count => vec![crate::trf!("app.lines_total", clip(rows[0], 120))],
            }
        }
    }
}

/// `exit_code=Some(0) timed_out=false ...\nstdout:\n...\nstderr:\n...` as a status
/// row, with the last lines when they were not streamed or the command failed.
fn shell_summary(failed: bool, output: &str, streamed: bool) -> Vec<String> {
    let header = output.lines().next().unwrap_or_default();
    // Still running in the background: the output so far, then where it went.
    if let Some(rest) = header.strip_prefix("[background #") {
        let id = rest.split(']').next().unwrap_or_default();
        let stdout = output
            .split_once("\nstdout:\n")
            .map(|(_, body)| body.split_once("\nstderr:\n").map_or(body, |(out, _)| out))
            .unwrap_or_default();
        let mut rows = if streamed {
            Vec::new()
        } else {
            tail(stdout, 3)
        };
        rows.push(crate::trf!("app.background_run"));
        return rows;
    }
    let Some(code) = header.strip_prefix("exit_code=") else {
        return tail(output, 4);
    };
    let code = code.split_whitespace().next().unwrap_or_default();
    let code = code
        .strip_prefix("Some(")
        .and_then(|code| code.strip_suffix(')'))
        .unwrap_or(crate::tr!("app.none"));
    let body = output
        .split_once('\n')
        .map(|(_, body)| body)
        .unwrap_or_default();
    let (stdout, stderr) = body
        .strip_prefix("stdout:\n")
        .unwrap_or(body)
        .split_once("\nstderr:\n")
        .unwrap_or((body, ""));
    let mut rows = Vec::new();
    if !streamed {
        let shown = if failed && !stderr.trim().is_empty() {
            stderr
        } else {
            stdout
        };
        rows.extend(tail(shown, if failed { 6 } else { 3 }));
    }
    rows.push(if header.contains("timed_out=true") {
        crate::tr!("app.timed_out").into()
    } else if failed {
        crate::trf!("app.exit_failure")
    } else {
        crate::trf!("app.exit_success")
    });
    rows
}

/// The closing row of a task; `stop` says why cove ended it before the model did.
#[allow(clippy::too_many_arguments)]
pub fn report(
    failed_tools: u32,
    tools: u32,
    model_calls: u32,
    tokens: u64,
    cost: Option<f64>,
    seconds: f64,
    verification: &str,
    stop: Option<&str>,
) -> String {
    let mut parts = vec![crate::trf!("app.calls")];
    if tools > 0 {
        parts.push(if failed_tools > 0 {
            crate::trf!("app.tools_failed")
        } else {
            crate::trf!("app.tool_count")
        });
    }
    parts.push(format!("{} tokens", short_count(tokens)));
    if let Some(cost) = cost {
        parts.push(usd(cost));
    }
    parts.push(duration(seconds));
    if !verification.is_empty() {
        parts.push(verification.to_owned());
    }
    match stop {
        Some(stop) => crate::trf!("app.report_stopped", parts.join(" · ")),
        None => crate::trf!("app.report_done", parts.join(" · ")),
    }
}

/// `52.1k`, `200k`, `1.2M`.
pub fn short_count(count: u64) -> String {
    let (value, unit) = match count {
        0..1000 => return count.to_string(),
        1000..1_000_000 => (count as f64 / 1000.0, "k"),
        _ => (count as f64 / 1_000_000.0, "M"),
    };
    let text = format!("{value:.1}");
    format!("{}{unit}", text.strip_suffix(".0").unwrap_or(&text))
}

pub fn duration(seconds: f64) -> String {
    if seconds < 60.0 {
        format!("{seconds:.0}s")
    } else {
        let whole = seconds as u64;
        format!("{}m{:02}s", whole / 60, whole % 60)
    }
}

/// Styles streamed markdown as it arrives: headings, bold, inline code, lists,
/// quotes, rules and fenced code. Only a line's opening marker or a lone `*` is
/// held back until the next characters decide it.
#[derive(Default)]
pub struct Markdown {
    pending: String,
    /// Something was written on the current line.
    mid_line: bool,
    fence: bool,
    bold: bool,
    code: bool,
    /// The style reapplied after inline code or bold ends (headings, code blocks).
    line_style: &'static str,
    /// Rows of a table being read; it is drawn aligned once it ends.
    table: Vec<String>,
}

impl Markdown {
    pub fn push(&mut self, text: &str) -> String {
        self.pending.push_str(text);
        // The terminal resets styles after every write, so a line continued from an
        // earlier push opens with the styles still in effect.
        let resume = if self.mid_line {
            self.active()
        } else {
            String::new()
        };
        let out = self.render(false);
        if out.is_empty() {
            return out;
        }
        resume + &out
    }

    /// The styles in effect at this point of the line.
    fn active(&self) -> String {
        let mut out = self.restyle();
        if self.code {
            out.push_str(CODE);
        }
        out
    }

    /// Writes what is held back and closes open styles.
    pub fn finish(&mut self) -> String {
        let mut out = self.render(true);
        if self.bold || self.code || !self.line_style.is_empty() {
            out.push_str(RESET);
        }
        self.bold = false;
        self.code = false;
        self.line_style = "";
        // What follows starts on a fresh row (the caller ends the line).
        self.mid_line = false;
        self.fence = false;
        out
    }

    fn render(&mut self, flush: bool) -> String {
        let mut out = String::new();
        loop {
            if self.pending.is_empty() {
                if flush && !self.table.is_empty() {
                    out.push_str(&table(&std::mem::take(&mut self.table)));
                }
                return out;
            }
            if !self.mid_line && !self.fence {
                let end = self.pending.find('\n');
                let line = &self.pending[..end.unwrap_or(self.pending.len())];
                if line.trim_start().starts_with('|') {
                    if end.is_none() && !flush {
                        return out;
                    }
                    let row = line.to_owned();
                    let taken = end.map_or(self.pending.len(), |end| end + 1);
                    self.pending.drain(..taken);
                    self.table.push(row);
                    continue;
                }
                // Any other line ends the table; leading spaces alone may still be a row.
                let decided = end.is_some() || flush || !line.trim().is_empty();
                if !self.table.is_empty() && decided {
                    out.push_str(&table(&std::mem::take(&mut self.table)));
                }
            }
            if !self.mid_line {
                match self.line_start(flush) {
                    Some(text) => out.push_str(&text),
                    None => return out,
                }
                continue;
            }
            let Some(c) = self.pending.chars().next() else {
                return out;
            };
            if c == '\n' {
                self.pending.remove(0);
                if self.bold || self.code || !self.line_style.is_empty() {
                    out.push_str(RESET);
                }
                self.bold = false;
                self.code = false;
                if !self.fence {
                    self.line_style = "";
                }
                out.push('\n');
                self.mid_line = false;
                continue;
            }
            if self.fence {
                let end = self.pending.find('\n').unwrap_or(self.pending.len());
                out.extend(self.pending.drain(..end));
                continue;
            }
            match c {
                '`' => {
                    self.pending.remove(0);
                    self.code = !self.code;
                    out.push_str(if self.code { CODE } else { RESET });
                    if !self.code {
                        out.push_str(&self.restyle());
                    }
                }
                '*' if !self.code => {
                    let mut chars = self.pending.chars();
                    chars.next();
                    match chars.next() {
                        None if !flush => return out,
                        Some('*') => {
                            self.pending.drain(..2);
                            self.bold = !self.bold;
                            out.push_str(if self.bold { BOLD } else { RESET });
                            if !self.bold {
                                out.push_str(&self.restyle());
                            }
                        }
                        _ => {
                            self.pending.remove(0);
                            out.push('*');
                        }
                    }
                }
                _ => {
                    let end = self
                        .pending
                        .find(['\n', '`', '*'])
                        .unwrap_or(self.pending.len())
                        .max(c.len_utf8());
                    out.extend(self.pending.drain(..end));
                }
            }
        }
    }

    fn restyle(&self) -> String {
        let mut out = self.line_style.to_owned();
        if self.bold {
            out.push_str(BOLD);
        }
        out
    }

    /// Decides the opening of a line; `None` while more text is needed.
    fn line_start(&mut self, flush: bool) -> Option<String> {
        let line_end = self.pending.find('\n');
        let line = &self.pending[..line_end.unwrap_or(self.pending.len())];
        let complete = line_end.is_some() || flush;
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        let maybe_fence = trimmed.is_empty() && self.fence || "```".starts_with(trimmed);
        if !complete && maybe_fence {
            return None;
        }
        if trimmed.starts_with("```") {
            // Fence lines are shown dim, whole.
            if !complete {
                return None;
            }
            let fence = line.to_owned();
            self.pending.drain(..line.len());
            self.fence = !self.fence;
            self.line_style = if self.fence { CODE } else { "" };
            self.mid_line = true;
            return Some(format!("{DIM}{fence}{RESET}"));
        }
        if self.fence {
            self.mid_line = true;
            return Some(CODE.to_owned());
        }
        // Too short to tell yet: `#`, `-`, `>`, a rule or a numbered item may follow.
        let undecided = trimmed.is_empty()
            || trimmed.len() < 4
                && trimmed.chars().all(|c| {
                    matches!(c, '#' | '-' | '*' | '_' | '+' | '>' | ' ') || c.is_ascii_digit()
                });
        if undecided && !complete {
            return None;
        }
        let rule = trimmed.len() >= 3
            && ["-", "*", "_"]
                .iter()
                .any(|mark| trimmed.chars().all(|c| c.to_string() == *mark || c == ' '));
        if rule && complete {
            self.pending.drain(..line.len());
            self.mid_line = true;
            return Some(format!(
                "{DIM}{}{RESET}",
                crate::text::borders(&"─".repeat(40))
            ));
        }
        if !complete
            && ["---", "***", "___"]
                .iter()
                .any(|mark| mark.starts_with(trimmed) || trimmed.starts_with(mark))
            && trimmed.len() < 8
        {
            return None;
        }
        self.mid_line = true;
        let hashes = trimmed.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
            self.pending.drain(..indent + hashes + 1);
            self.line_style = if hashes <= 2 { HEADING } else { BOLD };
            return Some(self.line_style.to_owned());
        }
        for marker in ["- ", "* ", "+ "] {
            if trimmed.starts_with(marker) {
                self.pending.drain(..indent + 2);
                return Some(format!("{}{CYAN}•{RESET} ", " ".repeat(indent)));
            }
        }
        if let Some(rest) = trimmed.strip_prefix('>') {
            let skip = indent + 1 + usize::from(rest.starts_with(' '));
            self.pending.drain(..skip);
            self.line_style = DIM;
            return Some(format!("{DIM}│ "));
        }
        Some(String::new())
    }
}

/// A markdown table with its columns aligned: the header bold, `│` between
/// cells, `─┼─` under the header; inline code and bold keep their styles.
fn table(rows: &[String]) -> String {
    let width = crossterm::terminal::size().map_or(80, |(width, _)| usize::from(width));
    table_with_width(rows, width)
}

fn table_with_width(rows: &[String], terminal_width: usize) -> String {
    let separator = |cells: &[String]| {
        cells.iter().all(|cell| {
            let cell = cell.trim_matches(':');
            !cell.is_empty() && cell.chars().all(|c| c == '-')
        })
    };
    let parsed: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            let row = row.trim();
            let row = row.strip_prefix('|').unwrap_or(row);
            let row = row.strip_suffix('|').unwrap_or(row);
            row.split('|').map(|cell| cell.trim().to_owned()).collect()
        })
        .collect();
    let header = parsed.len() > 1 && separator(&parsed[1]);
    let body: Vec<Vec<(String, usize)>> = parsed
        .iter()
        .enumerate()
        .filter(|(index, _)| !(header && *index == 1))
        .map(|(_, cells)| cells.iter().map(|cell| inline(cell)).collect())
        .collect();
    let columns = body.iter().map(Vec::len).max().unwrap_or(0);
    let natural: Vec<usize> = (0..columns)
        .map(|column| {
            body.iter()
                .filter_map(|row| row.get(column).map(|(_, width)| *width))
                .max()
                .unwrap_or(0)
        })
        .collect();
    let available = terminal_width.saturating_sub(2 + columns.saturating_sub(1) * 3);
    if available < columns * 2 {
        let mut out = String::new();
        let indent = if terminal_width >= 4 { "  " } else { "" };
        let width = terminal_width.saturating_sub(indent.len()).max(2);
        for (index, row) in body.iter().enumerate() {
            if header && body.len() > 1 && index == 0 {
                continue;
            }
            for (column, (text, _)) in row.iter().enumerate() {
                let label = if header && body.len() > 1 {
                    body[0]
                        .get(column)
                        .map_or("", |(text, _)| text.as_str())
                        .to_owned()
                } else {
                    crate::trf!("app.column", column + 1)
                };
                for (line, _) in wrap_cell(&format!("{label}:"), width) {
                    out.push_str(&format!("{indent}{BOLD}{line}{RESET}\n"));
                }
                for (line, _) in wrap_cell(text, width) {
                    out.push_str(&format!("{indent}{line}\n"));
                }
            }
            out.push('\n');
        }
        return out;
    }
    let mut widths: Vec<usize> = natural.iter().map(|width| (*width).clamp(1, 2)).collect();
    let mut remaining = available.saturating_sub(widths.iter().sum::<usize>());
    while remaining > 0 {
        let expandable = widths
            .iter()
            .zip(&natural)
            .filter(|(width, max)| width < max)
            .count();
        if expandable == 0 {
            break;
        }
        let share = (remaining / expandable).max(1);
        for (width, max) in widths.iter_mut().zip(&natural) {
            let add = share.min(max.saturating_sub(*width)).min(remaining);
            *width += add;
            remaining -= add;
        }
    }
    let rule: Vec<String> = widths.iter().map(|width| "─".repeat(*width)).collect();
    let rule = crate::text::borders(&rule.join("─┼─")).into_owned();
    let rule = format!("  {DIM}{rule}{RESET}\n");
    let bar = crate::text::borders("│");
    let mut out = String::new();
    let mut previous_height = 1;
    for (index, row) in body.iter().enumerate() {
        let bold = header && index == 0;
        let cells: Vec<Vec<(String, usize)>> = (0..columns)
            .map(|column| {
                let text = row.get(column).map_or("", |(text, _)| text.as_str());
                wrap_cell(text, widths[column])
            })
            .collect();
        let height = cells.iter().map(Vec::len).max().unwrap_or(1);
        if index > usize::from(header) && (height > 1 || previous_height > 1) {
            out.push_str(&rule);
        }
        for line in 0..height {
            let pieces: Vec<String> = (0..columns)
                .map(|column| {
                    let (text, width) = cells[column].get(line).cloned().unwrap_or_default();
                    let pad = " ".repeat(widths[column].saturating_sub(width));
                    if bold {
                        format!("{BOLD}{text}{RESET}{pad}")
                    } else {
                        format!("{text}{pad}")
                    }
                })
                .collect();
            out.push_str(&format!(
                "  {}\n",
                pieces.join(&format!(" {DIM}{bar}{RESET} "))
            ));
        }
        if bold {
            out.push_str(&rule);
        }
        previous_height = height;
    }
    out
}

/// Lines of at most `max_width` columns, broken after a space or around wide (CJK)
/// characters; a word longer than the line is cut where it overflows. Styles open at a
/// break are closed on that line and reopened on the next.
pub(crate) fn wrap_cell(text: &str, max_width: usize) -> Vec<(String, usize)> {
    use unicode_segmentation::UnicodeSegmentation;
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut active = String::new();
    let mut width = 0;
    // The last place on this line to break at: byte offset, width so far, open styles.
    let mut last_break: Option<(usize, usize, String)> = None;
    let mut remaining = text;
    while !remaining.is_empty() {
        if remaining.starts_with('\x1b') {
            let end = remaining.find('m').map_or(remaining.len(), |end| end + 1);
            let sequence = &remaining[..end];
            remaining = &remaining[end..];
            if sequence == RESET {
                active.clear();
            } else {
                active.push_str(sequence);
            }
            line.push_str(sequence);
            continue;
        }
        let grapheme = remaining.graphemes(true).next().unwrap_or(remaining);
        remaining = &remaining[grapheme.len()..];
        let grapheme = if grapheme == "\t" { " " } else { grapheme };
        let cell_width = crate::text::str_width(grapheme);
        if width > 0 && width + cell_width > max_width {
            if let Some((at, before, open)) = last_break.take().filter(|(_, w, _)| *w > 0) {
                let tail = line.split_off(at);
                if !open.is_empty() {
                    line.push_str(RESET);
                }
                lines.push((std::mem::take(&mut line), before));
                line = open + &tail;
                width -= before;
            }
            if width > 0 && width + cell_width > max_width {
                if !active.is_empty() {
                    line.push_str(RESET);
                }
                lines.push((std::mem::replace(&mut line, active.clone()), width));
                width = 0;
            }
        }
        let wide = cell_width > 1;
        if wide && width > 0 {
            last_break = Some((line.len(), width, active.clone()));
        }
        line.push_str(grapheme);
        width += cell_width;
        if wide || grapheme == " " {
            last_break = Some((line.len(), width, active.clone()));
        }
    }
    lines.push((line, width));
    lines
}

/// A table cell with `code` and **bold** styled, and its width on screen.
fn inline(cell: &str) -> (String, usize) {
    let mut out = String::new();
    let mut visible = String::new();
    let (mut code, mut bold) = (false, false);
    let mut chars = cell.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '`' => {
                code = !code;
                out.push_str(if code { CODE } else { RESET });
                if !code && bold {
                    out.push_str(BOLD);
                }
            }
            '*' if !code && chars.peek() == Some(&'*') => {
                chars.next();
                bold = !bold;
                out.push_str(if bold { BOLD } else { RESET });
            }
            c => {
                visible.push(if c == '\t' { ' ' } else { c });
                out.push(c);
            }
        }
    }
    if code || bold {
        out.push_str(RESET);
    }
    (out, crate::text::str_width(&visible))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn costs_show_cents_and_small_costs_four_places() {
        assert_eq!(usd(0.0), "$0.00");
        assert_eq!(usd(0.004), "$0.0040");
        assert_eq!(usd(0.03), "$0.03");
        assert_eq!(usd(1.234), "$1.23");
    }

    fn plain(text: &str) -> String {
        let mut out = String::new();
        let mut escape = false;
        for c in text.chars() {
            if c == '\x1b' {
                escape = true;
            } else if escape {
                escape = !c.is_ascii_alphabetic();
            } else {
                out.push(c);
            }
        }
        out
    }

    fn render(chunks: &[&str]) -> String {
        let mut markdown = Markdown::default();
        let mut out: String = chunks.iter().map(|chunk| markdown.push(chunk)).collect();
        out.push_str(&markdown.finish());
        out
    }

    #[test]
    fn markers_become_styles_across_chunk_boundaries() {
        let out = render(&[
            "## 方",
            "案\n- 先",
            "读 **代",
            "码*",
            "* 再改 `main",
            ".rs`\n",
        ]);
        assert_eq!(plain(&out), "方案\n• 先读 代码 再改 main.rs\n");
        assert!(out.contains(BOLD) && out.contains(CODE));
    }

    #[test]
    fn fenced_code_is_left_as_written() {
        let out = render(&["```rust\nlet a = *b ** c;\n", "```\n", "完成"]);
        assert_eq!(plain(&out), "```rust\nlet a = *b ** c;\n```\n完成");
    }

    #[test]
    fn plain_text_streams_without_waiting_for_the_line_end() {
        let mut markdown = Markdown::default();
        assert_eq!(plain(&markdown.push("好的，我来")), "好的，我来");
        assert_eq!(plain(&markdown.push("看看")), "看看");
        // A list marker needs the next character, a number the next two.
        assert_eq!(markdown.push("\n-"), "\n");
        assert_eq!(plain(&markdown.push(" 一")), "• 一");
        assert_eq!(
            plain(&markdown.push("\n---\n")),
            format!("\n{}\n", "─".repeat(40))
        );
        assert_eq!(plain(&markdown.push("1. 二")), "1. 二");
    }

    #[test]
    fn styles_carry_over_to_the_next_push() {
        let mut markdown = Markdown::default();
        markdown.push("见 `price-engine-");
        // The console reset the style after the last write; this one restores it.
        assert!(markdown.push("quote-binance` 目录").starts_with(CODE));
        markdown.push("\n## 二、");
        assert!(markdown.push("开始").starts_with(HEADING));
    }

    #[test]
    fn tables_are_aligned() {
        let out = render(&[
            "| 链路 | 从哪里看起 |\n|---|---|\n| 行",
            "情 | `a` → b |\n| 保证金 | c |\n\n",
            "完",
        ]);
        assert_eq!(
            plain(&out),
            "  链路   │ 从哪里看起\n  ───────┼───────────\n  行情   │ a → b     \n  保证金 │ c         \n\n完"
        );
    }

    #[test]
    fn table_wraps_each_cell_with_visible_column_boundaries() {
        let rows = [
            "| 名称 | 说明 |",
            "|---|---|",
            "| 一 | 这是很长的说明内容 |",
            "| 二 | 短 |",
        ]
        .map(str::to_owned);
        let out = plain(&table_with_width(&rows, 17));
        assert_eq!(
            out,
            "  名称 │ 说明    \n  ─────┼─────────\n  一   │ 这是很长\n       │ 的说明内\n       │ 容      \n  ─────┼─────────\n  二   │ 短      \n"
        );
        use unicode_width::UnicodeWidthStr;
        assert!(out.lines().all(|line| line.width() <= 17));
    }

    #[test]
    fn narrow_tables_show_column_labels_and_keep_graphemes_together() {
        let rows = [
            "| 名称 | 说明 | 状态 |",
            "|---|---|---|",
            "| 甲 | 👩‍💻测试 | 好 |",
        ]
        .map(str::to_owned);
        let out = plain(&table_with_width(&rows, 8));
        assert!(out.contains("名称:\n  甲\n"));
        assert!(out.contains("说明:\n  👩‍💻测试\n"));
        assert!(out.contains("状态:\n  好\n"));
        use unicode_width::UnicodeWidthStr;
        assert!(out.lines().all(|line| line.width() <= 8));
    }

    #[test]
    fn wrapped_inline_code_keeps_its_style() {
        let lines = wrap_cell(&inline("`abcdefgh`").0, 4);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].0, format!("{CODE}abcd{RESET}"));
        assert_eq!(lines[1].0, format!("{CODE}efgh{RESET}"));
    }

    /// Cells break at spaces and around CJK, not inside a word.
    #[test]
    fn cells_wrap_between_words() {
        let texts = |lines: Vec<(String, usize)>| -> Vec<String> {
            lines.into_iter().map(|(text, _)| plain(&text)).collect()
        };
        assert_eq!(
            texts(wrap_cell("is a positional record", 12)),
            ["is a ", "positional ", "record"]
        );
        assert_eq!(
            texts(wrap_cell("会抛ObjectDisposed", 12)),
            ["会抛", "ObjectDispos", "ed"]
        );
        assert_eq!(
            texts(wrap_cell("这是很长的说明内容", 8)),
            ["这是很长", "的说明内", "容"]
        );
        for (text, width) in wrap_cell("is a positional record", 12) {
            assert!(width <= 12);
            assert_eq!(
                width,
                unicode_width::UnicodeWidthStr::width(plain(&text).as_str())
            );
        }
        // A style open at the break carries over to the next line.
        let lines = wrap_cell(&inline("see `foo bar baz`").0, 9);
        assert_eq!(lines[0].0, format!("see {CODE}foo {RESET}"));
        assert_eq!(lines[1].0, format!("{CODE}bar baz{RESET}"));
    }

    #[test]
    fn narrow_tables_without_headers_number_the_columns() {
        let rows = ["| first | second | third |"].map(str::to_owned);
        let out = plain(&table_with_width(&rows, 8));
        assert!(out.contains("列 1:\n  first\n"));
        assert!(out.contains("列 2:\n  second\n"));
        assert!(out.contains("列 3:\n  third\n"));
    }

    #[test]
    fn narrow_header_only_table_keeps_its_content() {
        let rows = ["| 名称 | 说明 | 状态 |", "|---|---|---|"].map(str::to_owned);
        let out = plain(&table_with_width(&rows, 8));
        assert!(out.contains("名称"));
        assert!(out.contains("说明"));
        assert!(out.contains("状态"));
    }

    #[test]
    fn a_lone_star_is_kept() {
        assert_eq!(plain(&render(&["2 * 3 = 6"])), "2 * 3 = 6");
        assert_eq!(plain(&render(&["末尾*"])), "末尾*");
    }

    #[test]
    fn tool_titles_name_the_key_argument() {
        let input = serde_json::json!({"path": "src/main.rs", "offset": 40});
        assert_eq!(tool_title("read", &input), "读取 src/main.rs:40");
        let input = serde_json::json!({"pattern": "fn main", "include": "*.rs"});
        assert_eq!(tool_title("grep", &input), "搜索 \"fn main\" · *.rs");
        let input = serde_json::json!({"command": "cargo test\ncargo build"});
        assert_eq!(tool_title("shell", &input), "运行 cargo test…");
        assert_eq!(tool_title("todo", &serde_json::json!({})), "更新待办");
        let input = serde_json::json!({"pattern": "*.dll", "include_ignored": true});
        assert_eq!(
            tool_title("glob", &input),
            "查找文件 *.dll · 含被忽略的文件"
        );
    }

    #[test]
    fn helper_scripts_are_told_from_project_code() {
        // Not under the temp directory, which itself counts as scratch.
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        std::fs::create_dir_all(&base).unwrap();
        let dir = tempfile::tempdir_in(base).unwrap();
        let root = dir.path().join("proj");
        std::fs::create_dir_all(&root).unwrap();
        let shell =
            |command: &str| scratch_call("shell", &serde_json::json!({"command": command}), &root);
        let write = |path: &str| scratch_call("write", &serde_json::json!({"path": path}), &root);
        assert!(shell("python -c \"import json; print(1)\""));
        assert!(shell("python3 - <<'EOF'\nprint(1)\nEOF"));
        assert!(shell("@'\nprint(1)\n'@ | python -"));
        assert!(shell("cd sub && py -3 target/tmp/check.py"));
        assert!(shell("node -e \"console.log(1)\""));
        assert!(!shell("python -m pytest"));
        assert!(shell("python repro.py"));
        assert!(!shell("cargo test -- --nocapture"));
        assert!(!shell("git log | head"));
        // No Python packaging: a `.py` file is a helper; with it, project code.
        assert!(write("repro.py"));
        assert!(write("target/tmp/x.ps1"));
        assert!(!write("build.bat"));
        assert!(!write("src/main.rs"));
        // A module of a package directory is project code even without packaging.
        std::fs::create_dir_all(root.join("shop")).unwrap();
        std::fs::write(root.join("shop/__init__.py"), "").unwrap();
        assert!(!write("shop/pricing.py"));
        assert!(!scratch_call(
            "edit",
            &serde_json::json!({"path": "shop/pricing.py"}),
            &root
        ));
        std::fs::write(root.join("pyproject.toml"), "").unwrap();
        assert!(!write("repro.py"));
        assert!(!shell("python tools/gen.py"));
        assert!(write("tmp/repro.py"));
    }

    #[test]
    fn edits_show_the_lines_they_change() {
        let strip = |rows: Vec<String>| -> Vec<String> {
            rows.iter()
                .map(|row| {
                    regex::Regex::new(r"\x1b\[[0-9;]*m")
                        .unwrap()
                        .replace_all(row, "")
                        .into_owned()
                })
                .collect()
        };
        let input = serde_json::json!({
            "old": "def shipping(amount):\n    return 0 if amount > LIMIT else FEE\n",
            "new": "def shipping(amount):\n    return 0 if amount >= LIMIT else FEE\n",
        });
        assert_eq!(
            strip(edit_preview(&input)),
            [
                "  │ -     return 0 if amount > LIMIT else FEE",
                "  │ +     return 0 if amount >= LIMIT else FEE",
            ]
        );
        let long = serde_json::json!({
            "old_string": "a",
            "new_string": (0..12).map(|n| format!("line {n}")).collect::<Vec<_>>().join("\n"),
        });
        let rows = strip(edit_preview(&long));
        assert_eq!(rows.len(), 7);
        assert!(rows[6].contains("共 +12 −1 行"), "{rows:?}");
        assert!(edit_preview(&serde_json::json!({"path": "x"})).is_empty());
        assert_eq!(
            summary(
                "edit",
                false,
                "Edited src/a.py: 2 replacement(s)\n3: x",
                false
            ),
            ["改了 2 处"]
        );
    }

    #[test]
    fn question_receipts_show_the_answers() {
        let one = "[Q1] 接下来怎么走？\nUser reply: 3. 先修测试";
        assert_eq!(summary("question", false, one, false), ["答：3. 先修测试"]);
        let two = "[Q1] 先做哪个？\nAnswer: 先修测试\n\n[Q2] 要提交吗？\nAnswer: (no answer)\n\nThe user answered Q1 in their own words; read the later answers in its light, and treat (no answer) as skipped.";
        assert_eq!(
            summary("question", false, two, false),
            ["2 个问题，答：先修测试；(no answer)"]
        );
    }

    #[test]
    fn results_are_summarized() {
        let grep = "src/a.rs:1:fn main\nsrc/a.rs:9:fn main2\nsrc/b.rs:3:fn main";
        assert_eq!(summary("grep", false, grep, false), ["3 处匹配，2 个文件"]);
        let hinted = "No matches found (files excluded by .gitignore were skipped; include_ignored=true searches them)";
        assert_eq!(summary("grep", false, hinted, false), ["没有匹配"]);
        let hinted = hinted.replace("No matches found", "No files found");
        assert_eq!(summary("glob", false, &hinted, false), ["没有文件"]);
        let glob = "a.rs\nb.rs\n... search stopped after 20 s; results are incomplete, narrow path or pattern";
        assert_eq!(summary("glob", false, glob, false), ["2+ 个文件"]);
        let shell = "exit_code=Some(1) timed_out=false truncated=false encoding_warning=false\nstdout:\nok\nstderr:\nerror: boom\n";
        let rows = summary("shell", true, shell, false);
        assert_eq!(rows, ["error: boom", "✗ 退出码 1"]);
        let rows = summary("shell", false, &shell.replace("Some(1)", "Some(0)"), true);
        assert_eq!(plain(&rows.join("|")), "✓ 退出码 0");
        let read = "1\tuse a;\n2\tuse b;\n... [showing lines 1-2 of 90]\n[next: offset=3]";
        assert_eq!(summary("read", false, read, false), ["第 1-2，共 90 行"]);
        let refused = "The user denied this call (Run shell command (unsandboxed): curl x; user reply: 不要上传). Do not retry it.";
        assert_eq!(
            summary("shell", true, refused, false),
            ["已拒绝：不要上传（已告诉模型）"]
        );
        let unattended = "This call needs approval, but nobody can be asked: cove is running without a terminal (-p, a pipe or a background agent), so it was not run (git rm a). Do not retry it.";
        assert_eq!(
            summary("shell", true, unattended, false),
            ["未执行：需要批准，但没有终端可以询问（已告诉模型）"]
        );
    }
}
