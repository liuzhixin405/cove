//! Model-facing tools: files, search, shell, questions, todo, repo map, web, drawing and browser, composed into one executor.

pub mod browser;
pub mod draw;
pub mod extension_tools;
pub mod external;
pub mod jobs;
pub mod line_endings;
pub mod meta;
pub mod repomap;
pub mod view;
pub mod web;
pub mod workflow_tools;

use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    domain::{Error, Progress, Result, ToolDefinition, UserInput},
    process::{self, Shell},
    safety::permission::{Authorizer, Effect},
    session::{
        overlay::{EditSpec, Kind, OverlayStack},
        workspace::{Workspace, replace_file_bytes},
    },
    text_encoding::{self as text, TextKind},
};

pub(crate) mod edit;
mod question;
pub(crate) mod search;
mod todo;
mod tracker;

pub use todo::{Priority, Todo, TodoStatus, latest_todos, render as render_todos};
pub use tracker::{FileTracker, rejected_before_writing};

/// Largest file write and edit change (the checkpoint snapshot limit).
const FILE_LIMIT: u64 = 1024 * 1024;
/// Largest file read shows; bigger files need grep or the shell.
const READ_LIMIT: u64 = 32 * 1024 * 1024;
const READ_WINDOW: usize = 2000;
const READ_LINE_CHARS: usize = 2000;
/// Read stops collecting lines here; the kernel's per-result cap may cut further.
const READ_OUTPUT: usize = 256 * 1024;
const DIRECTORY_LIMIT: usize = 1000;
const SHELL_TIMEOUT: u64 = 120;
/// Edit results show the changed lines up to this size; past it, only their line numbers
/// (unless a whitespace-tolerant match applied the edit, which the model should see).
const SHORT_SNIPPET: usize = 400;
/// Longest foreground wait a call may ask for; the command runs on in the background
/// after it either way.
const SHELL_MAX_TIMEOUT: u64 = 3600;
/// Most overlay paths grep hands ripgrep as exclusions; more fall back to the built-in search.
const RG_EXCLUDES: usize = 200;
/// Why an overlay sub-task's shell refused a command.
pub const OVERLAY_SHELL_REFUSED: &str =
    "overlay sub-tasks cannot change files on disk; put steps that generate files after the merge";
/// Appended to an overlay sub-task's shell results.
const OVERLAY_SHELL_NOTE: &str = "[note: this ran in the main workspace, which does not have this sub-task's overlay changes; use read, grep or glob to see your own changes]";

/// What the model hears when nobody answered its question (and any after it): in
/// `auto` at once, in `bypass` after `ANSWER_TIMEOUT`.
fn unanswered_question() -> String {
    "(unanswered: nobody is answering, the session runs unattended. Go on with the option you judge best, and list in your final summary the choices you made for the user.)".to_owned()
}
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp"];
pub(crate) const REMOTE_PATH_REFUSED: &str = "network (UNC) and device paths outside the workspace are not opened by file tools; use the shell (it asks for approval) if you need them";

/// A network share (`\\server\share`, `\\?\UNC\…`) or device/object-namespace path
/// (`\\.\…`, `\\?\GLOBALROOT\…`) outside `root`: resolving it contacts another machine or
/// a device before any approval. `\\?\C:\…` is an ordinary drive path.
pub(crate) fn remote_outside(root: &Path, input: &Path) -> bool {
    matches!(
        input.components().next(),
        Some(Component::Prefix(prefix)) if matches!(
            prefix.kind(),
            std::path::Prefix::UNC(..)
                | std::path::Prefix::VerbatimUNC(..)
                | std::path::Prefix::DeviceNS(..)
                | std::path::Prefix::Verbatim(..)
        )
    ) && !crate::paths::key(input).starts_with(&format!(
        "{}/",
        crate::paths::key(root).trim_end_matches('/')
    ))
}

/// A JSON value as tool-result text, pretty-printed and bounded.
pub fn json_output(value: Value) -> Result<String> {
    Ok(crate::extensions::bounded(serde_json::to_string_pretty(
        &value,
    )?))
}

/// Why `shell` could not run a command written for another shell, read from its errors
/// (English and Chinese Windows messages).
fn dialect_mismatch(shell: &Shell, output: &process::CommandOutput) -> Option<&'static str> {
    let text = format!("{}\n{}", output.stderr, output.stdout).to_lowercase();
    let signs: &[(&str, &'static str)] = match shell.kind {
        process::ShellKind::PowerShell => &[
            ("is not a valid statement separator", "syntax error"),
            ("不是此版本中的有效语句分隔符", "syntax error"),
            ("parsererror", "syntax error"),
            ("unexpected token", "syntax error"),
            ("意外的标记", "syntax error"),
            (
                "is not recognized as the name of a cmdlet",
                "command not found",
            ),
            ("识别为 cmdlet", "command not found"),
        ],
        process::ShellKind::Posix => &[
            ("syntax error near unexpected token", "syntax error"),
            ("command not found", "command not found"),
            ("未找到命令", "command not found"),
        ],
        process::ShellKind::Cmd => &[
            (
                "is not recognized as an internal or external command",
                "command not found",
            ),
            ("不是内部或外部命令", "command not found"),
            ("was unexpected at this time", "syntax error"),
            ("此时不应有", "syntax error"),
        ],
    };
    signs
        .iter()
        .find(|(sign, _)| text.contains(sign))
        .map(|(_, why)| *why)
}

/// Whether an overlay sub-task may run `command`: auto-approvable
/// and read-only, so no redirect into a file, file-changing or build command, network
/// fetch, formatter or deletion; the overlay's changes would never see its effects.
fn overlay_shell_allowed(command: &str) -> bool {
    use crate::safety::permission::{classify, shell::Dialect};
    let dialect = Dialect::for_command(command);
    classify::auto_approvable(command, dialect)
        && classify::classify(command, dialect) == classify::Category::Safe
        && !classify::may_rewrite_sources(command, dialect)
        && !classify::deletes_files(command, dialect)
}

