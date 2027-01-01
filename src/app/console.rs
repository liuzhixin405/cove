//! The interactive terminal. While the REPL runs, one thread owns the keyboard
//! and keeps the input line on screen, also while a task works: plain text typed
//! then steers the task at its next model call, slash commands queue behind it,
//! Esc twice or Ctrl+C interrupts it, and questions are answered on the same
//! line (a single key where the question lists them). Everything printed goes
//! through [`write`], which draws it above the input instead of through it.

use std::{
    collections::VecDeque,
    io::{IsTerminal, Write},
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex, OnceLock, atomic::AtomicBool},
    time::{Duration, Instant},
};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures_util::future::BoxFuture;
use tokio::sync::{Notify, mpsc, oneshot};
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    app::completion::{self, Candidate, Completer},
    domain::{Block, Error, Message, Result, Usage},
    engine::turn::TurnHook,
    session::Session,
    tools::ToolOutput,
};

/// Most candidates listed below the input at once.
const PANEL_ROWS: usize = 6;
/// Characters one input may hold.
const LINE_LIMIT: usize = 64 * 1024;
/// How long the second Esc has to follow the first to interrupt a task.
const ESC_WINDOW: Duration = Duration::from_secs(2);
/// Lines the input history keeps.
const HISTORY_LIMIT: usize = 1000;
/// History file size that triggers a rewrite with the newest entries.
const HISTORY_FILE_LIMIT: u64 = 2 * 1024 * 1024;
/// Rows a multi-line input may take before the rest scrolls out of view.
const INPUT_ROWS: usize = 12;
/// Steering messages waiting for the running task.
const STEER_LIMIT: usize = 16;
/// How long keys are ignored after a question brought the window forward.
const FOCUS_KEY_HOLD: Duration = Duration::from_millis(700);
/// What the user typed, in the transcript: bright bold text on a shaded band, so a
/// question stands apart from replies in the default colour. Yellow while queued.
const USER_TEXT: &str = "1;96;48;5;237";
const USER_TEXT_QUEUED: &str = "1;93;48;5;237";

const STEER_PREFIX: &str =
    "[the user typed this while the task ran; treat it as an instruction from the user]";

static ACP_MODE: AtomicBool = AtomicBool::new(false);

pub fn set_acp_mode(enabled: bool) {
    ACP_MODE.store(enabled, std::sync::atomic::Ordering::Release);
}

/// What the keyboard thread hands the REPL.
#[derive(Debug, PartialEq, Eq)]
pub enum Input {
    /// A submitted line and the images attached to it (pasted paths, Alt+V).
    Line(String, Vec<PathBuf>),
    /// Ctrl+D on an empty line or a closed terminal.
    Closed,
}

static CONSOLE: OnceLock<Arc<Console>> = OnceLock::new();

/// How full the context is and what the session has used, for the usage row.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Meter {
    /// Tokens of the conversation as the model sees it.
    pub context: u64,
    pub window: u64,
    /// Where the automatic compaction starts.
    pub compact_at: u64,
    /// From where `/handoff` is suggested (0: never).
    pub handoff_at: u64,
    /// Tokens the session has used, input and output.
    pub session: u64,
    pub cost: Option<f64>,
    /// The thinking level requests use (`high`, `关闭`); empty leaves it out.
    pub thinking: String,
    /// Seconds the last finished turn took.
    pub turn: Option<f64>,
}

impl Meter {
    fn add_usage(&mut self, usage: Usage) {
        self.context = usage.input;
        self.session = self
            .session
            .saturating_add(usage.input.saturating_add(usage.output));
    }

    /// The row and whether the context nears the compaction point (from 80% of it).
    /// `running`: seconds the turn in progress has taken so far.
    pub fn row(&self, running: Option<f64>) -> Option<(String, bool)> {
        use crate::app::render::short_count;
        if self.window == 0 {
            return None;
        }
        let percent = self.context * 100 / self.window;
        let mut row = crate::trf!(
            "app.meter",
            short_count(self.context),
            short_count(self.window),
            short_count(self.session)
        );
        if let Some(cost) = self.cost {
            row.push_str(&format!(" · {}", crate::app::render::usd(cost)));
        }
        if !self.thinking.is_empty() {
            row.push_str(&crate::trf!("app.meter_thinking", self.thinking));
        }
        if let Some(seconds) = running.or(self.turn) {
            row.push_str(&crate::trf!(
                "app.meter_turn",
                crate::app::render::duration(seconds)
            ));
        }
        let near = self.compact_at > 0 && self.context * 5 >= self.compact_at * 4;
        if near {
            let tenths =
                (self.compact_at as u128 * 1000 + self.window as u128 / 2) / self.window as u128;
            row.push_str(&crate::trf!("app.meter_compact", tenths / 10, tenths % 10));
        } else if self.handoff_at > 0 && self.context >= self.handoff_at {
            row.push_str(crate::tr!("app.meter_handoff"));
        }
        Some((row, near))
    }
}

/// Status-row spinner frames; Braille dots where the terminal is known to draw them.
static SPINNER: LazyLock<&'static [&'static str]> = LazyLock::new(|| {
    let modern = ["WT_SESSION", "TERM_PROGRAM", "VSCODE_PID", "WEZTERM_PANE"]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
        || !cfg!(windows);
    if modern {
        &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]
    } else {
        &["-", "\\", "|", "/"]
    }
});

/// `NO_COLOR` set: styles are left out, cursor control stays.
static NO_COLOR: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()));
static SKIP_CHECKS: LazyLock<Arc<crate::domain::SkipChecks>> =
    LazyLock::new(|| Arc::new(crate::domain::SkipChecks::default()));

pub fn skip_checks_signal() -> Arc<crate::domain::SkipChecks> {
    SKIP_CHECKS.clone()
}

pub struct Console {
    state: Mutex<State>,
    interrupt: Notify,
    /// The agent panel was opened; its source refreshes it now.
    panel_wake: Notify,
    lines: tokio::sync::Mutex<mpsc::UnboundedReceiver<Input>>,
}

/// Whether the REPL should run the console: a terminal that understands control
/// sequences, unless `COVE_PLAIN_REPL` asks for plain line reading.
pub fn supported() -> bool {
    let plain = std::env::var("COVE_PLAIN_REPL")
        .is_ok_and(|value| matches!(value.trim(), "1" | "true" | "yes" | "on"));
    !plain
        && std::io::stdin().is_terminal()
        && std::io::stderr().is_terminal()
        && enable_virtual_terminal()
}

/// Styled presentation: the console runs and model text goes to the terminal.
pub fn rich() -> bool {
    active().is_some_and(|console| console.lock().stdout_terminal)
}

/// The console when the REPL owns the terminal.
pub fn active() -> Option<&'static Arc<Console>> {
    CONSOLE.get().filter(|console| console.lock().running)
}

/// Takes over the terminal: raw mode, bracketed paste and a keyboard thread.
/// `history` is the file typed lines are kept in across sessions, `cwd` resolves
/// pasted paths and clipboard images are saved in `scratch`.
pub fn start(
    history: Option<PathBuf>,
    cwd: PathBuf,
    scratch: PathBuf,
) -> Result<&'static Arc<Console>> {
    if CONSOLE.get().is_some() {
        return Err(Error::Session(crate::tr!("app.console_busy").into()));
    }
    let (sender, receiver) = mpsc::unbounded_channel();
    let mut state = State::new(sender, History::load(history));
    state.running = true;
    state.stdout_terminal = std::io::stdout().is_terminal();
    state.cwd = cwd;
    state.scratch = scratch;
    let console = CONSOLE.get_or_init(|| {
        Arc::new(Console {
            state: Mutex::new(state),
            interrupt: Notify::new(),
            panel_wake: Notify::new(),
            lines: tokio::sync::Mutex::new(receiver),
        })
    });
    crossterm::terminal::enable_raw_mode()?;
    crate::text::set_ambiguous_wide(ambiguous_wide());
    {
        let mut state = console.lock();
        state.pending.push_str("\x1b[?2004h");
        state.draw();
        state.flush();
    }
    std::thread::Builder::new()
        .name("console-keys".into())
        .spawn(move || keyboard(console))?;
    Ok(console)
}

/// Whether the terminal draws East Asian Ambiguous characters (`…`, `·`) two columns
/// wide: the legacy Windows console window under a CJK code page does. Windows Terminal
/// and editors host the console as a pseudo console and draw them one column wide.
/// `COVE_AMBIGUOUS_WIDE=1` or `0` overrides.
fn ambiguous_wide() -> bool {
    match std::env::var("COVE_AMBIGUOUS_WIDE").as_deref() {
        Ok("1") => return true,
        Ok("0") => return false,
        _ => {}
    }
    legacy_cjk_console()
}

#[cfg(windows)]
fn legacy_cjk_console() -> bool {
    use windows_sys::Win32::{
        System::Console::{GetConsoleOutputCP, GetConsoleWindow},
        UI::WindowsAndMessaging::GetClassNameW,
    };
    // SAFETY: plain queries; the class name buffer outlives the call.
    unsafe {
        if !matches!(GetConsoleOutputCP(), 932 | 936 | 949 | 950) {
            return false;
        }
        let window = GetConsoleWindow();
        if window.is_null() {
            return false;
        }
        let mut class = [0_u16; 64];
        let len = GetClassNameW(window, class.as_mut_ptr(), class.len() as i32);
        String::from_utf16_lossy(&class[..len.max(0) as usize]) == "ConsoleWindowClass"
    }
}

#[cfg(not(windows))]
fn legacy_cjk_console() -> bool {
    false
}

/// Gives the terminal back: the input line is removed and raw mode ends.
pub fn stop() {
    if let Some(console) = CONSOLE.get() {
        let mut state = console.lock();
        if state.running {
            if state.resizing.is_some() {
                state.settled();
            }
            state.close_history();
            state.erase();
            state.pending.push_str("\x1b[?2004l\x1b[0m");
            state.running = false;
            state.flush();
            let _ = crossterm::terminal::disable_raw_mode();
        }
    }
}

/// Prints `text` above the input line; plain writes when no console runs.
pub fn write(stdout: bool, text: &str) -> std::io::Result<()> {
    if let Some(console) = active() {
        console.lock().output(stdout, text);
        return Ok(());
    }
    if stdout && !ACP_MODE.load(std::sync::atomic::Ordering::Acquire) {
        let mut out = std::io::stdout();
        out.write_all(text.as_bytes())?;
        out.flush()
    } else {
        let mut out = std::io::stderr();
        out.write_all(text.as_bytes())?;
        out.flush()
    }
}

/// Resolves on Ctrl+C: the signal, or the keys while the console has raw mode.
pub async fn interrupted() -> std::io::Result<()> {
    match active() {
        Some(console) => {
            tokio::select! {
                signal = tokio::signal::ctrl_c() => signal,
                () = console.interrupt.notified() => Ok(()),
            }
        }
        None => tokio::signal::ctrl_c().await,
    }
}

impl Console {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The next line typed; slash commands typed while a task ran come first.
    pub async fn next_line(&self) -> Input {
        self.lines
            .lock()
            .await
            .recv()
            .await
            .unwrap_or(Input::Closed)
    }

    /// Marks a task as running (or done): the status row, steering and Esc twice.
    pub fn set_busy(&self, busy: bool) {
        let mut state = self.lock();
        state.busy = busy;
        state.esc_armed = None;
        state.activity.clear();
        if busy {
            state.started = Instant::now();
            state.tokens = (0, 0);
        } else {
            // Only turns that called the model; a slash command keeps the last time.
            if state.tokens != (0, 0) {
                state.meter.turn = Some(state.started.elapsed().as_secs_f64());
            }
            state.queued = 0;
            state.steered = 0;
            state.goal = None;
            state.task.clear();
        }
        state.redraw();
    }

    /// The running task's input line, for the Alt+M panel.
    pub fn set_task(&self, line: &str) {
        let mut state = self.lock();
        state.task = line.to_owned();
        state.redraw();
    }

    /// The main agent's plan, as `todo` renders it (rows other than items are
    /// ignored); empty for none.
    pub fn set_plan(&self, rendered: &str) {
        let mut state = self.lock();
        state.plan = rendered
            .lines()
            .filter(|line| plan_mark(line).is_some())
            .map(str::to_owned)
            .collect();
        state.redraw();
    }

    /// What the running task does now, for the status row (`思考中`, `运行 cargo test`).
    pub fn set_activity(&self, activity: &str) {
        let mut state = self.lock();
        if state.activity != activity {
            state.activity = activity.to_owned();
            state.redraw();
        }
    }

    /// How many background shell commands still run.
    pub fn set_background(&self, running: usize) {
        let mut state = self.lock();
        if state.background != running {
            state.background = running;
            state.redraw();
        }
    }

    /// Tokens a model call used; input already includes cache reads and writes.
    pub fn add_tokens(&self, usage: Usage) {
        let mut state = self.lock();
        state.tokens.0 += usage.input;
        state.tokens.1 += usage.output;
        state.meter.add_usage(usage);
        state.redraw();
    }

    /// The usage row: `context` only when the history was rebuilt (start, compaction,
    /// another session); otherwise the size the last model call reported stays.
    pub fn set_meter(
        &self,
        context: Option<u64>,
        window: u64,
        compact_at: u64,
        session: u64,
        cost: Option<f64>,
        thinking: String,
    ) {
        let mut state = self.lock();
        if let Some(context) = context {
            state.meter.context = context;
        }
        state.meter.window = window;
        state.meter.compact_at = compact_at;
        state.meter.session = session;
        state.meter.cost = cost;
        state.meter.thinking = thinking;
        state.redraw();
    }

    /// From what context size the usage row suggests `/handoff` (0: never).
    pub fn set_handoff_at(&self, handoff_at: u64) {
        self.lock().meter.handoff_at = handoff_at;
    }

    /// The project directory the console resolves paths against.
    pub fn cwd(&self) -> PathBuf {
        self.lock().cwd.clone()
    }

    /// Seconds since the running task started.
    pub fn elapsed(&self) -> f64 {
        self.lock().started.elapsed().as_secs_f64()
    }

    /// Completion candidates for the next lines.
    pub fn set_completer(&self, completer: Completer) {
        self.lock().completer = Some(completer);
    }

    /// A note in the status row until the next line is submitted.
    pub fn set_hint(&self, hint: &str) {
        let mut state = self.lock();
        state.hint = (!hint.is_empty()).then(|| hint.to_owned());
        state.redraw();
    }

    /// Nobody is in the middle of something on the input line: nothing typed or
    /// attached, no question, picker, search or history reader open. Only then may
    /// cove start a task by itself.
    pub fn input_is_idle(&self) -> bool {
        self.lock().input_is_idle()
    }

    /// The running task's goal in its own words, shown first in the status row.
    pub fn set_goal(&self, goal: Option<String>) {
        let mut state = self.lock();
        state.goal = goal;
        state.redraw();
    }

    /// Steering the task has not taken; the REPL runs it as the next task.
    pub fn take_steer(&self) -> Option<PendingSteer> {
        self.lock().drain_steer()
    }

    /// Asks a structured `Prompt` on the input line; the draft being typed is kept for later.
    pub async fn ask_prompt(&self, prompt: crate::domain::Prompt) -> Result<String> {
        let receiver = self.lock().ask_prompt(prompt);
        // The task waits for this answer: fetch whoever went to another window.
        if crate::app::focus::bring_terminal_forward() {
            self.lock().hold_answer_keys();
        }
        receiver.await.unwrap_or(Err(Error::Cancelled))
    }

    /// Blocking line prompt (startup setup / API key).
    pub fn ask_blocking(&self, prompt: &str, masked: bool) -> Result<String> {
        let structured = if masked {
            crate::domain::Prompt::masked(prompt)
        } else {
            crate::domain::Prompt::line(prompt)
        };
        let receiver = self.lock().ask_prompt(structured);
        receiver.blocking_recv().unwrap_or(Err(Error::Cancelled))
    }

    /// Withdraws the question being asked, if any.
    pub fn cancel_ask(&self) {
        let mut state = self.lock();
        state.end_ask(Err(Error::Cancelled));
        state.redraw();
    }

    /// Opens a picker below the input: typing filters, Enter submits the chosen
    /// value as a typed line. False when a question is waiting.
    pub fn choose(&self, title: &str, choices: Vec<Choice>) -> bool {
        let mut state = self.lock();
        if state.ask.is_some() || choices.is_empty() {
            return false;
        }
        state.editor.take();
        state.candidates.clear();
        state.choices = Some(Choices {
            title: title.to_owned(),
            items: choices,
            selected: 0,
        });
        state.redraw();
        true
    }

    /// Opens the history panel below the input, or the reader alone (`/turns`).
    /// False while a question waits.
    pub fn browse_history(&self, view: crate::app::history::HistoryView) -> bool {
        let mut state = self.lock();
        if state.ask.is_some() || view.is_empty() {
            return false;
        }
        state.editor.take();
        state.candidates.clear();
        state.choices = None;
        state.history_view = Some(view);
        state.sync_alternate();
        state.redraw();
        true
    }

    /// A session got a new title: the open history panel shows it, and for the
    /// session in use so does the window's title bar.
    pub fn retitle(&self, id: &str, title: &str) {
        let mut state = self.lock();
        if let Some(view) = state.history_view.as_mut() {
            view.retitle(id, title);
        }
        if retitles_window(&state.window_session, state.window_named, id) {
            state.window_title(title);
        }
        state.redraw();
    }

    /// The terminal window's title: `cove · <title>` of `session`; `named` when the
    /// user gave it that name.
    pub fn set_window_title(&self, session: &str, title: &str, named: bool) {
        let mut state = self.lock();
        state.window_session = session.to_owned();
        state.window_named = named;
        state.window_title(title);
        state.flush();
    }

