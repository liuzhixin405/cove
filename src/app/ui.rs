use std::{
    io::{IsTerminal, Write},
    time::Duration,
};

use crossterm::{
    ExecutableCommand,
    cursor::MoveLeft,
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    terminal::{self, Clear, ClearType},
};
use futures_util::future::BoxFuture;
use tokio_util::sync::CancellationToken;

use crate::{
    app::{completion::Completer, console},
    domain::{Error, Event as AgentEvent, Prompt, PromptKind, Result, UserInput},
    engine::agent::TaskReport,
};

pub struct ConsoleInput;

impl UserInput for ConsoleInput {
    fn ask_prompt(
        &self,
        mut prompt: Prompt,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            // One question at a time: a new one would withdraw the one being answered
            // (approvals, lock waits, gates, the question tool, loop detection).
            static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
            let _turn = tokio::select! {
                turn = TURN.lock() => turn,
                () = cancel.cancelled() => return Err(Error::Cancelled),
            };
            if let Some(console) = console::active() {
                if prompt.kind == PromptKind::Approval && console::rich() {
                    prompt.text = approval_box(&prompt.text);
                }
                return tokio::select! {
                    answer = console.ask_prompt(prompt) => answer,
                    () = cancel.cancelled() => {
                        console.cancel_ask();
                        Err(Error::Cancelled)
                    }
                };
            }
            if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
                return Err(Error::Approval("console input requires a terminal".into()));
            }
            crate::app::focus::bring_terminal_forward();
            let text = prompt.text;
            let masked = prompt.masked;
            tokio::task::spawn_blocking(move || read_answer(&text, &cancel, masked))
                .await
                .map_err(|err| Error::Tool(format!("console input failed: {err}")))?
        })
    }

    fn answer(&self, prompt: String, cancel: CancellationToken) -> BoxFuture<'_, Result<String>> {
        self.ask_prompt(Prompt::line(prompt), cancel)
    }
}

/// An approval question's leading lines framed in yellow, warnings in red; the
/// last line (where the answer is typed) stays below the frame.
fn approval_box(prompt: &str) -> String {
    let Some((head, tail)) = prompt.rsplit_once('\n') else {
        return prompt.to_owned();
    };
    let mut out = String::from("\n");
    for (index, line) in head.lines().enumerate() {
        if index == 0 {
            out.push_str(&format!("\x1b[33m┌\x1b[0m \x1b[1;33m{line}\x1b[0m\n"));
        } else if line.starts_with("警告") {
            out.push_str(&format!("\x1b[33m│\x1b[0m \x1b[31m{line}\x1b[0m\n"));
        } else if line.split_once(". ").is_some_and(|(number, _)| {
            !number.is_empty() && number.chars().all(|c| c.is_ascii_digit())
        }) {
            // Choice rows stay plain at the line start: the console reads them as the
            // options Up/Down walk. Only the part after " - " is dimmed.
            let (choice, covers) = line.split_once(" - ").unwrap_or((line, ""));
            if covers.is_empty() {
                out.push_str(&format!("  {choice}\n"));
            } else {
                out.push_str(&format!("  {choice} - \x1b[2m{covers}\x1b[0m\n"));
            }
        } else {
            out.push_str(&format!("\x1b[33m│\x1b[0m {line}\n"));
        }
    }
    out.push_str(&format!(
        "\x1b[33m└\x1b[0m \x1b[2m按 y/s/a 直接选，或上下键选择后回车；直接回车 = 拒绝\x1b[0m\n{tail}"
    ));
    out
}

struct RawMode;

impl Drop for RawMode {
    fn drop(&mut self) {
        if let Err(err) = terminal::disable_raw_mode() {
            eprintln!("无法恢复终端输入模式：{err}；如果终端显示异常，请关闭后重新打开它");
        }
    }
}

/// Blocking terminal prompt for startup setup; `masked` echoes `*` (for API keys).
pub fn prompt_line(prompt: &str, masked: bool) -> Result<String> {
    if let Some(console) = console::active() {
        return console.ask_blocking(prompt, masked);
    }
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return Err(Error::Approval(
            "这里需要在终端里输入；请在终端窗口中运行 cove，或先写好配置文件（见 docs/config.example.json）".into(),
        ));
    }
    read_answer(prompt, &CancellationToken::new(), masked)
}

