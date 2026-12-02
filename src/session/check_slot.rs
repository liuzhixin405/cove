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
                .join(crate::agents::lifecycle::project_key(root)),
            command,
            queue: tokio::sync::Mutex::new(()),
        }
    }

    pub fn command(&self) -> &str {
        &self.command
    }

    /// The directory the command runs in.
    pub fn tree(&self) -> PathBuf {
        self.dir.join(TREE)
    }

    /// The source files of the workspace: what git tracks plus untracked files it does
    /// not ignore (`git ls-files --cached --others --exclude-standard`); outside a git
    /// repository, the files the ignore rules let through.
    async fn sources(&self, cancel: &CancellationToken) -> Result<Vec<String>> {
        let listed = crate::process::git::Git::new(&self.root)
            .args([
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ])
            .limit(64 * 1024 * 1024)
            .output(cancel)
            .await;
        match listed {
            Ok(output) if output.ok => {
                let mut seen = BTreeSet::new();
                Ok(output
                    .stdout
                    .split(|byte| *byte == 0)
                    .filter(|entry| !entry.is_empty())
                    .map(|entry| String::from_utf8_lossy(entry).into_owned())
                    .filter(|entry| seen.insert(entry.clone()))
                    .collect())
            }
            Err(Error::Cancelled) => Err(Error::Cancelled),
            _ => {
                let root = self.root.clone();
                Ok(tokio::task::spawn_blocking(move || {
                    crate::agents::writes::workspace_files(&root)
                })
                .await
                .unwrap_or_default())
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
        let sources = self.sources(&cancel).await?;
        let (root, dir, files, deleted) = (
            self.root.clone(),
            self.dir.clone(),
            files.to_vec(),
            deleted.to_vec(),
        );
        tokio::task::spawn_blocking(move || -> Result<()> {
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
            sync_into(&root, &dir, &stack, &sources)?;
            Ok(())
        })
        .await
        .map_err(|err| Error::Tool(format!("check slot sync panicked: {err}")))??;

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
        let sources = self.sources(&cancel).await?;
        let synced = {
            let (root, dir, stack) = (self.root.clone(), self.dir.clone(), stack.clone());
            tokio::task::spawn_blocking(move || sync_into(&root, &dir, &stack, &sources))
                .await
                .map_err(|err| Error::Tool(format!("check slot sync panicked: {err}")))??
        };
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
            if std::fs::remove_file(&dead).is_ok() {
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
            if !manifest.files.contains_key(&key) && std::fs::remove_file(&target).is_ok() {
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
            if std::fs::remove_file(&target).is_ok() {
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
                content: format!("check could not run: {err}"),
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