    /// Which project this window works in: `place` is the directory name with the
    /// branch (`cove (main)`), `path` the full directory. Shown on the row above the
    /// input and in the window title; nothing is redrawn when neither changed.
    pub fn set_place(&self, place: &str, path: &str) {
        let mut state = self.lock();
        if state.place == place && state.place_path == path {
            return;
        }
        state.place = place.to_owned();
        state.place_path = path.to_owned();
        let title = state.window_text.clone();
        state.window_title(&title);
        state.redraw();
    }

    /// The session's permissions, whose mode the project row shows and Shift+Tab
    /// switches.
    pub fn set_permissions(&self, permissions: Arc<crate::safety::permission::Permissions>) {
        let mut state = self.lock();
        state.permissions = Some(permissions);
        state.redraw();
    }

    /// The permission mode a `/mode <mode> save` typed during a task asked to write
    /// to the configuration; taken once.
    pub fn take_mode_save(&self) -> Option<crate::safety::permission::Mode> {
        self.lock().mode_to_save.take()
    }

    /// Whether colors are used (`NO_COLOR` unset).
    pub fn color(&self) -> bool {
        !*NO_COLOR
    }

    /// Whether the agent panel is open (Alt+M).
    pub fn panel_open(&self) -> bool {
        self.lock().panel.is_some()
    }

    /// Waits until the agent panel is opened.
    pub async fn panel_opened(&self) {
        self.panel_wake.notified().await;
    }

    /// New content for the open agent panel: the sub-agent rows and the background
    /// command rows.
    pub fn set_panel(&self, lines: Vec<String>, jobs: Vec<String>) {
        let mut state = self.lock();
        if state.panel.is_some() {
            state.panel = Some(lines);
            state.panel_jobs = jobs;
            state.redraw();
        }
    }

    /// Clears the screen and scrollback, keeping the input.
    pub fn clear_screen(&self) {
        let mut state = self.lock();
        state.clear_screen();
        state.draw();
        state.flush();
    }
}

/// A line typed while a task ran, waiting to reach it.
pub struct PendingSteer {
    pub text: String,
    /// Files to send with it, read only when it is delivered.
    pub attachments: Vec<PathBuf>,
}

impl PendingSteer {
    /// Reads the attachments. One that cannot be read is named in the text, so the
    /// model knows it is missing, and in the failures shown to the user.
    fn load(self) -> (String, Vec<(PathBuf, Block)>, Vec<String>) {
        let mut text = self.text;
        let mut loaded = Vec::new();
        let mut failures = Vec::new();
        for path in self.attachments {
            match crate::model::images::attachment(&path) {
                Ok(block) => loaded.push((path, block)),
                Err(err) => {
                    let failure = crate::trf!("app.attach_failed", crate::paths::display(&path));
                    text.push_str(&format!("\n[{failure}]"));
                    failures.push(failure);
                }
            }
        }
        (text, loaded, failures)
    }

    /// The message that steers the running task, and what could not be attached.
    fn into_message(self) -> (Message, Vec<String>) {
        let (text, loaded, failures) = self.load();
        let mut message = Message::steer(format!("{STEER_PREFIX}\n{text}"));
        message
            .blocks
            .extend(loaded.into_iter().map(|(_, block)| block));
        (message, failures)
    }

    /// Text, readable files and failures, for a task that ended before taking it.
    pub fn into_next_line(self) -> (String, Vec<PathBuf>, Vec<String>) {
        let (text, loaded, failures) = self.load();
        let paths = loaded.into_iter().map(|(path, _)| path).collect();
        (text, paths, failures)
    }
}

/// Wakes the agent the moment steering text arrives mid-task.
static STEER_WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// The engine's view of mid-task typing: the in-flight model call is aborted so the
/// guidance is answered at once instead of at the next call boundary.
pub struct ConsoleSteer;

impl crate::domain::SteerSource for ConsoleSteer {
    fn wake(&self) -> BoxFuture<'_, ()> {
        Box::pin(async { STEER_WAKE.notified().await })
    }

    fn take(&self) -> Option<Message> {
        let (message, failures) = active()?.take_steer()?.into_message();
        for failure in failures {
            let notice = crate::text::visible(&format!("[steer] {failure}\n"));
            // A notice that cannot be written must not lose the message.
            let _ = write(false, &notice);
        }
        Some(message)
    }

    fn has_attachments(&self) -> bool {
        active().is_some_and(|console| console.lock().has_steer_attachments())
    }
}

/// The goal card: the task's own first line stays in the status row while it runs,
/// so long output never drifts away from what was asked.
pub struct GoalHook;

impl TurnHook for GoalHook {
    fn task_note<'a>(&'a self, session: &'a Session) -> BoxFuture<'a, Option<String>> {
        Box::pin(async {
            let goal = session
                .current_request
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(|line| line.chars().take(60).collect::<String>());
            if let Some(console) = active() {
                console.set_goal(goal);
            }
            None
        })
    }

    fn task_end<'a>(&'a self, _session: &'a Session, _completed: bool) -> BoxFuture<'a, ()> {
        Box::pin(async {
            if let Some(console) = active() {
                console.set_goal(None);
            }
        })
    }
}

/// Delivers what the user typed while a task ran at its next model call.
pub struct SteerHook;

impl SteerHook {
    /// Waiting text to ride on a tool result or nudge; `None` while attachments wait.
    fn take() -> Option<String> {
        let text = active()?.lock().drain_text_steer()?;
        Some(format!("{STEER_PREFIX}\n{text}"))
    }
}

impl TurnHook for SteerHook {
    fn tool_note(
        &self,
        _name: &str,
        _input: &serde_json::Value,
        _output: &ToolOutput,
    ) -> Option<String> {
        Self::take()
    }

    fn finish_nudge<'a>(&'a self, _session: &'a Session) -> BoxFuture<'a, Option<String>> {
        Box::pin(async { Self::take() })
    }
}

/// Keys arriving closer together than this are one burst: a paste, not typing.
const BURST: Duration = Duration::from_millis(8);

/// Waits up to [`BURST`] for the next event of a burst.
fn burst_continues(queue: &mut VecDeque<Event>) -> bool {
    if !queue.is_empty() {
        return true;
    }
    match event::poll(BURST) {
        Ok(true) => match event::read() {
            Ok(next) => {
                queue.push_back(next);
                true
            }
            Err(_) => false,
        },
        _ => false,
    }
}

fn keyboard(console: &'static Arc<Console>) {
    let mut queue: VecDeque<Event> = VecDeque::new();
    // The line as a burst of keys found it; a burst of image paths attaches them.
    let mut burst: Option<(Vec<char>, usize)> = None;
    let mut pasted_cr = false;
    loop {
        let event = match queue.pop_front() {
            Some(event) => event,
            None => match event::poll(Duration::from_millis(100)) {
                Ok(true) => match event::read() {
                    Ok(event) => event,
                    Err(_) => break,
                },
                Ok(false) => {
                    let mut state = console.lock();
                    if !state.running {
                        return;
                    }
                    state.tick();
                    continue;
                }
                Err(_) => break,
            },
        };
        // Mouse capture reports every move; only buttons and the wheel matter.
        if let Event::Mouse(mouse) = &event
            && mouse.kind == event::MouseEventKind::Moved
        {
            console.lock().settle_resize();
            continue;
        }
        // A console without bracketed paste delivers a pasted newline as Enter
        // and a pasted tab as Tab; nobody types on within a few milliseconds.
        let mut pasted = false;
        if let Event::Key(key) = &event
            && key.kind != KeyEventKind::Release
            && matches!(key.code, KeyCode::Enter | KeyCode::Tab)
            && key.modifiers.is_empty()
        {
            let press = |queue: &VecDeque<Event>| {
                queue.iter().any(
                    |next| matches!(next, Event::Key(next) if next.kind != KeyEventKind::Release),
                )
            };
            pasted = press(&queue);
            // Its own key release may come first; a few events decide it.
            for _ in 0..4 {
                if pasted || !matches!(event::poll(BURST), Ok(true)) {
                    break;
                }
                match event::read() {
                    Ok(next) => queue.push_back(next),
                    Err(_) => break,
                }
                pasted = press(&queue);
            }
        }
        {
            let mut state = console.lock();
            if !state.running {
                return;
            }
            let action = match event {
                // The LF of a pasted CR LF; the CR already made the newline.
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && std::mem::take(&mut pasted_cr)
                        && key.code == KeyCode::Enter
                        && key.modifiers == KeyModifiers::CONTROL =>
                {
                    Action::None
                }
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if burst.is_none() {
                        burst = Some((state.editor.buffer.clone(), state.editor.cursor));
                    }
                    pasted_cr = pasted && key.code == KeyCode::Enter;
                    if pasted {
                        let c = if key.code == KeyCode::Enter {
                            '\n'
                        } else {
                            ' '
                        };
                        state.editor.insert(c);
                        state.edited();
                        Action::None
                    } else {
                        state.key(key)
                    }
                }
                Event::Paste(text) => {
                    if !state.answer_keys_held() {
                        state.paste_text(&text);
                    }
                    Action::None
                }
                Event::Mouse(mouse) => {
                    state.history_mouse(mouse);
                    Action::None
                }
                Event::Resize(columns, rows) => {
                    if let Some(view) = state.history_view.as_mut() {
                        view.resized();
                    }
                    state.resized((columns, rows));
                    Action::None
                }
                _ => Action::None,
            };
            match action {
                Action::None => {}
                Action::Interrupt => console.interrupt.notify_waiters(),
                Action::SkipChecks => {
                    let _ = SKIP_CHECKS.trigger();
                }
                Action::Panel => console.panel_wake.notify_waiters(),
                #[cfg(windows)]
                Action::Paste => state.paste_clipboard(),
            }
            state.dirty = true;
        }
        // The line is drawn once a burst has been consumed, not once per key.
        if !burst_continues(&mut queue) {
            let mut state = console.lock();
            if let Some((before, cursor)) = burst.take() {
                state.burst_ended(before, cursor);
            }
            state.settle_resize();
            state.redraw();
        }
    }
    let state = console.lock();
    let _ = state.lines.send(Input::Closed);
}

enum Action {
    None,
    Interrupt,
    SkipChecks,
    Panel,
    #[cfg(windows)]
    Paste,
}

/// One entry of a picker.
#[derive(Clone, Debug)]
pub struct Choice {
    /// The line submitted when it is chosen.
    pub value: String,
    pub label: String,
    pub description: String,
}

struct Choices {
    title: String,
    items: Vec<Choice>,
    selected: usize,
}

fn wrap_display(text: &str, columns: usize) -> Vec<String> {
    wrap_display_rows(text, columns)
        .into_iter()
        .map(|(text, _)| text)
        .collect()
}

fn wrap_display_rows(text: &str, columns: usize) -> Vec<(String, bool)> {
    let columns = columns.max(1);
    let mut rows = Vec::new();
    let mut row = String::new();
    let mut style = String::new();
    let mut column = 0;
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '\x1b' {
            let mut sequence = String::from("\x1b");
            if chars.next_if_eq(&'[').is_some() {
                sequence.push('[');
                for next in chars.by_ref() {
                    sequence.push(next);
                    if next.is_ascii_alphabetic() {
                        if next == 'm' {
                            if !*NO_COLOR {
                                if sequence == "\x1b[0m" || sequence == "\x1b[m" {
                                    style.clear();
                                } else {
                                    style.push_str(&sequence);
                                }
                                row.push_str(&sequence);
                            }
                        }
                        break;
                    }
                }
            }
            continue;
        }
        if character == '\n' {
            rows.push((std::mem::take(&mut row), false));
            row.push_str(&style);
            column = 0;
            continue;
        }
        let character = if character == '\t' { ' ' } else { character };
        let next = crate::text::char_width(character);
        if column + next > columns && column > 0 {
            rows.push((std::mem::take(&mut row), true));
            row.push_str(&style);
            column = 0;
        }
        row.push(character);
        column += next;
    }
    if column > 0 || rows.is_empty() {
        rows.push((row, false));
    }
    rows
}

struct Ask {
    prompt: String,
    masked: bool,
    /// Keys that answer on an empty line without Enter.
    keys: Vec<char>,
    /// Numbered options as (number, label); Up/Down put a label on the line.
    options: Vec<(String, String)>,
    reply: oneshot::Sender<Result<String>>,
    draft: Vec<char>,
    countdown: Option<crate::domain::Countdown>,
    /// The countdown's seconds as last drawn.
    seconds_drawn: Option<u64>,
    /// Keys are ignored until then: see `State::hold_answer_keys`.
    held_until: Option<Instant>,
}

struct Search {
    query: String,
    /// History index of the current match.
    found: Option<usize>,
    draft: Vec<char>,
}

struct State {
    running: bool,
    stdout_terminal: bool,
    editor: Editor,
    completer: Option<Completer>,
    candidates: Vec<Candidate>,
    selected: usize,
    history: History,
    search: Option<Search>,
    ask: Option<Ask>,
    lines: mpsc::UnboundedSender<Input>,
    steer: VecDeque<PendingSteer>,
    busy: bool,
    queued: usize,
    steered: usize,
    /// The running task's goal in the user's own words (the status-row goal card).
    goal: Option<String>,
    esc_armed: Option<Instant>,
    /// The running task: when it started, what it does, tokens in and out.
    started: Instant,
    activity: String,
    tokens: (u64, u64),
    /// The running task's input line and the main agent's latest `todo` plan
    /// (rendered rows), for the Alt+M panel.
    task: String,
    plan: Vec<String>,
    /// Background shell commands still running, shown while idle too.
    background: usize,
    /// The spinner frame last drawn.
    frame: u64,
    /// Context and session usage, shown on a row of its own.
    meter: Meter,
    hint: Option<String>,
    /// What Esc cleared; Ctrl+Z puts it back.
    cleared: Option<Vec<char>>,
    /// The cursor's row within the drawn input block, when it is on screen.
    drawn: Option<usize>,
    /// The width the block was drawn at, and the display widths of its lines from
    /// its top down to the cursor (the last one up to the cursor): a terminal that
    /// rewraps on resize moves the block's top, so `erase` counts again.
    drawn_columns: usize,
    drawn_lines: Vec<usize>,
    /// Column after the last output character; output resumes there.
    out_col: usize,
    dirty: bool,
    pending: String,
    cwd: PathBuf,
    scratch: PathBuf,
    /// Images for the next line, with their status-row descriptions.
    attachments: Vec<(PathBuf, String)>,
    choices: Option<Choices>,
    /// The agent panel's lines while it is open.
    panel: Option<Vec<String>>,
    /// The panel's rows for background shell commands still running.
    panel_jobs: Vec<String>,
    /// The history panel or reader (`/continue`, `/resume`, `/turns`).
    history_view: Option<crate::app::history::HistoryView>,
    /// The session the window title shows, and whether the user named it (an AI
    /// title then never replaces the name there).
    window_session: String,
    window_named: bool,
    /// The session title the window title shows last; kept so that a new `place`
    /// can rewrite the window title without being told the title again.
    window_text: String,
    /// Which project this window works in, shown above the input and in the window
    /// title: the directory name with the branch (`cove (main)`), and the full path.
    place: String,
    place_path: String,
    /// The session's permissions: the project row shows their mode, and Shift+Tab or
    /// `/mode` typed during a task switch it at once.
    permissions: Option<Arc<crate::safety::permission::Permissions>>,
    /// `/mode <mode> save` typed during a task: switched at once, written to the
    /// configuration between tasks (`Console::take_mode_save`).
    mode_to_save: Option<crate::safety::permission::Mode>,
    /// The reader holds the alternate screen; output waits in `deferred` meanwhile.
    alternate: bool,
    deferred: String,
    /// The latest resize and the size it reported while the window is being resized:
    /// nothing is drawn until the size holds still (see [`State::settle`]); output waits
    /// in `deferred` meanwhile.
    resizing: Option<(Instant, (u16, u16))>,
}

/// How long the window size has to hold still after a resize before the input is
/// drawn again.
const RESIZE_SETTLE: Duration = Duration::from_millis(250);

/// What a resize in progress since `at` with `size` comes to at `now`, the terminal now
/// being `current`.
#[derive(Debug, PartialEq)]
enum Settle {
    Wait,
    /// The size changed again without an event yet: wait from now on.
    Moved((u16, u16)),
    Done,
}

fn settle(at: Instant, size: (u16, u16), now: Instant, current: Option<(u16, u16)>) -> Settle {
    match current {
        Some(current) if current != size => Settle::Moved(current),
        _ if now.saturating_duration_since(at) < RESIZE_SETTLE => Settle::Wait,
        _ => Settle::Done,
    }
}

impl State {
    fn new(lines: mpsc::UnboundedSender<Input>, history: History) -> Self {
        Self {
            running: false,
            stdout_terminal: false,
            editor: Editor::default(),
            completer: None,
            candidates: Vec::new(),
            selected: 0,
            history,
            search: None,
            ask: None,
            lines,
            steer: VecDeque::new(),
            busy: false,
            queued: 0,
            steered: 0,
            goal: None,
            esc_armed: None,
            started: Instant::now(),
            activity: String::new(),
            tokens: (0, 0),
            task: String::new(),
            plan: Vec::new(),
            background: 0,
            frame: 0,
            meter: Meter::default(),
            hint: None,
            cleared: None,
            drawn: None,
            drawn_columns: 0,
            drawn_lines: Vec::new(),
            out_col: 0,
            dirty: false,
            pending: String::new(),
            cwd: PathBuf::from("."),
            scratch: std::env::temp_dir(),
            attachments: Vec::new(),
            choices: None,
            panel: None,
            panel_jobs: Vec::new(),
            history_view: None,
            window_session: String::new(),
            window_named: false,
            window_text: String::new(),
            place: String::new(),
            place_path: String::new(),
            permissions: None,
            mode_to_save: None,
            alternate: false,
            deferred: String::new(),
            resizing: None,
        }
    }

