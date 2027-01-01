use std::{
    borrow::Cow,
    collections::HashMap,
    io::Write,
    path::{Component, Path, PathBuf},
    sync::Mutex,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use similar::TextDiff;

use crate::{
    domain::{Error, Result},
    persist::{atomic_json, read_json},
    session::{Store, new_id},
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Image {
    text: String,
    /// Base64 of content that is not UTF-8 (a GBK file); `text` is then empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    raw: Option<String>,
    readonly: bool,
    mode: Option<u32>,
}

/// UTF-8 content as text, anything else as base64.
fn payload(bytes: &[u8]) -> (String, Option<String>) {
    use base64::Engine;
    match std::str::from_utf8(bytes) {
        Ok(text) => (text.to_owned(), None),
        Err(_) => (
            String::new(),
            Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
        ),
    }
}

fn unpayload<'a>(text: &'a str, raw: Option<&str>) -> Cow<'a, [u8]> {
    use base64::Engine;
    match raw {
        Some(raw) => Cow::Owned(
            base64::engine::general_purpose::STANDARD
                .decode(raw)
                .unwrap_or_default(),
        ),
        None => Cow::Borrowed(text.as_bytes()),
    }
}

impl Image {
    fn bytes(&self) -> Cow<'_, [u8]> {
        unpayload(&self.text, self.raw.as_deref())
    }

    /// GBK content as text; `None` for bytes that are no text encoding we read.
    fn decoded(&self) -> Option<String> {
        crate::tools::text_encoding::decode_gbk(&self.bytes()).map(|(text, _)| text)
    }

    /// Text for diffs: GBK content decoded, other bytes lossily.
    fn diff_text(&self) -> Cow<'_, str> {
        if self.raw.is_none() {
            return Cow::Borrowed(&self.text);
        }
        let bytes = self.bytes();
        Cow::Owned(match crate::tools::text_encoding::decode_gbk(&bytes) {
            Some((text, _)) => text,
            None => String::from_utf8_lossy(&bytes).into_owned(),
        })
    }
}

/// UTF-8 text is checkpointed up to 1 MiB; other bytes (GBK text, generated PNGs) up to 4 MiB.
const TEXT_LIMIT: usize = 1024 * 1024;
const BINARY_LIMIT: usize = 4 * 1024 * 1024;

pub(crate) fn within_limit(bytes: &[u8]) -> bool {
    bytes.len() <= TEXT_LIMIT
        || (bytes.len() <= BINARY_LIMIT && std::str::from_utf8(bytes).is_err())
}