fn read_answer(prompt: &str, cancel: &CancellationToken, masked: bool) -> Result<String> {
    let mut output = std::io::stderr();
    write!(output, "\n{}", crate::text::visible(prompt))?;
    output.flush()?;
    terminal::enable_raw_mode()?;
    let _guard = RawMode;
    let mut answer = String::new();
    loop {
        if cancel.is_cancelled() {
            write!(output, "\r\n")?;
            return Err(Error::Cancelled);
        }
        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        if let Event::Key(key) = event::read()? {
            if key.kind == KeyEventKind::Release {
                continue;
            }
            match key.code {
                KeyCode::Enter => {
                    write!(output, "\r\n")?;
                    return Ok(answer);
                }
                KeyCode::Esc => {
                    cancel.cancel();
                }
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    cancel.cancel();
                }
                KeyCode::Char('d')
                    if key.modifiers.contains(KeyModifiers::CONTROL) && answer.is_empty() =>
                {
                    write!(output, "\r\n")?;
                    return Err(Error::InputClosed);
                }
                KeyCode::Char(c) if !c.is_control() && answer.len() < 4096 => {
                    answer.push(c);
                    if masked {
                        write!(output, "*")?;
                    } else {
                        write!(output, "{c}")?;
                    }
                }
                KeyCode::Backspace => {
                    if let Some(last) = answer.pop() {
                        let width = if masked {
                            1
                        } else {
                            crate::text::char_width(last) as u16
                        };
                        if width > 0 {
                            output
                                .execute(MoveLeft(width))?
                                .execute(Clear(ClearType::UntilNewLine))?;
                        }
                    }
                }
                _ => {}
            }
            output.flush()?;
        }
    }
}

static SHOW_REASONING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `show_reasoning`: print reasoning text live (to stderr) instead of hiding it.
pub fn set_show_reasoning(show: bool) {
    SHOW_REASONING.store(show, std::sync::atomic::Ordering::Relaxed);
}

static LIVE_OUTPUT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// `live_output: false` streams nothing while a command runs; the finished summary
/// prints a short tail instead (more lines and stderr when it failed).
pub fn set_live_output(live: bool) {
    LIVE_OUTPUT.store(live, std::sync::atomic::Ordering::Relaxed);
}

pub async fn consume_events(
    mut receiver: tokio::sync::mpsc::Receiver<AgentEvent>,
    cancel: CancellationToken,
) -> std::io::Result<()> {
    if console::rich() {
        let result = rich_events(receiver).await;
        if result.is_err() {
            cancel.cancel();
        }
        return result;
    }
    let result = async {
        let err = |text: String| console::write(false, &text);
        // Output already shown live is not repeated when the tool finishes.
        let mut streamed = false;
        while let Some(event) = receiver.recv().await {
            match event {
                AgentEvent::Output {
                    line,
                    stderr: error,
                } => {
                    streamed = true;
                    err(format!(
                        "  {} {}\n",
                        if error { "!" } else { "|" },
                        crate::text::visible(&line)
                    ))?;
                }
                AgentEvent::ToolFinished {
                    id: _,
                    name,
                    failed,
                    output,
                } if std::mem::take(&mut streamed) => {
                    let id = crate::app::blocks::BLOCKS.add(&name, failed, &output);
                    err(format!(
                        "[{}] {}: {}  #{id}\n",
                        if failed { "failed" } else { "ok" },
                        crate::text::visible(&name),
                        crate::text::visible(output.lines().next().unwrap_or_default())
                    ))?
                }
                AgentEvent::Notice(text) => {
                    err(format!("\n[notice] {}\n", crate::text::visible(&text)))?
                }
                AgentEvent::Text(text) => console::write(true, &crate::text::visible(&text))?,
                AgentEvent::Reasoning(text) => {
                    if SHOW_REASONING.load(std::sync::atomic::Ordering::Relaxed) {
                        // Dimmed on a terminal, so it reads as thinking, not the answer.
                        if std::io::stderr().is_terminal() {
                            err(format!("\x1b[2m{}\x1b[0m", crate::text::visible(&text)))?;
                        } else {
                            err(crate::text::visible(&text))?;
                        }
                    }
                }
                AgentEvent::ToolStarted { name, .. } => {
                    streamed = false;
                    err(format!("\n[tool] {}\n", crate::text::visible(&name)))?
                }
                AgentEvent::ToolFinished {
                    id: _,
                    name,
                    failed,
                    output,
                } => {
                    // Tool results are shown shortened; `/expand <n>` prints them in full.
                    let id = crate::app::blocks::BLOCKS.add(&name, failed, &output);
                    err(format!(
                        "[{}] {}: {}\n",
                        if failed { "failed" } else { "ok" },
                        crate::text::visible(&name),
                        crate::text::visible(&crate::app::blocks::inline(&output, id))
                    ))?
                }
                AgentEvent::Usage { .. } | AgentEvent::Activity(_) => {}
            }
        }
        console::write(true, "\n")
    }
    .await;
    if result.is_err() {
        cancel.cancel();
    }
    result
}