    /// Attaches a paste made only of image paths; false for other text.
    fn attach_pasted(&mut self, text: &str) -> bool {
        if self.ask.is_some() {
            return false;
        }
        let Some(paths) = crate::app::paste::image_paths(text, &self.cwd) else {
            return false;
        };
        for path in paths {
            self.attach(path);
        }
        true
    }

    fn paste_text(&mut self, text: &str) {
        if let Some(view) = self.history_view.as_mut() {
            if !view.reading() {
                self.editor.insert_text(&text.replace(['\r', '\n'], " "));
                view.filter_changed();
            }
            return;
        }
        if !self.attach_pasted(text) {
            self.editor.insert_text(text);
            self.edited();
        }
    }

    #[cfg(windows)]
    fn paste_clipboard(&mut self) {
        if std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some() {
            self.hint = Some(crate::tr!("app.paste_remote").into());
            return;
        }
        match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.get_text()) {
            Ok(text) => self.paste_text(&text),
            Err(_) => self.hint = Some(crate::tr!("app.paste_failed").into()),
        }
    }

    /// Everything waiting to steer the task, as one.
    fn drain_steer(&mut self) -> Option<PendingSteer> {
        self.steer.drain(..).reduce(|mut joined, next| {
            joined.text.push('\n');
            joined.text.push_str(&next.text);
            for path in next.attachments {
                if !joined.attachments.contains(&path) {
                    joined.attachments.push(path);
                }
            }
            joined
        })
    }

    fn has_steer_attachments(&self) -> bool {
        self.steer.iter().any(|steer| !steer.attachments.is_empty())
    }

    fn drain_text_steer(&mut self) -> Option<String> {
        if self.has_steer_attachments() {
            return None;
        }
        self.drain_steer().map(|steer| steer.text)
    }

    /// Queues a line for the running task, with the staged files and any `@path` in it.
    /// Returns how many files go with it.
    fn push_steer(&mut self, text: &str) -> usize {
        let (mut text, inline) =
            crate::commands::model::extract_inline(text, |raw| self.cwd.join(raw).is_file());
        let mut attachments: Vec<PathBuf> =
            self.attachments.drain(..).map(|(path, _)| path).collect();
        attachments.extend(inline.iter().map(|raw| self.cwd.join(raw)));
        if text.trim().is_empty() && !attachments.is_empty() {
            text = "See the attached files.".to_owned();
        }
        let count = attachments.len();
        self.steer.push_back(PendingSteer { text, attachments });
        count
    }

    fn attach(&mut self, path: PathBuf) {
        if self.attachments.iter().any(|(known, _)| *known == path) {
            return;
        }
        if self.attachments.len() >= 20 {
            self.hint = Some(crate::tr!("app.attach_limit").into());
            return;
        }
        let description = crate::app::paste::describe(&path);
        self.attachments.push((path, description));
    }

    /// A burst of keys that typed only image paths attaches them instead.
    fn burst_ended(&mut self, before: Vec<char>, cursor: usize) {
        let added = self.editor.buffer.len().saturating_sub(before.len());
        if added < 5
            || self.editor.buffer[..cursor] != before[..cursor]
            || self.editor.buffer[cursor + added..] != before[cursor..]
        {
            return;
        }
        let pasted: String = self.editor.buffer[cursor..cursor + added].iter().collect();
        if self.attach_pasted(&pasted) {
            self.editor.buffer = before;
            self.editor.cursor = cursor;
            self.edited();
        }
    }

    fn clipboard_image(&mut self) {
        match crate::app::paste::clipboard_image(&self.scratch) {
            Ok(path) => self.attach(path),
            Err(err) => self.hint = Some(err.to_string()),
        }
    }

    fn choice_key(&mut self, key: KeyEvent, control: bool) -> Action {
        let Some(choices) = self.choices.as_mut() else {
            return Action::None;
        };
        let query = self.editor.buffer.iter().collect::<String>().to_lowercase();
        let visible: Vec<usize> = filter(&choices.items, &query);
        match key.code {
            KeyCode::Up if !visible.is_empty() => {
                choices.selected = (choices.selected + visible.len() - 1) % visible.len();
            }
            KeyCode::Down if !visible.is_empty() => {
                choices.selected = (choices.selected + 1) % visible.len();
            }
            KeyCode::Esc => {
                self.choices = None;
                self.editor.take();
            }
            KeyCode::Char('c') if control => {
                self.choices = None;
                self.editor.take();
            }
            KeyCode::Enter => {
                let chosen = visible
                    .get(choices.selected.min(visible.len().saturating_sub(1)))
                    .map(|index| choices.items[*index].value.clone());
                if let Some(value) = chosen {
                    self.choices = None;
                    self.editor.restore(value.chars().collect());
                    return self.enter();
                }
            }
            KeyCode::Backspace => {
                self.editor.backspace();
                choices.selected = 0;
            }
            KeyCode::Char(c) if !control && !c.is_control() => {
                self.editor.insert(c);
                choices.selected = 0;
            }
            _ => {}
        }
        Action::None
    }

    fn ask_prompt(&mut self, prompt: crate::domain::Prompt) -> oneshot::Receiver<Result<String>> {
        let (reply, receiver) = oneshot::channel();
        self.close_history();
        self.end_ask(Err(Error::Cancelled));
        // A question's leading lines are output; its last line is the prompt.
        let (head, tail) = prompt.text.rsplit_once('\n').unwrap_or(("", &prompt.text));
        if !head.trim().is_empty() {
            self.notice(&format!("{head}\n"));
        }
        let draft = self.editor.take();
        self.ask = Some(Ask {
            prompt: crate::text::visible_styled(tail),
            masked: prompt.masked,
            keys: prompt.single_keys,
            options: prompt.options,
            reply,
            draft,
            countdown: prompt.countdown,
            seconds_drawn: None,
            held_until: None,
        });
        self.candidates.clear();
        self.redraw();
        receiver
    }

    /// The window was just brought forward for this question: what the user was
    /// typing into another one must not answer it. An approval takes a single key.
    fn hold_answer_keys(&mut self) {
        if let Some(ask) = &mut self.ask {
            ask.held_until = Some(Instant::now() + FOCUS_KEY_HOLD);
        }
    }

    fn answer_keys_held(&self) -> bool {
        self.ask
            .as_ref()
            .and_then(|ask| ask.held_until)
            .is_some_and(|until| Instant::now() < until)
    }

    /// Answers (or withdraws) the question and puts the draft back.
    fn end_ask(&mut self, answer: Result<String>) {
        if let Some(ask) = self.ask.take() {
            let _ = ask.reply.send(answer);
            self.editor.restore(ask.draft);
            self.edited();
        }
    }

    fn tick(&mut self) {
        if self.resizing.is_some() {
            self.settle_resize();
            return;
        }
        if self.esc_armed.is_some_and(|at| at.elapsed() > ESC_WINDOW) {
            self.esc_armed = None;
            self.redraw();
        } else if self.dirty
            || self.busy && self.ask.is_none() && self.spinner_moved()
            || self.countdown_moved()
        {
            self.redraw();
        }
    }

    /// The countdown of the question being asked: seconds left and what happens then.
    /// None when it waits for good, which it does outside the unattended modes.
    fn countdown(&self) -> Option<(u64, &str)> {
        let countdown = self.ask.as_ref()?.countdown.as_ref()?;
        // The mode the wait itself goes by (`safety::unattended::Unattended`).
        let mode = self.permissions.as_ref()?.chosen_mode();
        let now = Instant::now();
        if crate::safety::unattended::asks_nobody(mode) {
            Some((
                countdown.auto.seconds_left(now),
                countdown.auto_fallback.as_str(),
            ))
        } else {
            crate::safety::unattended::unattended(mode)
                .then(|| (countdown.seconds_left(now), countdown.fallback.as_str()))
        }
    }

    /// The countdown of the question being asked as the status row shows it:
    /// `· 9:32 后按拒绝处理`. None when it waits for good, which it does outside the
    /// unattended modes.
    fn countdown_text(&self) -> Option<String> {
        let (seconds, fallback) = self.countdown()?;
        Some(crate::trf!("app.countdown", seconds / 60, seconds % 60))
    }

    /// The status row fitted to `columns`, dim, with the countdown in yellow when
    /// it was not cut.
    fn styled_status(&self, row: &str, columns: usize) -> String {
        let fitted = crate::text::fit_width(row, columns);
        if let Some(countdown) = self.countdown_text()
            && let Some((before, after)) = fitted.split_once(countdown.as_str())
        {
            return format!(
                "{}{}{}",
                self.style("2", before),
                self.style(COUNTDOWN_COLOR, &countdown),
                self.style("2", after)
            );
        }
        self.style("2", fitted)
    }

    /// True when the countdown shows another number than the one last drawn.
    fn countdown_moved(&mut self) -> bool {
        let seconds = self.countdown().map(|(seconds, _)| seconds);
        let Some(ask) = self.ask.as_mut() else {
            return false;
        };
        let moved = seconds != ask.seconds_drawn;
        ask.seconds_drawn = seconds;
        moved
    }

    /// The window is being resized: the terminal rewraps the drawn block with every step,
    /// and a block drawn at a width already gone would be erased by the wrong number of
    /// rows (left behind, or rows above it taken). Drawing waits until the size holds.
    fn resized(&mut self, size: (u16, u16)) {
        self.resizing = Some((Instant::now(), size));
        self.dirty = true;
    }

    /// Ends a resize in progress once the size held still. Called when input is idle
    /// and after each batch of events, so steady typing or scrolling cannot hold it.
    fn settle_resize(&mut self) {
        let Some((at, size)) = self.resizing else {
            return;
        };
        let current = crossterm::terminal::size().ok();
        match settle(at, size, Instant::now(), current) {
            Settle::Wait => {}
            Settle::Moved(size) => self.resizing = Some((Instant::now(), size)),
            Settle::Done => self.settled(),
        }
    }

    /// The size held still: the block, drawn before the resize began, is erased once at
    /// the final width and drawn again, after the output that waited.
    fn settled(&mut self) {
        self.resizing = None;
        let deferred = if self.alternate {
            String::new()
        } else {
            std::mem::take(&mut self.deferred)
        };
        if deferred.is_empty() {
            self.redraw();
        } else {
            self.output(false, &deferred);
        }
    }

    /// Advances the spinner with the clock; true when a new frame is due.
    fn spinner_moved(&mut self) -> bool {
        let frame = self.started.elapsed().as_millis() as u64 / 150;
        let moved = frame != self.frame;
        self.frame = frame;
        moved
    }

    fn clear_screen(&mut self) {
        self.pending.push_str("\x1b[H\x1b[2J\x1b[3J");
        self.drawn = None;
        self.out_col = 0;
    }

    /// Keys while the history panel or reader is open.
    fn history_key(&mut self, key: KeyEvent) -> Action {
        use crate::app::history::{ListAction, ReaderAction};
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(view) = self.history_view.as_mut() else {
            return Action::None;
        };
        if view.reading() {
            match view.reader_key(key) {
                ReaderAction::None => {}
                ReaderAction::Leave => {
                    if view.reader_only() {
                        self.history_view = None;
                    }
                }
                ReaderAction::Submit(line) => {
                    self.history_view = None;
                    self.sync_alternate();
                    return self.submit(line);
                }
            }
            self.sync_alternate();
            return Action::None;
        }
        let query: String = self.editor.buffer.iter().collect();
        match view.list_key(key, &query) {
            ListAction::None => {}
            ListAction::Close => {
                self.history_view = None;
                self.editor.take();
            }
            ListAction::Submit(line) => {
                self.history_view = None;
                return self.submit(line);
            }
            ListAction::Prefill(text) => {
                self.history_view = None;
                self.editor.restore(text.chars().collect());
            }
            ListAction::Edit => {
                match key.code {
                    KeyCode::Char(c) if !control => self.editor.insert(c),
                    KeyCode::Backspace => self.editor.backspace(),
                    _ => {}
                }
                if let Some(view) = self.history_view.as_mut() {
                    view.filter_changed();
                }
            }
        }
        self.sync_alternate();
        Action::None
    }

    /// Submits `line` as if typed (a choice made in a panel).
    fn submit(&mut self, line: String) -> Action {
        self.editor.restore(line.chars().collect());
        self.enter()
    }

    /// The reader holds the alternate screen and the mouse; the panel and the input
    /// do not. Leaving gives the main screen back as it was, then writes what was
    /// output meanwhile.
    fn sync_alternate(&mut self) {
        let want = self
            .history_view
            .as_ref()
            .is_some_and(crate::app::history::HistoryView::reading);
        if want == self.alternate || !self.running {
            return;
        }
        if want {
            self.erase();
            self.pending.push_str("\x1b[?1049h\x1b[?25l");
            self.flush();
            let _ = crossterm::execute!(std::io::stderr(), crossterm::event::EnableMouseCapture);
            self.alternate = true;
        } else {
            let _ = crossterm::execute!(std::io::stderr(), crossterm::event::DisableMouseCapture);
            self.pending.push_str("\x1b[?1049l\x1b[?25h");
            self.alternate = false;
            self.drawn = None;
            self.flush();
            let deferred = std::mem::take(&mut self.deferred);
            if !deferred.is_empty() {
                self.output(false, &deferred);
            }
        }
    }

    fn window_title(&mut self, title: &str) {
        if !self.running {
            return;
        }
        self.window_text = title.to_owned();
        let shown = window_title_text(&self.place, title);
        self.pending.push_str(&format!("\x1b]0;{shown}\x07"));
    }

    fn close_history(&mut self) {
        if self.history_view.take().is_some() {
            self.sync_alternate();
        }
    }

    fn history_mouse(&mut self, event: crossterm::event::MouseEvent) {
        if let Some(view) = self.history_view.as_mut() {
            view.mouse(event);
        }
    }

    /// The reader on the whole alternate screen.
    fn draw_reader(&mut self) {
        let (columns, rows) = crossterm::terminal::size().map_or((80, 24), |(columns, rows)| {
            (usize::from(columns), usize::from(rows))
        });
        let Some(view) = &self.history_view else {
            return;
        };
        let lines = view.reader_lines(columns, rows.max(8));
        self.pending.push_str("\x1b[H");
        for (index, line) in lines.iter().enumerate() {
            if index > 0 {
                self.pending.push_str("\r\n");
            }
            self.pending.push_str(line);
            self.pending.push_str("\x1b[0m\x1b[K");
        }
        self.pending.push_str("\x1b[J");
        self.drawn = None;
    }

    /// The history panel below the input.
    fn history_rows(&self, columns: usize, max_rows: usize) -> Vec<String> {
        match &self.history_view {
            Some(view) if !view.reading() => {
                let query: String = self.editor.buffer.iter().collect();
                view.list_rows(&query, columns, max_rows)
            }
            _ => Vec::new(),
        }
    }

    /// Applies one key press.
    fn key(&mut self, key: KeyEvent) -> Action {
        if self.busy && self.history_view.is_some() {
            self.close_history();
        }
        if self.history_view.is_some() {
            return self.history_key(key);
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        // Stopping the task stays possible.
        let stops = key.code == KeyCode::Esc || (control && key.code == KeyCode::Char('c'));
        if self.answer_keys_held() && !stops {
            return Action::None;
        }
        #[cfg(windows)]
        if control && !alt && matches!(key.code, KeyCode::Char('v' | 'V')) {
            return Action::Paste;
        }
        if self.search.is_some() {
            return self.search_key(key, control);
        }
        if self.choices.is_some() {
            return self.choice_key(key, control);
        }
        if key.code != KeyCode::Esc {
            self.esc_armed = None;
        }
        // A question's one-key answer on an empty line.
        if let (Some(ask), KeyCode::Char(c)) = (&self.ask, key.code)
            && !control
            && !alt
            && self.editor.is_empty()
            && ask.keys.contains(&c.to_ascii_lowercase())
        {
            self.editor.insert(c.to_ascii_lowercase());
            return self.enter();
        }
        match key.code {
            // Alt/Shift/Ctrl+Enter type a newline; a pasted LF arrives as Ctrl+Enter.
            KeyCode::Enter if alt || control || key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.editor.insert('\n');
                self.edited();
            }
            KeyCode::Char('j') if control => {
                self.editor.insert('\n');
                self.edited();
            }
            KeyCode::Enter => return self.enter(),
            KeyCode::Char('c') if control => return self.control_c(),
            KeyCode::Char('d') if control && self.editor.is_empty() && self.ask.is_none() => {
                let _ = self.lines.send(Input::Closed);
            }
            KeyCode::Char('d') if control => {
                self.editor.delete();
                self.edited();
            }
            KeyCode::Char('a') if control => self.moved(self.editor.line_start()),
            KeyCode::Char('e') if control => self.moved(self.editor.line_end()),
            KeyCode::Char('b') if alt => self.moved(self.editor.word_left()),
            KeyCode::Char('f') if alt => self.moved(self.editor.word_right()),
            KeyCode::Char('u') if control => {
                self.editor.kill_to_start();
                self.edited();
            }
            KeyCode::Char('k') if control => {
                self.editor.kill_to_end();
                self.edited();
            }
            KeyCode::Char('w') if control => {
                self.editor.delete_word_back();
                self.edited();
            }
            KeyCode::Backspace if alt && self.editor.is_empty() => {
                // Alt+Backspace on an empty line takes back the last attachment.
                if let Some((path, _)) = self.attachments.pop()
                    && path.starts_with(&self.scratch)
                {
                    let _ = std::fs::remove_file(path);
                }
            }
            KeyCode::Backspace if alt || control => {
                self.editor.delete_word_back();
                self.edited();
            }
            KeyCode::Char('v' | 'V') if alt => self.clipboard_image(),
            KeyCode::Char('m' | 'M') if alt => {
                if self.panel.take().is_none() {
                    self.panel = Some(vec![crate::tr!("app.loading").into()]);
                    self.panel_jobs.clear();
                    return Action::Panel;
                }
            }
            KeyCode::Char('r') if control && self.ask.is_none() => {
                self.search = Some(Search {
                    query: String::new(),
                    found: self.history.find("", self.history.lines.len()),
                    draft: self.editor.buffer.clone(),
                });
                self.candidates.clear();
            }
            KeyCode::Char('s' | 'S')
                if control && self.busy && self.ask.is_none() && SKIP_CHECKS.is_active() =>
            {
                self.hint = Some(crate::tr!("app.skip_requested").into());
                return Action::SkipChecks;
            }
            KeyCode::Char('z') if control => {
                if self.editor.is_empty()
                    && let Some(cleared) = self.cleared.take()
                {
                    self.editor.restore(cleared);
                    self.hint = None;
                    self.edited();
                }
            }
            KeyCode::Char('l') if control => self.clear_screen(),
            KeyCode::Char(c) if !control && !c.is_control() => {
                if self.editor.buffer.len() < LINE_LIMIT {
                    self.editor.insert(c);
                    self.edited();
                }
            }
            KeyCode::Tab => self.complete(),
            // Shift+Tab: default → auto → bypass → default (plan: `/mode plan`).
            KeyCode::BackTab if self.permissions.is_some() => {
                let current = self
                    .permissions
                    .as_ref()
                    .map(|permissions| permissions.chosen_mode());
                if let Some(current) = current {
                    self.switch_mode(next_mode(current));
                }
            }
            KeyCode::Backspace => {
                self.editor.backspace();
                self.edited();
            }
            KeyCode::Delete => {
                self.editor.delete();
                self.edited();
            }
            KeyCode::Left if control || alt => self.moved(self.editor.word_left()),
            KeyCode::Right if control || alt => self.moved(self.editor.word_right()),
            KeyCode::Left => self.moved(self.editor.cluster_left()),
            KeyCode::Right => self.moved(self.editor.cluster_right()),
            KeyCode::Home => self.moved(self.editor.line_start()),
            KeyCode::End => self.moved(self.editor.line_end()),
            KeyCode::Up | KeyCode::Down => self.vertical(key.code == KeyCode::Up),
            KeyCode::Esc => return self.escape(),
            _ => {}
        }
        Action::None
    }

    fn vertical(&mut self, up: bool) {
        if !self.candidates.is_empty() {
            let count = self.candidates.len();
            self.selected = if up {
                (self.selected + count - 1) % count
            } else {
                (self.selected + 1) % count
            };
        } else if let Some(cursor) = self.editor.vertical(up) {
            self.moved(cursor);
        } else if let Some(ask) = &self.ask {
            // Up/Down walk a question's options while the line holds none or one.
            let line: String = self.editor.buffer.iter().collect();
            let at = ask.options.iter().position(|(_, label)| *label == line);
            if (line.is_empty() || at.is_some()) && !ask.options.is_empty() {
                let count = ask.options.len();
                let next = match (at, up) {
                    (None, true) => count - 1,
                    (None, false) => 0,
                    (Some(at), true) => (at + count - 1) % count,
                    (Some(at), false) => (at + 1) % count,
                };
                let label = ask.options[next].1.chars().collect();
                self.editor.restore(label);
            }
        } else if let Some(line) = self.history.step(up, &self.editor.buffer) {
            self.editor.restore(line);
            self.candidates.clear();
        }
    }

    fn control_c(&mut self) -> Action {
        if !self.candidates.is_empty() {
            self.candidates.clear();
        } else if !self.editor.is_empty() {
            self.editor.take();
            self.edited();
        } else if self.ask.is_some() {
            self.end_ask(Err(Error::Cancelled));
        } else if self.busy {
            self.notice(crate::tr!("app.stopping"));
            return Action::Interrupt;
        } else {
            self.hint = Some(crate::tr!("app.exit_hint").into());
        }
        Action::None
    }

    fn escape(&mut self) -> Action {
        if !self.candidates.is_empty() {
            self.candidates.clear();
        } else if self.panel.is_some() {
            self.panel = None;
        } else if !self.editor.is_empty() {
            self.cleared = Some(self.editor.take());
            self.hint = Some(crate::tr!("app.cleared").into());
            self.edited();
        } else if self.ask.is_some() {
            self.end_ask(Err(Error::Cancelled));
        } else if self.busy && esc_interrupts() {
            if self
                .esc_armed
                .take()
                .is_some_and(|at| at.elapsed() <= ESC_WINDOW)
            {
                self.notice(crate::tr!("app.stopping"));
                return Action::Interrupt;
            }
            self.esc_armed = Some(Instant::now());
        }
        Action::None
    }

    fn enter(&mut self) -> Action {
        // `\` at the end continues the input on the next line.
        if self.editor.cursor == self.editor.buffer.len()
            && self.editor.buffer.last() == Some(&'\\')
        {
            self.editor.backspace();
            self.editor.insert('\n');
            self.edited();
            return Action::None;
        }
        if self.ask.is_none() {
            self.accept_candidate();
        }
        let line: String = self.editor.take().into_iter().collect();
        self.candidates.clear();
        self.cleared = None;
        self.hint = None;
        if let Some(ask) = &self.ask {
            let shown = if ask.masked {
                "*".repeat(line.chars().count().min(8))
            } else {
                line.clone()
            };
            let answer = ask
                .options
                .iter()
                .find(|(_, label)| *label == line)
                .map_or(line.clone(), |(number, _)| number.clone());
            let echo = format!(
                "{}{}\n",
                ask.prompt,
                self.style(
                    USER_TEXT,
                    &format!(" {} ", crate::text::visible_styled(&shown))
                )
            );
            self.notice(&echo);
            self.end_ask(Ok(answer));
            return Action::None;
        }
        if line.chars().count() > 1 {
            self.history.push(&line);
        }
        let line = if line.trim().is_empty() && !self.attachments.is_empty() {
            "Please analyze these attachments.".to_owned()
        } else {
            line
        };
        if line.trim().is_empty() {
            // An empty line lets the REPL show what waits (approvals).
            if !self.busy {
                let _ = self.lines.send(Input::Line(String::new(), Vec::new()));
            }
            return Action::None;
        }
        if self.busy && !line.trim_start().starts_with('/') {
            if self.steer.len() >= STEER_LIMIT {
                self.notice(&crate::trf!("app.steer_full"));
            } else {
                let trimmed = line.trim();
                let immediate = trimmed.starts_with('!') && trimmed.len() > 1;
                let text = if immediate {
                    trimmed[1..].trim()
                } else {
                    trimmed
                };
                let files = self.push_steer(text);
                self.steered += 1;
                if immediate {
                    STEER_WAKE.notify_one();
                }
                let tag = if files > 0 {
                    crate::trf!("app.attached")
                } else {
                    String::new()
                };
                let echo = self.user_echo(&line, "33", &tag);
                let how = if immediate {
                    crate::tr!("app.steer_sent")
                } else {
                    crate::tr!("app.steer_pending")
                };
                self.notice(&format!("{echo}{}\n", self.style("2", how)));
            }
            return Action::None;
        }
        // A permission mode typed during a task applies to it at once; saving it to
        // the configuration waits in the queue like any command.
        if self.busy
            && let Some((mode, save)) = Self::mode_line(&line)
            && self.permissions.is_some()
        {
            self.switch_mode(mode);
            if save {
                // Only the saving waits: replaying the line after the task would
                // switch back to this mode over any later switch.
                self.mode_to_save = Some(mode);
                let echo = self.user_echo(&line, "33", crate::tr!("app.save_pending"));
                self.notice(&echo);
            }
            return Action::None;
        }
        let echo = if self.busy {
            self.queued += 1;
            self.user_echo(&line, "33", crate::tr!("app.queued"))
        } else {
            self.user_echo(&line, "36", "")
        };
        self.notice(&echo);
        let attachments = self.attachments.drain(..).map(|(path, _)| path).collect();
        let _ = self.lines.send(Input::Line(line, attachments));
        Action::None
    }

    fn search_key(&mut self, key: KeyEvent, control: bool) -> Action {
        let Some(search) = self.search.as_mut() else {
            return Action::None;
        };
        let newest = self.history.lines.len();
        match key.code {
            KeyCode::Char('r') if control => {
                if let Some(at) = search.found
                    && let Some(older) = self.history.find(&search.query, at)
                {
                    search.found = Some(older);
                }
            }
            KeyCode::Char('g' | 'c') if control => {
                let search = self.search.take().expect("searching");
                self.editor.restore(search.draft);
            }
            KeyCode::Esc => {
                let search = self.search.take().expect("searching");
                self.editor.restore(search.draft);
            }
            KeyCode::Char(c) if !control && !c.is_control() => {
                search.query.push(c);
                let from = search.found.map_or(newest, |at| at + 1);
                search.found = self.history.find(&search.query, from);
            }
            KeyCode::Backspace => {
                search.query.pop();
                search.found = self.history.find(&search.query, newest);
            }
            _ => {
                // Enter or a movement key takes the match into the line.
                let search = self.search.take().expect("searching");
                match search.found.and_then(|at| self.history.lines.get(at)) {
                    Some(line) => {
                        self.editor.restore(line.chars().collect());
                        self.history.at = search.found;
                    }
                    None => self.editor.restore(search.draft),
                }
                if key.code == KeyCode::Enter {
                    return self.enter();
                }
            }
        }
        Action::None
    }

    fn moved(&mut self, cursor: usize) {
        let cursor = cursor.min(self.editor.buffer.len());
        if cursor != self.editor.cursor {
            self.editor.cursor = cursor;
            self.refresh_candidates();
        }
    }

    /// After an edit: the history walk restarts and the candidates follow.
    fn edited(&mut self) {
        self.history.reset();
        self.refresh_candidates();
    }

    /// Recomputes the candidates for the word before the cursor.
    fn refresh_candidates(&mut self) {
        self.selected = 0;
        self.candidates = match (&self.completer, &self.ask) {
            (Some(completer), None) => {
                let line = self.editor.before_cursor();
                let word = completion::current_word(&line);
                if (line.starts_with('/') && !line.contains('\n')) || word.starts_with('@') {
                    completer.suggest(&line)
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        };
    }

    fn complete(&mut self) {
        let Some(chosen) = self.candidates.get(self.selected).cloned() else {
            return;
        };
        let line = self.editor.before_cursor();
        let typed = completion::current_word(&line).chars().count();
        let common = completion::common_prefix(&self.candidates);
        if self.candidates.len() > 1 && common.chars().count() > typed {
            self.editor.replace_word(&common, false);
        } else {
            self.editor.replace_word(&chosen.text, true);
            // A command that takes nothing more is complete as it is.
            let complete = self.editor.before_cursor() == chosen.text
                && chosen.text.starts_with('/')
                && self
                    .completer
                    .as_ref()
                    .is_some_and(|completer| !completer.takes_arguments(&chosen.text));
            if !chosen.text.ends_with('/') && !complete {
                if self.editor.buffer.get(self.editor.cursor) == Some(&' ') {
                    self.editor.cursor += 1;
                } else {
                    self.editor.insert(' ');
                }
            }
        }
        self.edited();
    }

    /// Enter on a partly typed command or argument takes the selected candidate;
    /// a typed `@path`, a bare `/` and an exact match are sent as written.
    fn accept_candidate(&mut self) {
        let line = self.editor.before_cursor();
        let word = completion::current_word(&line);
        if word.is_empty() || word == "/" || word.starts_with('@') {
            return;
        }
        if let Some(chosen) = self.candidates.get(self.selected).cloned()
            && chosen.text != word
        {
            self.editor.replace_word(&chosen.text, true);
        }
    }

    // --- drawing -----------------------------------------------------------

    /// A submitted line as the user's turn: a blank row, `>` and the text on a
    /// shaded band, so it stands apart from replies and tool rows.
    /// The text takes the bright form of the marker's colour (cyan, or yellow while
    /// queued), so a question is easy to find among replies in the default colour.
    fn user_echo(&self, line: &str, marker: &str, tag: &str) -> String {
        let text = match marker {
            "33" => USER_TEXT_QUEUED,
            _ => USER_TEXT,
        };
        let mut out = String::from("\n");
        for (index, row) in crate::text::visible_styled(line).lines().enumerate() {
            let lead = if index == 0 { ">" } else { " " };
            out.push_str(&format!(
                "{} {}",
                self.style(&format!("1;{marker}"), lead),
                self.style(text, &format!(" {row} "))
            ));
            if index == 0 {
                out.push_str(&self.style("2", tag));
            }
            out.push('\n');
        }
        out
    }

    fn style(&self, code: &str, text: &str) -> String {
        if *NO_COLOR {
            text.to_owned()
        } else {
            format!("\x1b[{code}m{text}\x1b[0m")
        }
    }

    fn columns(&self) -> usize {
        usize::from(
            crossterm::terminal::size()
                .map_or(80, |(columns, _)| columns)
                .max(2),
        )
    }

    /// A message of the console's own on a row of its own, also when model text
    /// stopped mid-line.
    fn notice(&mut self, text: &str) {
        if self.out_col > 0 {
            self.output(
                false,
                &format!(
                    "
{text}"
                ),
            );
        } else {
            self.output(false, text);
        }
    }

    /// Output above the input: the input is taken off, the output continues
    /// where it stopped, and the input is drawn again below it.
    fn output(&mut self, stdout: bool, text: &str) {
        if text.is_empty() {
            return;
        }
        if stdout && !self.stdout_terminal {
            let mut out = std::io::stdout();
            let _ = out.write_all(text.as_bytes());
            let _ = out.flush();
            return;
        }
        if !self.running {
            return;
        }
        if self.alternate || self.resizing.is_some() {
            self.deferred.push_str(text);
            return;
        }
        let columns = self.columns();
        self.erase();
        if self.out_col > 0 {
            self.pending
                .push_str(&format!("\x1b[1A\x1b[{}G", self.out_col + 1));
        }
        let mut column = self.out_col;
        let mut escape = false;
        let mut sequence = String::new();
        for character in crate::text::visible_styled(text).chars() {
            if escape || character == '\x1b' {
                sequence.push(character);
                escape = character == '\x1b' || !character.is_ascii_alphabetic();
                if !escape {
                    if !*NO_COLOR || !sequence.ends_with('m') {
                        self.pending.push_str(&sequence);
                    }
                    sequence.clear();
                }
                continue;
            }
            match character {
                '\n' => {
                    self.pending.push_str("\r\n");
                    column = 0;
                }
                '\t' => {
                    let spaces = (8 - column % 8).min(columns - column.min(columns));
                    self.pending.push_str(&" ".repeat(spaces.max(1)));
                    column += spaces.max(1);
                }
                character => {
                    let width = crate::text::char_width(character);
                    if column + width > columns {
                        column = 0;
                    }
                    self.pending.push(character);
                    column += width;
                }
            }
            column = column.min(columns);
        }
        if column >= columns {
            self.pending.push_str("\r\n");
            column = 0;
        } else if column > 0 {
            self.pending.push_str("\x1b[0m\r\n");
        }
        self.out_col = column;
        self.draw();
        self.flush();
    }

    /// Takes the input block off the screen; the cursor is left where it began.
    fn erase(&mut self) {
        if let Some(row) = self.drawn.take() {
            let columns = self.columns();
            // A resized terminal may have rewrapped the block: its top is then as many
            // rows up as its lines take at the new width.
            let row = if columns == self.drawn_columns {
                row
            } else {
                rows_above_cursor(&self.drawn_lines, columns)
            };
            if row > 0 {
                self.pending.push_str(&format!("\x1b[{row}A"));
            }
            self.pending.push_str("\r\x1b[J");
        }
    }

    fn redraw(&mut self) {
        if !self.running {
            self.dirty = false;
            return;
        }
        if self.resizing.is_some() {
            self.dirty = true;
            return;
        }
        self.dirty = false;
        self.erase();
        self.draw();
        self.flush();
    }

    fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let mut out = std::io::stderr();
        let _ = out.write_all(std::mem::take(&mut self.pending).as_bytes());
        let _ = out.flush();
    }

    /// Draws the project row, the status row, the input and the candidates; the
    /// cursor must be at the start of a row.
    fn draw(&mut self) {
        if !self.running {
            return;
        }
        if self.alternate {
            self.draw_reader();
            return;
        }
        let columns = self.columns();
        let mut screen = Screen::new(columns);
        if let Some(place) = self.place_row() {
            screen.text(&self.styled_place_row(&place, columns - 1));
            screen.newline();
        }
        if let Some(status) = self.status() {
            screen.text(&self.styled_status(&status, columns - 1));
            screen.newline();
        }
        let running = self.busy.then(|| self.started.elapsed().as_secs_f64());
        if let Some((meter, near)) = self.meter.row(running) {
            screen.text(&self.style(
                if near { "33" } else { "2" },
                crate::text::fit_width(&meter, columns - 1),
            ));
            screen.newline();
        }
        let cursor = if let Some(search) = &self.search {
            let found = search.found.and_then(|at| self.history.lines.get(at));
            let label = if found.is_some() || search.query.is_empty() {
                crate::tr!("app.history_search")
            } else {
                crate::tr!("app.history_empty")
            };
            screen.text(&self.style(
                "36",
                &format!("{label} {} > ", crate::text::visible_styled(&search.query)),
            ));
            let at = screen.position();
            let shown = found.map_or(String::new(), |line| {
                crate::text::visible_styled(line).replace('\n', " ")
            });
            screen.text(crate::text::fit_width(
                &shown,
                columns.saturating_sub(at.1 + 1),
            ));
            at
        } else {
            self.draw_input(&mut screen, columns)
        };
        let screen_rows = usize::from(crossterm::terminal::size().map_or(24, |(_, rows)| rows));
        let room = screen_rows.saturating_sub(screen.position().0 + 2);
        let rows = [
            self.panel(columns),
            self.choice_rows(columns),
            self.agent_rows(columns),
            self.history_rows(columns, room),
        ];
        for row in rows.into_iter().flatten() {
            screen.newline();
            screen.text(&row);
        }
        let (text, end) = screen.finish();
        let height = usize::from(crossterm::terminal::size().map_or(24, |(_, height)| height));
        let (text, row, column, input_height) = fit_input(text, cursor, end, columns, height);
        self.pending.push_str(&text);
        let end = input_height.saturating_sub(1);
        if end > row {
            self.pending.push_str(&format!("\x1b[{}A", end - row));
        }
        self.pending.push_str(&format!("\r\x1b[{}G", column + 1));
        self.drawn = Some(row);
        self.drawn_columns = columns;
        self.drawn_lines = line_widths(&text, row, column, columns);
    }

    /// The prompt and the input lines; returns where the cursor goes.
    fn draw_input(&self, screen: &mut Screen, columns: usize) -> (usize, usize) {
        let (prompt, masked) = match &self.ask {
            Some(ask) => (self.style("1", &ask.prompt), ask.masked),
            None if self.busy => (self.style("33", "> "), false),
            None => (self.style("36", "> "), false),
        };
        screen.text(&prompt);
        let indent = " ".repeat(screen.column.min(8));
        if self.editor.is_empty() {
            let at = screen.position();
            let placeholder = if self.ask.is_some() {
                ""
            } else if self.busy {
                // Steering goes first: a narrow terminal cuts the end off.
                if cfg!(windows) {
                    crate::tr!("app.busy_windows")
                } else {
                    crate::tr!("app.busy_hint")
                }
            } else {
                // Without the keyboard enhancement protocol most Unix terminals send the
                // same byte for Ctrl+Enter and Enter; Ctrl+J is what works there.
                if cfg!(windows) {
                    crate::tr!("app.idle_windows")
                } else {
                    crate::tr!("app.idle_hint")
                }
            };
            screen.text(&self.style(
                "2",
                crate::text::fit_width(placeholder, columns.saturating_sub(at.1 + 1)),
            ));
            return at;
        }
        let shown: Vec<char> = if masked {
            vec!['*'; self.editor.buffer.len()]
        } else {
            self.editor.buffer.clone()
        };
        // A tall input shows the lines around the cursor.
        let lines: Vec<&[char]> = shown.split(|c| *c == '\n').collect();
        let cursor_line = self.editor.buffer[..self.editor.cursor]
            .iter()
            .filter(|c| **c == '\n')
            .count();
        let first = cursor_line.saturating_sub(INPUT_ROWS - 1);
        let mut at = screen.position();
        let mut offset: usize = lines[..first].iter().map(|line| line.len() + 1).sum();
        for (index, line) in lines.iter().enumerate().skip(first).take(INPUT_ROWS) {
            if index > first {
                screen.newline();
                screen.text(&indent);
            }
            for (column, c) in line.iter().enumerate() {
                if offset + column == self.editor.cursor {
                    at = screen.position();
                }
                screen.text(&crate::text::visible_styled(&c.to_string()));
            }
            if offset + line.len() == self.editor.cursor {
                at = screen.position();
            }
            offset += line.len() + 1;
        }
        at
    }

    /// See [`Console::input_is_idle`].
    fn input_is_idle(&self) -> bool {
        self.editor.buffer.is_empty()
            && self.attachments.is_empty()
            && self.ask.is_none()
            && self.choices.is_none()
            && self.search.is_none()
            && self.history_view.is_none()
            && self.steer.is_empty()
    }

    /// The row naming the project, above the status row:
    /// `  cove (main) · auto 模式：…（Shift+Tab 切换） · D:\github\cove`.
    /// The name and the mode come first so that a narrow terminal cuts the path.
    fn place_row(&self) -> Option<String> {
        if self.place.is_empty() {
            return None;
        }
        let mut row = format!("  {}", crate::text::visible_row(&self.place));
        if let Some(label) = self.mode_label() {
            row.push_str(" · ");
            row.push_str(&label);
        }
        if !self.place_path.is_empty() {
            row.push_str(" · ");
            row.push_str(&crate::text::visible_row(&self.place_path));
        }
        Some(row)
    }

    /// The session's permission mode as the project row shows it.
    fn mode_label(&self) -> Option<String> {
        let permissions = self.permissions.as_ref()?;
        Some(mode_label(permissions.mode(), permissions.chosen_mode()))
    }

    /// The project row fitted to `columns`, dim, with the mode in light yellow when
    /// it was not cut.
    fn styled_place_row(&self, row: &str, columns: usize) -> String {
        let fitted = crate::text::fit_width(row, columns);
        if let Some(label) = self.mode_label()
            && let Some((before, after)) = fitted.split_once(label.as_str())
        {
            return format!(
                "{}{}{}",
                self.style("2", before),
                self.style(MODE_LABEL_COLOR, &label),
                self.style("2", after)
            );
        }
        self.style("2", fitted)
    }

    /// Switches the session's permission mode at once (Shift+Tab, or `/mode` typed
    /// while a task runs), saying so.
    fn switch_mode(&mut self, mode: crate::safety::permission::Mode) {
        let Some(permissions) = &self.permissions else {
            return;
        };
        permissions.set_chosen_mode(mode);
        // A plan the model or a workflow entered goes on; the mode applies after it.
        let when = if permissions.mode() == mode {
            crate::tr!("app.mode_now")
        } else {
            crate::tr!("app.mode_later")
        };
        let warning = if mode == crate::safety::permission::Mode::Bypass {
            crate::tr!("app.bypass_warning")
        } else {
            ""
        };
        let line = crate::trf!("app.mode_switched", mode.name());
        let line = self.style("2", &line);
        self.notice(&format!("{line}\n"));
    }

    /// `/mode <permission mode> [save]` typed while a task runs: the mode, and whether
    /// the line asks to save it. Workflows (`review`, `once`, `direct`) are left to
    /// the queue: they change the next task, not this one.
    fn mode_line(line: &str) -> Option<(crate::safety::permission::Mode, bool)> {
        match line.split_whitespace().collect::<Vec<_>>()[..] {
            ["/mode", value] => Some((crate::safety::permission::Mode::parse(value)?, false)),
            ["/mode", value, "save"] => {
                Some((crate::safety::permission::Mode::parse(value)?, true))
            }
            _ => None,
        }
    }

    fn status(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.esc_armed.is_some() {
            parts.push(crate::tr!("app.interrupt_hint").to_owned());
        } else if self.ask.is_some() {
            let mut waiting = crate::tr!("app.waiting").to_owned();
            if let Some(countdown) = self.countdown_text() {
                waiting.push(' ');
                waiting.push_str(&countdown);
            }
            parts.push(waiting);
        } else if self.busy {
            if let Some(goal) = &self.goal {
                parts.push(crate::trf!("app.goal"));
            }
            let elapsed = self.started.elapsed().as_secs_f64();
            let activity = if self.activity.is_empty() {
                crate::tr!("app.running")
            } else {
                &self.activity
            };
            let mut text = format!(
                "{} {activity}… {}",
                SPINNER[(self.frame as usize) % SPINNER.len()],
                crate::app::render::duration(elapsed)
            );
            if self.tokens != (0, 0) {
                text.push_str(&format!(
                    " · ↑{} ↓{} tokens",
                    crate::app::render::short_count(self.tokens.0),
                    crate::app::render::short_count(self.tokens.1)
                ));
            }
            text.push_str(crate::tr!("app.interrupt_keys"));
            if self.panel.is_none() {
                text.push_str(crate::tr!("app.tasks_key"));
            }
            if self.steered > 0 {
                text.push_str(&crate::trf!("app.steer_count", self.steered));
            }
            if self.queued > 0 {
                text.push_str(&crate::trf!("app.queued_count", self.queued));
            }
            parts.push(text);
        }
        if self.background > 0 && self.esc_armed.is_none() && self.ask.is_none() {
            parts.push(crate::trf!("app.jobs_count", self.background));
        }
        if self.search.is_some() {
            parts.push(crate::tr!("app.history_keys").to_owned());
        } else if !self.candidates.is_empty() {
            parts.push(crate::tr!("app.completion_keys").to_owned());
        }
        if !self.attachments.is_empty() {
            let mut shown: Vec<String> = self
                .attachments
                .iter()
                .take(4)
                .enumerate()
                .map(|(index, (_, description))| format!("#{} {description}", index + 1))
                .collect();
            if self.attachments.len() > 4 {
                shown.push("...".into());
            }
            parts.push(crate::trf!(
                "app.attachments",
                self.attachments.len(),
                shown.join(" | ")
            ));
        }
        if self.choices.is_some() {
            parts.push(crate::tr!("app.selection_keys").to_owned());
        }
        if let Some(hint) = &self.hint {
            parts.push(hint.clone());
        }
        (!parts.is_empty()).then(|| {
            format!(
                "  {}",
                crate::text::visible_styled(&parts.join(" | ")).replace(['\n', '\t'], " ")
            )
        })
    }

    /// The picker: a title with the position, five entries around the selection.
    fn choice_rows(&self, columns: usize) -> Vec<String> {
        let Some(choices) = &self.choices else {
            return Vec::new();
        };
        let query = self.editor.buffer.iter().collect::<String>().to_lowercase();
        let visible = filter(&choices.items, &query);
        if visible.is_empty() {
            return vec![self.style(
                "2",
                crate::text::fit_width(&crate::trf!("app.no_match", choices.title), columns - 1),
            )];
        }
        let selected = choices.selected.min(visible.len() - 1);
        let mut rows = vec![self.style(
            "2",
            crate::text::fit_width(
                &format!("{} | {}/{}", choices.title, selected + 1, visible.len()),
                columns - 1,
            ),
        )];
        let start = selected
            .saturating_sub(2)
            .min(visible.len().saturating_sub(5));
        for (offset, index) in visible.iter().enumerate().skip(start).take(5) {
            let item = &choices.items[*index];
            let label = crate::text::fit_width(&crate::text::visible_row(&item.label), columns - 3)
                .to_owned();
            let room = columns.saturating_sub(3 + crate::text::width(&label) + 3);
            let description =
                crate::text::fit_width(&crate::text::visible_row(&item.description), room)
                    .to_owned();
            let entry = if offset == selected {
                format!("> {}", self.style("7", &label))
            } else {
                format!("  {label}")
            };
            if description.is_empty() {
                rows.push(entry);
            } else {
                rows.push(format!("{entry} | {}", self.style("2", &description)));
            }
        }
        rows
    }

    /// The task panel (Alt+M), at most eight rows: the main task (state, time and
    /// action, the request, plan progress), then subagents and background agents.
    fn agent_rows(&self, columns: usize) -> Vec<String> {
        const ROWS: usize = 8;
        let Some(lines) = &self.panel else {
            return Vec::new();
        };
        let fit = |text: &str| {
            crate::text::fit_width(&crate::text::visible_row(text), columns - 1).to_owned()
        };
        let mut rows = vec![self.style(
            "2",
            crate::text::fit_width(crate::tr!("app.panel_title"), columns - 1),
        )];
        if self.busy {
            let activity = if self.activity.is_empty() {
                crate::tr!("app.running")
            } else {
                &self.activity
            };
            rows.push(fit(&crate::trf!(
                "app.main_running",
                crate::app::render::duration(self.started.elapsed().as_secs_f64())
            )));
            let task = self.task.trim();
            if !task.is_empty() {
                rows.push(fit(&crate::trf!("app.request", task.replace('\n', " "))));
            }
        } else {
            rows.push(fit(crate::tr!("app.main_idle")));
        }
        if let Some(plan) = plan_summary(&self.plan) {
            rows.push(fit(&crate::trf!("app.plan")));
        }
        let lines: Vec<&String> = lines
            .iter()
            .filter(|line| !line.trim().is_empty())
            .collect();
        if !self.panel_jobs.is_empty() {
            // The sub-agent part keeps all its rows (its header plus every line;
            // approvals waiting on the user are among them); the command part,
            // header included, gets what is left, and always at least one row.
            let sub_agent_rows = 1 + lines.len();
            let room = ROWS.saturating_sub(rows.len() + sub_agent_rows);
            let total = self.panel_jobs.len();
            // The header and every command fit: `1 + total <= room`.
            if total < room {
                rows.push(fit(crate::tr!("app.jobs")));
                rows.extend(self.panel_jobs.iter().map(|job| fit(job)));
            } else if room >= 2 {
                // Header, as many commands as fit, then one row counting the rest.
                let shown = room - 2;
                rows.push(fit(crate::tr!("app.jobs")));
                rows.extend(self.panel_jobs.iter().take(shown).map(|job| fit(job)));
                if shown == 0 {
                    rows.push(fit(&crate::trf!("app.jobs_running")));
                } else {
                    rows.push(fit(&crate::trf!("app.jobs_more", total - shown)));
                }
            } else {
                // One row at most: no header, only the count.
                rows.push(fit(&crate::trf!("app.jobs_running")));
            }
        }
        if lines.is_empty() {
            rows.push(fit(crate::tr!("app.agents_none")));
        } else {
            rows.push(fit(crate::tr!("app.agents")));
            let room = ROWS.saturating_sub(rows.len()).max(1);
            for line in lines.into_iter().take(room) {
                rows.push(fit(line));
            }
        }
        rows
    }

    /// Candidate rows: the selection marked and reversed, descriptions dimmed,
    /// each within one terminal row.
    fn panel(&self, columns: usize) -> Vec<String> {
        if self.candidates.is_empty() || self.search.is_some() {
            return Vec::new();
        }
        let start = self.selected.saturating_sub(PANEL_ROWS - 1);
        let shown = &self.candidates[start..self.candidates.len().min(start + PANEL_ROWS)];
        let label = shown
            .iter()
            .map(|candidate| crate::text::width(&candidate.text))
            .max()
            .unwrap_or(0)
            .min(32);
        let mut rows = Vec::new();
        for (index, candidate) in shown.iter().enumerate() {
            let text =
                crate::text::fit_width(&crate::text::visible_styled(&candidate.text), columns - 3)
                    .to_owned();
            let pad = " ".repeat(label.saturating_sub(crate::text::width(&text)));
            let room = columns.saturating_sub(3 + crate::text::width(&text) + pad.len() + 2);
            let description =
                crate::text::fit_width(&crate::text::visible_styled(&candidate.description), room)
                    .to_owned();
            let entry = if start + index == self.selected {
                format!("> {}", self.style("7", &text))
            } else {
                format!("  {text}")
            };
            rows.push(format!("{entry}{pad}  {}", self.style("2", &description)));
        }
        let more = self.candidates.len() - shown.len();
        if more > 0 {
            rows.push(format!(
                "  {}",
                self.style("2", &crate::trf!("app.candidates_more"))
            ));
        }
        rows
    }
}

