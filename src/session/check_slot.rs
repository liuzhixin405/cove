//! Persistent isolated workspace mirror under `<data dir>/check-slots/<project hash>/`:
//! used by overlay compile checks (`overlay_check`), baseline verification (`CommandVerifier`),
//! and regression verification (`Regression`) so pre-change baseline runs never overwrite
//! files in the user's real workspace.
//!
//! Only one check runs in a project's slot at a time (both in-process and across cove
//! processes); each run syncs only files that changed since the last sync, keeping warm
//! build caches (`target/`, `.pytest_cache/`, etc.) inside `<slot>/tree`.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::{
    domain::{Error, Progress, Result, ToolDefinition},
    persist,
    safety::permission::{Authorizer, Effect},
    session::overlay::{Content, Overlay, OverlayStack, content_hash},
    tools::ToolOutput,
};

const MANIFEST: &str = "manifest.json";
const TREE: &str = "tree";
const LOCK: &str = "slot.lock";
/// The links [`link_into`] made in the tree.
const LINKS: &str = "links.json";
/// A project's slot not used for this long is removed.
const STALE_SLOT_DAYS: u64 = 14;
const VERSION: u32 = 1;
/// Output of a check kept in its result.
const OUTPUT_LIMIT: usize = 12 * 1024;

/// One synced file: the hash of what the slot holds, and the size and modification time
/// of the workspace file it was copied from (`None`: it came from a layer).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SlotFile {
    hash: String,
    #[serde(default)]
    source: Option<(u64, u128)>,
    #[serde(default)]
    slot: Option<(u64, u128)>,
}

#[derive(Default, Serialize, Deserialize)]
struct Manifest {
    version: u32,
    files: BTreeMap<String, SlotFile>,
}

/// What one sync changed in the slot.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Synced {
    pub written: usize,
    pub removed: usize,
    pub files: usize,
}

pub struct CheckSlot {
    root: PathBuf,
    dir: PathBuf,
    command: String,
    queue: tokio::sync::Mutex<()>,
    /// See [`CheckSlot::environment_complete`].
    complete: std::sync::atomic::AtomicBool,
}

/// What [`CheckSlot::sources`] found to sync.
#[derive(Default)]
struct Sources {
    files: Vec<String>,
    /// Ignored entries linked into the slot rather than copied: installed dependencies
    /// (`node_modules`, virtual environments) and large files.
    links: Vec<String>,
    complete: bool,
}

/// Ignored-file limits: copied files past them leave the slot unable to stand in for the
/// workspace. Files over the size limit are linked instead.
const MAX_IGNORED_FILES: usize = 4000;
const MAX_IGNORED_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_IGNORED_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_WALK_DEPTH: usize = 24;

/// Directories holding environments, caches or build output, never inputs of a run.
fn environment_dir(name: &str) -> bool {
    [
        ".git",
        ".hg",
        ".svn",
        ".venv",
        "venv",
        "node_modules",
        "target",
        "__pycache__",
        ".pytest_cache",
        ".mypy_cache",
        ".ruff_cache",
        ".tox",
        ".nox",
        ".gradle",
        ".next",
        ".nuxt",
        ".turbo",
        ".cache",
        ".idea",
        ".vscode",
        "dist",
        "build",
        "coverage",
        "bin",
        "obj",
    ]
    .iter()
    .any(|skip| name.eq_ignore_ascii_case(skip))
}

/// Installed dependencies a run needs as they are: linked into the slot.
fn dependency_dir(path: &Path, name: &str) -> bool {
    name.eq_ignore_ascii_case("node_modules") || path.join("pyvenv.cfg").is_file()
}

fn environment_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [".pyc", ".pyo", ".log", ".tmp", ".swp"]
        .iter()
        .any(|ext| lower.ends_with(ext))
        || lower == ".ds_store"
        || lower == "thumbs.db"
}

/// Collects ignored inputs below `root`.
struct Collector<'a> {
    root: &'a Path,
    known: &'a BTreeSet<String>,
    out: Sources,
    copied_bytes: u64,
}

impl Collector<'_> {
    /// `false` once the limits are reached.
    fn file(&mut self, relative: &Path, len: u64) -> bool {
        let name = relative
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let key = slashed(relative);
        if environment_file(&name) || self.known.contains(&key) {
            return true;
        }
        if len > MAX_IGNORED_FILE_BYTES {
            self.out.links.push(key);
            return true;
        }
        if self.out.files.len() >= MAX_IGNORED_FILES
            || self.copied_bytes + len > MAX_IGNORED_TOTAL_BYTES
        {
            self.out.complete = false;
            return false;
        }
        self.copied_bytes += len;
        self.out.files.push(key);
        true
    }

    /// An ignored entry (file or directory) and everything below it.
    fn entry(&mut self, relative: &Path, depth: usize) -> bool {
        let absolute = self.root.join(relative);
        if crate::safety::protected::is_protected_in(self.root, &absolute) {
            return true;
        }
        // Links are not followed: what they point to is not the workspace's own.
        let Ok(meta) = std::fs::symlink_metadata(&absolute) else {
            return true;
        };
        if meta.is_file() {
            return self.file(relative, meta.len());
        }
        if !meta.is_dir() {
            return true;
        }
        let name = relative
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !relative.as_os_str().is_empty() {
            if dependency_dir(&absolute, &name) {
                // Files git tracks under it are synced one by one; a link there would
                // have them written through it into the workspace.
                let prefix = format!("{}/", slashed(relative));
                if self
                    .known
                    .range(prefix.clone()..)
                    .next()
                    .is_some_and(|key| key.starts_with(&prefix))
                {
                    self.out.complete = false;
                    return false;
                }
                self.out.links.push(slashed(relative));
                return true;
            }
            if environment_dir(&name) {
                return true;
            }
        }
        if depth >= MAX_WALK_DEPTH {
            self.out.complete = false;
            return false;
        }
        let Ok(entries) = std::fs::read_dir(&absolute) else {
            return true;
        };
        let mut names: Vec<std::ffi::OsString> =
            entries.flatten().map(|entry| entry.file_name()).collect();
        names.sort();
        for child in names {
            if !self.entry(&relative.join(child), depth + 1) {
                return false;
            }
        }
        true
    }
}