/// What the console shows last, so each kind of output opens its own block.
#[derive(PartialEq)]
enum Block {
    None,
    Reply,
    Reasoning,
    Tool,
}

/// The console's view of a task: replies under a white `●` with markdown styled,
/// reasoning dim and italic under `✻`, each tool as a cyan `●` title with its result
/// under `└`, and what the task does now in the status row.
async fn rich_events(mut receiver: tokio::sync::mpsc::Receiver<AgentEvent>) -> std::io::Result<()> {
    use crate::app::render;
    const REASONING: &str = "\x1b[2;3m";
    let console = console::active();
    let activity = |text: &str| {
        if let Some(console) = console {
            console.set_activity(text);
        }
    };
    let mut markdown = render::Markdown::default();
    let mut block = Block::None;
    // Whether the last character written ended a line.
    let mut line_done = true;
    // Running tools: name, title, whether the title was written and whether the call
    // is a hidden helper script; the title row
    // last written, while nothing followed it except its own live output.
    let mut running: Vec<(String, String, bool, bool)> = Vec::new();
    // The changed lines of edits still running, shown with their results.
    let mut previews: Vec<(String, Vec<String>)> = Vec::new();
    let mut open: Option<String> = None;
    let mut streamed = false;
    // `/expand` ids of helper-script calls left out of the transcript.
    let mut hidden: Vec<u64> = Vec::new();
    let verbose = crate::app::blocks::VERBOSE.load(std::sync::atomic::Ordering::Relaxed);
    let root = console.map(|console| console.cwd());
    // Reply deltas batch here; flushed on line boundaries, at 4 KiB, or before any
    // other kind of output, so streaming does not write the terminal per token.
    let mut buffered = String::new();
    // Hidden reasoning since then; a dim row says how long it took.
    let mut thinking: Option<std::time::Instant> = None;
    activity("思考中");
    // Starts a block of another kind on a fresh row, after a blank row.
    let open_block = |block: &mut Block,
                      next: Block,
                      line_done: &mut bool,
                      markdown: &mut render::Markdown|
     -> std::io::Result<()> {
        let mut out = markdown.finish();
        if !*line_done || !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
        *line_done = true;
        *block = next;
        console::write(true, &out)
    };
    while let Some(event) = receiver.recv().await {
        // Anything that is not reply text flushes buffered reply deltas first.
        if !matches!(event, AgentEvent::Text(_)) && !buffered.is_empty() {
            line_done = buffered.ends_with('\n');
            console::write(true, &buffered)?;
            buffered.clear();
        }
        if !matches!(
            event,
            AgentEvent::Reasoning(_) | AgentEvent::Usage { .. } | AgentEvent::Activity(_)
        ) && let Some(since) = thinking.take()
        {
            open_block(&mut block, Block::Reasoning, &mut line_done, &mut markdown)?;
            console::write(false, &thought(since.elapsed().as_secs_f64()))?;
        }
        match event {
            AgentEvent::Text(text) => {
                if block != Block::Reply {
                    open_block(&mut block, Block::Reply, &mut line_done, &mut markdown)?;
                    console::write(true, "\x1b[1;37m●\x1b[0m ")?;
                    activity("回复中");
                    open = None;
                }
                buffered.push_str(&markdown.push(&crate::text::visible(&text)));
                if buffered.ends_with('\n') || buffered.len() >= 4096 {
                    line_done = buffered.ends_with('\n');
                    console::write(true, &buffered)?;
                    buffered.clear();
                }
            }
            AgentEvent::Reasoning(text) => {
                activity("思考中");
                if !SHOW_REASONING.load(std::sync::atomic::Ordering::Relaxed) {
                    thinking.get_or_insert_with(std::time::Instant::now);
                    continue;
                }
                if block != Block::Reasoning {
                    open_block(&mut block, Block::Reasoning, &mut line_done, &mut markdown)?;
                    console::write(false, "\x1b[2m✻ 思考过程\x1b[0m\n")?;
                    open = None;
                }
                let text = crate::text::visible(&text);
                line_done = text.ends_with('\n');
                console::write(false, &format!("{REASONING}{text}\x1b[0m"))?;
            }
            AgentEvent::ToolStarted { name, input, .. } => {
                // The title is written with the first live output or the result,
                // so calls running side by side do not leave a row of bare titles.
                let title = render::tool_title(&name, &input);
                let scratch = !verbose
                    && root
                        .as_deref()
                        .is_some_and(|root| render::scratch_call(&name, &input, root));
                if scratch {
                    activity("运行辅助脚本");
                    running.push((name, title, false, true));
                    continue;
                }
                if block != Block::Tool || !line_done {
                    open_block(&mut block, Block::Tool, &mut line_done, &mut markdown)?;
                }
                activity(&title);
                if name == "edit" {
                    previews.push((name.clone(), render::edit_preview(&input)));
                }
                running.push((name, title, false, false));
                streamed = false;
            }
            AgentEvent::Output { line, stderr } => {
                if !LIVE_OUTPUT.load(std::sync::atomic::Ordering::Relaxed)
                    || running.last().is_some_and(|(_, _, _, scratch)| *scratch)
                {
                    // Quiet: the finished summary prints a short tail instead.
                    continue;
                }
                streamed = true;
                let mut out = String::new();
                if let Some((_, title, shown, _)) = running.last_mut()
                    && !*shown
                {
                    *shown = true;
                    out.push_str(&render::tool_started(&crate::text::visible(title)));
                    open = Some(title.clone());
                }
                out.push_str(&render::output_line(&crate::text::visible(&line), stderr));
                console::write(false, &out)?;
            }
            AgentEvent::ToolFinished {
                id: _,
                name,
                failed,
                output,
            } => {
                let id = crate::app::blocks::BLOCKS.add(&name, failed, &output);
                // The main agent's plan for the Alt+M panel (subagent tools arrive as
                // output rows, not here).
                if name == "todo"
                    && !failed
                    && let Some(console) = console
                {
                    console.set_plan(&output);
                }
                let finished = running
                    .iter()
                    .position(|(running, _, _, _)| *running == name)
                    .map(|at| running.remove(at));
                let next = |running: &[(String, String, bool, bool)]| match running.last() {
                    Some((_, _, _, true)) => "运行辅助脚本".to_owned(),
                    Some((_, title, _, _)) => title.clone(),
                    None => "思考中".to_owned(),
                };
                if let Some((_, _, _, true)) = finished {
                    hidden.push(id);
                    activity(&next(&running));
                    continue;
                }
                let title = finished.map(|(_, title, _, _)| title);
                let mut out = String::new();
                if let Some(title) = title
                    && open.as_ref() != Some(&title)
                {
                    out.push_str(&render::tool_started(&crate::text::visible(&title)));
                }
                // An edit shows the lines it changed above its result.
                if let Some(at) = previews.iter().position(|(running, _)| *running == name) {
                    let (_, rows) = previews.remove(at);
                    if !failed {
                        for row in rows {
                            out.push_str(&row);
                            out.push('\n');
                        }
                    }
                }
                // `verbose`: the whole result above its summary (output shown live is not repeated).
                if verbose && !streamed {
                    for line in output.lines() {
                        out.push_str(&render::output_line(&crate::text::visible(line), false));
                    }
                }
                out.push_str(&render::tool_finished(
                    &name,
                    failed,
                    &crate::text::visible(&output),
                    id,
                    std::mem::take(&mut streamed),
                ));
                console::write(false, &out)?;
                open = None;
                activity(&next(&running));
            }
            AgentEvent::Notice(text) => {
                if !line_done || block != Block::None {
                    open_block(&mut block, Block::None, &mut line_done, &mut markdown)?;
                }
                console::write(
                    false,
                    &format!("\x1b[33m!\x1b[0m {}\n", crate::text::visible(&text)),
                )?;
                open = None;
            }
            AgentEvent::Activity(text) => activity(&crate::text::visible(&text)),
            AgentEvent::Usage { tokens, .. } => {
                if let Some(console) = console {
                    console.add_tokens(tokens);
                }
            }
        }
    }
    if !buffered.is_empty() {
        line_done = buffered.ends_with('\n');
        console::write(true, &buffered)?;
    }
    let mut out = markdown.finish();
    if !line_done || !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    console::write(true, &out)?;
    if hidden.is_empty() {
        return Ok(());
    }
    let ids: Vec<String> = hidden.iter().map(|id| format!("#{id}")).collect();
    console::write(
        false,
        &format!(
            "\x1b[2m（{} 个辅助脚本调用未展示：{}，/expand 查看）\x1b[0m\n",
            hidden.len(),
            ids.join(" ")
        ),
    )
}