fn fit_input(
    text: String,
    cursor: (usize, usize),
    end: usize,
    columns: usize,
    height: usize,
) -> (String, usize, usize, usize) {
    let (row, column) = if cursor.1 >= columns {
        (cursor.0 + 1, 0)
    } else {
        cursor
    };
    let limit = height.saturating_sub(1).max(1);
    if end + 1 <= limit {
        return (text, row, column, end + 1);
    }
    let mut rows = wrap_display(&text.replace("\r\n", "\n"), columns);
    while rows.len() <= row {
        rows.push(String::new());
    }
    let start = row.saturating_add(1).saturating_sub(limit);
    let shown = rows
        .iter()
        .skip(start)
        .take(limit)
        .cloned()
        .collect::<Vec<_>>();
    (shown.join("\x1b[0m\r\n"), row - start, column, shown.len())
}

/// Indexes of the choices whose label or description contains `query`.
fn filter(items: &[Choice], query: &str) -> Vec<usize> {
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            format!("{} {}", item.label, item.description)
                .to_lowercase()
                .contains(query)
        })
        .map(|(index, _)| index)
        .collect()
}

/// `COVE_ESC_INTERRUPT=0` keeps a bare Esc from interrupting tasks.
fn esc_interrupts() -> bool {
    !std::env::var("COVE_ESC_INTERRUPT").is_ok_and(|value| value.trim() == "0")
}