fn image(path: &Path) -> Result<Option<Image>> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    if !metadata.is_file()
        || metadata.file_type().is_symlink()
        || metadata.len() > BINARY_LIMIT as u64
    {
        return Err(Error::Workspace(
            "snapshots require regular files (UTF-8 <= 1 MiB, other <= 4 MiB)".into(),
        ));
    }
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        Some(metadata.permissions().mode())
    };
    #[cfg(not(unix))]
    let mode = None;
    let bytes = std::fs::read(path)?;
    if !within_limit(&bytes) {
        return Err(Error::Workspace(
            "snapshots require UTF-8 files <= 1 MiB".into(),
        ));
    }
    let (text, raw) = payload(&bytes);
    Ok(Some(Image {
        text,
        raw,
        readonly: metadata.permissions().readonly(),
        mode,
    }))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum ChangeState {
    Intent,
    Applied,
    Reverted,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Change {
    path: PathBuf,
    before: Option<Image>,
    after: Option<Image>,
    state: ChangeState,
    /// The original before-image no longer isolates the agent's work.
    #[serde(default)]
    external: bool,
    /// Only for Git restores: ordinary undo must still require the tool's own after-image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restored: Option<RestoreStamp>,
    /// Only a successful model-facing read since this edit can confirm drift.
    #[serde(skip)]
    reread: Option<[u8; 32]>,
    #[serde(default)]
    intended: Option<String>,
    /// Base64 of an intended content that is not UTF-8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    intended_raw: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct RestoreStamp {
    /// The target blob, not whatever another writer may leave just after checkout.
    blob: String,
    /// Recheck even after planning; Git's index also omits most permission bits.
    disk: Option<[u8; 32]>,
}

#[derive(Default)]
pub(crate) struct RestoreChecks(HashMap<String, Vec<(PathBuf, String)>>);

impl Change {
    fn set_intended(&mut self, data: Option<&[u8]>) {
        match data {
            Some(data) => {
                let (text, raw) = payload(data);
                self.intended = Some(text);
                self.intended_raw = raw;
            }
            None => {
                self.intended = None;
                self.intended_raw = None;
            }
        }
    }

    fn intended_bytes(&self) -> Option<Cow<'_, [u8]>> {
        self.intended
            .as_deref()
            .map(|text| unpayload(text, self.intended_raw.as_deref()))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Checkpoint {
    version: u32,
    id: String,
    root: PathBuf,
    changes: Vec<Change>,
    shell_effects: bool,
    undone: bool,
    /// Directories [`Workspace::create_dirs`] created (workspace-relative, parents first):
    /// `undo` removes those left empty.
    #[serde(default)]
    created_dirs: Vec<PathBuf>,
}

/// See [`Workspace::task_baseline`].
#[derive(Debug, Default)]
pub struct TaskBaseline {
    /// Workspace-relative path and raw bytes before the task (UTF-8, GBK, or binary).
    pub files: Vec<(PathBuf, Vec<u8>)>,
    /// Files the task created that still exist.
    pub created: Vec<PathBuf>,
}

pub struct Workspace {
    root: PathBuf,
    store: Store,
    current: Mutex<Option<Checkpoint>>,
    /// Lines added and removed by edits since the last `take_line_changes`.
    lines: Mutex<(u64, u64)>,
}

impl Workspace {
    pub fn new(root: PathBuf, store: Store) -> Result<Self> {
        Ok(Self {
            root: root.canonicalize()?,
            store,
            current: Mutex::new(None),
            lines: Mutex::default(),
        })
    }

    pub fn store_root(&self) -> &Path {
        self.store.root()
    }

    /// Lines added and removed by edits since the previous call.
    pub fn take_line_changes(&self) -> (u64, u64) {
        self.lines
            .lock()
            .map(|mut lines| std::mem::take(&mut *lines))
            .unwrap_or_default()
    }

    pub fn begin(&self) -> Result<String> {
        let checkpoint = Checkpoint {
            version: 1,
            id: new_id(),
            root: self.root.clone(),
            changes: Vec::new(),
            shell_effects: false,
            undone: false,
            created_dirs: Vec::new(),
        };
        let id = checkpoint.id.clone();
        self.persist(&checkpoint)?;
        *self
            .current
            .lock()
            .map_err(|_| Error::Workspace("checkpoint lock poisoned".into()))? = Some(checkpoint);
        Ok(id)
    }

    fn load_checkpoint(&self, id: &str) -> Result<Checkpoint> {
        let cp: Checkpoint = read_json(&self.store.checkpoint_path(id)?)?;
        if cp.version != 1 || cp.id != id || cp.root != self.root {
            return Err(Error::Workspace(
                "checkpoint identity or workspace mismatch".into(),
            ));
        }
        Ok(cp)
    }

    pub fn activate(&self, id: Option<&str>) -> Result<()> {
        let checkpoint = match id {
            Some(id) => {
                let cp = self.load_checkpoint(id)?;
                for change in &cp.changes {
                    if change.restored.as_ref().is_some_and(|s| s.disk.is_none()) {
                        self.resolve_restored(&change.path)?;
                    } else {
                        self.resolve(&change.path)?;
                    }
                }
                Some(cp)
            }
            None => None,
        };
        *self
            .current
            .lock()
            .map_err(|_| Error::Workspace("checkpoint lock poisoned".into()))? = checkpoint;
        Ok(())
    }

    fn persist(&self, checkpoint: &Checkpoint) -> Result<()> {
        atomic_json(&self.store.checkpoint_path(&checkpoint.id)?, checkpoint)
    }

    fn resolve(&self, relative: &Path) -> Result<PathBuf> {
        if relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err(Error::Workspace("invalid checkpoint path".into()));
        }
        #[cfg(windows)]
        if relative
            .components()
            .any(|part| part.as_os_str().to_string_lossy().contains(':'))
        {
            return Err(Error::Workspace(
                "alternate data stream in checkpoint".into(),
            ));
        }
        if relative.components().any(|part| {
            part.as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(".git")
        }) {
            return Err(Error::Workspace("Git metadata in checkpoint".into()));
        }
        let candidate = self.root.join(relative);
        let parent = candidate
            .parent()
            .ok_or_else(|| Error::Workspace("missing parent".into()))?
            .canonicalize()?;
        if !parent.starts_with(&self.root) {
            return Err(Error::Workspace(
                "checkpoint path escaped through a link".into(),
            ));
        }
        let path = parent.join(
            candidate
                .file_name()
                .ok_or_else(|| Error::Workspace("missing filename".into()))?,
        );
        if path != candidate {
            return Err(Error::Workspace(
                "checkpoint parent was replaced by a link".into(),
            ));
        }
        if let Ok(metadata) = std::fs::symlink_metadata(&path)
            && !metadata.is_file()
        {
            return Err(Error::Workspace(
                "checkpoint target is not a regular file".into(),
            ));
        }
        Ok(path)
    }

    /// Creates the missing directories of `dir` (inside the workspace) and records them in
    /// the active checkpoint first, so `undo` removes them again when they are left empty.
    pub fn create_dirs(&self, dir: &Path) -> Result<()> {
        let relative = dir
            .strip_prefix(&self.root)
            .map_err(|_| Error::Workspace("directory outside workspace".into()))?;
        if relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err(Error::Workspace("invalid directory path".into()));
        }
        #[cfg(windows)]
        if relative
            .components()
            .any(|part| part.as_os_str().to_string_lossy().contains(':'))
        {
            return Err(Error::Workspace(
                "alternate data stream in directory path".into(),
            ));
        }
        if relative.components().any(|part| {
            part.as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(".git")
        }) {
            return Err(Error::Workspace("Git metadata in directory path".into()));
        }
        // Verify the deepest existing ancestor before touching disk, so a symlink or
        // Windows junction inside the workspace cannot create directories outside it.
        let candidate = self.root.join(relative);
        let mut existing = candidate.as_path();
        while !existing.exists() {
            existing = existing
                .parent()
                .ok_or_else(|| Error::Workspace("missing parent".into()))?;
        }
        let real = existing.canonicalize()?;
        if !real.starts_with(&self.root) {
            return Err(Error::Workspace(
                "directory path escaped workspace through a link".into(),
            ));
        }
        if crate::safety::protected::is_protected_in(&self.root, &real) {
            return Err(Error::Workspace(
                "directory path is inside cove's protected data directory".into(),
            ));
        }
        let mut missing = Vec::new();
        let mut path = PathBuf::new();
        for part in relative.components() {
            path.push(part);
            if !self.root.join(&path).exists() {
                missing.push(path.clone());
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        {
            let mut guard = self
                .current
                .lock()
                .map_err(|_| Error::Workspace("checkpoint lock poisoned".into()))?;
            let cp = guard
                .as_mut()
                .ok_or_else(|| Error::Workspace("no active checkpoint".into()))?;
            for path in missing {
                if !cp.created_dirs.contains(&path) {
                    cp.created_dirs.push(path);
                }
            }
            self.persist(cp)?;
        }
        std::fs::create_dir_all(&candidate)?;
        if !candidate.canonicalize()?.starts_with(&self.root) {
            return Err(Error::Workspace(
                "directory escaped workspace during creation".into(),
            ));
        }
        Ok(())
    }

    pub fn replace(&self, path: &Path, expected: Option<&str>, text: &str) -> Result<()> {
        self.replace_bytes(path, expected.map(str::as_bytes), text.as_bytes())
    }

    /// Journaled replacement of a file's bytes (any encoding); `expected` is the current content.
    pub fn replace_bytes(&self, path: &Path, expected: Option<&[u8]>, text: &[u8]) -> Result<()> {
        self.replace_checked(path, expected, text, false)
    }

    pub(crate) fn record_read(&self, path: &Path, bytes: &[u8]) {
        if let Ok(relative) = path.strip_prefix(&self.root)
            && let Ok(mut guard) = self.current.lock()
            && let Some(cp) = guard.as_mut()
            && let Some(change) = cp.changes.iter_mut().find(|c| c.path == relative)
            && change.state == ChangeState::Applied
        {
            change.reread = Some(Sha256::digest(bytes).into());
        }
    }

    pub(crate) fn replace_checked(
        &self,
        path: &Path,
        expected: Option<&[u8]>,
        text: &[u8],
        allow_reread: bool,
    ) -> Result<()> {
        if !within_limit(text) {
            return Err(Error::Workspace(
                "new content exceeds 1 MiB (4 MiB for non-UTF-8)".into(),
            ));
        }
        let relative = path
            .strip_prefix(&self.root)
            .map_err(|_| Error::Workspace("edit outside workspace".into()))?
            .to_path_buf();
        let resolved = self.resolve(&relative)?;
        let before = image(&resolved)?;
        if before.as_ref().map(|image| image.bytes()).as_deref() != expected {
            return Err(Error::Workspace("file changed before snapshot".into()));
        }
        let mut guard = self
            .current
            .lock()
            .map_err(|_| Error::Workspace("checkpoint lock poisoned".into()))?;
        let cp = guard
            .as_mut()
            .ok_or_else(|| Error::Workspace("no active checkpoint".into()))?;
        if cp.undone {
            return Err(Error::Workspace(
                "cannot write into a reverted checkpoint; start a new task".into(),
            ));
        }
        let index = cp.changes.iter().position(|change| change.path == relative);
        let previous = index.map(|index| cp.changes[index].clone());
        if let Some(index) = index {
            let change = &mut cp.changes[index];
            if change.state != ChangeState::Applied {
                return Err(Error::Workspace(
                    "上次编辑结果未确定，请手动核对文件，用 /status 和 /resolve <call-id> executed|not-run 处理，重读不能解除未决状态".into(),
                ));
            }
            if change.after != before {
                if !allow_reread
                    || expected.is_none()
                    || change.reread != expected.map(|bytes| Sha256::digest(bytes).into())
                {
                    return Err(Error::Workspace(
                        "文件在上次编辑后又被改动；请用 read 重读当前版本、保留外部改动，edit 的 old 需精确匹配".into(),
                    ));
                }
                change.external = true;
                // A not-run resolution must compare against the actual pre-dispatch version.
                change.after = before.clone();
            }
            change.reread = None;
        } else {
            if cp.changes.len() >= 100 {
                return Err(Error::Workspace("checkpoint exceeds 100 files".into()));
            }
            cp.changes.push(Change {
                path: relative,
                before: before.clone(),
                after: before.clone(),
                state: ChangeState::Intent,
                external: false,
                restored: None,
                reread: None,
                intended: None,
                intended_raw: None,
            });
        }
        let index = index.unwrap_or(cp.changes.len() - 1);
        cp.changes[index].state = ChangeState::Intent;
        cp.changes[index].set_intended(Some(text));
        self.persist(cp).map_err(|err| {
            Error::Uncertain(format!(
                "could not persist edit intent; no write dispatched: {err}"
            ))
        })?;
        if let Err(err) = replace_file_bytes(&resolved, expected, Some(text)) {
            let actual = image(&resolved).map_err(|read| {
                Error::Uncertain(format!(
                    "edit failed: {err}; cannot inspect effects: {read}"
                ))
            })?;
            if actual != before {
                return Err(Error::Uncertain(format!(
                    "edit failed and file changed; inspect intent before resolving: {err}"
                )));
            }
            if let Some(previous) = previous {
                cp.changes[index] = previous;
            } else {
                cp.changes.remove(index);
            }
            self.persist(cp).map_err(|save| {
                Error::Uncertain(format!(
                    "edit failed: {err}; cannot persist unchanged checkpoint: {save}"
                ))
            })?;
            return Err(err);
        }
        let after = image(&resolved).map_err(|err| {
            Error::Uncertain(format!("file replaced but result snapshot failed: {err}"))
        })?;
        if after.as_ref().map(|image| image.bytes()).as_deref() != Some(text) {
            return Err(Error::Uncertain(
                "file changed before result snapshot; inspect it manually".into(),
            ));
        }
        cp.changes[index].after = after;
        cp.changes[index].restored = None;
        cp.changes[index].state = ChangeState::Applied;
        cp.changes[index].set_intended(None);
        let (added, removed) = line_changes(expected.unwrap_or_default(), text);
        if let Ok(mut lines) = self.lines.lock() {
            lines.0 = lines.0.saturating_add(added);
            lines.1 = lines.1.saturating_add(removed);
        }
        self.persist(cp).map_err(|err| {
            Error::Uncertain(format!("file replaced but result journal failed: {err}"))
        })
    }

    pub fn resolve_edit(&self, path: &Path, executed: bool) -> Result<()> {
        let candidate = self.root.join(path);
        let parent = candidate
            .parent()
            .ok_or_else(|| Error::Workspace("missing parent".into()))?
            .canonicalize()?;
        let target = parent.join(
            candidate
                .file_name()
                .ok_or_else(|| Error::Workspace("missing filename".into()))?,
        );
        let relative = target
            .strip_prefix(&self.root)
            .map_err(|_| Error::Workspace("resolution outside workspace".into()))?;
        let resolved = self.resolve(relative)?;
        let actual = image(&resolved)?;
        let mut guard = self
            .current
            .lock()
            .map_err(|_| Error::Workspace("checkpoint lock poisoned".into()))?;
        let cp = guard
            .as_mut()
            .ok_or_else(|| Error::Workspace("no active checkpoint".into()))?;
        let Some(index) = cp.changes.iter().position(|change| change.path == relative) else {
            return Ok(());
        };
        let change = &mut cp.changes[index];
        if change.state == ChangeState::Intent {
            if executed {
                let intended = change.intended_bytes().map(Cow::into_owned);
                if intended.is_none()
                    || actual.as_ref().map(|image| image.bytes().into_owned()) != intended
                {
                    return Err(Error::Workspace(
                        "current file does not match the recorded edit intent; inspect manually"
                            .into(),
                    ));
                }
                change.after = actual;
                change.restored = None;
                change.state = ChangeState::Applied;
                change.set_intended(None);
            } else {
                if actual != change.after {
                    return Err(Error::Workspace(
                        "cannot declare not-run: file differs from the pre-execution snapshot"
                            .into(),
                    ));
                }
                if !change.external && change.before == change.after {
                    cp.changes.remove(index);
                } else {
                    change.state = ChangeState::Applied;
                    change.set_intended(None);
                }
            }
        } else if !executed || change.state != ChangeState::Applied || actual != change.after {
            return Err(Error::Workspace(
                "checkpoint contradicts this resolution; inspect manually".into(),
            ));
        }
        self.persist(cp)
    }

    /// Whether an interrupted edit of `path` happened, as far as the checkpoint can
    /// tell, and settles its entry: `Some(true)` when the file holds the recorded
    /// intent, `Some(false)` when it still holds the earlier content, `None` without a
    /// recorded intent or when the file holds neither.
    pub fn settle_edit(&self, path: &Path) -> Option<bool> {
        let relative = path.strip_prefix(&self.root).unwrap_or(path);
        let intent = {
            let guard = self.current.lock().ok()?;
            guard
                .as_ref()?
                .changes
                .iter()
                .any(|change| change.path == relative && change.state == ChangeState::Intent)
        };
        if !intent {
            return None;
        }
        if self.resolve_edit(path, true).is_ok() {
            Some(true)
        } else if self.resolve_edit(path, false).is_ok() {
            Some(false)
        } else {
            None
        }
    }

    /// Identifies the current task's file-tool results; `None` when nothing changed.
    pub fn fingerprint(&self) -> Result<Option<u64>> {
        use std::hash::{Hash, Hasher};
        let guard = self
            .current
            .lock()
            .map_err(|_| Error::Workspace("checkpoint lock poisoned".into()))?;
        let Some(cp) = guard.as_ref() else {
            return Ok(None);
        };
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        let mut changed = false;
        for change in cp
            .changes
            .iter()
            .filter(|change| change.before != change.after)
        {
            changed = true;
            change.path.hash(&mut hasher);
            change
                .after
                .as_ref()
                .map(|image| image.bytes())
                .hash(&mut hasher);
        }
        Ok(changed.then(|| hasher.finish()))
    }

    /// Workspace-relative paths the current task's file tools changed.
    pub fn changed_paths(&self) -> Result<Vec<PathBuf>> {
        let guard = self
            .current
            .lock()
            .map_err(|_| Error::Workspace("checkpoint lock poisoned".into()))?;
        Ok(guard.as_ref().map_or_else(Vec::new, |cp| {
            cp.changes
                .iter()
                .filter(|change| change.before != change.after)
                .map(|change| change.path.clone())
                .collect()
        }))
    }

    /// Changed paths the current task's file tools created that are gone again, usually
    /// scratch scripts removed in the shell. Files the project had before are not included.
    pub fn deleted_scratch_paths(&self) -> Result<Vec<PathBuf>> {
        let guard = self
            .current
            .lock()
            .map_err(|_| Error::Workspace("checkpoint lock poisoned".into()))?;
        Ok(guard.as_ref().map_or_else(Vec::new, |cp| {
            cp.changes
                .iter()
                .filter(|change| change.before.is_none() && change.after.is_some())
                .filter(|change| {
                    std::fs::symlink_metadata(self.root.join(&change.path))
                        .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
                })
                .map(|change| change.path.clone())
                .collect()
        }))
    }

    /// Shell commands may have changed files this task (not in the checkpoint).
    pub fn shell_effects(&self) -> bool {
        self.current
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|cp| cp.shell_effects))
            .unwrap_or(false)
    }

    pub fn note_shell(&self) -> Result<()> {
        if self.note_shell_if_active()? {
            Ok(())
        } else {
            Err(Error::Workspace("no active checkpoint".into()))
        }
    }

    /// A manual server connection can precede the first task.
    pub(crate) fn note_shell_if_active(&self) -> Result<bool> {
        let mut guard = self
            .current
            .lock()
            .map_err(|_| Error::Workspace("checkpoint lock poisoned".into()))?;
        let Some(cp) = guard.as_mut() else {
            return Ok(false);
        };
        cp.shell_effects = true;
        self.persist(cp)?;
        Ok(true)
    }

    pub fn diff(&self) -> Result<String> {
        let guard = self
            .current
            .lock()
            .map_err(|_| Error::Workspace("checkpoint lock poisoned".into()))?;
        let Some(cp) = guard.as_ref() else {
            return Ok("本任务还没有检查点（文件工具未改动任何文件）。\n".into());
        };
        let mut result = String::from("文件工具记录的改动（不是完整的 Git/工作区 diff）：\n");
        for change in &cp.changes {
            let path = self.resolve(&change.path)?;
            let current = image(&path)?;
            if change.external || current != change.after {
                result.push_str(&format!(
                    "注意：{} 含外部改动，以下差异不全是文件工具产生的。\n",
                    crate::paths::display(&change.path)
                ));
            }
            // Bytes that are not text in any encoding we read (PNG output) get a summary line.
            let binary = |image: &Option<Image>| {
                image
                    .as_ref()
                    .is_some_and(|image| image.raw.is_some() && image.decoded().is_none())
            };
            if binary(&change.before) || binary(&current) {
                let size = |image: &Option<Image>| {
                    image.as_ref().map_or("absent".to_owned(), |image| {
                        format!("{} bytes", image.bytes().len())
                    })
                };
                result.push_str(&format!(
                    "Binary file {} changed: {} -> {}\n",
                    change.path.to_string_lossy(),
                    size(&change.before),
                    size(&current)
                ));
                continue;
            }
            let before = change
                .before
                .as_ref()
                .map_or(Cow::Borrowed(""), |image| image.diff_text());
            let after = current
                .as_ref()
                .map_or(Cow::Borrowed(""), |image| image.diff_text());
            result.push_str(
                &TextDiff::from_lines(before.as_ref(), after.as_ref())
                    .unified_diff()
                    .header(
                        &format!("before/{}", change.path.to_string_lossy()),
                        &format!("current/{}", change.path.to_string_lossy()),
                    )
                    .to_string(),
            );
            if result.len() > 256 * 1024 {
                result.truncate(result.floor_char_boundary(256 * 1024));
                result.push_str("\n[diff truncated]\n");
                break;
            }
        }
        if cp.changes.is_empty() {
            result.push_str("没有记录到改动。\n");
        }
        if cp.shell_effects {
            result.push_str("警告：Shell 命令的效果没有完整记录，也不会回滚。请另外检查 git diff 和未跟踪文件。\n");
        }
        Ok(result)
    }

    fn check_clean(&self, change: &Change) -> Result<()> {
        if change.state != ChangeState::Applied {
            return Err(Error::Workspace(format!(
                "{} 的编辑未确认或已撤销；请手动核对文件，未决调用用 /status 和 /resolve 处理",
                crate::paths::display(&change.path)
            )));
        }
        if change.external || image(&self.resolve(&change.path)?)? != change.after {
            return Err(Error::Workspace(format!(
                "{} 含无法与工具编辑分离的外部改动；请手动核对，不自动回滚或用作改前基准",
                crate::paths::display(&change.path)
            )));
        }
        Ok(())
    }

    // Git prunes empty parents when it removes a file.
    fn resolve_restored(&self, relative: &Path) -> Result<Option<PathBuf>> {
        match self.resolve(relative) {
            Ok(path) => Ok(Some(path)),
            Err(Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    // Git can restore files larger than an edit image.
    fn restore_digest(&self, relative: &Path) -> Result<Option<[u8; 32]>> {
        let Some(path) = self.resolve_restored(relative)? else {
            return Ok(None);
        };
        let mut file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let permissions = file.metadata()?.permissions();
        let mut hash = Sha256::new();
        hash.update([permissions.readonly() as u8]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            hash.update(permissions.mode().to_le_bytes());
        }
        std::io::copy(&mut file, &mut hash)?;
        Ok(Some(hash.finalize().into()))
    }

    /// A snapshot may predate the active task. Check the latest recorded result
    /// for each path, and never cross a known mixed edit in an earlier task.
    pub(crate) fn check_restore(
        &self,
        checkpoints: &[String],
        planned: &[super::snapshot::Planned],
    ) -> Result<RestoreChecks> {
        let mut checks = RestoreChecks::default();
        let mut paths: HashMap<_, _> = planned
            .iter()
            .map(|item| (crate::paths::key(Path::new(&item.path)), Some(item)))
            .collect();
        if paths.is_empty() {
            return Ok(checks);
        }
        let mut check = |cp: &Checkpoint| -> Result<()> {
            if !cp.undone {
                for change in &cp.changes {
                    let key = crate::paths::key(&change.path);
                    let Some(item) = paths.get_mut(&key) else {
                        continue;
                    };
                    if change.external || change.state == ChangeState::Intent {
                        self.check_clean(change)?;
                    }
                    let Some(item) = item.take() else {
                        continue;
                    };
                    if item.action == "nested" {
                        continue;
                    }
                    if let Some(stamp) = &change.restored
                        && change.state == ChangeState::Applied
                    {
                        if stamp.blob != item.current_blob
                            || stamp.disk != self.restore_digest(&change.path)?
                        {
                            return Err(Error::Workspace(format!(
                                "{} 在 Git 恢复后又有外部改动；请手动核对，不自动回滚",
                                crate::paths::display(&change.path)
                            )));
                        }
                    } else {
                        self.check_clean(change)?;
                    }
                    checks
                        .0
                        .entry(cp.id.clone())
                        .or_default()
                        .push((change.path.clone(), item.target_blob.clone()));
                }
            }
            Ok(())
        };
        let active = {
            let guard = self
                .current
                .lock()
                .map_err(|_| Error::Workspace("checkpoint lock poisoned".into()))?;
            if let Some(cp) = guard.as_ref() {
                check(cp)?;
            }
            guard.as_ref().map(|cp| cp.id.clone())
        };
        for id in checkpoints
            .iter()
            .rev()
            .filter(|id| Some(*id) != active.as_ref())
        {
            check(&self.load_checkpoint(id)?)?;
        }
        Ok(checks)
    }

    pub(crate) fn record_restore(&self, checks: RestoreChecks) -> Result<()> {
        let mut guard = self
            .current
            .lock()
            .map_err(|_| Error::Workspace("checkpoint lock poisoned".into()))?;
        for (id, paths) in checks.0 {
            let active = guard.as_mut().filter(|cp| cp.id == id);
            let mut cp = match &active {
                Some(cp) => (**cp).clone(),
                None => self.load_checkpoint(&id)?,
            };
            for (path, blob) in paths {
                let change = cp
                    .changes
                    .iter_mut()
                    .find(|c| c.path == path)
                    .ok_or_else(|| Error::Workspace("恢复期间检查点已变更".into()))?;
                change.restored = Some(RestoreStamp {
                    blob,
                    disk: self.restore_digest(&path)?,
                });
                change.reread = None;
            }
            self.persist(&cp)?;
            if let Some(active) = active {
                *active = cp;
            }
        }
        Ok(())
    }

    fn preflight(&self, cp: &Checkpoint) -> Result<()> {
        if cp.undone {
            return Err(Error::Workspace(
                "这个检查点已经撤销过了；/undo list 可查看更早的 Git 快照".into(),
            ));
        }
        for change in &cp.changes {
            if change.state != ChangeState::Reverted {
                self.check_clean(change)?;
            }
        }
        Ok(())
    }

    pub fn undo_preview(&self) -> Result<String> {
        let guard = self
            .current
            .lock()
            .map_err(|_| Error::Workspace("checkpoint lock poisoned".into()))?;
        let cp = guard
            .as_ref()
            .ok_or_else(|| Error::Workspace("本任务没有可撤销的文件工具改动".into()))?;
        self.preflight(cp)?;
        let mut output = format!("回滚检查点 {}：\n", cp.id);
        for change in &cp.changes {
            if change.state == ChangeState::Applied {
                output.push_str(&format!(
                    "  {} {}\n",
                    if change.before.is_some() {
                        "恢复"
                    } else {
                        "删除新建的文件"
                    },
                    change.path.to_string_lossy()
                ));
            }
        }
        if cp.shell_effects {
            output.push_str("警告：Shell 命令的效果不会恢复，这里只回滚文件工具的改动。\n");
        }
        output.push_str("输入 /undo confirm 执行回滚（执行前会再次核对当前文件内容）。\n");
        Ok(output)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Puts back files a crashed regression check of cove before 0.9.0 left at their
    /// baseline (`<data>/checkpoints/swap-<project>.json`). A file whose content is no
    /// longer that baseline is left alone and the journal kept. `None` when no journal.
    pub fn recover_legacy_swap(&self) -> Option<String> {
        #[derive(Deserialize)]
        struct Journal {
            version: u32,
            root: PathBuf,
            files: Vec<SwapFile>,
        }
        #[derive(Deserialize)]
        struct SwapFile {
            path: PathBuf,
            current: String,
            baseline: String,
        }
        let journal_path = self.store.root().join("checkpoints").join(format!(
            "swap-{}.json",
            crate::agents::lifecycle::project_key(&self.root)
        ));
        if !journal_path.is_file() {
            return None;
        }
        let kept = |why: String| {
            Some(format!(
                "旧版本的回归检查中断时留下了基线交换记录，{why}；请手动核对后删除 {}",
                crate::paths::display(&journal_path)
            ))
        };
        let journal: Journal = match read_json(&journal_path) {
            Ok(journal) => journal,
            Err(err) => return kept(format!("无法读取（{err}）")),
        };
        if journal.version != 1 || crate::paths::key(&journal.root) != crate::paths::key(&self.root)
        {
            return kept("记录不属于当前工作区".into());
        }
        let mut drifted = Vec::new();
        let mut restored = 0;
        for file in &journal.files {
            let Ok(resolved) = self.resolve(&file.path) else {
                drifted.push(crate::paths::display(&file.path));
                continue;
            };
            let actual = image(&resolved).ok().flatten().map(|image| image.text);
            if actual.as_deref() == Some(file.current.as_str()) {
                continue;
            }
            if actual.as_deref() == Some(file.baseline.as_str())
                && replace_file(&resolved, Some(&file.baseline), Some(&file.current)).is_ok()
            {
                restored += 1;
            } else {
                drifted.push(crate::paths::display(&file.path));
            }
        }
        if !drifted.is_empty() {
            return kept(format!(
                "{} 已被改动，未自动恢复（另恢复了 {restored} 个文件）",
                drifted.join("、")
            ));
        }
        if let Err(err) = std::fs::remove_file(&journal_path) {
            return kept(format!("已恢复 {restored} 个文件，但记录删除失败（{err}）"));
        }
        Some(format!(
            "已恢复旧版本回归检查中断时留在基线内容的 {restored} 个文件（共记录 {} 个）",
            journal.files.len()
        ))
    }

    /// Content of `relative` before the current task first changed it: `Ok(None)` when the
    /// task created it; an error when untracked, uncertain or mixed with external edits.
    pub fn baseline(&self, relative: &Path) -> Result<Option<String>> {
        let guard = self
            .current
            .lock()
            .map_err(|_| Error::Workspace("checkpoint lock poisoned".into()))?;
        let cp = guard
            .as_ref()
            .ok_or_else(|| Error::Workspace("no active checkpoint".into()))?;
        let change = cp
            .changes
            .iter()
            .find(|change| change.path == relative)
            .ok_or_else(|| {
                Error::Workspace(format!(
                    "{} was not changed by file tools in this task; no baseline",
                    relative.to_string_lossy()
                ))
            })?;
        self.check_clean(change)?;
        Ok(change.before.as_ref().map(|image| image.text.clone()))
    }

    /// Raw bytes of `relative` before the current task first changed it: `Ok(None)` when the
    /// task created it; an error when untracked, uncertain or mixed with external edits.
    pub fn baseline_bytes(&self, relative: &Path) -> Result<Option<Vec<u8>>> {
        let guard = self
            .current
            .lock()
            .map_err(|_| Error::Workspace("checkpoint lock poisoned".into()))?;
        let cp = guard
            .as_ref()
            .ok_or_else(|| Error::Workspace("no active checkpoint".into()))?;
        let change = cp
            .changes
            .iter()
            .find(|change| change.path == relative)
            .ok_or_else(|| {
                Error::Workspace(format!(
                    "{} was not changed by file tools in this task; no baseline",
                    relative.to_string_lossy()
                ))
            })?;
        self.check_clean(change)?;
        Ok(change.before.as_ref().map(|image| image.bytes().to_vec()))
    }

    /// What it takes to put the project back as it was before the current task's file-tool
    /// changes: the before-bytes of each changed file (including GBK/binary), and the files
    /// the task created. `None` for uncertain edits or external changes.
    /// Created files that are gone again are skipped.
    pub fn task_baseline(&self) -> Result<Option<TaskBaseline>> {
        let guard = self
            .current
            .lock()
            .map_err(|_| Error::Workspace("checkpoint lock poisoned".into()))?;
        let Some(cp) = guard.as_ref() else {
            return Ok(None);
        };
        let mut baseline = TaskBaseline::default();
        for change in &cp.changes {
            if change.external || change.state != ChangeState::Applied {
                return Ok(None);
            }
            let Ok(current) = self.resolve(&change.path).and_then(|path| image(&path)) else {
                return Ok(None);
            };
            if current != change.after && (change.before.is_some() || current.is_some()) {
                return Ok(None);
            }
            if change.before == change.after {
                continue;
            }
            match (&change.before, current) {
                (None, None) => {}
                (None, Some(_)) => baseline.created.push(change.path.clone()),
                (Some(before), Some(_)) => {
                    baseline
                        .files
                        .push((change.path.clone(), before.bytes().to_vec()));
                }
                (Some(_), None) => return Ok(None),
            }
        }
        Ok(Some(baseline))
    }

    pub fn undo(&self) -> Result<()> {
        let mut guard = self
            .current
            .lock()
            .map_err(|_| Error::Workspace("checkpoint lock poisoned".into()))?;
        let cp = guard
            .as_mut()
            .ok_or_else(|| Error::Workspace("本任务没有可撤销的文件工具改动".into()))?;
        self.preflight(cp)?;
        for index in (0..cp.changes.len()).rev() {
            let change = &cp.changes[index];
            if change.state == ChangeState::Reverted {
                continue;
            }
            let path = self.resolve(&change.path)?;
            if image(&path)? != change.after {
                return Err(Error::Workspace(
                    "回滚过程中文件被改动；已完成的恢复都有记录，请检查后重试 /undo".into(),
                ));
            }
            replace_file_bytes(
                &path,
                change.after.as_ref().map(|image| image.bytes()).as_deref(),
                change.before.as_ref().map(|image| image.bytes()).as_deref(),
            )?;
            if let Some(before) = &change.before {
                let mut permissions = std::fs::metadata(&path)?.permissions();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Some(mode) = before.mode {
                        permissions.set_mode(mode);
                    }
                }
                #[cfg(not(unix))]
                permissions.set_readonly(before.readonly);
                std::fs::set_permissions(&path, permissions)?;
            }
            cp.changes[index].state = ChangeState::Reverted;
            self.persist(cp)?;
        }
        // Deepest first; a directory something else now uses is not empty and stays.
        for dir in cp.created_dirs.iter().rev() {
            if dir
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
            {
                let _ = std::fs::remove_dir(self.root.join(dir));
            }
        }
        cp.undone = true;
        self.persist(cp)
    }
}

/// Lines added and removed from `before` to `after`; binary content counts nothing.
fn line_changes(before: &[u8], after: &[u8]) -> (u64, u64) {
    let (Ok(before), Ok(after)) = (std::str::from_utf8(before), std::str::from_utf8(after)) else {
        return (0, 0);
    };
    let mut changes = (0, 0);
    for change in similar::TextDiff::from_lines(before, after).iter_all_changes() {
        match change.tag() {
            similar::ChangeTag::Insert => changes.0 += 1,
            similar::ChangeTag::Delete => changes.1 += 1,
            similar::ChangeTag::Equal => {}
        }
    }
    changes
}

pub fn replace_file(path: &Path, expected: Option<&str>, text: Option<&str>) -> Result<()> {
    replace_file_bytes(path, expected.map(str::as_bytes), text.map(str::as_bytes))
}

/// Atomic replacement of `path` (or removal for `None`) when it still holds `expected`.
pub fn replace_file_bytes(path: &Path, expected: Option<&[u8]>, text: Option<&[u8]>) -> Result<()> {
    if text.is_some_and(|text| !within_limit(text)) {
        return Err(Error::Workspace("new content exceeds 1 MiB".into()));
    }
    let current = image(path)?;
    if current.as_ref().map(|image| image.bytes()).as_deref() != expected {
        return Err(Error::Workspace("file changed before replacement".into()));
    }
    let Some(text) = text else {
        if current.is_some() {
            std::fs::remove_file(path)?;
        }
        return Ok(());
    };
    let mut temporary = tempfile::NamedTempFile::new_in(
        path.parent()
            .ok_or_else(|| Error::Workspace("missing parent".into()))?,
    )?;
    if current.is_some() {
        temporary
            .as_file()
            .set_permissions(std::fs::metadata(path)?.permissions())?;
    }
    temporary.write_all(text)?;
    temporary.as_file().sync_all()?;
    if image(path)? != current {
        return Err(Error::Workspace("file changed during replacement".into()));
    }
    if current.is_some() {
        crate::persist::replace_with(temporary, path)?;
    } else {
        temporary
            .persist_noclobber(path)
            .map_err(|err| Error::Io(err.error))?;
    }
    Ok(())
}