/// The row standing for hidden reasoning; the first one tells how to show it.
fn thought(seconds: f64) -> String {
    static HINTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let hint = if HINTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        ""
    } else {
        "（配置 show_reasoning: true 可显示思考内容）"
    };
    format!(
        "\x1b[2;3m✻ 思考了 {}{hint}\x1b[0m\n",
        crate::app::render::duration(seconds.max(1.0))
    )
}

/// REPL lines: from the console on a terminal, else from plain stdin lines.
pub struct ReplInput {
    lines: Option<tokio::sync::mpsc::Receiver<Result<Option<String>>>>,
    /// Images the console attached to the last line read.
    pub attachments: Vec<std::path::PathBuf>,
}

impl ReplInput {
    pub fn open() -> Self {
        if console::active().is_some() {
            return Self {
                lines: None,
                attachments: Vec::new(),
            };
        }
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        std::thread::spawn(move || {
            use std::io::{BufRead, Read};
            let stdin = std::io::stdin();
            let mut reader = std::io::BufReader::new(stdin.lock());
            loop {
                let mut line = String::new();
                let read = (&mut reader).take(64 * 1024 + 1).read_line(&mut line);
                let result = match read {
                    Ok(0) => Ok(None),
                    Ok(_) if line.len() <= 64 * 1024 => Ok(Some(line)),
                    Ok(_) => Err(Error::Limit(
                        "输入行超过 64 KiB；请把长文本存成文件，再用 @路径 附加".into(),
                    )),
                    Err(err) => Err(Error::Io(err)),
                };
                let finished = !matches!(result, Ok(Some(_)));
                if sender.blocking_send(result).is_err() || finished {
                    break;
                }
            }
        });
        Self {
            lines: Some(receiver),
            attachments: Vec::new(),
        }
    }