/// The status mark of a `todo` row (`[ ]`, `[>]`, `[✓]`, `[x]`) and the item text
/// after `id. `; `None` for other rows.
fn plan_mark(row: &str) -> Option<(&str, &str)> {
    let (mark, rest) = ["[ ]", "[>]", "[✓]", "[x]"]
        .into_iter()
        .find_map(|mark| Some((mark, row.strip_prefix(mark)?)))?;
    let rest = rest.trim_start();
    let text = rest
        .split_once(". ")
        .filter(|(id, _)| !id.contains(' '))
        .map_or(rest, |(_, text)| text);
    Some((mark, text.trim()))
}

/// `完成 3/5 · 当前：…` (or `下一项：…`) for the panel, cancelled items left out;
/// `None` without a plan.
fn plan_summary(plan: &[String]) -> Option<String> {
    let items: Vec<(&str, &str)> = plan
        .iter()
        .filter_map(|row| plan_mark(row))
        .filter(|(mark, _)| *mark != "[x]")
        .collect();
    if items.is_empty() {
        return None;
    }
    let done = items.iter().filter(|(mark, _)| *mark == "[✓]").count();
    let mut text = crate::trf!("app.done", items.len());
    if let Some((_, current)) = items.iter().find(|(mark, _)| *mark == "[>]") {
        text.push_str(&crate::trf!("app.plan_current"));
    } else if let Some((_, next)) = items.iter().find(|(mark, _)| *mark == "[ ]") {
        text.push_str(&crate::trf!("app.plan_next"));
    } else {
        text.push_str(crate::tr!("app.plan_done"));
    }
    Some(text)
}