/// Ignored entries of `root` (`listed`: files, and directories ending in `/`; `""` walks
/// the whole root) that are inputs a run may read: copied files, plus links for installed
/// dependencies and large files. Skips `known` files, environments, caches and cove's own
/// data. Stops at the limits with `complete = false`.
fn environment_inputs(root: &Path, listed: &[String], known: &BTreeSet<String>) -> Sources {
    let mut collector = Collector {
        root,
        known,
        out: Sources {
            complete: true,
            ..Sources::default()
        },
        copied_bytes: 0,
    };
    for entry in listed {
        let Some(relative) = plain_relative(entry.trim_end_matches('/'))
            .or_else(|| entry.is_empty().then(PathBuf::new))
        else {
            continue;
        };
        // Inside a directory that is never an input (`target/debug/x`).
        let parents_skipped = relative.parent().is_some_and(|parent| {
            parent
                .components()
                .any(|part| environment_dir(&part.as_os_str().to_string_lossy()))
        });
        if parents_skipped {
            continue;
        }
        if !collector.entry(&relative, 0) {
            break;
        }
    }
    collector.out
}

fn slashed(relative: &Path) -> String {
    relative
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// The tool definition offered to overlay items while a check slot is configured.
pub fn definition(command: &str) -> ToolDefinition {
    ToolDefinition {
        name: "check".into(),
        description: format!(
            "Run the project's compile check (`{command}`) on the main workspace plus your overlay changes and those of the items you depend on, \
             in a shared check slot (one check at a time; a call waits for its turn). It only compiles: tests run once after all items are merged. \
             Returns the exit code and the output; fix compile errors in your own writes and check again."
        ),
        schema: serde_json::json!({"type":"object","properties":{},"additionalProperties":false}),
    }
}

/// Size and modification time (nanoseconds since the epoch) of a file.
fn stamp(path: &Path) -> Option<(u64, u128)> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    let nanos = modified
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    Some((meta.len(), nanos))
}