/// Another installed shell that reads `command` as read-only, so it may run again there
/// without a new approval: the shell its syntax names first, then the others.
fn retry_shell(shell: &Shell, command: &str, _why: &str) -> Option<&'static Shell> {
    use crate::safety::permission::shell::Dialect;
    let mut order: Vec<process::ShellKind> = Vec::new();
    if let Some(dialect) = crate::safety::permission::shell::detect(command) {
        order.push(match dialect {
            Dialect::Posix => process::ShellKind::Posix,
            Dialect::PowerShell => process::ShellKind::PowerShell,
            Dialect::Cmd => process::ShellKind::Cmd,
        });
    }
    order.extend([
        process::ShellKind::Posix,
        process::ShellKind::PowerShell,
        process::ShellKind::Cmd,
    ]);
    order
        .into_iter()
        .filter(|kind| *kind != shell.kind)
        .filter(|kind| crate::safety::permission::classify::read_only(command, Dialect::of(*kind)))
        .find_map(Shell::available)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolResultMeta {
    Shell {
        exit_code: Option<i32>,
        timed_out: bool,
        stalled: bool,
        background_id: Option<u32>,
    },
    Mcp {
        server: String,
        tool: String,
        is_error: bool,
    },
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ToolOutput {
    pub content: String,
    pub failed: bool,
    /// Images the model should see with this result (the `read` tool on an image).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<crate::domain::ImagePart>,
    /// The user refused the call: the model sees an error, but the task did not fail.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refused: bool,
    /// Structured execution metadata for in-process consumers (`Evidence`, `render`).
    #[serde(skip)]
    pub meta: Option<ToolResultMeta>,
}

pub trait ToolExecutor: Send + Sync {
    fn definitions(&self) -> Vec<ToolDefinition>;
    /// The shell commands these tools run in the background, if any:
    /// the task loop delivers their results and waits for them. Required, so a wrapper
    /// cannot hide them.
    fn jobs(&self) -> Option<Arc<jobs::Jobs>>;
    /// Tools that make model requests themselves and report spend through a `Ledger`.
    /// Required, like `concurrent`: a wrapper that forgot to forward these silently
    /// lost parallel reads, so every implementation now says what it does.
    fn metered(&self, name: &str) -> bool;
    /// Read-only tools without approval prompts or side effects that the kernel may run
    /// concurrently with neighbouring calls of the same kind. `input` decides for tools
    /// whose arguments matter (`agent` with a read-only type).
    fn concurrent(&self, name: &str, input: &Value) -> bool;
    fn execute(
        &self,
        name: String,
        input: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<ToolOutput>>;
}

#[derive(Clone)]
pub struct LocalTools {
    root: PathBuf,
    authorizer: Arc<dyn Authorizer>,
    user_input: Option<Arc<dyn UserInput>>,
    workspace: Option<Arc<Workspace>>,
    progress: Option<Arc<Progress>>,
    files: Arc<FileTracker>,
    shell: Shell,
    ripgrep: bool,
    jobs: Arc<jobs::Jobs>,
    /// Where file tools read and write: the disk, or an overlay sub-task's layers.
    view: view::FileView,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    #[serde(alias = "file_path", alias = "filePath")]
    path: PathBuf,
    /// First line, 1-based.
    #[serde(default, alias = "start_line")]
    offset: Option<usize>,
    #[serde(default, alias = "lines")]
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    #[serde(alias = "file_path", alias = "filePath")]
    path: PathBuf,
    #[serde(alias = "text")]
    content: String,
    /// Accepted for compatibility; replacing a file requires having read it instead.
    #[serde(default)]
    #[allow(dead_code)]
    overwrite: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    #[serde(alias = "file_path", alias = "filePath")]
    path: PathBuf,
    #[serde(alias = "old_string", alias = "oldString")]
    old: String,
    #[serde(alias = "new_string", alias = "newString")]
    new: String,
    #[serde(default, alias = "replaceAll")]
    replace_all: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobArgs {
    pattern: String,
    #[serde(default)]
    path: Option<PathBuf>,
    #[serde(default)]
    include_ignored: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrepArgs {
    pattern: String,
    #[serde(default)]
    include: Option<String>,
    #[serde(default)]
    path: Option<PathBuf>,
    #[serde(default, alias = "-i")]
    ignore_case: bool,
    #[serde(default)]
    context: Option<usize>,
    #[serde(default)]
    files_only: bool,
    #[serde(default)]
    include_ignored: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RepoMapArgs {
    #[serde(default)]
    query: String,
    path: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AskArgs {
    question: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShellArgs {
    command: String,
    #[serde(default)]
    timeout_seconds: Option<u64>,
    /// Milliseconds.
    #[serde(default)]
    timeout: Option<u64>,
    #[serde(default)]
    #[allow(dead_code)]
    description: Option<String>,
    /// Start in the background and return after a few seconds.
    #[serde(default)]
    run_in_background: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShellTaskArgs {
    action: String,
    #[serde(default)]
    id: Option<Value>,
}

impl ShellTaskArgs {
    /// `3`, `"3"` or `"#3"`.
    fn id(&self) -> Option<u32> {
        match self.id.as_ref()? {
            Value::Number(number) => number.as_u64().and_then(|id| u32::try_from(id).ok()),
            Value::String(text) => text.trim().trim_start_matches('#').parse().ok(),
            _ => None,
        }
    }
}

enum Call {
    Read(ReadArgs),
    Write(WriteArgs),
    Edit(EditArgs),
    Glob(GlobArgs),
    Grep(GrepArgs),
    RepoMap(RepoMapArgs),
    Shell(ShellArgs),
    ShellTask(ShellTaskArgs),
    Ask(AskArgs),
    Question(question::QuestionArgs),
    Todo(todo::TodoArgs),
}

impl Call {
    fn parse(name: &str, input: Value) -> Result<Self> {
        if let Some(field) = crate::engine::tool_output::masked_input_field(name, &input) {
            return Err(Error::Tool(format!(
                "`{field}` {} Read the file (or the saved input it names) and pass the actual text.",
                crate::engine::tool_output::PLACEHOLDER_REFUSED
            )));
        }
        Ok(match name {
            "read" => Self::Read(serde_json::from_value(input)?),
            "write" => Self::Write(serde_json::from_value(input)?),
            "edit" => Self::Edit(serde_json::from_value(input)?),
            "glob" => Self::Glob(serde_json::from_value(input)?),
            "grep" => Self::Grep(serde_json::from_value(input)?),
            "repo_map" => Self::RepoMap(serde_json::from_value(input)?),
            "shell" => Self::Shell(serde_json::from_value(input)?),
            "shell_task" => Self::ShellTask(serde_json::from_value(input)?),
            // Older sessions may still call the single-question tool.
            "ask_user" => Self::Ask(serde_json::from_value(input)?),
            "question" => Self::Question(serde_json::from_value(input)?),
            "todo" => Self::Todo(serde_json::from_value(input)?),
            _ => return Err(Error::Tool(format!("unknown tool {name}"))),
        })
    }
}

/// `path` relative to `root` with forward slashes, as tool results show paths.
pub fn display_path(root: &Path, path: &Path) -> String {
    search::display(root, path)
}

/// What `edit` makes of a file's bytes (`shown` names it in errors): the new bytes and
/// how `old` matched. Line endings, BOM and GBK encoding are kept as `edit` keeps them.
fn edited(
    existing: &[u8],
    shown: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<(Vec<u8>, edit::Applied)> {
    let decoded = text::decode_editable(existing, shown).map_err(Error::Tool)?;
    // read shows lines without `\r`, so the model works in LF: match the file's LF view
    // and give every line back its own ending (see `line_endings`).
    let (lf_old, lf_new) = (line_endings::to_lf(old), line_endings::to_lf(new));
    let (applied, written) = if lf_old != lf_new {
        let applied = edit::apply(
            &line_endings::to_lf(&decoded.text),
            &lf_old,
            &lf_new,
            replace_all,
        )
        .map_err(Error::Tool)?;
        let written = line_endings::restore(&decoded.text, &applied.result);
        (applied, written)
    } else if old != new {
        // Only `\r` differs: the model changes line endings on purpose, byte for byte.
        let mut applied = edit::apply(&decoded.text, old, new, replace_all)
            .map_err(|err| {
                Error::Tool(format!(
                    "{err} (old and new differ only in line endings, so old must match the file's bytes, \\r included)"
                ))
            })?;
        applied.note.push_str(" (line endings changed as written)");
        let written = applied.result.clone();
        (applied, written)
    } else {
        return Err(Error::Tool("old and new must differ".into()));
    };
    let data = match decoded.legacy {
        Some(legacy) => legacy.encode(&written).map_err(|err| {
            Error::Tool(format!(
                "{shown} is {0}-encoded, and {err} in new. The file was left unchanged.",
                legacy.name()
            ))
        })?,
        None => written.into_bytes(),
    };
    Ok((data, applied))
}

/// Applies an overlay `Edit` intent to `existing` exactly as the `edit` tool would (the
/// merge replays intents with it); the error says why it does
/// not apply (no match, several matches, encoding).
pub fn replay_edit(
    existing: &[u8],
    shown: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> std::result::Result<Vec<u8>, String> {
    if old.is_empty() {
        return Err("old must not be empty".into());
    }
    edited(existing, shown, old, new, replace_all)
        .map(|(data, _)| data)
        .map_err(|err| match err {
            Error::Tool(text) => text,
            other => other.to_string(),
        })
}

fn failed(content: String) -> ToolOutput {
    ToolOutput {
        content,
        failed: true,
        ..Default::default()
    }
}

/// `Error`'s Display implementation is for the UI, not the next model request.
pub(crate) fn model_error(err: &Error) -> String {
    match err {
        Error::InputClosed => "Input closed".into(),
        Error::Cancelled => "Cancelled".into(),
        Error::Limit(detail) => format!("Limit reached: {detail}"),
        Error::Stopped(stopped) => match stopped.stop {
            crate::engine::agent::Stop::Limit(_) => "Model call limit reached".into(),
            crate::engine::agent::Stop::Stalled(_) => "Stopped for lack of progress".into(),
        },
        Error::Verification { .. } => "Automatic verification failed".into(),
        Error::Approval(detail) => format!("Approval required: {detail}"),
        Error::Denied(detail) => format!("Denied: {detail}"),
        Error::Unattended(detail) => format!("No terminal for approval: {detail}"),
        Error::Provider(_) if crate::model::provider::refused(err) => {
            "The model refused the request (stop_reason=refusal)".into()
        }
        Error::Provider(detail) => format!("Model service: {detail}"),
        Error::ConsumerClosed => "Event receiver disconnected".into(),
        Error::Workspace(detail) => format!("Workspace: {detail}"),
        Error::Uncertain(detail) => format!("Uncertain side effects: {detail}"),
        Error::Tool(detail) | Error::Session(detail) => detail.clone(),
        Error::Io(_) | Error::Json(_) => err.to_string(),
    }
}

impl LocalTools {
    pub fn new(root: PathBuf, authorizer: Arc<dyn Authorizer>) -> Result<Self> {
        let root = root.canonicalize()?;
        if !root.is_dir() {
            return Err(Error::Tool("workspace is not a directory".into()));
        }
        Ok(Self {
            root,
            authorizer,
            user_input: None,
            workspace: None,
            progress: None,
            files: Arc::new(FileTracker::default()),
            shell: Shell::current().clone(),
            ripgrep: true,
            jobs: Arc::new(jobs::Jobs::new(None)),
            view: view::FileView::Disk,
        })
    }

    /// The tools of an overlay sub-task: `read`, `glob`, `grep`
    /// and `repo_map` see `stack` (its layers above the main workspace), `write` and `edit`
    /// go only into its top layer and record intents there. Nothing reaches the disk or a
    /// checkpoint: the workspace is dropped, `stack.changed_paths()` lists the writes.
    /// Boundaries, protected paths, ignore rules and approvals stay as they are; `shell`
    /// runs read-only commands only, in the main workspace, and background commands
    /// (`run_in_background`, `shell_task`) are off. The read tracker and the job registry
    /// are new, so the sub-task shares neither with the tools it was made from.
    /// `stack.root()` must be this workspace.
    pub fn with_overlay(mut self, stack: Arc<OverlayStack>) -> Result<Self> {
        if !view::same_root(stack.root(), &self.root) {
            return Err(Error::Tool(
                "the overlay belongs to another workspace".into(),
            ));
        }
        self.workspace = None;
        self.files = Arc::new(FileTracker::default());
        self.jobs = Arc::new(jobs::Jobs::new(Some(self.jobs.dir())));
        self.view = view::FileView::Overlay(stack);
        Ok(self)
    }

    /// The overlay stack these tools write into, if they belong to an overlay sub-task.
    pub fn overlay(&self) -> Option<&Arc<OverlayStack>> {
        self.view.overlay()
    }

    /// Output files of background shell commands go under `dir` (`<data dir>/tool-outputs/shell`).
    pub fn with_job_dir(mut self, dir: PathBuf) -> Self {
        self.jobs = Arc::new(jobs::Jobs::new(Some(dir)));
        self
    }

    /// Another registry for background shell commands (tests use shorter limits).
    pub fn with_jobs(mut self, jobs: Arc<jobs::Jobs>) -> Self {
        self.jobs = jobs;
        self
    }

    /// The background shell commands of these tools.
    pub fn background_jobs(&self) -> Arc<jobs::Jobs> {
        self.jobs.clone()
    }

    /// Shell output is forwarded here line by line while the command runs.
    pub fn with_progress(mut self, progress: Arc<Progress>) -> Self {
        self.progress = Some(progress);
        self
    }

    pub fn with_user_input(mut self, input: Option<Arc<dyn UserInput>>) -> Self {
        self.user_input = input;
        self
    }

    pub fn with_workspace(mut self, workspace: Arc<Workspace>) -> Self {
        self.workspace = Some(workspace);
        self
    }

    /// The interpreter of the `shell` tool; defaults to `Shell::current()`.
    pub fn with_shell(mut self, shell: Shell) -> Self {
        self.shell = shell;
        self
    }

    /// `false` keeps grep on the built-in search even when ripgrep is installed.
    pub fn with_ripgrep(mut self, enabled: bool) -> Self {
        self.ripgrep = enabled;
        self
    }

    /// Same workspace and read tracker under another authorizer, without questions,
    /// checkpoint or live output (read-only sub-agents).
    pub fn restricted(&self, authorizer: Arc<dyn Authorizer>) -> Self {
        Self {
            authorizer,
            user_input: None,
            workspace: None,
            progress: None,
            jobs: Arc::new(jobs::Jobs::new(Some(self.jobs.dir()))),
            ..self.clone()
        }
    }

    pub fn shell(&self) -> &Shell {
        &self.shell
    }

    pub fn file_tracker(&self) -> Arc<FileTracker> {
        self.files.clone()
    }

    /// Canonical path inside the workspace. With `new`, missing parent directories are
    /// allowed; the deepest existing ancestor must still lie inside the workspace.
    /// In an overlay, a file only its layers hold resolves like a new one.
    fn resolve(&self, path: &Path, new: bool) -> Result<PathBuf> {
        match self.resolve_on_disk(path, new) {
            Err(Error::Io(err))
                if !new
                    && err.kind() == std::io::ErrorKind::NotFound
                    && self.overlay().is_some() =>
            {
                match self.resolve_on_disk(path, true) {
                    Ok(resolved) if self.view.stat(&resolved).is_ok() => Ok(resolved),
                    _ => Err(Error::Io(err)),
                }
            }
            resolved => resolved,
        }
    }

    /// A network (UNC) or device path that does not lie in the workspace: touching it
    /// contacts another machine before any approval.
    fn remote_outside(&self, input: &Path) -> bool {
        remote_outside(&self.root, input)
    }

    fn resolve_on_disk(&self, path: &Path, new: bool) -> Result<PathBuf> {
        if path.as_os_str().is_empty()
            || path.components().any(|c| matches!(c, Component::ParentDir))
        {
            return Err(Error::Tool(
                "empty paths and parent traversal are not allowed".into(),
            ));
        }
        if self.remote_outside(path) {
            return Err(Error::Tool(REMOTE_PATH_REFUSED.into()));
        }
        #[cfg(windows)]
        if path
            .components()
            .any(|c| matches!(c, Component::Normal(name) if name.to_string_lossy().contains(':')))
        {
            return Err(Error::Tool(
                "Windows alternate data streams are not allowed".into(),
            ));
        }
        let candidate = self.root.join(path);
        let resolved = if new && !candidate.exists() {
            let mut missing = Vec::new();
            let mut existing = candidate.as_path();
            while !existing.exists() {
                missing.push(
                    existing
                        .file_name()
                        .ok_or_else(|| Error::Tool("missing filename".into()))?
                        .to_owned(),
                );
                existing = existing
                    .parent()
                    .ok_or_else(|| Error::Tool("missing parent".into()))?;
            }
            let mut resolved = existing.canonicalize()?;
            if !resolved.is_dir() {
                return Err(Error::Tool(format!(
                    "{} is not a directory",
                    search::display(&self.root, &resolved)
                )));
            }
            for name in missing.iter().rev() {
                resolved.push(name);
            }
            resolved
        } else {
            candidate.canonicalize()?
        };
        if !resolved.starts_with(&self.root) {
            return Err(Error::Tool(
                "path is outside the workspace (including link targets)".into(),
            ));
        }
        if crate::safety::protected::is_protected_in(&self.root, &resolved) {
            return Err(Error::Tool(
                "path is inside cove's own data directory (configuration, keys, sessions); tools cannot access it".into(),
            ));
        }
        let relative = resolved
            .strip_prefix(&self.root)
            .map_err(|_| Error::Tool("invalid root".into()))?;
        if relative
            .components()
            .any(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case(".git"))
        {
            return Err(Error::Tool(
                "direct access to Git metadata is not allowed".into(),
            ));
        }
        Ok(resolved)
    }

    /// Translates Git Bash `/c/foo/bar` paths on Windows when the POSIX form does not exist.
    fn normalize_msys_path(path: &Path) -> Option<PathBuf> {
        #[cfg(windows)]
        {
            let text = path.to_str()?;
            let bytes = text.as_bytes();
            if bytes.len() >= 2
                && bytes[0] == b'/'
                && bytes[1].is_ascii_alphabetic()
                && (bytes.len() == 2 || bytes[2] == b'/')
                && !path.exists()
            {
                let drive = (bytes[1] as char).to_ascii_uppercase();
                let rest = text.get(3..).unwrap_or_default().replace('/', "\\");
                return Some(PathBuf::from(format!("{drive}:\\{rest}")));
            }
            None
        }
        #[cfg(not(windows))]
        {
            let _ = path;
            None
        }
    }

    fn canonicalize_allowing_missing(candidate: &Path) -> Result<PathBuf> {
        let mut missing = Vec::new();
        let mut existing = candidate;
        while !existing.exists() {
            let Some(name) = existing.file_name() else {
                break;
            };
            missing.push(name.to_owned());
            let Some(parent) = existing.parent() else {
                break;
            };
            existing = parent;
        }
        let mut resolved = existing.canonicalize()?;
        for name in missing.iter().rev() {
            resolved.push(name);
        }
        Ok(resolved)
    }

    /// Resolves a read/search path (`allow_missing` lets pre-auth resolve a nonexistent
    /// target via its deepest existing ancestor before asking permission).
    /// Returns `(canonical_path, outside_workspace)`.
    fn resolve_read(&self, path: &Path, allow_missing: bool) -> Result<(PathBuf, bool)> {
        if self.overlay().is_some() {
            return self
                .resolve(path, allow_missing)
                .map(|resolved| (resolved, false));
        }
        if path.as_os_str().is_empty() {
            return Err(Error::Tool(
                "empty paths and parent traversal are not allowed".into(),
            ));
        }
        #[cfg(windows)]
        if path
            .components()
            .any(|c| matches!(c, Component::Normal(name) if name.to_string_lossy().contains(':')))
        {
            return Err(Error::Tool(
                "Windows alternate data streams are not allowed".into(),
            ));
        }
        let input = Self::normalize_msys_path(path).unwrap_or_else(|| path.to_path_buf());
        if !input.is_absolute() && matches!(input.components().next(), Some(Component::Prefix(_))) {
            return Err(Error::Tool(
                "drive-relative paths are not allowed; use an absolute or workspace-relative path"
                    .into(),
            ));
        }
        // Resolving `\\server\share\…` contacts the server (and may hand it Windows
        // credentials) before anyone approved reading there.
        if self.remote_outside(&input) {
            return Err(Error::Tool(REMOTE_PATH_REFUSED.into()));
        }
        let mut candidate = if input.is_absolute() {
            PathBuf::new()
        } else {
            self.root.clone()
        };
        for comp in input.components() {
            match comp {
                Component::Prefix(prefix) => candidate = PathBuf::from(prefix.as_os_str()),
                Component::RootDir => candidate.push(Component::RootDir.as_os_str()),
                Component::CurDir => {}
                Component::ParentDir => {
                    candidate = match candidate.canonicalize() {
                        Ok(real) => real,
                        Err(_) if allow_missing => Self::canonicalize_allowing_missing(&candidate)?,
                        Err(err) => return Err(err.into()),
                    };
                    candidate.pop();
                }
                Component::Normal(name) => candidate.push(name),
            }
        }
        let resolved = match candidate.canonicalize() {
            Ok(real) => real,
            Err(_) if allow_missing => Self::canonicalize_allowing_missing(&candidate)?,
            Err(err) => return Err(err.into()),
        };
        let job_scope = self.jobs.scope_name();
        let readable_spill =
            crate::safety::protected::is_readable_tool_output_for(&resolved, Some(&job_scope))
                && !resolved.is_dir();
        if crate::safety::protected::is_protected_in(&self.root, &resolved) && !readable_spill {
            return Err(Error::Tool(
                "path is inside cove's own data directory (configuration, keys, sessions); tools cannot access it".into(),
            ));
        }
        let check_part = if let Ok(relative) = resolved.strip_prefix(&self.root) {
            relative
        } else {
            resolved.as_path()
        };
        if check_part
            .components()
            .any(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case(".git"))
        {
            return Err(Error::Tool(
                "direct access to Git metadata is not allowed".into(),
            ));
        }
        let outside = !resolved.starts_with(&self.root) && !readable_spill;
        Ok((resolved, outside))
    }

    /// Resolves a candidate file yielded while walking an already-authorized search `base`.
    fn resolve_within(&self, base: &Path, path: &Path) -> Result<PathBuf> {
        let job_scope = self.jobs.scope_name();
        let base_is_spill =
            crate::safety::protected::is_readable_tool_output_for(base, Some(&job_scope))
                && !base.is_dir();
        let resolved = if (self.overlay().is_some() || base.starts_with(&self.root))
            && !base_is_spill
        {
            self.resolve(path, false)?
        } else {
            let candidate = if path.is_absolute() {
                path.to_path_buf()
            } else {
                base.join(path)
            };
            let resolved = candidate.canonicalize()?;
            if !resolved.starts_with(base) {
                return Err(Error::Tool("entry escaped search directory".into()));
            }
            let readable_spill =
                crate::safety::protected::is_readable_tool_output_for(&resolved, Some(&job_scope))
                    && !resolved.is_dir();
            if crate::safety::protected::is_protected_in(base, &resolved) && !readable_spill {
                return Err(Error::Tool("protected path".into()));
            }
            if let Ok(relative) = resolved.strip_prefix(base)
                && relative
                    .components()
                    .any(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case(".git"))
            {
                return Err(Error::Tool("git metadata".into()));
            }
            resolved
        };
        let readable_spill =
            crate::safety::protected::is_readable_tool_output_for(&resolved, Some(&job_scope))
                && !resolved.is_dir();
        let check_effect = if resolved.starts_with(&self.root) || readable_spill {
            Effect::ReadPath(resolved.clone())
        } else {
            Effect::ReadOutside(resolved.clone())
        };
        let base_effect = if base.starts_with(&self.root) {
            Effect::ReadPath(base.to_path_buf())
        } else {
            Effect::ReadOutside(base.to_path_buf())
        };
        let base_already_authorized_exact_or_asked =
            resolved == base || self.authorizer.blocks_walk_entry(&base_effect);
        let blocked = if base_already_authorized_exact_or_asked {
            self.authorizer.is_denied(&check_effect)
        } else {
            self.authorizer.blocks_walk_entry(&check_effect)
        };
        if blocked {
            return Err(Error::Tool("denied by policy rule".into()));
        }
        Ok(resolved)
    }

    fn shown(&self, path: &Path) -> String {
        search::display(&self.root, path)
    }

    /// Current bytes of a file a tool is about to change, bounded by the snapshot limit.
    fn read_bounded(&self, path: &Path) -> Result<Vec<u8>> {
        let len = match self.view.stat(path)? {
            Kind::File(len) => len,
            // As reading a directory fails on disk.
            Kind::Dir => return Ok(self.view.read(path)?),
        };
        if len > FILE_LIMIT {
            return Err(Error::Tool(format!(
                "{} exceeds 1 MiB; file tools change files up to 1 MiB",
                self.shown(path)
            )));
        }
        Ok(self.view.read(path)?)
    }

    /// Replaces `path` when it still holds `expected`: on disk through the checkpoint, or
    /// in the overlay's top layer, where `edit` becomes the recorded intent.
    fn replace(
        &self,
        path: &Path,
        expected: Option<&[u8]>,
        data: &[u8],
        edit: Option<EditSpec>,
        allow_reread: bool,
    ) -> Result<()> {
        if let Some(stack) = self.overlay() {
            let relative = path
                .strip_prefix(stack.root())
                .map_err(|_| Error::Tool("path is outside the workspace".into()))?;
            return stack.write(relative, expected, data, edit);
        }
        if let Some(workspace) = &self.workspace {
            workspace.replace_checked(path, expected, data, allow_reread)
        } else {
            replace_file_bytes(path, expected, Some(data))
        }
    }

    fn files(&self) -> ignore::Walk {
        let mut walk = ignore::WalkBuilder::new(&self.root);
        walk.hidden(false).follow_links(false).require_git(false);
        let root = self.root.clone();
        walk.filter_entry(move |entry| {
            entry.file_name() != ".git"
                && !crate::safety::protected::is_protected_in(&root, entry.path())
        });
        walk.build()
    }

    fn list_directory(&self, path: &Path) -> Result<String> {
        let mut entries: Vec<String> = self
            .view
            .list(path)?
            .into_iter()
            .filter(|(name, _)| !name.eq_ignore_ascii_case(".git"))
            .map(|(name, dir)| if dir { format!("{name}/") } else { name })
            .collect();
        entries.sort();
        let total = entries.len();
        let mut out = format!("Directory: {}/ ({total} entries)\n\n", self.shown(path));
        if total == 0 {
            out.push_str("(empty)");
        }
        out.push_str(&entries[..total.min(DIRECTORY_LIMIT)].join("\n"));
        if total > DIRECTORY_LIMIT {
            out.push_str(&format!(
                "\n... and {} more (use glob to narrow)",
                total - DIRECTORY_LIMIT
            ));
        }
        Ok(out)
    }

    fn read(&self, args: ReadArgs) -> Result<String> {
        if args.offset == Some(0) || args.limit == Some(0) {
            return Err(Error::Tool("offset and limit must be >= 1".into()));
        }
        let (path, _) = self.resolve_read(&args.path, false)?;
        let shown = self.shown(&path);
        let len = match self.view.stat(&path)? {
            Kind::Dir => return self.list_directory(&path),
            Kind::File(len) => len,
        };
        if path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                IMAGE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
            })
        {
            // Real images were returned before this point (`images::read_output`).
            return Err(Error::Tool(format!(
                "{shown} has an image extension but is not a readable PNG/JPEG/GIF/WebP within the size limits"
            )));
        }
        if len > READ_LIMIT {
            return Err(Error::Tool(format!(
                "{shown} exceeds 32 MiB; search it with grep or inspect parts with the shell"
            )));
        }
        let bytes = self.view.read(&path)?;
        let mut note = None;
        let content = match text::sniff(&bytes) {
            TextKind::Binary => {
                return Err(Error::Tool(format!(
                    "{shown} is a binary file; read only shows text. Use the shell (file, xxd, or the format's own tool) to inspect it."
                )));
            }
            TextKind::Utf16 => {
                // Recorded, so converting it with write afterwards is not refused as unread.
                self.files.record(&path, &bytes);
                return Err(Error::Tool(text::utf16_advice(&shown)));
            }
            TextKind::Utf8 => String::from_utf8_lossy(&bytes).into_owned(),
            TextKind::Legacy => match text::decode_gbk(&bytes) {
                Some((decoded, legacy)) => {
                    note = Some(format!(
                        "[note: file is {0}-encoded; shown decoded here, and edit/write keep it in {0}]",
                        legacy.name()
                    ));
                    decoded
                }
                None => {
                    note = Some("[note: file is not valid UTF-8, and not GBK either (probably another ANSI code page); non-ASCII text below is garbled, and edit/write will refuse this file]".into());
                    String::from_utf8_lossy(&bytes).into_owned()
                }
            },
        };
        self.files.record(&path, &bytes);
        let content = content.strip_prefix(text::UTF8_BOM).unwrap_or(&content);
        let total = content.lines().count();
        let offset = args.offset.unwrap_or(1);
        let limit = args.limit.unwrap_or(READ_WINDOW);
        // Lines are shown without `\r`; say so when the file has them, so shell edits
        // (sed, echo, cat <<EOF write LF) do not mix endings unknowingly.
        let endings =
            line_endings::describe(content).map_or(String::new(), |note| format!("; {note}"));
        let mut out = format!("File: {shown} ({total} lines total{endings})\n");
        if let Some(note) = note {
            out.push_str(&note);
            out.push('\n');
        }
        out.push('\n');
        let mut last = offset - 1;
        for (index, line) in content.lines().enumerate().skip(offset - 1).take(limit) {
            let row = format!(
                "{}: {}\n",
                index + 1,
                crate::text::clip_counted(line, READ_LINE_CHARS)
            );
            if out.len() + row.len() > READ_OUTPUT && last >= offset {
                break;
            }
            out.push_str(&row);
            last = index + 1;
        }
        if last < offset {
            out.push_str("(no lines in range)\n");
        } else if last < total {
            out.push_str(&format!(
                "... [showing lines {offset}-{last} of {total}]\n[next: offset={}]",
                last + 1
            ));
        }
        if (last >= offset || total == 0)
            && let Some(workspace) = &self.workspace
        {
            workspace.record_read(&path, &bytes);
        }
        Ok(out.trim_end().to_owned())
    }

    fn write(&self, args: WriteArgs) -> Result<String> {
        let path = self.resolve(&args.path, true)?;
        let shown = self.shown(&path);
        // An overlay holds new directories implicitly; nothing is created on disk.
        if let Some(parent) = path.parent()
            && self.overlay().is_none()
            && !parent.exists()
        {
            if let Some(workspace) = &self.workspace {
                workspace.create_dirs(parent)?;
            } else {
                std::fs::create_dir_all(parent)?;
                let canonical = parent.canonicalize()?;
                if !canonical.starts_with(&self.root)
                    || crate::safety::protected::is_protected_in(&self.root, &canonical)
                {
                    return Err(Error::Tool("parent directory left the workspace".into()));
                }
            }
        }
        let lines = args.content.lines().count();
        // read_bounded checks the 1 MiB limit before reading; a plain read first would
        // allocate an oversize file in full, then read it again.
        let existing = match self.read_bounded(&path) {
            Ok(bytes) => Some(bytes),
            Err(Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };
        let Some(existing) = existing else {
            let content = line_endings::for_new_file(&self.root, &path, &args.content);
            let data = content.as_bytes();
            self.replace(&path, None, data, None, false)?;
            self.files.record(&path, data);
            return Ok(format!(
                "Created {shown} ({} bytes, {lines} lines)",
                data.len()
            ));
        };
        self.files
            .check(&path, &shown, &existing)
            .map_err(Error::Tool)?;
        let decoded = text::decode_editable(&existing, &shown).map_err(Error::Tool)?;
        let content = text::match_existing(&args.content, &decoded.text);
        let data = match decoded.legacy {
            Some(legacy) => legacy.encode(&content).map_err(|err| {
                Error::Tool(format!(
                    "{shown} is {0}-encoded, and {err} in content. The file was left unchanged; use characters {0} has, or convert the file to UTF-8 first.",
                    legacy.name()
                ))
            })?,
            None => content.into_bytes(),
        };
        self.replace(&path, Some(&existing), &data, None, true)?;
        self.files.record(&path, &data);
        Ok(format!(
            "Overwrote {shown} ({} bytes, {lines} lines{})",
            data.len(),
            decoded
                .legacy
                .map_or(String::new(), |legacy| format!(", kept {}", legacy.name()))
        ))
    }

    fn edit(&self, args: EditArgs) -> Result<String> {
        if args.old.is_empty() {
            return Err(Error::Tool("old must not be empty".into()));
        }
        let path = self.resolve(&args.path, false)?;
        let shown = self.shown(&path);
        let existing = self.read_bounded(&path)?;
        let (data, applied) = edited(&existing, &shown, &args.old, &args.new, args.replace_all)?;
        let edit = EditSpec {
            old: args.old,
            new: args.new,
            replace_all: args.replace_all,
        };
        self.replace(
            &path,
            Some(&existing),
            &data,
            Some(edit),
            applied.note.is_empty(),
        )?;
        self.files.record(&path, &data);
        let mut out = format!(
            "Edited {shown}: {} replacement(s){}",
            applied.replacements, applied.note
        );
        let snippets = edit::snippets(&applied.result, &applied.spots, applied.inserted_len);
        if applied.note.is_empty() && snippets.len() > SHORT_SNIPPET {
            // An exact replacement wrote what the model just sent: where it landed is enough.
            out.push_str(&format!(
                " at {}",
                edit::regions(&applied.result, &applied.spots, applied.inserted_len)
            ));
            if applied.replacements > applied.spots.len() {
                out.push_str(&format!(" (first {} listed)", applied.spots.len()));
            }
        } else if !snippets.is_empty() {
            out.push('\n');
            out.push_str(&snippets);
            if applied.replacements > applied.spots.len() {
                out.push_str(&format!(
                    "\n(first {} of {} replacements shown)",
                    applied.spots.len(),
                    applied.replacements
                ));
            }
        }
        Ok(out)
    }

    fn search_base(&self, path: Option<&Path>, allow_missing: bool) -> Result<(PathBuf, bool)> {
        match path {
            Some(path) if !path.as_os_str().is_empty() && path != Path::new(".") => {
                self.resolve_read(path, allow_missing)
            }
            _ => Ok((self.root.clone(), false)),
        }
    }

    fn grep_options(args: &GrepArgs) -> search::GrepOptions {
        search::GrepOptions {
            pattern: args.pattern.clone(),
            include: args
                .include
                .clone()
                .filter(|include| !include.trim().is_empty()),
            ignore_case: args.ignore_case,
            context: args.context.unwrap_or(0).min(search::GREP_MAX_CONTEXT),
            files_only: args.files_only,
            include_ignored: args.include_ignored,
        }
    }

    fn local(&self, call: Call, cancel: &CancellationToken) -> Result<String> {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        match call {
            Call::Read(args) => self.read(args),
            Call::Write(args) => self.write(args),
            Call::Edit(args) => self.edit(args),
            Call::Glob(args) => {
                let (base, _) = self.search_base(args.path.as_deref(), false)?;
                if !matches!(self.view.stat(&base), Ok(Kind::Dir)) {
                    return Err(Error::Tool("glob path must be a directory".into()));
                }
                let shadow = if base.starts_with(&self.root) {
                    self.view.shadow()
                } else {
                    None
                };
                search::glob(
                    &self.root,
                    &base,
                    &args.pattern,
                    args.include_ignored,
                    shadow.as_ref(),
                    cancel,
                    &|path| self.resolve_within(&base, path).ok(),
                )
            }
            Call::Grep(args) => {
                let (base, _) = self.search_base(args.path.as_deref(), false)?;
                let options = Self::grep_options(&args);
                let shadow = if base.starts_with(&self.root) {
                    self.view.shadow()
                } else {
                    None
                };
                let found = search::builtin_grep(
                    &self.root,
                    &base,
                    &options,
                    shadow.as_ref(),
                    cancel,
                    &|path| self.resolve_within(&base, path).ok(),
                )?;
                Ok(search::grep_result(
                    found, false, &options, &self.root, &base,
                ))
            }
            Call::Todo(args) => todo::execute(args),
            Call::RepoMap(args) => {
                let prefix = match &args.path {
                    Some(path) if !path.as_os_str().is_empty() && path != Path::new(".") => {
                        let resolved = self.resolve(path, false)?;
                        if !matches!(self.view.stat(&resolved), Ok(Kind::Dir)) {
                            return Err(Error::Tool("path must be a directory".into()));
                        }
                        resolved
                    }
                    _ => self.root.clone(),
                };
                let shadow = self.view.shadow();
                let mut files = Vec::new();
                // An overlay's files are mapped from their layered content, and come first:
                // past the scan's file limit they are what the sub-task is working on.
                let mut contents = std::collections::HashMap::new();
                let prefix_key = crate::paths::key(&prefix);
                for (path, bytes) in shadow.iter().flat_map(|shadow| &shadow.files) {
                    if !search::under(&prefix_key, path) || search::ignored(&self.root, path) {
                        continue;
                    }
                    let Ok(full) = self.resolve_within(&prefix, path) else {
                        continue;
                    };
                    if let Ok(relative) = full.strip_prefix(&self.root) {
                        contents.insert(relative.to_path_buf(), bytes.clone());
                        files.push((relative.to_path_buf(), full.clone()));
                    }
                }
                for entry in self.files() {
                    if cancel.is_cancelled() {
                        return Err(Error::Cancelled);
                    }
                    let Ok(entry) = entry else { continue };
                    if !entry.file_type().is_some_and(|kind| kind.is_file())
                        || shadow
                            .as_ref()
                            .is_some_and(|shadow| shadow.hides(&self.root, entry.path()))
                    {
                        continue;
                    }
                    let Ok(full) = self.resolve_within(&prefix, entry.path()) else {
                        continue;
                    };
                    if !full.starts_with(&prefix) {
                        continue;
                    }
                    if let Ok(relative) = full.strip_prefix(&self.root) {
                        files.push((relative.to_path_buf(), full.clone()));
                    }
                    if files.len() >= 20_000 {
                        break;
                    }
                }
                let terms: Vec<String> = args
                    .query
                    .split(|c: char| c.is_whitespace() || c == ',' || c == '|')
                    .map(str::to_owned)
                    .collect();
                let map =
                    repomap::query_with(files.into_iter(), &contents, &terms, 12 * 1024, cancel)?;
                Ok(if map.is_empty() {
                    format!(
                        "No files match (only {} source files are mapped); try other terms, grep or glob.",
                        repomap::LANGUAGES
                    )
                } else {
                    map
                })
            }
            Call::Shell(_) | Call::ShellTask(_) | Call::Ask(_) | Call::Question(_) => {
                unreachable!()
            }
        }
    }

    async fn ask(&self, call: Call, cancel: CancellationToken) -> Result<ToolOutput> {
        let Some(input) = &self.user_input else {
            return Err(Error::Approval(crate::tr!("engine.no_terminal").into()));
        };
        match call {
            Call::Ask(args) => {
                if args.question.trim().is_empty() || args.question.len() > 4096 {
                    return Ok(failed("question must be nonempty and <= 4096 bytes".into()));
                }
                let content = input
                    .ask_or_fallback(
                        crate::domain::Prompt::line(format!("{}\n> ", args.question)),
                        crate::tr!("engine.unanswered_fallback").into(),
                        cancel,
                    )
                    .await?
                    .unwrap_or_else(unanswered_question);
                Ok(ToolOutput {
                    content,
                    failed: false,
                    ..Default::default()
                })
            }
            Call::Question(args) => {
                if let Err(err) = args.validate() {
                    return Ok(failed(model_error(&err)));
                }
                let mut answers = Vec::new();
                // The first question answered in the user's own words: later ones may no
                // longer apply, so the user may skip them; the user decides, not the tool.
                let mut own_words = None;
                for index in 0..args.len() {
                    if cancel.is_cancelled() {
                        return Err(Error::Cancelled);
                    }
                    let prefix = own_words.is_some().then_some(crate::tr!("engine.previous"));
                    let prompt = args.structured_prompt(index, prefix);
                    let Some(raw) = input
                        .ask_or_fallback(
                            prompt,
                            crate::tr!("engine.unanswered_fallback").into(),
                            cancel.clone(),
                        )
                        .await?
                    else {
                        // Nobody is there for this question or the ones after it.
                        answers.push(format!("Q{}: {}", index + 1, unanswered_question()));
                        break;
                    };
                    answers.push(args.answer(index, &raw));
                    if own_words.is_none() && args.own_words(index, &raw) && index + 1 < args.len()
                    {
                        own_words = Some(index + 1);
                    }
                }
                if let Some(number) = own_words {
                    answers.push(format!(
                        "The user answered Q{number} in their own words; read the later answers in its light, and treat (no answer) as skipped."
                    ));
                }
                Ok(ToolOutput {
                    content: answers.join("\n\n"),
                    failed: false,
                    ..Default::default()
                })
            }
            _ => unreachable!(),
        }
    }

    /// Lines stripped from shell results for the model (the terminal still shows
    /// everything live): git's per-file CRLF warnings, repeated on every git command,
    /// and cargo's progress boilerplate.
    fn quiet(text: &str) -> String {
        const CARGO_PROGRESS: &[&str] = &[
            "Compiling ",
            "Finished ",
            "Downloading ",
            "Downloaded ",
            "Updating ",
            "Locking ",
        ];
        text.lines()
            .filter(|line| {
                let trimmed = line.trim_start();
                !trimmed.starts_with("warning: in the working copy of '")
                    && !trimmed.starts_with("warning: LF will be replaced by CRLF")
                    && !trimmed.starts_with("warning: CRLF will be replaced by LF")
                    && !CARGO_PROGRESS.iter().any(|verb| trimmed.starts_with(verb))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    async fn run_shell(&self, args: ShellArgs, cancel: CancellationToken) -> Result<ToolOutput> {
        let seconds = match (args.timeout_seconds, args.timeout) {
            (Some(seconds), _) => seconds,
            (None, Some(millis)) => millis.div_ceil(1000),
            (None, None) => SHELL_TIMEOUT,
        };
        if args.command.trim().is_empty()
            || args.command.len() > 64 * 1024
            || !(1..=SHELL_MAX_TIMEOUT).contains(&seconds)
        {
            return Ok(failed(format!(
                "shell requires a nonempty command <= 64 KiB and timeout 1..{SHELL_MAX_TIMEOUT} seconds"
            )));
        }
        if let Some(workspace) = &self.workspace {
            workspace.note_shell()?;
        }
        // Routed like the permission check judged it, unless a shell was set explicitly.
        let shell = if self.shell == *Shell::current() {
            Shell::route(&args.command)
        } else {
            &self.shell
        };
        // Every command runs while it keeps working (output, CPU or I/O); `seconds` is
        // how long this call waits before it goes on in the background.
        let (kind, wait) = if args.run_in_background {
            (jobs::Kind::Detached, jobs::DETACHED_WAIT)
        } else {
            (jobs::Kind::Moved, Duration::from_secs(seconds))
        };
        let (id, ran) = self
            .shell_job(shell, &args.command, kind, wait, &cancel)
            .await?;
        let mut output = match ran {
            jobs::Foreground::Done(output) => output,
            jobs::Foreground::Moved => {
                return Ok(self.backgrounded(id, kind, wait, &args.command, "").await);
            }
        };
        let mut note = String::new();
        if args.run_in_background {
            note.push_str(&format!(
                "[note: the command ended within {}s, so it is not running in the background]\n",
                wait.as_secs()
            ));
        }
        if (output.code != Some(0) && !output.timed_out && output.stalled.is_none())
            && let Some(mismatch) = dialect_mismatch(shell, &output)
        {
            match retry_shell(shell, &args.command, mismatch) {
                Some(other) => {
                    let retried = format!(
                        "[note: {} could not run this ({mismatch}); it was run read-only in {} instead. Write {} syntax next time.]\n",
                        shell.dialect(),
                        other.dialect(),
                        other.dialect()
                    );
                    let (id, ran) = self
                        .shell_job(other, &args.command, kind, wait, &cancel)
                        .await?;
                    output = match ran {
                        jobs::Foreground::Done(output) => output,
                        jobs::Foreground::Moved => {
                            return Ok(self
                                .backgrounded(id, kind, wait, &args.command, &retried)
                                .await);
                        }
                    };
                    note.push_str(&retried);
                }
                None => {
                    note.push_str(&format!(
                        "[hint: {} could not run this ({mismatch}). The shell tool runs {}; rewrite the command in that syntax.]\n",
                        shell.dialect(),
                        shell.describe()
                    ));
                }
            }
        }
        if let Some(reason) = &output.stalled {
            note.push_str(&format!(
                "[stalled: stopped for lack of any activity] {reason}\n"
            ));
        }
        Ok(ToolOutput {
            failed: output.code != Some(0) || output.timed_out || output.stalled.is_some(),
            content: format!(
                "{note}exit_code={:?} timed_out={} truncated={} encoding_warning={}\nstdout:\n{}\nstderr:\n{}",
                output.code,
                output.timed_out,
                output.truncated,
                output.encoding_warning,
                Self::quiet(&output.stdout),
                Self::quiet(&output.stderr)
            ),
            meta: Some(ToolResultMeta::Shell {
                exit_code: output.code,
                timed_out: output.timed_out,
                stalled: output.stalled.is_some(),
                background_id: None,
            }),
            ..Default::default()
        })
    }

    /// Starts `command` in the job registry and waits for it in the foreground.
    async fn shell_job(
        &self,
        shell: &Shell,
        command: &str,
        kind: jobs::Kind,
        wait: Duration,
        cancel: &CancellationToken,
    ) -> Result<(u32, jobs::Foreground)> {
        let id = self.jobs.start(
            shell.clone(),
            self.root.clone(),
            command.to_owned(),
            kind,
            // A longer wait than the idle limit says the command may stay quiet that long.
            (kind == jobs::Kind::Moved).then_some(wait),
            self.progress.clone(),
            self.workspace.clone(),
        );
        let ran = self
            .jobs
            .wait_foreground(id, wait, kind == jobs::Kind::Detached, cancel)
            .await?;
        Ok((id, ran))
    }

    /// The result of a call whose command runs on in the background: what it printed
    /// so far, and how its result reaches the model.
    async fn backgrounded(
        &self,
        id: u32,
        kind: jobs::Kind,
        wait: Duration,
        command: &str,
        note: &str,
    ) -> ToolOutput {
        let (stdout, stderr, truncated, file) = self.jobs.snapshot(id).unwrap_or_default();
        let (total, idle) = self.jobs.limits();
        let idle = idle.max(wait);
        let (head, user) = match kind {
            jobs::Kind::Moved => (
                format!(
                    "[background #{id}] Still running after {}s, so it was moved to the background (not stopped). Full output: {file}\n\
                     It runs on until it exits, shows no activity for {}s, or reaches {}s in total; its result is delivered to you automatically when it ends. \
                     Do not poll or sleep: continue with other work, or end your reply and the task waits for it. Check or stop it with shell_task (id {id}).",
                    wait.as_secs(),
                    idle.as_secs(),
                    total.as_secs()
                ),
                crate::trf!("engine.moved", process::clock(wait)),
            ),
            jobs::Kind::Detached => (
                format!(
                    "[background #{id}] Started in the background. Full output: {file}\n\
                     It runs until stopped (shell_task stop, id {id}) or the session ends; it is not waited for when your turn ends, and if it exits on its own its result is delivered to you. Do not poll or sleep."
                ),
                crate::trf!("engine.started_job", crate::text::short(command, 60)),
            ),
        };
        if let Some(progress) = &self.progress {
            progress.notice(user).await;
        }
        ToolOutput {
            content: format!(
                "{head}\n{note}exit_code=None timed_out=false truncated={truncated} encoding_warning=false\nstdout:\n{}\nstderr:\n{}",
                Self::quiet(&stdout),
                Self::quiet(&stderr)
            ),
            failed: false,
            meta: Some(ToolResultMeta::Shell {
                exit_code: None,
                timed_out: false,
                stalled: false,
                background_id: Some(id),
            }),
            ..Default::default()
        }
    }

    async fn shell_task(&self, args: ShellTaskArgs) -> ToolOutput {
        let missing = |id: u32| {
            failed(format!(
                "no background shell command #{id}; shell_task list shows them"
            ))
        };
        let reply = |content: String| ToolOutput {
            content,
            ..Default::default()
        };
        match (args.action.as_str(), args.id()) {
            ("list", _) => reply(self.jobs.list()),
            ("output", Some(id)) => self.jobs.output(id).map_or_else(|| missing(id), reply),
            ("stop", Some(id)) => self.jobs.stop(id).await.map_or_else(|| missing(id), reply),
            ("output" | "stop", None) => failed(format!("shell_task {} needs id", args.action)),
            (action, _) => failed(format!(
                "unknown shell_task action {action}; use output, stop or list"
            )),
        }
    }

    async fn grep(&self, args: GrepArgs, cancel: CancellationToken) -> Result<String> {
        let shadow = self.view.shadow();
        let base_inside_workspace =
            self.search_base(args.path.as_deref(), true)
                .is_ok_and(|(base, _)| {
                    base.starts_with(&self.root)
                        && !crate::safety::protected::is_protected_in(&self.root, &base)
                });
        // Past this many changed paths the exclusions would not fit a command line;
        // external paths use the built-in walker so protected dirs and symlinks are checked per file.
        let rg = search::ripgrep().filter(|_| {
            self.ripgrep
                && !self.authorizer.has_read_deny_rules()
                && base_inside_workspace
                && shadow
                    .as_ref()
                    .is_none_or(|shadow| shadow.hidden.len() <= RG_EXCLUDES)
        });
        let Some(rg) = rg else {
            let tools = self.clone();
            return tokio::task::spawn_blocking(move || tools.local(Call::Grep(args), &cancel))
                .await
                .map_err(|err| Error::Tool(format!("grep task failed: {err}")))?;
        };
        let (base, _) = self.search_base(args.path.as_deref(), false)?;
        let options = Self::grep_options(&args);
        let target = self.shown(&base);
        let shadow = shadow.filter(|_| base.starts_with(&self.root));
        let Some(shadow) = shadow else {
            let found =
                search::ripgrep_search(rg, &self.root, &target, &options, &[], &cancel).await?;
            return Ok(search::grep_result(
                found, true, &options, &self.root, &base,
            ));
        };
        // rg searches the disk without what the layers changed; those are searched here.
        // A base only the layers hold (a new directory) has nothing on disk for rg.
        let mut found = if shadow.hides(&self.root, &base) || !base.exists() {
            search::Found::default()
        } else {
            search::ripgrep_search(rg, &self.root, &target, &options, &shadow.hidden, &cancel)
                .await?
        };
        let printed = !found.lines.is_empty();
        let tools = self.clone();
        let (root, layered_base) = (self.root.clone(), base.clone());
        let layered = tokio::task::spawn_blocking(move || {
            let options = Self::grep_options(&args);
            search::grep_layers(&root, &layered_base, &options, &shadow, printed, &|path| {
                tools.resolve_within(&layered_base, path).ok()
            })
        })
        .await
        .map_err(|err| Error::Tool(format!("grep task failed: {err}")))??;
        found.lines.extend(layered);
        Ok(search::grep_result(
            found, true, &options, &self.root, &base,
        ))
    }
}

impl ToolExecutor for LocalTools {
    fn definitions(&self) -> Vec<ToolDefinition> {
        fn definition(
            name: &str,
            description: &str,
            properties: Value,
            required: &[&str],
        ) -> ToolDefinition {
            ToolDefinition {
                name: name.into(),
                description: description.into(),
                schema: json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
            }
        }
        const IGNORED_PARAM: &str = "also search files .gitignore excludes (node_modules, build output; stops after 20 s); use only when needed";
        let mut definitions = vec![
            definition(
                "read",
                "Read a file (workspace or external path) as numbered lines, or list a directory (subdirectories end with /). \
                 Shows 2000 lines from offset (1-based) unless limit is given; lines over 2000 characters are clipped. \
                 When more remains the result ends with [next: offset=N]. Also reads spilled tool-output files. GBK/GB18030 files are decoded; binary and UTF-16 files are refused.",
                json!({
                    "path":{"type":"string"},
                    "offset":{"type":"integer","minimum":1,"description":"first line, 1-based"},
                    "limit":{"type":"integer","minimum":1,"description":"number of lines"}
                }),
                &["path"],
            ),
            definition(
                "write",
                "Create a file (parent directories are created) or replace a whole file. Replacing an existing file requires having read its current version in this session. \
                 An existing file keeps its line endings (CRLF), UTF-8 BOM and GBK encoding. Prefer edit for partial changes.",
                json!({
                    "path":{"type":"string"},"content":{"type":"string"}
                }),
                &["path", "content"],
            ),
            definition(
                "edit",
                "Replace exact text in an existing file; old must match exactly once unless replace_all=true (a multiple match lists its line numbers). \
                 Write old/new with LF; CRLF files and GBK encoding are kept. If old differs only in whitespace from one unique block, that block is replaced and new is re-indented to the file. \
                 The result shows the changed lines with context.",
                json!({
                    "path":{"type":"string"},"old":{"type":"string"},"new":{"type":"string"},
                    "replace_all":{"type":"boolean"}
                }),
                &["path", "old", "new"],
            ),
            definition(
                "glob",
                "Find workspace files by glob; respects ignore files. A pattern without / matches file names anywhere (*.rs); with / it matches the path relative to path, and ** crosses directories (src/**/*.ts). At most 200 results. \
                 To list what .gitignore excludes (e.g. build output to clean up), run git status --short --ignored or git clean -ndX first.",
                json!({
                    "pattern":{"type":"string"},
                    "path":{"type":"string","description":"directory to search (default: workspace)"},
                    "include_ignored":{"type":"boolean","description":IGNORED_PARAM}
                }),
                &["pattern"],
            ),
            definition(
                "grep",
                "Regex search in workspace files (ripgrep when installed, else built in); respects ignore files. Output lines are path:line:text (context lines use -). At most 100 lines.",
                json!({
                    "pattern":{"type":"string"},
                    "include":{"type":"string","description":"file glob, e.g. *.rs"},
                    "path":{"type":"string","description":"file or directory to search"},
                    "ignore_case":{"type":"boolean"},
                    "context":{"type":"integer","minimum":0,"maximum":10},
                    "files_only":{"type":"boolean","description":"list matching files only"},
                    "include_ignored":{"type":"boolean","description":IGNORED_PARAM}
                }),
                &["pattern"],
            ),
            definition(
                "repo_map",
                &format!(
                    "Repository map: source files with their types, functions and methods (signature and line), most referenced first. \
                     query: space-separated path fragments or identifiers (case-insensitive), plus the files most connected to the matches; \
                     path: only files under this directory; neither: the most referenced files. Capped at 12 KiB. Maps {}.",
                    repomap::LANGUAGES
                ),
                json!({"query":{"type":"string"},"path":{"type":"string"}}),
                &[],
            ),
            definition(
                "shell",
                &format!(
                    "Run a command in {} in the workspace directory; write that shell's syntax. A command plainly written for another installed shell (PowerShell cmdlets, cmd %VAR%) runs in that shell. Non-interactive: no pager, editor or credential prompt, colours off. \
                     Waits up to timeout_seconds (default 120); a command still running then moves to the background, is not stopped, and its result is delivered to you when it ends. \
                     Any command is stopped after 180 s without activity (output, CPU or I/O), or after timeout_seconds when that is longer (give ssh, sleep and other long-silent commands a long timeout_seconds), and at 3600 s in total. \
                     run_in_background: true starts a command that keeps running (dev server, watcher) and returns after a few seconds with its id and first output; it runs until stopped or the session ends. \
                     Long output keeps its head and tail (stdout ~30 KB, stderr ~10 KB). Host access is NOT sandboxed. \
                     Run the project's check command as it is (e.g. `cargo test`, not piped into tail or grep): a passing run is then reused by the end-of-task verification and the pre-commit check instead of running again. \
                     Not for reading, searching or editing files.",
                    self.shell.describe()
                ),
                json!({
                    "command":{"type":"string"},
                    "description":{"type":"string","description":"what the command does, in a few words"},
                    "timeout_seconds":{"type":"integer","minimum":1,"maximum":SHELL_MAX_TIMEOUT},
                    "run_in_background":{"type":"boolean"}
                }),
                &["command"],
            ),
            definition(
                "shell_task",
                "Check or stop shell commands running in the background (moved there at timeout_seconds, or started with run_in_background). \
                 Each one's result is delivered to you automatically when it ends: do not poll, sleep or wait for it. \
                 output: its state and latest output; stop: end it and its child processes; list: all of them.",
                json!({
                    "action":{"enum":["output","stop","list"]},
                    "id":{"type":"integer","minimum":1}
                }),
                &["action"],
            ),
            definition(
                "todo",
                "Replace the task plan for multi-step work. Send the full list each time; at most one item in_progress. Mark items completed only after doing them, cancelled when dropped. \
                 Items get ids todo-1, todo-2, ... unless given; depends lists ids that must finish first. \
                 For a plan you will run with execute_plan: writes lists the only files the item may change (workspace-relative files, directories or globs, optionally file::symbol), \
                 which execute_plan enforces per file; estimate_minutes is your estimate for the item.",
                json!({"todos":{"type":"array","maxItems":50,"items":{"type":"object","properties":{
                    "content":{"type":"string"},
                    "status":{"enum":["pending","in_progress","completed","cancelled"]},
                    "priority":{"enum":["high","medium","low"]},
                    "id":{"type":"string"},
                    "depends":{"type":"array","items":{"type":"string"}},
                    "writes":{"type":"array","maxItems":64,"items":{"type":"string"}},
                    "estimate_minutes":{"type":"number","minimum":0}
                },"required":["content","status"],"additionalProperties":false}}}),
                &["todos"],
            ),
        ];
        if self.overlay().is_some() {
            definitions.retain(|definition| definition.name != "shell_task");
            if let Some(shell) = definitions.iter_mut().find(|d| d.name == "shell") {
                if let Some(properties) = shell.schema["properties"].as_object_mut() {
                    properties.remove("run_in_background");
                }
                shell.description.push_str(
                    " In this overlay sub-task only read-only commands run (no redirects into files, file-changing commands, builds, generators or formatters), in the main workspace without your overlay changes, and nothing runs in the background.",
                );
            }
        }
        if self
            .user_input
            .as_ref()
            .is_some_and(|input| input.allows_questions())
        {
            definitions.push(definition(
                "question",
                "Ask the user one or more questions when requirements need clarification or a choice. The task waits for the answer and continues. Options are shown numbered; the user answers by number(s) or with free text. Put questions together only when they do not depend on each other's answers.",
                json!({"questions":{"type":"array","minItems":1,"maxItems":8,"items":{"type":"object","properties":{
                    "question":{"type":"string"},
                    "header":{"type":"string","description":"short topic label"},
                    "options":{"type":"array","maxItems":12,"items":{"type":"object","properties":{
                        "label":{"type":"string"},"description":{"type":"string"}
                    },"required":["label"],"additionalProperties":false}},
                    "multiple":{"type":"boolean","description":"allow several options"}
                },"required":["question"],"additionalProperties":false}}}),
                &["questions"],
            ));
        }
        definitions
    }

    fn concurrent(&self, name: &str, _input: &Value) -> bool {
        meta::of(name).is_some_and(|tool| tool.concurrent)
    }

    fn jobs(&self) -> Option<Arc<jobs::Jobs>> {
        Some(self.jobs.clone())
    }

    fn metered(&self, _name: &str) -> bool {
        false
    }

    fn execute(
        &self,
        name: String,
        input: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<ToolOutput>> {
        Box::pin(async move {
            let call = match Call::parse(&name, input) {
                Ok(call) => call,
                Err(err) => return Ok(failed(model_error(&err))),
            };
            if matches!(call, Call::Ask(_) | Call::Question(_)) {
                return self.ask(call, cancel).await;
            }
            if self.overlay().is_some() {
                match &call {
                    Call::Shell(args) if args.run_in_background => {
                        return Ok(failed(format!(
                            "{OVERLAY_SHELL_REFUSED} (run_in_background is off in overlay sub-tasks)"
                        )));
                    }
                    Call::Shell(args) if !overlay_shell_allowed(&args.command) => {
                        return Ok(failed(format!(
                            "{OVERLAY_SHELL_REFUSED} (only read-only commands run here: no redirects into files, file-changing commands, builds, generators or formatters)"
                        )));
                    }
                    Call::ShellTask(_) => {
                        return Ok(failed(
                            "shell_task is off in overlay sub-tasks: they run no background commands".into(),
                        ));
                    }
                    _ => {}
                }
            }
            let effect = match &call {
                Call::Read(args) => self.resolve_read(&args.path, true).map(|(path, outside)| {
                    if outside {
                        Effect::ReadOutside(path)
                    } else {
                        Effect::ReadPath(path)
                    }
                }),
                Call::Glob(args) => {
                    self.search_base(args.path.as_deref(), true)
                        .map(|(path, outside)| {
                            if outside {
                                Effect::ReadOutside(path)
                            } else {
                                Effect::ReadPath(path)
                            }
                        })
                }
                Call::Grep(args) => {
                    self.search_base(args.path.as_deref(), true)
                        .map(|(path, outside)| {
                            if outside {
                                Effect::ReadOutside(path)
                            } else {
                                Effect::ReadPath(path)
                            }
                        })
                }
                Call::RepoMap(args) => match &args.path {
                    Some(path) if !path.as_os_str().is_empty() && path != Path::new(".") => {
                        self.resolve(path, true).map(Effect::ReadPath)
                    }
                    _ => Ok(Effect::ReadPath(self.root.clone())),
                },
                Call::Write(args) => self.resolve(&args.path, true).map(Effect::Write),
                Call::Edit(args) => self.resolve(&args.path, false).map(Effect::Write),
                Call::Shell(args) => Ok(Effect::Shell(args.command.clone())),
                _ => Ok(Effect::Read),
            };
            let effect = match effect {
                Ok(effect) => effect,
                Err(err) => return Ok(failed(model_error(&err))),
            };
            let approval = self.authorizer.authorize(effect, cancel.clone());
            match (&call, &self.workspace) {
                // After a refusal, a script this task's file tools wrote asks.
                (Call::Shell(_), Some(workspace)) => {
                    let changed = workspace.changed_paths().unwrap_or_default();
                    crate::safety::permission::with_written(
                        &self.root,
                        workspace.root(),
                        &changed,
                        approval,
                    )
                    .await?
                }
                _ => approval.await?,
            }
            // Images (sniffed by content) go to the model as native image parts.
            // Decoding/resizing/base64 runs off the async workers.
            if let Call::Read(args) = &call {
                // A file an overlay changed is read from its layer, never as a disk image.
                let path = self
                    .resolve_read(&args.path, false)
                    .ok()
                    .map(|(path, _)| path)
                    .filter(|path| !self.view.shadows(path));
                let image = tokio::task::spawn_blocking(move || {
                    crate::model::images::read_output(path.as_deref())
                })
                .await
                .map_err(|err| Error::Tool(format!("image read task failed: {err}")))?;
                if let Some(image) = image {
                    return Ok(image);
                }
            }
            let result = match call {
                Call::Shell(args) => {
                    let mut output = shell_outcome(self.run_shell(args, cancel).await)?;
                    if self.overlay().is_some() {
                        output.content.push('\n');
                        output.content.push_str(OVERLAY_SHELL_NOTE);
                    }
                    return Ok(defused(output));
                }
                Call::ShellTask(args) => return Ok(defused(self.shell_task(args).await)),
                Call::Grep(args) => self.grep(args, cancel).await,
                call => {
                    let tools = self.clone();
                    tokio::task::spawn_blocking(move || tools.local(call, &cancel))
                        .await
                        .map_err(|err| Error::Tool(format!("local tool task failed: {err}")))?
                }
            };
            match result {
                Ok(content) => Ok(ToolOutput {
                    content,
                    failed: false,
                    ..Default::default()
                }),
                Err(err @ (Error::Cancelled | Error::Uncertain(_))) => Err(err),
                Err(err) => Ok(failed(model_error(&err))),
            }
        })
    }
}

/// Command output with tool-call markup disarmed (`text::defuse_calls`).
fn defused(mut output: ToolOutput) -> ToolOutput {
    if let std::borrow::Cow::Owned(content) = crate::text::defuse_calls(&output.content) {
        output.content = content;
    }
    output
}

/// A shell command that failed inside cove (its output could not be collected, say)
/// goes to the model as a failed call, as other tools' errors do, instead of ending
/// the task; it is told the command may have run.
fn shell_outcome(result: Result<ToolOutput>) -> Result<ToolOutput> {
    match result {
        Ok(output) => Ok(output),
        Err(err @ (Error::Cancelled | Error::Uncertain(_))) => Err(err),
        Err(err) => Ok(failed(format!(
            "{}\n[note: the command may have run, but its result could not be collected; check whether it took effect before running it again]",
            model_error(&err)
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_errors_keep_user_text_but_not_localized_labels() {
        let err = Error::Workspace("missing 文件.txt".into());
        assert_eq!(model_error(&err), "Workspace: missing 文件.txt");
        let err = Error::Provider(crate::tr!("engine.refusal_reason").into());
        assert_eq!(
            model_error(&err),
            "The model refused the request (stop_reason=refusal)"
        );
    }

    #[test]
    fn a_shell_error_inside_cove_goes_to_the_model_as_a_failed_call() {
        let output = shell_outcome(Err(Error::Tool("process output cleanup timed out".into())))
            .expect("a failed call, not an error that ends the task");
        assert!(output.failed);
        assert!(output.content.contains("process output cleanup timed out"));
        assert!(output.content.contains("may have run"));
        assert!(matches!(
            shell_outcome(Err(Error::Cancelled)),
            Err(Error::Cancelled)
        ));
        assert!(matches!(
            shell_outcome(Err(Error::Uncertain("journal".into()))),
            Err(Error::Uncertain(_))
        ));
    }

    fn output(stderr: &str) -> process::CommandOutput {
        process::CommandOutput {
            code: Some(1),
            stdout: String::new(),
            stderr: stderr.into(),
            truncated: false,
            timed_out: false,
            stalled: None,
            encoding_warning: false,
        }
    }

    /// Review finding 2 (0110): a placeholder copied from an old masked call is not
    /// written into a file, and nothing else is refused.
    #[test]
    fn the_placeholder_of_a_masked_input_is_refused() {
        let placeholder = "[input masked: 900 bytes moved out of the context; the whole call input is saved to x.json]";
        for (name, input) in [
            ("write", json!({"path": "a.rs", "content": placeholder})),
            (
                "edit",
                json!({"path": "a.rs", "old": "a", "new": placeholder}),
            ),
            ("shell", json!({"command": placeholder})),
        ] {
            let Err(Error::Tool(message)) = Call::parse(name, input) else {
                panic!("{name} accepted the placeholder");
            };
            assert!(message.contains("placeholder"), "{message}");
        }
        assert!(Call::parse("write", json!({"path": "a.rs", "content": "fn main() {}"})).is_ok());
    }

    #[test]
    fn the_shell_tool_asks_for_check_commands_as_they_are() {
        use crate::safety::permission::{LocalAuthorizer, Mode};
        let dir = tempfile::tempdir().unwrap();
        let tools = LocalTools::new(
            dir.path().to_path_buf(),
            Arc::new(LocalAuthorizer {
                mode: Mode::Bypass,
                input: None,
            }),
        )
        .unwrap();
        let shell = tools
            .definitions()
            .into_iter()
            .find(|definition| definition.name == "shell")
            .unwrap();
        assert!(
            shell
                .description
                .contains("Run the project's check command as it is"),
            "{}",
            shell.description
        );
        assert!(shell.description.contains("not piped into tail or grep"));
    }

    #[test]
    fn dialect_mismatches_are_read_from_english_and_chinese_errors() {
        let shell = |kind| Shell {
            kind,
            path: "x".into(),
        };
        let ps = shell(process::ShellKind::PowerShell);
        assert_eq!(
            dialect_mismatch(&ps, &output("标记“&&”不是此版本中的有效语句分隔符。")),
            Some("syntax error")
        );
        assert_eq!(
            dialect_mismatch(
                &ps,
                &output("无法将“grep”项识别为 cmdlet、函数、脚本文件或可运行程序的名称。")
            ),
            Some("command not found")
        );
        let bash = shell(process::ShellKind::Posix);
        assert_eq!(
            dialect_mismatch(&bash, &output("bash: Get-ChildItem: command not found")),
            Some("command not found")
        );
        let cmd = shell(process::ShellKind::Cmd);
        assert_eq!(
            dialect_mismatch(
                &cmd,
                &output("'grep' 不是内部或外部命令，也不是可运行的程序")
            ),
            Some("command not found")
        );
        assert_eq!(dialect_mismatch(&bash, &output("error: test failed")), None);
    }

    #[tokio::test]
    async fn a_question_nobody_answers_lets_the_model_go_on_in_auto_and_waits_in_default() {
        struct Allow;
        impl Authorizer for Allow {
            fn authorize(
                &self,
                _: Effect,
                _: CancellationToken,
            ) -> futures_util::future::BoxFuture<'_, Result<()>> {
                Box::pin(async { Ok(()) })
            }
        }
        struct Nobody;
        impl UserInput for Nobody {
            fn answer(
                &self,
                _: String,
                cancel: CancellationToken,
            ) -> futures_util::future::BoxFuture<'_, Result<String>> {
                Box::pin(async move {
                    cancel.cancelled().await;
                    Err(Error::Cancelled)
                })
            }
        }
        let short = std::time::Duration::from_millis(50);
        let dir = tempfile::tempdir().unwrap();
        let tools = |mode| {
            let input = crate::safety::unattended::Unattended::new(
                Arc::new(Nobody),
                crate::safety::permission::fixed(mode),
            )
            .with_timeout(short);
            LocalTools::new(dir.path().into(), Arc::new(Allow))
                .unwrap()
                .with_user_input(Some(Arc::new(input)))
        };
        let auto = tools(crate::safety::permission::Mode::Auto);
        let questions = json!({"questions":[
            {"question":"Which DB?","options":[{"label":"Postgres"},{"label":"SQLite"}]},
            {"question":"Port?","options":[{"label":"80"},{"label":"8080"}]}
        ]});
        let out = auto
            .execute(
                "question".into(),
                questions.clone(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(!out.failed);
        assert!(
            out.content.starts_with("Q1: (unanswered"),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("list in your final summary"),
            "{}",
            out.content
        );
        let out = auto
            .execute(
                "ask_user".into(),
                json!({"question":"Go on?"}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(out.content.starts_with("(unanswered"), "{}", out.content);

        let default = tools(crate::safety::permission::Mode::Default);
        let waiting = default.execute("question".into(), questions, CancellationToken::new());
        assert!(
            tokio::time::timeout(short * 6, waiting).await.is_err(),
            "default mode answered for the user"
        );
    }

    #[test]
    fn resolve_read_handles_parent_traversal_across_verbatim_roots() {
        struct Allow;
        impl Authorizer for Allow {
            fn authorize(
                &self,
                _: Effect,
                _: CancellationToken,
            ) -> futures_util::future::BoxFuture<'_, Result<()>> {
                Box::pin(async { Ok(()) })
            }
        }

        let parent = tempfile::tempdir().unwrap();
        let repo = parent.path().join("repo");
        let sibling = parent.path().join("sibling");
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(repo.join("inside.txt"), "in").unwrap();
        std::fs::write(sibling.join("outside.txt"), "out").unwrap();

        let tools = LocalTools::new(repo.clone(), Arc::new(Allow)).unwrap();

        let (inside, out_flag) = tools
            .resolve_read(Path::new("sub/../inside.txt"), false)
            .unwrap();
        assert!(!out_flag);
        assert_eq!(
            crate::paths::key(&inside),
            crate::paths::key(&repo.join("inside.txt"))
        );

        let (sib, out_flag) = tools
            .resolve_read(Path::new("../sibling/outside.txt"), false)
            .unwrap();
        assert!(out_flag);
        assert_eq!(
            crate::paths::key(&sib),
            crate::paths::key(&sibling.join("outside.txt"))
        );

        let (parent_dir, out_flag) = tools.resolve_read(Path::new(".."), true).unwrap();
        assert!(out_flag);
        assert_eq!(
            crate::paths::key(&parent_dir),
            crate::paths::key(parent.path())
        );

        let (missing_sib, out_flag) = tools
            .resolve_read(Path::new("../sibling/missing.txt"), true)
            .unwrap();
        assert!(out_flag);
        assert_eq!(
            crate::paths::key(&missing_sib),
            crate::paths::key(&sibling.join("missing.txt"))
        );

        // A network share is refused before anything contacts it (TEST-NET address).
        if cfg!(windows) {
            for remote in [
                r"\\192.0.2.1\share\x.txt",
                r"\\?\UNC\192.0.2.1\share\x.txt",
                r"\\?\GLOBALROOT\Device\Mup\192.0.2.1\share\x.txt",
                r"\\.\pipe\x",
            ] {
                let refused = tools.resolve_read(Path::new(remote), true);
                assert!(
                    matches!(&refused, Err(Error::Tool(msg)) if msg.contains("UNC")),
                    "{remote}: {refused:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn policy_deny_rules_block_in_workspace_and_external_read_glob_and_grep() {
        let parent = tempfile::tempdir().unwrap();
        let repo = parent.path().join("repo");
        let ext = parent.path().join("ext");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::write(repo.join("prod.env"), "SECRET_IN=1\n").unwrap();
        std::fs::write(repo.join("ok.txt"), "PUBLIC_IN=1\n").unwrap();
        std::fs::write(ext.join("prod.env"), "SECRET_EXT=1\n").unwrap();
        std::fs::write(ext.join("ok.txt"), "PUBLIC_EXT=1\n").unwrap();

        let rules: Vec<crate::safety::permission::policy::PolicyRule> =
            serde_json::from_value(serde_json::json!([
                {"tool_pattern": "*", "action": "deny", "param_match": {"path": "*.env"}}
            ]))
            .unwrap();
        let canonical_repo = repo.canonicalize().unwrap();
        let perms = Arc::new(
            crate::safety::permission::Permissions::new(
                crate::safety::permission::Mode::Bypass,
                canonical_repo.clone(),
                vec![canonical_repo],
                None,
            )
            .with_rules(rules),
        );
        let tools = LocalTools::new(repo.clone(), perms).unwrap();
        let cancel = CancellationToken::new();

        // Direct workspace read of prod.env is denied.
        let r_in = tools
            .execute(
                "read".into(),
                serde_json::json!({"path": "prod.env"}),
                cancel.clone(),
            )
            .await;
        assert!(matches!(r_in, Err(Error::Denied(_))), "{r_in:?}");

        // Workspace grep skips prod.env even when ripgrep is installed.
        let g_in = tools
            .execute(
                "grep".into(),
                serde_json::json!({"pattern": "SECRET_IN|PUBLIC_IN"}),
                cancel.clone(),
            )
            .await
            .unwrap();
        assert!(!g_in.content.contains("SECRET_IN"), "{}", g_in.content);
        assert!(g_in.content.contains("PUBLIC_IN"), "{}", g_in.content);

        // External grep & glob skip ext/prod.env too.
        let ext_display = crate::paths::display(&ext);
        let g_ext = tools
            .execute(
                "grep".into(),
                serde_json::json!({"pattern": "SECRET_EXT|PUBLIC_EXT", "path": ext_display}),
                cancel.clone(),
            )
            .await
            .unwrap();
        assert!(!g_ext.content.contains("SECRET_EXT"), "{}", g_ext.content);
        assert!(g_ext.content.contains("PUBLIC_EXT"), "{}", g_ext.content);

        // Active-session spilled tool-output files are searchable with `grep`, while
        // directory listing of `tool-outputs/` and other sessions' logs stay blocked.
        let data_dir = parent.path().join("cove-data");
        let spill_dir = data_dir.join("tool-outputs");
        let own_log_dir = spill_dir.join("shell").join("sess-active-1");
        let other_log_dir = spill_dir.join("shell").join("sess-other-2");
        std::fs::create_dir_all(&own_log_dir).unwrap();
        std::fs::create_dir_all(&other_log_dir).unwrap();
        crate::safety::protected::protect(&data_dir);
        crate::safety::protected::set_active_session_scope("sess-active-1");
        let spill_file = spill_dir.join("output_0123456789abcdef_shell.txt");
        std::fs::write(&spill_file, "PANIC_IN_SPILL=42\n").unwrap();
        std::fs::write(own_log_dir.join("1.log"), "OWN_BG_OK=1\n").unwrap();
        std::fs::write(other_log_dir.join("1.log"), "OTHER_SESSION_SECRET=1\n").unwrap();

        let g_spill = tools
            .execute(
                "grep".into(),
                serde_json::json!({
                    "pattern": "PANIC_IN_SPILL",
                    "path": crate::paths::display(&spill_file)
                }),
                cancel.clone(),
            )
            .await
            .unwrap();
        assert!(
            g_spill.content.contains("PANIC_IN_SPILL=42"),
            "{}",
            g_spill.content
        );

        let r_dir = tools
            .execute(
                "read".into(),
                serde_json::json!({"path": crate::paths::display(&spill_dir)}),
                cancel.clone(),
            )
            .await
            .unwrap();
        assert!(r_dir.failed, "{}", r_dir.content);

        let r_other = tools
            .execute(
                "read".into(),
                serde_json::json!({"path": crate::paths::display(&other_log_dir.join("1.log"))}),
                cancel.clone(),
            )
            .await
            .unwrap();
        assert!(r_other.failed, "{}", r_other.content);
    }
}