/// Display widths of the lines (split at `\r\n`) of a block drawn at `columns`,
/// from its top down to the cursor at `row`, `column`; the last entry is how far
/// the cursor is into its line.
fn line_widths(text: &str, row: usize, column: usize, columns: usize) -> Vec<usize> {
    let mut widths = Vec::new();
    let mut top = 0;
    for line in text.split("\r\n") {
        let mut screen = Screen::new(columns);
        screen.text(line);
        let rows = screen.row + 1;
        if row < top + rows {
            widths.push((row - top) * columns + column);
            return widths;
        }
        widths.push(display_width(line));
        top += rows;
    }
    widths.push(column);
    widths
}

/// Columns `line` takes; control sequences take none, as in [`Screen::text`].
fn display_width(line: &str) -> usize {
    let mut width = 0;
    let mut escape = false;
    for c in line.chars() {
        if escape {
            escape = !c.is_ascii_alphabetic();
        } else if c == '\x1b' {
            escape = true;
        } else {
            width += crate::text::char_width(c);
        }
    }
    width
}

/// Rows from the cursor up to the block's top once a terminal rewrapped the lines
/// of [`line_widths`] at `columns`.
fn rows_above_cursor(widths: &[usize], columns: usize) -> usize {
    let Some((cursor, above)) = widths.split_last() else {
        return 0;
    };
    let columns = columns.max(1);
    above
        .iter()
        .map(|width| width.div_ceil(columns).max(1))
        .sum::<usize>()
        + cursor / columns
}

/// Lays text out the way the terminal will: rows and columns from the block's
/// start, wrapping at the margin.
struct Screen {
    columns: usize,
    text: String,
    row: usize,
    column: usize,
}

impl Screen {
    fn new(columns: usize) -> Self {
        Self {
            columns,
            text: String::new(),
            row: 0,
            column: 0,
        }
    }

    fn position(&self) -> (usize, usize) {
        (self.row, self.column)
    }

    /// Appends text without newlines; control sequences take no room.
    fn text(&mut self, text: &str) {
        let mut escape = false;
        for c in text.chars() {
            self.text.push(c);
            if escape {
                escape = !c.is_ascii_alphabetic();
                continue;
            }
            if c == '\x1b' {
                escape = true;
                continue;
            }
            let width = crate::text::char_width(c);
            if self.column + width > self.columns {
                self.row += 1;
                self.column = 0;
            }
            self.column += width;
        }
    }

    fn newline(&mut self) {
        self.text.push_str("\r\n");
        self.row += 1;
        self.column = 0;
    }

    /// The text to write and the row the terminal's cursor ends on.
    fn finish(mut self) -> (String, usize) {
        if self.column >= self.columns {
            self.newline();
        }
        (self.text, self.row)
    }
}

/// The line being typed; `cursor` indexes `buffer`.
#[derive(Default)]
struct Editor {
    buffer: Vec<char>,
    cursor: usize,
}

impl Editor {
    fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    fn take(&mut self) -> Vec<char> {
        self.cursor = 0;
        std::mem::take(&mut self.buffer)
    }

    fn restore(&mut self, buffer: Vec<char>) {
        self.cursor = buffer.len();
        self.buffer = buffer;
    }

    fn before_cursor(&self) -> String {
        self.buffer[..self.cursor].iter().collect()
    }

    fn insert(&mut self, c: char) {
        self.buffer.insert(self.cursor, c);
        self.cursor += 1;
    }

    /// Pasted text: newlines kept (CR LF as one), tabs as spaces, other control
    /// characters dropped.
    fn insert_text(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        for c in text.chars() {
            if self.buffer.len() >= LINE_LIMIT {
                break;
            }
            match c {
                '\t' => self.insert(' '),
                '\n' => self.insert('\n'),
                c if !c.is_control() => self.insert(c),
                _ => {}
            }
        }
    }

    /// Grapheme cluster boundaries of the buffer as char indexes, so an emoji
    /// with its selector or a letter with combining marks moves as one.
    fn boundaries(&self) -> Vec<usize> {
        let text: String = self.buffer.iter().collect();
        let mut at = 0;
        let mut bounds = vec![0];
        for cluster in text.graphemes(true) {
            at += cluster.chars().count();
            bounds.push(at);
        }
        bounds
    }

    fn cluster_left(&self) -> usize {
        self.boundaries()
            .into_iter()
            .rev()
            .find(|at| *at < self.cursor)
            .unwrap_or(0)
    }

    fn cluster_right(&self) -> usize {
        self.boundaries()
            .into_iter()
            .find(|at| *at > self.cursor)
            .unwrap_or(self.buffer.len())
    }

    fn backspace(&mut self) {
        let start = self.cluster_left();
        self.buffer.drain(start..self.cursor);
        self.cursor = start;
    }

    fn delete(&mut self) {
        let end = self.cluster_right();
        self.buffer.drain(self.cursor..end);
    }

    fn word_left(&self) -> usize {
        let mut at = self.cursor;
        while at > 0 && !is_word(self.buffer[at - 1]) {
            at -= 1;
        }
        while at > 0 && is_word(self.buffer[at - 1]) {
            at -= 1;
        }
        at
    }

    fn word_right(&self) -> usize {
        let mut at = self.cursor;
        let len = self.buffer.len();
        while at < len && !is_word(self.buffer[at]) {
            at += 1;
        }
        while at < len && is_word(self.buffer[at]) {
            at += 1;
        }
        at
    }

    fn delete_word_back(&mut self) {
        let start = self.word_left();
        self.buffer.drain(start..self.cursor);
        self.cursor = start;
    }

    fn kill_to_start(&mut self) {
        let start = self.line_start();
        self.buffer.drain(start..self.cursor);
        self.cursor = start;
    }

    fn kill_to_end(&mut self) {
        let end = self.line_end();
        self.buffer.drain(self.cursor..end);
    }

    /// Start of the cursor's line within a multi-line input.
    fn line_start(&self) -> usize {
        self.buffer[..self.cursor]
            .iter()
            .rposition(|c| *c == '\n')
            .map_or(0, |at| at + 1)
    }

    fn line_end(&self) -> usize {
        self.buffer[self.cursor..]
            .iter()
            .position(|c| *c == '\n')
            .map_or(self.buffer.len(), |at| self.cursor + at)
    }

    /// The cursor one line up or down in a multi-line input; `None` on the
    /// first (last) line, where Up (Down) walks the history instead.
    fn vertical(&self, up: bool) -> Option<usize> {
        let start = self.line_start();
        let column = self.cursor - start;
        if up {
            if start == 0 {
                return None;
            }
            let previous_end = start - 1;
            let previous_start = self.buffer[..previous_end]
                .iter()
                .rposition(|c| *c == '\n')
                .map_or(0, |at| at + 1);
            Some(previous_start + column.min(previous_end - previous_start))
        } else {
            let end = self.line_end();
            if end == self.buffer.len() {
                return None;
            }
            let next_start = end + 1;
            let next_end = self.buffer[next_start..]
                .iter()
                .position(|c| *c == '\n')
                .map_or(self.buffer.len(), |at| next_start + at);
            Some(next_start + column.min(next_end - next_start))
        }
    }

    /// Replaces the word before the cursor with `text`; `whole` also replaces the
    /// rest of the word after the cursor.
    fn replace_word(&mut self, text: &str, whole: bool) {
        let line = self.before_cursor();
        let start = self.cursor - completion::current_word(&line).chars().count();
        let mut end = self.cursor;
        while whole && self.buffer.get(end).is_some_and(|c| !c.is_whitespace()) {
            end += 1;
        }
        self.buffer.splice(start..end, text.chars());
        self.cursor = start + text.chars().count();
    }
}

/// Letters (CJK included), digits and `_`.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Typed lines, oldest first, in a file of one JSON string per line (so
/// multi-line entries survive).
struct History {
    lines: Vec<String>,
    path: Option<PathBuf>,
    /// The entry Up/Down shows, and the draft it replaced.
    at: Option<usize>,
    draft: Vec<char>,
}

impl History {
    fn load(path: Option<PathBuf>) -> Self {
        let mut lines: Vec<String> = path
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .map(|text| {
                text.lines()
                    .filter_map(|line| serde_json::from_str::<String>(line).ok())
                    .filter(|line| keeps(line))
                    .collect()
            })
            .unwrap_or_default();
        let overflow = lines.len().saturating_sub(HISTORY_LIMIT);
        lines.drain(..overflow);
        Self {
            lines,
            path,
            at: None,
            draft: Vec::new(),
        }
    }

    fn reset(&mut self) {
        self.at = None;
    }

    /// The line Up (or Down) shows, or `None` when there is nothing further.
    fn step(&mut self, up: bool, current: &[char]) -> Option<Vec<char>> {
        let next = match (self.at, up) {
            (None, true) if !self.lines.is_empty() => {
                self.draft = current.to_vec();
                self.lines.len() - 1
            }
            (Some(at), true) if at > 0 => at - 1,
            (Some(at), false) if at + 1 < self.lines.len() => at + 1,
            (Some(_), false) => {
                self.at = None;
                return Some(std::mem::take(&mut self.draft));
            }
            _ => return None,
        };
        self.at = Some(next);
        Some(self.lines[next].chars().collect())
    }

    /// The newest entry before index `before` containing `query`, ignoring case.
    fn find(&self, query: &str, before: usize) -> Option<usize> {
        let query = query.to_lowercase();
        self.lines[..before.min(self.lines.len())]
            .iter()
            .rposition(|line| line.to_lowercase().contains(&query))
    }

    fn push(&mut self, line: &str) {
        self.at = None;
        if !keeps(line) || self.lines.last().is_some_and(|last| last == line) {
            return;
        }
        self.lines.push(line.to_owned());
        let overflow = self.lines.len().saturating_sub(HISTORY_LIMIT);
        self.lines.drain(..overflow);
        if let Some(path) = &self.path {
            let _ = self.save(path, line);
        }
    }

    /// Appends the entry; a file grown past its limit is rewritten with the
    /// entries kept in memory.
    fn save(&self, path: &std::path::Path, line: &str) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let large = std::fs::metadata(path).is_ok_and(|meta| meta.len() > HISTORY_FILE_LIMIT);
        if large {
            let text: String = self
                .lines
                .iter()
                .filter_map(|line| serde_json::to_string(line).ok())
                .map(|line| line + "\n")
                .collect();
            return crate::persist::write_atomic(path, text.as_bytes(), false)
                .map_err(std::io::Error::other);
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(path)?;
        let json = serde_json::to_string(line).map_err(std::io::Error::other)?;
        file.write_all(format!("{json}\n").as_bytes())
    }
}

/// Whether a line may be kept: no keys, tokens or passwords in it.
fn keeps(line: &str) -> bool {
    if line.trim().is_empty() {
        return false;
    }
    let lower = line.trim_start().to_lowercase();
    let mut words = lower.split_whitespace();
    let command = words.next().unwrap_or_default();
    let key = words.next().unwrap_or_default();
    const SECRET_KEYS: [&str; 6] = [
        "api_key", "api-key", "apikey", "token", "secret", "password",
    ];
    if command == "/api-key"
        || (command == "/config" && SECRET_KEYS.iter().any(|secret| key.contains(secret)))
    {
        return false;
    }
    if (command == "/base-url" || (command == "/config" && key == "base_url"))
        && lower.split("://").nth(1).is_some_and(|rest| {
            rest.split('/')
                .next()
                .is_some_and(|host| host.contains('@'))
        })
    {
        return false;
    }
    !crate::safety::secrets::contains_secret(line)
        && crate::safety::permission::safety::secrets(line).is_empty()
}

/// The color (SGR) the permission mode is drawn in on the project row: light yellow
/// for every mode, so switching modes changes only the words, never the color.
const MODE_LABEL_COLOR: &str = "93";

/// The color (SGR) the countdown on the status row is drawn in, so it stands out
/// from the dim rest of the row.
const COUNTDOWN_COLOR: &str = "33";

/// The permission mode as the project row shows it (what it means for a task left
/// alone, and how to switch).
/// `chosen` is the mode a plan the model or a workflow entered returns to.
fn mode_label(
    mode: crate::safety::permission::Mode,
    chosen: crate::safety::permission::Mode,
) -> String {
    use crate::safety::permission::Mode;
    let meaning = match mode {
        Mode::Plan if chosen != Mode::Plan => {
            crate::trf!("app.plan_return", chosen.name())
        }
        Mode::Default => crate::tr!("app.mode_default").to_owned(),
        Mode::Auto => crate::tr!("app.mode_auto").to_owned(),
        Mode::Bypass => crate::tr!("app.mode_bypass").to_owned(),
        Mode::Plan => crate::tr!("app.mode_plan").to_owned(),
    };
    crate::trf!("app.mode_label", mode.name())
}

/// The mode Shift+Tab switches to: default → auto → bypass → default. Plan mode is
/// left with it too (to default); entering it takes `/mode plan`.
fn next_mode(mode: crate::safety::permission::Mode) -> crate::safety::permission::Mode {
    use crate::safety::permission::Mode;
    match mode {
        Mode::Default => Mode::Auto,
        Mode::Auto => Mode::Bypass,
        Mode::Bypass | Mode::Plan => Mode::Default,
    }
}

/// The window title: `cove · <place> · <session title>`, either part left out
/// while empty. Control characters are dropped (they would end the escape
/// sequence early) and each part is cut to a length a tab still shows usefully.
fn window_title_text(place: &str, title: &str) -> String {
    let clean = |text: &str, max: usize| {
        let text: String = text.chars().filter(|c| !c.is_control()).collect();
        crate::text::clip_chars(text.trim(), max)
    };
    let mut parts = vec!["cove".to_owned()];
    for part in [clean(place, 60), clean(title, 80)] {
        if !part.is_empty() {
            parts.push(part);
        }
    }
    parts.join(" · ")
}

/// Whether a new AI title for session `id` goes into the window title: only when the
/// window shows that session and the user has not named it.
fn retitles_window(window_session: &str, named: bool, id: &str) -> bool {
    window_session == id && !named
}

/// Turns on control-sequence processing for the console; false where the
/// console cannot do it (then the REPL reads plain lines).
#[cfg(windows)]
fn enable_virtual_terminal() -> bool {
    use windows_sys::Win32::System::Console::{
        ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle,
        STD_ERROR_HANDLE, SetConsoleMode,
    };
    // SAFETY: a standard handle and a local out-parameter.
    unsafe {
        let handle = GetStdHandle(STD_ERROR_HANDLE);
        let mut mode = 0;
        if GetConsoleMode(handle, &mut mode) == 0 {
            return false;
        }
        SetConsoleMode(
            handle,
            mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING,
        ) != 0
    }
}