/// A listed path as a plain relative path: no `..`, root, prefix or `.git` part.
fn plain_relative(path: &str) -> Option<PathBuf> {
    let candidate = Path::new(path);
    let mut out = PathBuf::new();
    for part in candidate.components() {
        match part {
            Component::Normal(name) if !name.eq_ignore_ascii_case(".git") => out.push(name),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

impl CheckSlot {
    /// The slot of the workspace `root` (canonical) with `command`.
    pub fn new(data_dir: &Path, root: &Path, command: String) -> Self {
        Self {
            root: root.to_path_buf(),
            dir: data_dir
                .join("check-slots")
                .join(crate::paths::project_key(root)),
            command,
            queue: tokio::sync::Mutex::new(()),
            complete: std::sync::atomic::AtomicBool::new(true),
        }
    }

    pub fn command(&self) -> &str {
        &self.command
    }

    /// The directory the command runs in.
    pub fn tree(&self) -> PathBuf {
        self.dir.join(TREE)
    }

    /// The source files of the workspace: what git tracks (submodules included) plus untracked
    /// files it does not ignore, plus ignored files that are not environments, caches or build
    /// output (`.env`, generated code); outside a git repository, every file outside those.
    /// `complete` is false when ignored inputs had to be left out (too many or too large).
    async fn sources(&self, cancel: &CancellationToken) -> Result<Sources> {
        let git = |args: &[&str]| {
            crate::process::git::Git::new(&self.root)
                .args(args.iter().copied())
                .limit(64 * 1024 * 1024)
                .output(cancel)
        };
        let listed = git(&[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .await;
        let mut seen = BTreeSet::new();
        let mut files = Vec::new();
        let split = |stdout: &[u8]| -> Vec<String> {
            stdout
                .split(|byte| *byte == 0)
                .filter(|entry| !entry.is_empty())
                .map(|entry| String::from_utf8_lossy(entry).into_owned())
                .collect()
        };
        match listed {
            Ok(output) if output.ok => {
                for entry in split(output.stdout.as_slice()) {
                    if seen.insert(entry.clone()) {
                        files.push(entry);
                    }
                }
            }
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            _ => {
                let root = self.root.clone();
                return Ok(tokio::task::spawn_blocking(move || {
                    let files = crate::agents::writes::workspace_files(&root);
                    let known: BTreeSet<String> = files.iter().cloned().collect();
                    let extra = environment_inputs(&root, &[String::new()], &known);
                    let mut sources = Sources {
                        files,
                        links: extra.links,
                        complete: extra.complete,
                    };
                    sources.files.extend(extra.files);
                    sources
                })
                .await
                .unwrap_or_default());
            }
        }
        if self.root.join(".gitmodules").is_file() {
            match git(&["ls-files", "-z", "--cached", "--recurse-submodules"]).await {
                Ok(output) if output.ok => {
                    for entry in split(output.stdout.as_slice()) {
                        if seen.insert(entry.clone()) {
                            files.push(entry);
                        }
                    }
                }
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                _ => {
                    return Ok(Sources {
                        files,
                        links: Vec::new(),
                        complete: false,
                    });
                }
            }
        }
        let ignored = match git(&[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ])
        .await
        {
            Ok(output) if output.ok => split(output.stdout.as_slice()),
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            _ => {
                return Ok(Sources {
                    files,
                    links: Vec::new(),
                    complete: false,
                });
            }
        };
        let root = self.root.clone();
        let extra = tokio::task::spawn_blocking(move || environment_inputs(&root, &ignored, &seen))
            .await
            .unwrap_or_default();
        files.extend(extra.files);
        Ok(Sources {
            files,
            links: extra.links,
            complete: extra.complete,
        })
    }

    /// Whether the last sync carried every input of the workspace's environment the slot
    /// can hold; when false, a run in the slot may fail where the workspace would not.
    pub fn environment_complete(&self) -> bool {
        self.complete.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Removes what earlier runs left behind, holding the slot's lock: temporary baseline
    /// layers of a run that crashed, and the slots of projects not checked for
    /// [`STALE_SLOT_DAYS`] days (they hold copies of ignored files such as `.env`).
    fn tidy(&self) {
        if let Ok(entries) = std::fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with("baseline-")
                    && entry.file_type().is_ok_and(|kind| kind.is_dir())
                {
                    let _ = std::fs::remove_dir_all(entry.path());
                }
            }
        }
        let Some(slots) = self.dir.parent() else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(slots) else {
            return;
        };
        let limit = std::time::Duration::from_secs(STALE_SLOT_DAYS * 24 * 3600);
        for entry in entries.flatten() {
            let path = entry.path();
            if path == self.dir || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let used = [MANIFEST, LOCK, LINKS]
                .iter()
                .filter_map(|name| {
                    std::fs::metadata(path.join(name))
                        .and_then(|m| m.modified())
                        .ok()
                })
                .max()
                .or_else(|| entry.metadata().and_then(|m| m.modified()).ok());
            if used
                .and_then(|time| time.elapsed().ok())
                .is_none_or(|age| age < limit)
            {
                continue;
            }
            // Another process checking that project keeps it. Everything but the lock file
            // goes while the lock is held; the lock file stays (deleting it after release
            // could pull it from under a process that just took it).
            if let Ok(lock) = persist::try_lock(
                &path.join(LOCK),
                std::time::Duration::from_millis(50),
                |err| Error::Tool(err.to_string()),
            ) {
                if let Ok(inside) = std::fs::read_dir(&path) {
                    for item in inside.flatten() {
                        if item.file_name() == LOCK {
                            continue;
                        }
                        let _ = if item.file_type().is_ok_and(|kind| kind.is_dir()) {
                            std::fs::remove_dir_all(item.path())
                        } else {
                            std::fs::remove_file(item.path())
                        };
                    }
                }
                drop(lock);
            }
        }
    }

    /// Makes the slot's tree hold `stack`'s view of `sources` plus the files its layers
    /// created: changed files are rewritten, files no longer there are removed.
    pub fn sync(&self, stack: &OverlayStack, sources: &[String]) -> Result<Synced> {
        sync_into(&self.root, &self.dir, stack, sources)
    }

    /// Runs `command` inside `<slot>/tree` with `files` overridden to their baseline bytes
    /// and `deleted` files hidden from the slot, leaving the real workspace completely untouched.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_with_overrides(
        &self,
        files: &[(PathBuf, Vec<u8>)],
        deleted: &[PathBuf],
        command: &str,
        limit: crate::process::Limit,
        env: &[(&str, String)],
        prepend_pythonpath: bool,
        live_progress: Option<Arc<Progress>>,
        cancel: CancellationToken,
    ) -> Result<crate::process::CommandOutput> {
        let _turn = tokio::select! {
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            turn = self.queue.lock() => turn,
        };
        std::fs::create_dir_all(&self.dir)
            .map_err(|err| persist::io_context("create", &self.dir, err))?;
        let lock_path = self.dir.join(LOCK);
        let _lock = tokio::select! {
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            lock = persist::try_lock_async(&lock_path, crate::process::WATCHED_TOTAL, |err| {
                Error::Tool(format!("the check slot stayed busy: {err}"))
            }) => lock?,
        };
        self.tidy();
        let Sources {
            files: sources,
            links,
            complete,
        } = self.sources(&cancel).await?;
        let mut overridden: Vec<PathBuf> = files.iter().map(|(path, _)| path.clone()).collect();
        overridden.extend(deleted.iter().cloned());
        let (links, links_complete) = usable_links(links, &overridden);
        let (root, dir, files, deleted) = (
            self.root.clone(),
            self.dir.clone(),
            files.to_vec(),
            deleted.to_vec(),
        );
        let linked = tokio::task::spawn_blocking(move || -> Result<bool> {
            let tmp = tempfile::Builder::new()
                .prefix("baseline-")
                .tempdir_in(&dir)
                .map_err(|err| persist::io_context("create temp overlay", &dir, err))?;
            let layer = Arc::new(Overlay::open(tmp.path().to_path_buf())?);
            let stack = OverlayStack::new(&root, vec![layer])?;
            let mut seen = std::collections::BTreeSet::new();
            for (path, bytes) in &files {
                if !seen.insert(crate::paths::key(path)) {
                    continue;
                }
                let current = stack
                    .read(path)
                    .ok()
                    .or_else(|| std::fs::read(root.join(path)).ok());
                stack.write(path, current.as_deref(), bytes, None)?;
            }
            for path in &deleted {
                if !seen.insert(crate::paths::key(path)) {
                    continue;
                }
                if let Some(current) = stack
                    .read(path)
                    .ok()
                    .or_else(|| std::fs::read(root.join(path)).ok())
                {
                    stack.delete(path, &current)?;
                }
            }
            unlink_stale(&dir, &links);
            sync_into(&root, &dir, &stack, &sources)?;
            Ok(link_into(&root, &dir, &links))
        })
        .await
        .map_err(|err| Error::Tool(format!("check slot sync panicked: {err}")))??;
        self.complete.store(
            complete && linked && links_complete,
            std::sync::atomic::Ordering::Relaxed,
        );

        let tree = crate::paths::plain(&self.tree());
        let mut full_env: Vec<(&str, String)> = env.to_vec();
        let py_path_value;
        if prepend_pythonpath {
            let mut dirs = vec![tree.clone()];
            if tree.join("src").is_dir() && !tree.join("src").join("__init__.py").is_file() {
                dirs.push(tree.join("src"));
            }
            if let Some(existing) = std::env::var_os("PYTHONPATH") {
                dirs.extend(std::env::split_paths(&existing));
            }
            if let Ok(joined) = std::env::join_paths(dirs) {
                py_path_value = joined.to_string_lossy().into_owned();
                full_env.push(("PYTHONPATH", py_path_value));
            }
        }
        if full_env.is_empty()
            && let Some(progress) = live_progress
        {
            crate::process::shell_live(&tree, command, limit, cancel, Some(progress)).await
        } else {
            crate::process::shell_with_env(&tree, command, limit, cancel, &full_env).await
        }
    }

    /// Waits for the slot, syncs `stack` into it and runs the command there.
    pub async fn check(
        &self,
        stack: &Arc<OverlayStack>,
        authorizer: &Arc<dyn Authorizer>,
        progress: Option<Arc<Progress>>,
        cancel: CancellationToken,
    ) -> Result<ToolOutput> {
        authorizer
            .authorize(
                Effect::Shell(format!("overlay check: {}", self.command)),
                cancel.clone(),
            )
            .await?;
        let waited = SystemTime::now();
        let _turn = tokio::select! {
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            turn = self.queue.lock() => turn,
        };
        std::fs::create_dir_all(&self.dir)
            .map_err(|err| persist::io_context("create", &self.dir, err))?;
        // Another cove process may be checking the same project.
        let lock_path = self.dir.join(LOCK);
        let _lock = tokio::select! {
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            lock = persist::try_lock_async(&lock_path, crate::process::WATCHED_TOTAL, |err| {
                Error::Tool(format!("the check slot stayed busy: {err}"))
            }) => lock?,
        };
        let queued = waited.elapsed().unwrap_or_default();
        self.tidy();
        let Sources {
            files: sources,
            links,
            complete,
        } = self.sources(&cancel).await?;
        let overridden: Vec<PathBuf> = stack.files().into_iter().map(|(path, _)| path).collect();
        let (links, links_complete) = usable_links(links, &overridden);
        let (synced, linked) = {
            let (root, dir, stack) = (self.root.clone(), self.dir.clone(), stack.clone());
            tokio::task::spawn_blocking(move || -> Result<(Synced, bool)> {
                unlink_stale(&dir, &links);
                let synced = sync_into(&root, &dir, &stack, &sources)?;
                Ok((synced, link_into(&root, &dir, &links)))
            })
            .await
            .map_err(|err| Error::Tool(format!("check slot sync panicked: {err}")))??
        };
        self.complete.store(
            complete && linked && links_complete,
            std::sync::atomic::Ordering::Relaxed,
        );
        if let Some(progress) = &progress {
            progress
                .line(format!("[check] $ {}", self.command), false)
                .await;
        }
        let tree = crate::paths::plain(&self.tree());
        let output = crate::process::shell_live(
            &tree,
            &self.command,
            crate::process::Limit::watched(
                crate::process::WATCHED_TOTAL,
                crate::process::IDLE_LIMIT,
            ),
            cancel,
            progress,
        )
        .await?;
        let status = if let Some(reason) = &output.stalled {
            format!("stopped, no sign of work: {reason}")
        } else if output.timed_out {
            "timed out".to_owned()
        } else {
            match output.code {
                Some(0) => "exit 0 (passed)".to_owned(),
                Some(code) => {
                    format!("exit {code} (failed: fix the errors in your writes and check again)")
                }
                None => "ended without an exit code".to_owned(),
            }
        };
        let mut text = format!(
            "check `{}` in the shared check slot (main workspace + the layers this item sees; {} of {} files updated, {} removed",
            self.command, synced.written, synced.files, synced.removed
        );
        if queued.as_secs() >= 1 {
            text.push_str(&format!("; waited {} s for the slot", queued.as_secs()));
        }
        text.push_str(&format!("): {status}"));
        let body = format!("{}\n{}", output.stdout.trim_end(), output.stderr.trim_end());
        let body = body.trim();
        if !body.is_empty() {
            text.push('\n');
            text.push_str(&crate::text::visible(crate::text::tail(body, OUTPUT_LIMIT)));
        }
        Ok(ToolOutput {
            content: text,
            ..Default::default()
        })
    }
}

/// Whether a directory between `tree` and `path` is a symbolic link: deleting there would
/// delete in the workspace.
fn under_link(tree: &Path, path: &Path) -> bool {
    let mut above = path.parent();
    while let Some(dir) = above.filter(|dir| *dir != tree && dir.starts_with(tree)) {
        if std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return true;
        }
        above = dir.parent();
    }
    false
}

/// Removes `path` when it is a symbolic link (to a file or a directory); never what it
/// points to.
fn remove_link(path: &Path) {
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        let _ = std::fs::remove_file(path).or_else(|_| std::fs::remove_dir(path));
    }
}

#[cfg(unix)]
fn make_link(source: &Path, link: &Path, _dir: bool) -> bool {
    std::os::unix::fs::symlink(source, link).is_ok()
}

/// Without Developer Mode Windows refuses symbolic links: directories then get a junction,
/// files a hard link (same volume only).
#[cfg(windows)]
fn make_link(source: &Path, link: &Path, dir: bool) -> bool {
    if dir {
        std::os::windows::fs::symlink_dir(source, link).is_ok()
            || persist::junction(source, link).is_ok()
    } else {
        std::os::windows::fs::symlink_file(source, link).is_ok()
            || std::fs::hard_link(source, link).is_ok()
    }
}

/// The links of `links` the slot can use: none at or above a path the run overrides (an
/// override must not be replaced by the workspace original, nor written through a link
/// into the workspace). `false` when one had to be left out: the slot then lacks it.
fn usable_links(links: Vec<String>, overridden: &[PathBuf]) -> (Vec<String>, bool) {
    let overridden: Vec<String> = overridden.iter().map(|p| crate::paths::key(p)).collect();
    let before = links.len();
    let kept: Vec<String> = links
        .into_iter()
        .filter(|link| {
            let Some(relative) = plain_relative(link) else {
                return false;
            };
            let link = crate::paths::key(&relative);
            !overridden
                .iter()
                .any(|path| *path == link || path.starts_with(&format!("{link}/")))
        })
        .collect();
    let complete = kept.len() == before;
    (kept, complete)
}

/// Removes the links of earlier syncs that `links` no longer wants, before the sync writes
/// anything: a path that stopped being a link (a large file that shrank or got tracked)
/// is then written as a copy and kept.
fn unlink_stale(dir: &Path, links: &[String]) {
    let tree = dir.join(TREE);
    let earlier: Vec<String> = persist::read_json(&dir.join(LINKS)).unwrap_or_default();
    let wanted: BTreeSet<&String> = links.iter().collect();
    for stale in earlier.iter().filter(|link| !wanted.contains(link)) {
        if let Some(relative) = plain_relative(stale) {
            let path = tree.join(relative);
            remove_link(&path);
            // A hard link (a large file on Windows): removing the name leaves the file.
            if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    let _ = persist::atomic_json(&dir.join(LINKS), &links);
}

/// Makes `tree/<link>` a symbolic link to `root/<link>` for each of `links` (installed
/// dependencies and large files, used as they are); [`unlink_stale`] has removed the
/// unwanted ones. `false` when a link could not be made: the slot then lacks it.
fn link_into(root: &Path, dir: &Path, links: &[String]) -> bool {
    let tree = dir.join(TREE);
    let mut ok = true;
    for link in links {
        let Some(relative) = plain_relative(link) else {
            continue;
        };
        let (target, source) = (tree.join(&relative), root.join(&relative));
        if std::fs::read_link(&target)
            .is_ok_and(|points| crate::paths::key(&points) == crate::paths::key(&source))
        {
            continue;
        }
        match std::fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_symlink() => remove_link(&target),
            Ok(meta) if meta.is_dir() => {
                let _ = std::fs::remove_dir_all(&target);
            }
            Ok(_) => {
                let _ = std::fs::remove_file(&target);
            }
            Err(_) => {}
        }
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        ok &= make_link(&source, &target, source.is_dir());
    }
    ok
}

fn prune_empty_ancestors(tree: &Path, file: &Path) {
    let mut cur = file.parent();
    while let Some(dir) = cur {
        if dir == tree || !dir.starts_with(tree) || std::fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
}

/// [`CheckSlot::sync`] of the workspace `root` into the slot directory `dir`.
fn sync_into(root: &Path, dir: &Path, stack: &OverlayStack, sources: &[String]) -> Result<Synced> {
    let tree = dir.join(TREE);

    std::fs::create_dir_all(&tree).map_err(|err| persist::io_context("create", &tree, err))?;
    let manifest_path = dir.join(MANIFEST);
    let mut manifest: Manifest = if manifest_path.is_file() {
        persist::read_json(&manifest_path).unwrap_or_default()
    } else {
        Manifest::default()
    };
    if manifest.version != VERSION {
        manifest = Manifest {
            version: VERSION,
            files: BTreeMap::new(),
        };
    } else {
        // Normalize any pre-existing case-preserving keys so Windows/macOS lookups match.
        manifest.files = manifest
            .files
            .into_iter()
            .filter_map(|(name, file)| {
                let rel = plain_relative(&name)?;
                Some((crate::paths::key(&rel), file))
            })
            .collect();
    }
    let mut wanted: BTreeMap<String, PathBuf> = BTreeMap::new();
    for source in sources {
        if let Some(relative) = plain_relative(source) {
            wanted.insert(crate::paths::key(&relative), relative);
        }
    }
    for (path, _) in stack.files() {
        wanted.insert(crate::paths::key(&path), path);
    }
    let mut synced = Synced::default();
    // Remove stale and explicitly deleted files BEFORE writing new ones so replacing a file
    // with a directory (`foo` -> `foo/bar.rs`), a directory with a file (`foo/bar.rs` -> `foo`),
    // or differing Windows casing never collides.
    for key in manifest.files.keys() {
        let deleted = match wanted.get(key) {
            None => true,
            Some(rel) => match stack.lookup(rel) {
                Some(Content::Deleted) => true,
                Some(_) => false,
                None => !root.join(rel).is_file(),
            },
        };
        if deleted && let Some(relative) = plain_relative(key) {
            let dead = tree.join(relative);
            if !under_link(&tree, &dead) && std::fs::remove_file(&dead).is_ok() {
                prune_empty_ancestors(&tree, &dead);
                synced.removed += 1;
            }
        }
    }
    let mut next = BTreeMap::new();
    for (key, relative) in wanted {
        let target = tree.join(&relative);
        let layered = stack.lookup(&relative);
        if layered == Some(Content::Deleted) {
            if !manifest.files.contains_key(&key)
                && !under_link(&tree, &target)
                && std::fs::remove_file(&target).is_ok()
            {
                prune_empty_ancestors(&tree, &target);
                synced.removed += 1;
            }
            continue;
        }
        let source = match layered {
            Some(_) => None,
            None => stamp(&root.join(&relative)),
        };
        let target_stamp = stamp(&target);
        if let (Some(known), Some(src_stamp)) = (manifest.files.get(&key), source)
            && known.source == Some(src_stamp)
            && known.slot.is_some()
            && known.slot == target_stamp
            && target.is_file()
        {
            next.insert(key, known.clone());
            continue;
        }
        let Ok(bytes) = stack.read(&relative) else {
            // Listed by `git ls-files --cached` yet unlinked on disk: remove from slot too.
            if !under_link(&tree, &target) && std::fs::remove_file(&target).is_ok() {
                prune_empty_ancestors(&tree, &target);
                synced.removed += 1;
            }
            continue;
        };
        let hash = content_hash(&bytes);
        let current = manifest.files.get(&key);
        let target_unchanged = current.is_some_and(|known| {
            known.hash == hash
                && known.slot.is_some()
                && known.slot == target_stamp
                && target.is_file()
        });
        if !target_unchanged {
            // A link left from when this file (or a directory above it) was linked: replace
            // the link, never write through it into the workspace.
            let mut above = target.parent();
            while let Some(dir) = above.filter(|dir| *dir != tree && dir.starts_with(&tree)) {
                remove_link(dir);
                above = dir.parent();
            }
            remove_link(&target);
            if std::fs::symlink_metadata(&target).is_ok_and(|m| m.is_dir()) {
                let _ = std::fs::remove_dir_all(&target);
            }
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|err| persist::io_context("create", parent, err))?;
            }
            persist::write_atomic(&target, &bytes, false)?;
            synced.written += 1;
        }
        let slot = stamp(&target);
        next.insert(key, SlotFile { hash, source, slot });
    }
    synced.files = next.len();
    persist::atomic_json(
        &manifest_path,
        &Manifest {
            version: VERSION,
            files: next,
        },
    )?;
    Ok(synced)
}

/// The `check` tool of one overlay item: its stack in the hub's slot.
pub struct CheckRun {
    pub slot: Arc<CheckSlot>,
    pub stack: Arc<OverlayStack>,
    pub authorizer: Arc<dyn Authorizer>,
    pub progress: Arc<Progress>,
}

impl CheckRun {
    pub async fn execute(&self, cancel: CancellationToken) -> Result<ToolOutput> {
        match self
            .slot
            .check(
                &self.stack,
                &self.authorizer,
                Some(self.progress.clone()),
                cancel,
            )
            .await
        {
            Ok(output) => Ok(output),
            Err(
                err @ (Error::Approval(_)
                | Error::Denied(_)
                | Error::Unattended(_)
                | Error::Cancelled
                | Error::Uncertain(_)),
            ) => Err(err),
            Err(err) => Ok(ToolOutput {
                content: format!("check could not run: {}", crate::tools::model_error(&err)),
                failed: true,
                ..Default::default()
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignored_inputs_join_the_slot_but_environments_and_caches_do_not() {
        let work = tempfile::tempdir().unwrap();
        let root = work.path().canonicalize().unwrap();
        for dir in ["gen", "target/debug", ".venv/lib", "env/lib", "data"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join(".env"), "KEY=1").unwrap();
        std::fs::write(root.join("gen/models.py"), "x = 1").unwrap();
        std::fs::write(root.join("gen/models.pyc"), "bytecode").unwrap();
        std::fs::write(root.join("target/debug/out"), "bin").unwrap();
        std::fs::write(root.join(".venv/lib/site.py"), "site").unwrap();
        std::fs::write(root.join("env/pyvenv.cfg"), "home = /usr").unwrap();
        std::fs::write(root.join("env/lib/site.py"), "site").unwrap();
        std::fs::write(root.join("data/known.json"), "{}").unwrap();
        let listed: Vec<String> = [".env", "gen/", "target/", ".venv/", "env/", "data/"]
            .iter()
            .map(|entry| (*entry).to_owned())
            .collect();
        let known: BTreeSet<String> = ["data/known.json".to_owned()].into();
        let found = environment_inputs(&root, &listed, &known);
        let mut files = found.files.clone();
        files.sort();
        assert_eq!(files, [".env", "gen/models.py"]);
        // The virtual environment is linked, not copied.
        assert_eq!(found.links, ["env"]);
        assert!(found.complete);

        // The whole-root walk outside git skips the same directories.
        let walked = environment_inputs(&root, &[String::new()], &known);
        assert_eq!(walked.links, ["env"]);
        let mut files = walked.files;
        files.sort();
        assert_eq!(files, [".env", "gen/models.py"]);

        // A large ignored file is linked and does not count against the limits.
        let big = std::fs::File::create(root.join("gen/big.bin")).unwrap();
        big.set_len(MAX_IGNORED_FILE_BYTES + 1).unwrap();
        drop(big);
        let found = environment_inputs(&root, &listed, &known);
        assert!(found.complete && found.links.contains(&"gen/big.bin".to_owned()));
        std::fs::remove_file(root.join("gen/big.bin")).unwrap();

        // A dependency directory holding tracked files cannot be linked.
        let tracked: BTreeSet<String> = ["env/requirements.txt".to_owned()].into();
        assert!(!environment_inputs(&root, &listed, &tracked).complete);

        // Too many ignored inputs: the slot cannot stand in for the workspace.
        for index in 0..=MAX_IGNORED_FILES {
            std::fs::write(root.join(format!("gen/f{index}.txt")), "").unwrap();
        }
        assert!(!environment_inputs(&root, &listed, &known).complete);
    }

    #[test]
    fn links_point_at_the_workspace_and_go_away_without_touching_it() {
        let work = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let root = work.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::write(root.join("node_modules/pkg/index.js"), "x").unwrap();
        let dir = data.path().join("slot");
        std::fs::create_dir_all(dir.join(TREE)).unwrap();
        unlink_stale(&dir, &["node_modules".into()]);
        if !link_into(&root, &dir, &["node_modules".into()]) {
            // Neither a symbolic link nor a junction could be made: reported, not faked.
            #[cfg(windows)]
            panic!("a junction needs no privilege on Windows");
            #[cfg(not(windows))]
            {
                assert!(!dir.join(TREE).join("node_modules").exists());
                return;
            }
        }
        let linked = dir.join(TREE).join("node_modules");
        assert_eq!(
            crate::paths::key(&std::fs::read_link(&linked).unwrap()),
            crate::paths::key(&root.join("node_modules"))
        );
        assert_eq!(
            std::fs::read_to_string(linked.join("pkg/index.js")).unwrap(),
            "x"
        );
        assert!(under_link(&dir.join(TREE), &linked.join("pkg/index.js")));
        assert!(link_into(&root, &dir, &["node_modules".into()]));
        // No longer wanted: the link goes, the workspace's directory stays.
        unlink_stale(&dir, &[]);
        assert!(std::fs::symlink_metadata(&linked).is_err());
        assert!(root.join("node_modules/pkg/index.js").is_file());
    }

    #[test]
    fn tidying_removes_crash_leftovers_and_slots_unused_for_two_weeks() {
        let data = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let root = work.path().canonicalize().unwrap();
        let slot = CheckSlot::new(data.path(), &root, String::new());
        std::fs::create_dir_all(slot.dir.join("baseline-x1")).unwrap();
        let slots = slot.dir.parent().unwrap().to_path_buf();
        let old = slots.join("old-project");
        let recent = slots.join("recent-project");
        for other in [&old, &recent] {
            std::fs::create_dir_all(other.join(TREE)).unwrap();
            std::fs::write(other.join(MANIFEST), "{}").unwrap();
        }
        let weeks_ago = SystemTime::now() - std::time::Duration::from_secs(15 * 24 * 3600);
        std::fs::File::options()
            .write(true)
            .open(old.join(MANIFEST))
            .unwrap()
            .set_modified(weeks_ago)
            .unwrap();
        slot.tidy();
        assert!(!slot.dir.join("baseline-x1").exists());
        assert!(!old.join(TREE).exists() && !old.join(MANIFEST).exists());
        assert!(recent.join(TREE).exists());
    }

    #[test]
    fn links_never_replace_what_the_run_overrides() {
        let links = vec!["node_modules".to_owned(), "big.bin".to_owned()];
        let (kept, complete) = usable_links(links.clone(), &[PathBuf::from("src/a.rs")]);
        assert_eq!(kept, links);
        assert!(complete);
        let (kept, complete) = usable_links(links, &[PathBuf::from("node_modules/pkg/index.js")]);
        assert_eq!(kept, vec!["big.bin".to_owned()]);
        assert!(!complete);
    }

    #[test]
    fn a_link_that_became_a_plain_input_keeps_its_fresh_copy() {
        let work = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let root = work.path().canonicalize().unwrap();
        std::fs::write(root.join("big.bin"), "big").unwrap();
        let dir = data.path().join("slot");
        std::fs::create_dir_all(dir.join(TREE)).unwrap();
        unlink_stale(&dir, &["big.bin".into()]);
        let linked = link_into(&root, &dir, &["big.bin".into()]);
        let layer = Arc::new(Overlay::open(data.path().join("layer")).unwrap());
        let stack = OverlayStack::new(&root, vec![layer]).unwrap();
        // Next sync: the file is a plain input now.
        unlink_stale(&dir, &[]);
        sync_into(&root, &dir, &stack, &["big.bin".into()]).unwrap();
        assert!(link_into(&root, &dir, &[]));
        let copy = dir.join(TREE).join("big.bin");
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "big");
        assert!(
            !std::fs::symlink_metadata(&copy)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let _ = linked;
    }

    #[test]
    fn a_sync_copies_sources_and_layers_then_only_what_changed() {
        let work = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let root = work.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "a").unwrap();
        std::fs::write(root.join("src/b.rs"), "b").unwrap();
        std::fs::write(root.join("gone.rs"), "g").unwrap();
        let layer = Arc::new(Overlay::open(data.path().join("layer")).unwrap());
        let stack = OverlayStack::new(&root, vec![layer]).unwrap();
        let slot = CheckSlot::new(data.path(), &root, "cargo check".into());
        let sources = vec![
            "src/a.rs".to_owned(),
            "src/b.rs".to_owned(),
            "gone.rs".to_owned(),
            "../x".to_owned(),
        ];
        let first = slot.sync(&stack, &sources).unwrap();
        assert_eq!((first.written, first.files), (3, 3));
        assert_eq!(std::fs::read(slot.tree().join("src/a.rs")).unwrap(), b"a");
        // Build output in the slot stays; nothing unchanged is rewritten.
        std::fs::create_dir(slot.tree().join("target")).unwrap();
        std::fs::write(slot.tree().join("target/cache"), "warm").unwrap();
        let again = slot.sync(&stack, &sources).unwrap();
        assert_eq!((again.written, again.removed), (0, 0));
        // The layer's edit, its new file and its deletion reach the slot; the disk does not change.
        stack
            .write(Path::new("src/a.rs"), Some(b"a"), b"A", None)
            .unwrap();
        stack
            .write(Path::new("src/new.rs"), None, b"n", None)
            .unwrap();
        stack.delete(Path::new("src/b.rs"), b"b").unwrap();
        let layered = slot.sync(&stack, &sources).unwrap();
        assert_eq!((layered.written, layered.removed), (2, 1));
        assert_eq!(std::fs::read(slot.tree().join("src/a.rs")).unwrap(), b"A");
        assert_eq!(std::fs::read(slot.tree().join("src/new.rs")).unwrap(), b"n");
        assert!(!slot.tree().join("src/b.rs").exists());
        assert_eq!(std::fs::read(root.join("src/a.rs")).unwrap(), b"a");
        // A file that left the sources is removed; the build output is kept.
        let fewer = vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()];
        let pruned = slot.sync(&stack, &fewer).unwrap();
        assert_eq!(pruned.removed, 1);
        assert!(!slot.tree().join("gone.rs").exists());
        assert_eq!(
            std::fs::read(slot.tree().join("target/cache")).unwrap(),
            b"warm"
        );
        // An unstaged deletion of a git-tracked file (still listed in `sources`) removes
        // `<slot>/tree/<rel>` immediately and allows a directory of the same name.
        std::fs::write(root.join("tracked"), "old").unwrap();
        let tracked_sources = vec!["src/a.rs".to_owned(), "tracked".to_owned()];
        slot.sync(&stack, &tracked_sources).unwrap();
        assert!(slot.tree().join("tracked").is_file());
        std::fs::remove_file(root.join("tracked")).unwrap();
        std::fs::create_dir(root.join("tracked")).unwrap();
        std::fs::write(root.join("tracked/sub.rs"), "sub").unwrap();
        let replaced_sources = vec![
            "src/a.rs".to_owned(),
            "tracked".to_owned(),
            "tracked/sub.rs".to_owned(),
        ];
        let replaced = slot.sync(&stack, &replaced_sources).unwrap();
        assert_eq!(replaced.removed, 1);
        assert!(slot.tree().join("tracked/sub.rs").is_file());
        // And the reverse (`tracked/sub.rs` directory replaced back by regular file `tracked`).
        std::fs::remove_dir_all(root.join("tracked")).unwrap();
        std::fs::write(root.join("tracked"), "back").unwrap();
        let back_sources = vec!["src/a.rs".to_owned(), "tracked".to_owned()];
        let back = slot.sync(&stack, &back_sources).unwrap();
        assert_eq!(back.removed, 1);
        assert_eq!(std::fs::read(slot.tree().join("tracked")).unwrap(), b"back");
    }
}