    /// The next line; on the console, `completer` offers completions while typing.
    pub async fn read(&mut self, completer: Completer) -> Result<Option<String>> {
        if let Some(console) = console::active() {
            console.set_completer(completer);
            return Ok(match console.next_line().await {
                console::Input::Line(line, attachments) => {
                    self.attachments = attachments;
                    Some(line)
                }
                console::Input::Closed => None,
            });
        }
        let receiver = self
            .lines
            .as_mut()
            .ok_or_else(|| Error::Session("输入源不可用；请重新启动 cove".into()))?;
        tokio::select! {
            signal = tokio::signal::ctrl_c() => { signal?; Err(Error::Cancelled) },
            line = receiver.recv() => line.unwrap_or(Ok(None)),
        }
    }
}

pub fn print_text(text: &str, diagnostic: bool) -> std::io::Result<()> {
    console::write(!diagnostic, &crate::text::visible(text))
}

pub fn print_error(text: &str) -> std::io::Result<()> {
    console::write(false, &format!("错误：{}\n", crate::text::visible(text)))
}

pub fn print_report(report: &TaskReport) -> std::io::Result<()> {
    let cost = report
        .estimated_cost
        .map(|cost| format!("预估费用 {}", crate::app::render::usd(cost)))
        .unwrap_or_else(|| "费用未知".into());
    let verification = match report.verification {
        Some(crate::safety::verify::Outcome::Passed) => "验证通过",
        Some(crate::safety::verify::Outcome::Failed) => "验证未通过",
        Some(crate::safety::verify::Outcome::NotRun) => "验证未运行",
        None => "无自动验证",
    };
    let stop = report.stop.map(|stop| stop.note()).or_else(|| {
        (report.verification == Some(crate::safety::verify::Outcome::Failed))
            .then(|| "自动检查失败".to_owned())
    });
    if console::rich() {
        let seconds = console::active().map_or(0.0, |console| console.elapsed());
        let verification = if report.verification.is_some() {
            verification
        } else {
            ""
        };
        return console::write(
            false,
            &crate::app::render::report(
                report.tools_failed,
                report.tools_run,
                report.model_calls,
                report.usage.input + report.usage.output,
                report.estimated_cost,
                seconds,
                verification,
                stop.as_deref(),
            ),
        );
    }
    let ending = match &stop {
        Some(stop) => format!("{stop}，任务没有完成"),
        None => "这是模型自行结束，不代表已独立验收".to_owned(),
    };
    console::write(
        false,
        &format!(
            "\n[summary] 模型调用 {} 次，工具 {} 个（失败 {}），输入 {} / 输出 {} tokens，{}；{verification}；{ending}\n",
            report.model_calls,
            report.tools_run,
            report.tools_failed,
            report.usage.input,
            report.usage.output,
            cost
        ),
    )
}