#[cfg(not(windows))]
fn enable_virtual_terminal() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn windows_ctrl_v_requests_clipboard_text() {
        let (mut state, _) = state();
        assert!(matches!(
            state.key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL)),
            Action::Paste
        ));
    }

    #[test]
    fn ai_titles_change_the_window_only_for_its_session_and_never_a_name() {
        assert!(retitles_window("s1", false, "s1"));
        assert!(
            !retitles_window("s2", false, "s1"),
            "the user switched sessions"
        );
        assert!(!retitles_window("s1", true, "s1"), "the user named it");
    }

    #[test]
    fn pasted_text_is_inserted_without_submitting_or_control_characters() {
        let (mut state, mut receiver) = state();
        state.paste_text("first\r\nsecond\tthird\u{7}");
        assert_eq!(line(&state), "first\nsecond third");
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn display_wrap_preserves_styles_and_streamed_lines() {
        let expected = if *NO_COLOR {
            vec!["ab", "cd", "ne", "xt"]
        } else {
            vec!["\x1b[31mab", "\x1b[31mcd\x1b[0m", "ne", "xt"]
        };
        assert_eq!(wrap_display("\x1b[31mabcd\x1b[0m\nnext", 2), expected);
    }

    #[test]
    fn small_terminal_keeps_the_input_cursor_visible() {
        let (text, row, column, height) =
            fit_input("one\r\ntwo\r\nthree\r\nfour".into(), (3, 2), 3, 20, 3);
        assert_eq!(text, "three\x1b[0m\r\nfour");
        assert_eq!((row, column, height), (1, 2, 2));
    }

    #[test]
    fn drawing_the_input_does_not_clear_the_terminal_scrollback() {
        let (mut state, _) = state();
        state.running = true;
        state.draw();
        assert!(!state.pending.contains("\x1b[2J"));
        assert!(!state.pending.contains("\x1b[?1049h"));
    }

    #[test]
    fn the_window_title_names_the_project_and_the_session() {
        assert_eq!(window_title_text("", ""), "cove");
        assert_eq!(window_title_text("cove (main)", ""), "cove · cove (main)");
        assert_eq!(window_title_text("", "修 bug"), "cove · 修 bug");
        assert_eq!(
            window_title_text("cove (main)", "修\u{7} bug"),
            "cove · cove (main) · 修 bug",
            "a control character would end the escape sequence"
        );
        let long = window_title_text("", &"题".repeat(100));
        assert_eq!(long.chars().count(), "cove · ".chars().count() + 80);
    }

    #[test]
    fn the_input_is_idle_only_with_nothing_typed_or_open() {
        let (mut state, _) = state();
        assert!(state.input_is_idle());
        typed(&mut state, "x");
        assert!(!state.input_is_idle(), "a line is being typed");
        press(&mut state, KeyCode::Backspace, KeyModifiers::NONE);
        assert!(state.input_is_idle());
    }

    #[test]
    fn the_project_row_comes_first_and_never_wraps() {
        let (mut state, _) = state();
        state.running = true;
        state.place = "cove (main)".into();
        state.place_path = "D:\\github\\cove".into();
        state.draw();
        let drawn = state.pending.clone();
        let row = drawn.split("\r\n").next().unwrap();
        assert!(row.contains("cove (main) · D:\\github\\cove"), "{drawn:?}");
        // A path too long for the terminal is cut; the row never wraps.
        state.pending.clear();
        state.place_path = "x".repeat(500);
        state.draw();
        let row = state.pending.split("\r\n").next().unwrap();
        let shown = row.replace("\x1b[2m", "").replace("\x1b[0m", "");
        assert!(crate::text::width(&shown) < state.columns(), "{shown:?}");
        // Without a project the row is left out.
        state.pending.clear();
        state.place.clear();
        state.draw();
        assert!(!state.pending.contains(" · x"));
    }

    fn with_permissions(
        state: &mut State,
        mode: crate::safety::permission::Mode,
    ) -> Arc<crate::safety::permission::Permissions> {
        let permissions = Arc::new(crate::safety::permission::Permissions::new(
            mode,
            "/p".into(),
            vec!["/p".into()],
            None,
        ));
        state.permissions = Some(permissions.clone());
        permissions
    }

    /// The project row as drawn, without its colors.
    fn drawn_place_row(state: &mut State) -> String {
        state.pending.clear();
        state.draw();
        let row = state.pending.split("\r\n").next().unwrap().to_owned();
        let mut plain = String::new();
        let mut rest = row.as_str();
        while let Some(start) = rest.find("\x1b[") {
            plain.push_str(&rest[..start]);
            let end = rest[start..]
                .find('m')
                .map_or(rest.len(), |m| start + m + 1);
            rest = &rest[end..];
        }
        plain.push_str(rest);
        plain
    }

    #[test]
    fn a_waiting_question_counts_down_only_in_an_unattended_mode() {
        use crate::safety::permission::Mode;
        let (mut state, _) = state();
        let permissions = with_permissions(&mut state, Mode::Default);
        let mut prompt = crate::domain::Prompt::line("continue? ");
        prompt.countdown = Some(crate::domain::Countdown {
            since: Instant::now(),
            wait: Duration::from_secs(180),
            fallback: "按拒绝处理".into(),
            auto_fallback: "按允许处理".into(),
            auto: crate::domain::AutoTakeover::default(),
        });
        let _answer = state.ask_prompt(prompt);
        assert_eq!(state.status().as_deref(), Some("  等待你的回答"));
        assert!(!state.countdown_moved());

        permissions.set_chosen_mode(Mode::Bypass);
        assert!(state.countdown_moved(), "the countdown appears");
        assert_eq!(
            state.status().as_deref(),
            Some("  等待你的回答 · 3:00 后按拒绝处理")
        );
        // As if a second had passed.
        let ask = state.ask.as_mut().unwrap();
        ask.countdown.as_mut().unwrap().since -= Duration::from_secs(1);
        assert!(state.countdown_moved());
        assert_eq!(
            state.status().as_deref(),
            Some("  等待你的回答 · 2:59 后按拒绝处理")
        );
        // Drawn on the status row, the countdown stands out in its own color while
        // the rest of the row stays dim.
        state.running = true;
        state.pending.clear();
        state.draw();
        let row = state.pending.split("\r\n").next().unwrap().to_owned();
        let countdown = state.countdown_text().expect("a countdown");
        if *NO_COLOR {
            assert!(
                row.starts_with(&format!("  等待你的回答 {countdown}")),
                "{row:?}"
            );
        } else {
            let painted =
                format!("\x1b[2m  等待你的回答 \x1b[0m\x1b[{COUNTDOWN_COLOR}m{countdown}\x1b[0m");
            assert!(row.starts_with(&painted), "{row:?}");
        }

        // Auto takes the question over after its own, short wait.
        permissions.set_chosen_mode(Mode::Auto);
        assert!(state.countdown_moved());
        assert_eq!(
            state.status().as_deref(),
            Some("  等待你的回答 · 0:05 后按允许处理")
        );
    }

    #[test]
    fn the_project_row_shows_the_mode_before_the_path_in_every_mode() {
        use crate::safety::permission::Mode;
        let (mut state, _) = state();
        state.running = true;
        state.place = "cove (main)".into();
        state.place_path = "D:\\github\\cove".into();
        let permissions = with_permissions(&mut state, Mode::Default);
        for (mode, says) in [
            (
                Mode::Default,
                "default 模式：需批准时会停下等你（Shift+Tab 切换）",
            ),
            (
                Mode::Auto,
                "auto 模式：无人值守，全部放行（Shift+Tab 切换）",
            ),
            (
                Mode::Bypass,
                "bypass 模式：提问等待10分钟（Shift+Tab 切换）",
            ),
            (Mode::Plan, "plan 模式：只读（Shift+Tab 切换）"),
        ] {
            permissions.set_mode(mode);
            let row = drawn_place_row(&mut state);
            let expected = format!("cove (main) · {says} · D:\\github\\cove");
            if crate::text::width(&expected) + 2 < state.columns() {
                assert!(row.contains(&expected), "{row:?}");
            } else {
                assert!(row.contains(&format!("cove (main) · {says}")), "{row:?}");
            }
        }
        // A long path is what gets cut; the mode stays whole and the row never wraps.
        permissions.set_mode(Mode::Default);
        state.place_path = "x".repeat(500);
        let row = drawn_place_row(&mut state);
        assert!(
            row.contains("default 模式：需批准时会停下等你（Shift+Tab 切换）"),
            "{row:?}"
        );
        assert!(crate::text::width(&row) < state.columns(), "{row:?}");
    }

    #[test]
    fn shift_tab_cycles_default_auto_bypass_at_once() {
        use crate::safety::permission::Mode;
        let (mut state, mut lines) = state();
        state.running = true;
        state.busy = true;
        state.place = "cove (main)".into();
        let permissions = with_permissions(&mut state, Mode::Default);
        for expected in [Mode::Auto, Mode::Bypass, Mode::Default] {
            press(&mut state, KeyCode::BackTab, KeyModifiers::SHIFT);
            assert_eq!(permissions.mode(), expected);
            let row = drawn_place_row(&mut state);
            assert!(
                row.contains(&format!("{} 模式：", expected.name())),
                "{row:?}"
            );
        }
        // Plan mode is left to default; entering it takes /mode plan.
        permissions.set_mode(Mode::Plan);
        press(&mut state, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(permissions.mode(), Mode::Default);
        // A plan the model entered keeps going: Shift+Tab changes what it returns to.
        permissions.set_mode(Mode::Auto);
        permissions.enter_plan(crate::safety::permission::PlanOrigin::Model);
        press(&mut state, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(permissions.mode(), Mode::Plan);
        assert_eq!(permissions.chosen_mode(), Mode::Bypass);
        let row = drawn_place_row(&mut state);
        assert!(
            row.contains("plan 模式：只读，计划批准后回到 bypass"),
            "{row:?}"
        );
        // Nothing is queued: the switch is not a command for later.
        assert!(lines.try_recv().is_err());
    }

    #[test]
    fn a_permission_mode_typed_during_a_task_applies_at_once() {
        use crate::safety::permission::Mode;
        let (mut state, mut lines) = state();
        state.busy = true;
        let permissions = with_permissions(&mut state, Mode::Default);
        typed(&mut state, "/mode auto");
        press(&mut state, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(permissions.mode(), Mode::Auto);
        assert!(lines.try_recv().is_err(), "a mode switch was queued");
        // save: in force now, written to the configuration once the task ends (and
        // the line is not replayed, which would undo a later switch).
        typed(&mut state, "/mode bypass save");
        press(&mut state, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(permissions.mode(), Mode::Bypass);
        assert!(lines.try_recv().is_err());
        assert_eq!(state.mode_to_save.take(), Some(Mode::Bypass));
        // A workflow changes the next task: it waits in the queue as before.
        typed(&mut state, "/mode review");
        press(&mut state, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(permissions.mode(), Mode::Bypass);
        assert_eq!(
            lines.try_recv(),
            Ok(Input::Line("/mode review".into(), Vec::new()))
        );
    }

    #[test]
    fn nothing_is_drawn_while_the_window_is_being_resized() {
        let (mut state, _) = state();
        state.running = true;
        state.draw();
        state.pending.clear();
        state.resized((100, 30));
        state.redraw();
        state.output(false, "model text\n");
        assert!(state.pending.is_empty(), "{:?}", state.pending);
        assert_eq!(state.deferred, "model text\n");
        // Once the size holds, the output that waited goes out with the input after it.
        state.settled();
        assert!(state.resizing.is_none() && state.deferred.is_empty());

        let at = Instant::now();
        let later = at + RESIZE_SETTLE;
        assert_eq!(settle(at, (100, 30), at, Some((100, 30))), Settle::Wait);
        assert_eq!(
            settle(at, (100, 30), later, Some((90, 30))),
            Settle::Moved((90, 30))
        );
        assert_eq!(settle(at, (100, 30), later, Some((100, 30))), Settle::Done);
        assert_eq!(settle(at, (100, 30), later, None), Settle::Done);
    }

    fn history_view() -> crate::app::history::HistoryView {
        let turn = crate::session::TurnRecord {
            input: "turn".into(),
            reply: "content".into(),
            images: 0,
            steer: false,
            archived: false,
        };
        let summary = crate::session::SessionSummary {
            id: "abcdef12".into(),
            title: "session".into(),
            cwd: ".".into(),
            updated: crate::session::now(),
            unfinished: false,
            interrupted: false,
            turns: vec![turn],
            model: String::new(),
            cost: None,
            lines_added: 0,
            lines_removed: 0,
            compacted: false,
        };
        crate::app::history::HistoryView::new(
            "恢复会话",
            vec![crate::app::history::HistoryEntry {
                summary,
                command: "/resume abcdef12".into(),
                current: false,
            }],
            false,
            false,
        )
    }

    #[test]
    fn the_history_panel_filters_with_the_input_and_submits_the_choice() {
        let (mut state, mut lines) = state();
        state.history_view = Some(history_view());
        typed(&mut state, "sess");
        assert_eq!(line(&state), "sess");
        assert!(
            state
                .history_rows(80, 30)
                .iter()
                .any(|row| row.contains("1 条"))
        );
        press(&mut state, KeyCode::Enter, KeyModifiers::NONE);
        assert!(state.history_view.is_none());
        assert_eq!(
            lines.try_recv(),
            Ok(Input::Line("/resume abcdef12".into(), Vec::new()))
        );
    }

    #[test]
    fn incoming_question_closes_the_history_view() {
        let (mut state, _) = state();
        state.history_view = Some(history_view());
        let _answer = state.ask_prompt(crate::domain::Prompt::line("approve?"));
        assert!(state.history_view.is_none());
        typed(&mut state, "yes");
        assert_eq!(line(&state), "yes");
    }

    #[test]
    fn the_history_view_does_not_block_running_task_input_or_interrupt() {
        let (mut state, _) = state();
        state.busy = true;
        state.history_view = Some(history_view());
        typed(&mut state, "continue with this");
        press(&mut state, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            state.steer.front().map(|steer| steer.text.as_str()),
            Some("continue with this")
        );

        state.history_view = Some(history_view());
        assert!(press(&mut state, KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(state.history_view.is_none());

        state.history_view = Some(history_view());
        assert!(!press(&mut state, KeyCode::Esc, KeyModifiers::NONE));
        assert!(press(&mut state, KeyCode::Esc, KeyModifiers::NONE));
    }

    #[test]
    fn the_usage_row_names_context_session_and_when_to_compact() {
        let mut meter = Meter {
            context: 52_100,
            window: 200_000,
            compact_at: 127_500,
            handoff_at: 0,
            session: 1_250_000,
            cost: Some(3.2),
            thinking: String::new(),
            turn: None,
        };
        assert_eq!(
            meter.row(None),
            Some((
                "  上下文 52.1k/200k（26%）· 本会话 1.2M tokens · $3.20".into(),
                false
            ))
        );
        meter.thinking = "high".into();
        meter.turn = Some(65.0);
        assert!(
            meter
                .row(None)
                .unwrap()
                .0
                .ends_with("· $3.20 · 思考 high · 本轮 1m05s")
        );
        assert!(meter.row(Some(3.0)).unwrap().0.ends_with("· 本轮 3s"));
        meter.context = 110_000;
        let (row, near) = meter.row(None).unwrap();
        assert!(
            near && row.ends_with("自动压缩阈值约 63.8%（按对话估算），可输入 /compact"),
            "{row}"
        );
        meter.window = 1_000_000;
        meter.compact_at = 765_000;
        meter.context = 732_600;
        assert!(meter.row(None).unwrap().0.contains("76.5%"));
        // Below the compaction hint, a large context suggests a handoff.
        meter.handoff_at = 150_000;
        assert!(!meter.row(None).unwrap().0.contains("/handoff"));
        meter.context = 160_000;
        let (row, near) = meter.row(None).unwrap();
        assert!(!near && row.ends_with(" · 换话题可 /handoff"), "{row}");
        meter.context = 149_999;
        assert!(!meter.row(None).unwrap().0.contains("/handoff"));
        assert_eq!(Meter::default().row(None), None);
    }

    #[test]
    fn meter_does_not_count_cached_input_twice() {
        let mut meter = Meter::default();
        meter.add_usage(Usage {
            input: 100,
            output: 5,
            cache_read: 80,
            cache_write: 10,
            ..Default::default()
        });
        assert_eq!(meter.context, 100);
        assert_eq!(meter.session, 105);
    }

    fn state() -> (State, mpsc::UnboundedReceiver<Input>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let state = State::new(sender, History::load(None));
        (state, receiver)
    }

    fn press(state: &mut State, code: KeyCode, modifiers: KeyModifiers) -> bool {
        matches!(state.key(KeyEvent::new(code, modifiers)), Action::Interrupt)
    }

    fn typed(state: &mut State, text: &str) {
        for c in text.chars() {
            press(state, KeyCode::Char(c), KeyModifiers::NONE);
        }
    }

    fn line(state: &State) -> String {
        state.editor.buffer.iter().collect()
    }

    /// A busy console whose directory holds `a.png` and `notes.txt`.
    fn busy_with_files() -> (State, mpsc::UnboundedReceiver<Input>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        image::RgbImage::new(4, 4)
            .save(dir.path().join("a.png"))
            .unwrap();
        std::fs::write(dir.path().join("notes.txt"), "from the notes").unwrap();
        let (mut state, lines) = state();
        state.cwd = dir.path().to_path_buf();
        state.busy = true;
        (state, lines, dir)
    }

    fn submit(state: &mut State, text: &str) {
        typed(state, text);
        press(state, KeyCode::Enter, KeyModifiers::NONE);
    }

    fn image_blocks(message: &Message) -> usize {
        let is_image = |block: &&Block| matches!(block, Block::Image { .. });
        message.blocks.iter().filter(is_image).count()
    }

    fn all_text(message: &Message) -> String {
        let texts = message.blocks.iter().filter_map(|block| match block {
            Block::Text(text) => Some(text.as_str()),
            _ => None,
        });
        texts.collect()
    }

    #[test]
    fn a_message_with_an_image_steers_the_running_task() {
        let (mut state, mut lines, dir) = busy_with_files();
        state.attach(dir.path().join("a.png"));
        submit(&mut state, "look at this");
        assert!(lines.try_recv().is_err(), "it was queued");
        assert!(state.attachments.is_empty());
        assert!(state.has_steer_attachments());
        // A tool result cannot carry an image, so the text waits with it.
        assert_eq!(state.drain_text_steer(), None);
        let (message, failures) = state.drain_steer().unwrap().into_message();
        assert_eq!(failures, Vec::<String>::new());
        assert_eq!(message.origin, crate::domain::Origin::Steer);
        assert!(all_text(&message).ends_with("look at this"));
        assert_eq!(image_blocks(&message), 1);
    }

    #[test]
    fn an_image_alone_steers_with_the_default_text() {
        let (mut state, mut lines, dir) = busy_with_files();
        state.attach(dir.path().join("a.png"));
        press(&mut state, KeyCode::Enter, KeyModifiers::NONE);
        assert!(lines.try_recv().is_err());
        let (message, _) = state.drain_steer().unwrap().into_message();
        assert!(all_text(&message).contains("Please analyze these attachments."));
        assert_eq!(image_blocks(&message), 1);
    }

    #[test]
    fn at_paths_in_steering_text_are_attached() {
        let (mut state, _lines, _dir) = busy_with_files();
        submit(&mut state, "compare @a.png with @notes.txt and @missing");
        let (message, _) = state.drain_steer().unwrap().into_message();
        assert_eq!(image_blocks(&message), 1);
        let text = all_text(&message);
        assert!(text.contains("compare with and @missing"), "{text}");
        assert!(text.contains("from the notes"), "{text}");
    }

    #[test]
    fn a_vanished_attachment_leaves_the_text_to_be_delivered() {
        let (mut state, _lines, dir) = busy_with_files();
        state.attach(dir.path().join("a.png"));
        submit(&mut state, "still send this");
        std::fs::remove_file(dir.path().join("a.png")).unwrap();
        let (message, failures) = state.drain_steer().unwrap().into_message();
        assert_eq!(failures.len(), 1);
        assert!(all_text(&message).contains("still send this"));
        assert!(all_text(&message).contains("a.png"));
        assert_eq!(image_blocks(&message), 0);
    }

    #[test]
    fn untaken_attachments_go_with_the_next_message() {
        let (mut state, _lines, dir) = busy_with_files();
        state.attach(dir.path().join("a.png"));
        submit(&mut state, "first");
        submit(&mut state, "second @notes.txt");
        let (text, paths, failures) = state.drain_steer().unwrap().into_next_line();
        assert_eq!(text, "first\nsecond");
        assert_eq!(
            paths,
            [dir.path().join("a.png"), dir.path().join("notes.txt")]
        );
        assert!(failures.is_empty());
    }

    #[test]
    fn keys_typed_as_the_window_appears_do_not_answer() {
        let (mut state, _lines) = state();
        let mut reply = state.ask_prompt(crate::domain::Prompt::approval(
            "run? [y/a/n] ",
            vec!['y', 'a', 'n'],
            Vec::new(),
        ));
        state.hold_answer_keys();
        press(&mut state, KeyCode::Char('a'), KeyModifiers::NONE);
        press(&mut state, KeyCode::Enter, KeyModifiers::NONE);
        assert!(reply.try_recv().is_err(), "a stray key answered");
        assert_eq!(line(&state), "");
        state.ask.as_mut().unwrap().held_until = Some(Instant::now());
        press(&mut state, KeyCode::Char('y'), KeyModifiers::NONE);
        assert_eq!(reply.try_recv().unwrap().unwrap(), "y");
    }

    #[tokio::test]
    async fn a_question_brings_the_terminal_forward() {
        let (state, _lines) = state();
        let console = Console {
            state: Mutex::new(state),
            interrupt: Notify::new(),
            panel_wake: Notify::new(),
            lines: tokio::sync::Mutex::new(mpsc::unbounded_channel().1),
        };
        let before = crate::app::focus::RAISED.load(std::sync::atomic::Ordering::SeqCst);
        let answered = async {
            tokio::task::yield_now().await;
            assert_eq!(
                crate::app::focus::RAISED.load(std::sync::atomic::Ordering::SeqCst),
                before + 1
            );
            console.cancel_ask();
        };
        let prompt = crate::domain::Prompt::line("continue? ");
        let (answer, ()) = tokio::join!(console.ask_prompt(prompt), answered);
        assert!(answer.is_err());
    }

    #[test]
    fn lines_queue_steer_and_interrupt_while_busy() {
        let (mut state, mut lines) = state();
        typed(&mut state, "hello");
        press(&mut state, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            lines.try_recv(),
            Ok(Input::Line("hello".into(), Vec::new()))
        );
        state.busy = true;
        typed(&mut state, "use the v2 API");
        press(&mut state, KeyCode::Enter, KeyModifiers::NONE);
        assert!(lines.try_recv().is_err());
        assert_eq!(
            state.steer.front().map(|steer| steer.text.as_str()),
            Some("use the v2 API")
        );
        // A `!` prefix steers immediately; the bang is stripped from the text.
        typed(&mut state, "!stop this now");
        press(&mut state, KeyCode::Enter, KeyModifiers::NONE);
        assert!(lines.try_recv().is_err());
        assert_eq!(
            state.steer.back().map(|steer| steer.text.as_str()),
            Some("stop this now")
        );
        typed(&mut state, "/status");
        press(&mut state, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            lines.try_recv(),
            Ok(Input::Line("/status".into(), Vec::new()))
        );
        // Esc twice on an empty line interrupts; once only arms.
        assert!(!press(&mut state, KeyCode::Esc, KeyModifiers::NONE));
        assert!(press(&mut state, KeyCode::Esc, KeyModifiers::NONE));
        assert!(press(&mut state, KeyCode::Char('c'), KeyModifiers::CONTROL));
        state.busy = false;
        assert!(!press(
            &mut state,
            KeyCode::Char('c'),
            KeyModifiers::CONTROL
        ));
        assert!(state.hint.as_deref().unwrap().contains("/exit"));
        press(&mut state, KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert_eq!(lines.try_recv(), Ok(Input::Closed));
    }

    #[test]
    fn editing_keys_move_by_words_clusters_and_lines() {
        let (mut state, _lines) = state();
        typed(&mut state, "fix the 档案 bug");
        press(&mut state, KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert_eq!(line(&state), "fix the 档案 ");
        press(&mut state, KeyCode::Left, KeyModifiers::CONTROL);
        assert_eq!(state.editor.cursor, 8);
        press(&mut state, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert_eq!(line(&state), "fix the ");
        press(&mut state, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(line(&state), "");
        press(&mut state, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(line(&state), "fix the ");
        // An emoji with its selector is one step.
        state.editor.restore("a⚠\u{fe0f}".chars().collect());
        press(&mut state, KeyCode::Backspace, KeyModifiers::NONE);
        assert_eq!(line(&state), "a");
        // Multi-line: Ctrl+Enter, Ctrl+J, a trailing backslash, Up within the input.
        state.editor.restore("zero".chars().collect());
        press(&mut state, KeyCode::Enter, KeyModifiers::CONTROL);
        assert_eq!(line(&state), "zero\n");
        state.editor.restore("one".chars().collect());
        press(&mut state, KeyCode::Char('j'), KeyModifiers::CONTROL);
        typed(&mut state, "two\\");
        press(&mut state, KeyCode::Enter, KeyModifiers::NONE);
        typed(&mut state, "three");
        assert_eq!(line(&state), "one\ntwo\nthree");
        press(&mut state, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(state.editor.cursor, "one\ntwo".len());
        press(&mut state, KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert_eq!(line(&state), "one\n\nthree");
        let mut editor = Editor::default();
        editor.insert_text("a\r\nb\tc\x07");
        assert_eq!(editor.buffer.iter().collect::<String>(), "a\nb c");
    }

    #[test]
    fn history_walks_searches_and_keeps_no_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input_history.jsonl");
        let (sender, _lines) = mpsc::unbounded_channel();
        let mut state = State::new(sender, History::load(Some(path.clone())));
        for entry in [
            "first",
            "second\nline",
            "second\nline",
            "/config api_key sk-abc",
            "third",
        ] {
            state.editor.restore(entry.chars().collect());
            press(&mut state, KeyCode::Enter, KeyModifiers::NONE);
        }
        assert_eq!(state.history.lines, ["first", "second\nline", "third"]);
        typed(&mut state, "draft");
        press(&mut state, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(line(&state), "third");
        press(&mut state, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(line(&state), "second\nline");
        press(&mut state, KeyCode::Down, KeyModifiers::NONE);
        press(&mut state, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(line(&state), "draft");
        press(&mut state, KeyCode::Char('r'), KeyModifiers::CONTROL);
        typed(&mut state, "fir");
        press(&mut state, KeyCode::Right, KeyModifiers::NONE);
        assert_eq!(line(&state), "first");
        // The file survives a restart.
        let reloaded = History::load(Some(path));
        assert_eq!(reloaded.lines, ["first", "second\nline", "third"]);
        assert!(!keeps("/config token abc"));
        assert!(!keeps("/base-url https://user:pw@host/v1"));
        assert!(keeps("/base-url https://host/v1"));
    }

    #[test]
    fn questions_take_one_key_answers_and_options() {
        let (mut state, _lines) = state();
        typed(&mut state, "draft");
        let mut reply = state.ask_prompt(crate::domain::Prompt::approval(
            "Approve shell `ls`? [y/N/a=always in this project] ",
            vec!['y', 'a'],
            Vec::new(),
        ));
        assert_eq!(state.ask.as_ref().unwrap().keys, ['y', 'a']);
        typed(&mut state, "a");
        assert_eq!(reply.try_recv().unwrap().unwrap(), "a");
        assert_eq!(line(&state), "draft");
        let text = "[Q1/1]\nWhich DB?\n  1. Postgres - server\n  2. SQLite\nAnswer with a number or your own text\n> ";
        let options = vec![
            ("1".to_owned(), "Postgres".to_owned()),
            ("2".to_owned(), "SQLite".to_owned()),
        ];
        let mut reply = state.ask_prompt(crate::domain::Prompt::choice(
            text,
            vec!['1', '2'],
            options.clone(),
        ));
        state.editor.take();
        press(&mut state, KeyCode::Down, KeyModifiers::NONE);
        press(&mut state, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(line(&state), "SQLite");
        press(&mut state, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(reply.try_recv().unwrap().unwrap(), "2");
        let mut reply =
            state.ask_prompt(crate::domain::Prompt::choice(text, vec!['1', '2'], options));
        state.editor.take();
        typed(&mut state, "1");
        assert_eq!(reply.try_recv().unwrap().unwrap(), "1");
        // Line prompts never intercept single keys on an empty line (blind typing preserved).
        let mut reply = state.ask_prompt(crate::domain::Prompt::line("Save rule? [y/n] "));
        typed(&mut state, "yes, check exporter");
        assert_eq!(line(&state), "yes, check exporter");
        press(&mut state, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(reply.try_recv().unwrap().unwrap(), "yes, check exporter");
        let mut reply = state.ask_prompt(crate::domain::Prompt::masked("Key: "));
        press(&mut state, KeyCode::Esc, KeyModifiers::NONE);
        press(&mut state, KeyCode::Esc, KeyModifiers::NONE);
        assert!(reply.try_recv().unwrap().is_err());
    }

    #[test]
    fn pickers_filter_and_submit_and_pasted_images_attach() {
        let (mut state, mut lines) = state();
        state.choices = Some(Choices {
            title: "Resume".into(),
            items: vec![
                Choice {
                    value: "/resume aaa".into(),
                    label: "1. fix login".into(),
                    description: String::new(),
                },
                Choice {
                    value: "/resume bbb".into(),
                    label: "2. add search".into(),
                    description: "idle".into(),
                },
            ],
            selected: 0,
        });
        typed(&mut state, "sea");
        assert_eq!(filter(&state.choices.as_ref().unwrap().items, "sea"), [1]);
        press(&mut state, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            lines.try_recv(),
            Ok(Input::Line("/resume bbb".into(), Vec::new()))
        );
        assert!(state.choices.is_none());

        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("shot.png");
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[0; 4])
            .unwrap();
        std::fs::write(&image, bytes).unwrap();
        state.cwd = dir.path().to_owned();
        typed(&mut state, "see ");
        let (before, cursor) = (state.editor.buffer.clone(), state.editor.cursor);
        typed(&mut state, "shot.png");
        state.burst_ended(before, cursor);
        assert_eq!(line(&state), "see ");
        assert_eq!(state.attachments.len(), 1);
        state.editor.take();
        press(&mut state, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            lines.try_recv(),
            Ok(Input::Line(
                "Please analyze these attachments.".into(),
                vec![image]
            ))
        );
        assert!(state.attachments.is_empty());
    }

    #[test]
    fn busy_input_mentions_immediate_steering_in_narrow_terminals() {
        let (mut state, _) = state();
        state.busy = true;
        for columns in [30, 80] {
            let mut screen = Screen::new(columns);
            state.draw_input(&mut screen, columns);
            let (output, _) = screen.finish();
            assert!(output.contains("! 插话"), "{output}");
            if columns == 80 {
                assert!(output.contains("! 插话") && output.contains("/命令排队"));
                assert!(output.contains("添加附件"), "{output}");
            }
        }
    }

    #[test]
    fn busy_status_mentions_the_task_panel_until_it_is_open() {
        let (mut state, _) = state();
        state.busy = true;
        assert!(state.status().unwrap().contains("Alt+M 查看任务"));
        state.panel = Some(Vec::new());
        assert!(!state.status().unwrap().contains("Alt+M"));
    }

    #[test]
    fn the_task_panel_sums_up_the_main_task_without_subagents() {
        let (mut state, _) = state();
        state.panel = Some(Vec::new());
        assert_eq!(state.agent_rows(80)[1], "主任务：空闲");
        state.busy = true;
        state.activity = "运行 cargo test".into();
        state.task = "给面板加上主任务简介".into();
        state.plan = crate::tools::render_todos(&[
            todo(1, "写优化文档", crate::tools::TodoStatus::Completed),
            todo(2, "改 console.rs", crate::tools::TodoStatus::InProgress),
            todo(3, "跑测试", crate::tools::TodoStatus::Pending),
            todo(4, "不做了", crate::tools::TodoStatus::Cancelled),
        ])
        .lines()
        .map(str::to_owned)
        .collect();
        let rows = state.agent_rows(80).join("\n");
        assert!(
            rows.contains("主任务：运行中") && rows.contains("运行 cargo test"),
            "{rows}"
        );
        assert!(rows.contains("请求：给面板加上主任务简介"), "{rows}");
        assert!(
            rows.contains("计划：完成 1/3 · 当前：改 console.rs"),
            "{rows}"
        );
        assert!(rows.contains("子代理：无"), "{rows}");
        state.panel = Some(vec!["a1b2 bg:general running".into()]);
        let rows = state.agent_rows(80);
        assert!(
            rows.len() <= 8 && rows.join("\n").contains("a1b2"),
            "{rows:?}"
        );
    }

    #[test]
    fn the_task_panel_lists_running_background_commands_before_subagents() {
        let (mut state, _) = state();
        state.panel = Some(Vec::new());
        assert!(!state.agent_rows(80).join("\n").contains("后台命令"));
        let job = |id: u32| format!("#{id} 运行 1m02s · sleep 120");
        state.panel_jobs = (70..73).map(job).collect();
        let rows = state.agent_rows(80);
        assert_eq!(
            rows[1..],
            [
                "主任务：空闲",
                "后台命令：",
                "#70 运行 1m02s · sleep 120",
                "#71 运行 1m02s · sleep 120",
                "#72 运行 1m02s · sleep 120",
                "子代理：无",
            ]
        );
        // Too many to fit: the rest fold into one row, the sub-agent part keeps its room.
        state.panel_jobs = (1..11).map(job).collect();
        state.panel = Some(vec!["agent-2 explore 运行中 7秒".into()]);
        let rows = state.agent_rows(80);
        assert_eq!(rows.len(), 8, "{rows:?}");
        assert_eq!(rows[6..], ["子代理：", "agent-2 explore 运行中 7秒"]);
        assert_eq!(rows[5], "另有 8 个后台命令", "{rows:?}");
        // Approvals and the count stay; the commands shrink to one row.
        state.panel_jobs = (70..73).map(job).collect();
        state.panel = Some(vec![
            "agent-2 explore 运行中 7秒".into(),
            "待确认：写 a.txt".into(),
            "已结束 1 个（/status agents 查看）".into(),
        ]);
        let rows = state.agent_rows(80);
        assert_eq!(rows.len(), 8, "{rows:?}");
        assert_eq!(rows[3], "3 个后台命令在运行", "{rows:?}");
        assert!(
            state
                .agent_rows(12)
                .iter()
                .all(|row| display_width(row) < 12)
        );
        assert_eq!(
            rows[6..],
            ["待确认：写 a.txt", "已结束 1 个（/status agents 查看）"]
        );
    }

    #[test]
    fn a_busy_task_panel_keeps_approvals_ahead_of_background_commands() {
        let (mut state, _) = state();
        state.busy = true;
        state.task = "修一个 bug".into();
        state.plan = vec!["[ ] todo-1. 甲".into(), "1 open of 1".into()];
        state.panel_jobs = (70..73)
            .map(|id| format!("#{id} 运行 1m02s · sleep 120"))
            .collect();
        state.panel = Some(vec![
            "agent-2 explore 运行中 7秒".into(),
            "待确认：写 a.txt".into(),
        ]);
        let rows = state.agent_rows(80);
        // Title, main task, request, plan; then the commands fold into one row
        // with no header, so the sub-agent part keeps its approval.
        assert_eq!(rows.len(), 8, "{rows:?}");
        assert_eq!(rows[4], "3 个后台命令在运行", "{rows:?}");
        assert_eq!(
            rows[5..],
            ["子代理：", "agent-2 explore 运行中 7秒", "待确认：写 a.txt"]
        );
    }

    #[test]
    fn plan_summary_names_the_next_item_or_says_all_done() {
        let plan = |rows: &[&str]| {
            plan_summary(&rows.iter().map(|row| (*row).to_owned()).collect::<Vec<_>>())
        };
        assert_eq!(plan(&[]), None);
        assert_eq!(
            plan(&["[✓] todo-1. 甲", "[ ] todo-2. 乙 [high]", "2 open of 2"]).as_deref(),
            Some("完成 1/2 · 下一项：乙 [high]")
        );
        assert_eq!(
            plan(&["[✓] todo-1. 甲"]).as_deref(),
            Some("完成 1/1 · 全部完成")
        );
    }

    fn todo(index: usize, content: &str, status: crate::tools::TodoStatus) -> crate::tools::Todo {
        crate::tools::Todo {
            content: content.into(),
            status,
            priority: None,
            id: Some(format!("todo-{index}")),
            depends: Vec::new(),
            writes: Vec::new(),
            estimate_minutes: None,
        }
    }

    #[test]
    fn erase_after_a_narrowing_resize_reaches_the_rewrapped_top() {
        // Status (30 columns), meter (30), then the input with the cursor at 2:
        // drawn at 40 columns, the cursor is two rows down.
        let text = format!(
            "{}\r\n{}\r\n> ",
            "s".repeat(30),
            "\x1b[2mm\x1b[0m".repeat(30)
        );
        let widths = line_widths(&text, 2, 2, 40);
        assert_eq!(widths, [30, 30, 2]);
        assert_eq!(rows_above_cursor(&widths, 40), 2);
        // At 20 columns both rows wrap in two: the top is four rows up.
        assert_eq!(rows_above_cursor(&widths, 20), 4);
        // An input that wrapped at the old width: the cursor's offset counts.
        let widths = line_widths("> 12345678\r\n", 0, 5, 10);
        assert_eq!(widths, [5]);
        assert_eq!(rows_above_cursor(&widths, 4), 1);
    }

    #[test]
    fn screen_layout_wraps_like_the_terminal() {
        let mut screen = Screen::new(10);
        screen.text("\x1b[36m> \x1b[0m12345678");
        assert_eq!(screen.position(), (0, 10));
        screen.text("9");
        assert_eq!(screen.position(), (1, 1));
        screen.text("档案档案档");
        assert_eq!(screen.position(), (2, 2));
        let (_, end) = screen.finish();
        assert_eq!(end, 2);
    }
}
