use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::{
    domain::{Error, Result},
    extensions::identifier,
    persist::atomic_json,
    safety::permission::{Authorizer, Effect},
    session::new_id,
};

fn text(path: &Path, limit: usize) -> Result<String> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(Error::Tool(format!(
            "{} exceeds {limit} bytes",
            crate::paths::display(path)
        )));
    }
    String::from_utf8(bytes).map_err(|_| Error::Tool("extension data must be UTF-8".into()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Project,
    Global,
}

impl Scope {
    pub fn name(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Global => "global",
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum MemoryArgs {
    List {
        scope: Scope,
    },
    Search {
        scope: Scope,
        query: String,
    },
    Read {
        scope: Scope,
        id: String,
    },
    Add {
        scope: Scope,
        title: String,
        content: String,
        source: String,
    },
    Update {
        scope: Scope,
        id: String,
        title: String,
        content: String,
        source: String,
    },
    Delete {
        scope: Scope,
        id: String,
    },
}

/// Largest memory content.
pub const ENTRY_LIMIT: usize = 25 * 1024;
/// Largest total content of one scope.
pub const TOTAL_LIMIT: usize = 300 * 1024;
/// Most entries in one scope.
pub const ENTRIES_LIMIT: usize = 256;
const SOURCES_KEPT: usize = 8;
/// Share of a scope's limits at which cove suggests a cleanup (0089).
pub const NEAR_FULL: f64 = 0.8;

/// How much of one scope's limits its entries use.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Usage {
    pub entries: usize,
    /// Content bytes, counted as the limit counts them (titles excluded).
    pub bytes: usize,
}

impl Usage {
    pub fn of<'a>(entries: impl IntoIterator<Item = &'a Entry>) -> Self {
        entries
            .into_iter()
            .fold(Self::default(), |usage, entry| Self {
                entries: usage.entries + 1,
                bytes: usage.bytes + entry.content.len(),
            })
    }

    /// The larger of the two shares used, entries or bytes.
    pub fn ratio(&self) -> f64 {
        (self.entries as f64 / ENTRIES_LIMIT as f64).max(self.bytes as f64 / TOTAL_LIMIT as f64)
    }

    pub fn near_full(&self) -> bool {
        self.ratio() >= NEAR_FULL
    }

    /// `212 条，224 KiB / 300 KiB，已用 83%`.
    pub fn summary(&self) -> String {
        format!(
            "{} 条（上限 {ENTRIES_LIMIT}），{} KiB / {} KiB，已用 {:.0}%",
            self.entries,
            self.bytes / 1024,
            TOTAL_LIMIT / 1024,
            self.ratio() * 100.0
        )
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceType {
    UserStatement,
    ModelInference,
}

/// What produced one revision of a memory: inputs, not proof of truth.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct ProvenanceSource {
    /// "tool", "operator", "extraction" or "dream".
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session: String,
    /// 1-based inclusive message range of the source transcript window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<(usize, usize)>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub transcript_hash: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub evidence: String,
    #[serde(default)]
    pub at: u64,
    /// Hash of the content this source produced; differs after an external edit.
    #[serde(default)]
    pub content_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_type: Option<EvidenceType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<Scope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_at: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub version: u32,
    pub id: String,
    pub title: String,
    pub content: String,
    pub source: String,
    #[serde(default)]
    pub created: u64,
    #[serde(default)]
    pub updated: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provenance: Vec<ProvenanceSource>,
}

pub fn content_hash(content: &str) -> String {
    format!("{:x}", Sha256::digest(content.as_bytes()))
}

/// Refuses content that looks like a credential; memories are injected into prompts.
pub fn screen(content: &str) -> Result<()> {
    static SECRET: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let pattern = SECRET.get_or_init(|| {
        regex::Regex::new(
            r"-----BEGIN [A-Z ]*PRIVATE KEY-----|\bsk-[A-Za-z0-9_-]{20,}|\bAKIA[0-9A-Z]{16}\b|\bgh[pousr]_[A-Za-z0-9]{30,}|\bxox[abprs]-[A-Za-z0-9-]{10,}|\bAIza[0-9A-Za-z_-]{30,}",
        )
        .expect("valid secret pattern")
    });
    if pattern.is_match(content) {
        return Err(Error::Tool(
            "memory content looks like a credential; secrets are never stored".into(),
        ));
    }
    Ok(())
}

pub struct Memory {
    project: PathBuf,
    global: PathBuf,
    authorizer: Arc<dyn Authorizer>,
}

pub(crate) struct RestoreSnapshot {
    pub(crate) entry: Entry,
    pub(crate) current: Option<Entry>,
    backup_hash: String,
    current_hash: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeRequest {
    pub(crate) survivor: String,
    pub(crate) duplicate: String,
    pub(crate) survivor_revision: String,
    pub(crate) duplicate_revision: String,
    pub(crate) title: String,
    pub(crate) content: String,
    pub(crate) source: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DreamUpdate {
    pub(crate) id: String,
    pub(crate) revision: String,
    pub(crate) title: String,
    pub(crate) content: String,
    pub(crate) source: String,
}

pub(crate) enum RestoreFailure {
    Rejected(Error),
    Write(Error),
}

impl From<Error> for RestoreFailure {
    fn from(error: Error) -> Self {
        Self::Rejected(error)
    }
}

impl From<std::io::Error> for RestoreFailure {
    fn from(error: std::io::Error) -> Self {
        Self::Rejected(error.into())
    }
}

impl Memory {
    pub(crate) fn revision(entry: &Entry) -> Result<String> {
        Ok(content_hash(&serde_json::to_string(entry)?))
    }

    pub(crate) fn update_dream(
        &self,
        request: &DreamUpdate,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let scope = Scope::Project;
        let _lock = self.lock(scope)?;
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let current = self.read(scope, &request.id)?;
        if Self::revision(&current)? != request.revision {
            return Err(Error::Tool(
                "memory changed since it was read; review again".into(),
            ));
        }
        if current.provenance.is_empty()
            || current
                .provenance
                .iter()
                .any(|source| source.evidence_type != Some(EvidenceType::ModelInference))
        {
            return Err(Error::Tool(
                "dream cannot replace user statements or unknown evidence; review manually".into(),
            ));
        }
        if current.provenance.len() >= SOURCES_KEPT {
            return Err(Error::Tool(
                "update would discard provenance; review manually".into(),
            ));
        }
        let others = self
            .entries(scope)?
            .iter()
            .filter(|entry| entry.id != request.id)
            .map(|entry| entry.content.len())
            .sum();
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        self.write(
            scope,
            Some(current),
            request.id.clone(),
            request.title.clone(),
            request.content.clone(),
            request.source.clone(),
            ProvenanceSource {
                kind: "dream".into(),
                evidence: crate::text::clip(&request.source, 256, crate::text::TRUNCATED),
                ..ProvenanceSource::default()
            },
            others,
        )
    }

    pub(crate) fn merge_project(
        &self,
        request: &MergeRequest,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let scope = Scope::Project;
        let _lock = self.lock(scope)?;
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if request.survivor == request.duplicate {
            return Err(Error::Tool("cannot merge a memory into itself".into()));
        }
        let mut survivor = self.read(scope, &request.survivor)?;
        let duplicate = self.read(scope, &request.duplicate)?;
        if Self::revision(&survivor)? != request.survivor_revision
            || Self::revision(&duplicate)? != request.duplicate_revision
        {
            return Err(Error::Tool(
                "memory changed since it was read; review again".into(),
            ));
        }
        if survivor.content.trim().is_empty()
            || duplicate.content.trim().is_empty()
            || !request.content.contains(survivor.content.trim())
            || !request.content.contains(duplicate.content.trim())
        {
            return Err(Error::Tool(
                "merge must retain both original contents; review manually".into(),
            ));
        }
        for source in &duplicate.provenance {
            if !survivor.provenance.contains(source) {
                survivor.provenance.push(source.clone());
            }
        }
        let evidence = format!(
            "merged from {}; original source: {}",
            duplicate.id,
            crate::text::clip(&duplicate.source, 512, crate::text::TRUNCATED)
        );
        screen(&evidence)?;
        survivor.provenance.push(ProvenanceSource {
            kind: "merge_input".into(),
            evidence,
            at: duplicate.updated,
            content_hash: content_hash(&duplicate.content),
            scope: Some(scope),
            project: self
                .project
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned),
            ..ProvenanceSource::default()
        });
        if survivor.provenance.len() >= SOURCES_KEPT {
            return Err(Error::Tool(
                "merge would discard provenance; review manually".into(),
            ));
        }
        let entries = self.entries(scope)?;
        let others = entries
            .iter()
            .filter(|entry| entry.id != survivor.id)
            .map(|entry| entry.content.len())
            .sum();
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        self.write(
            scope,
            Some(survivor),
            request.survivor.clone(),
            request.title.clone(),
            request.content.clone(),
            request.source.clone(),
            ProvenanceSource {
                kind: "dream".into(),
                evidence: "merged project memories".into(),
                ..ProvenanceSource::default()
            },
            others,
        )?;
        std::fs::remove_file(self.path(scope, &request.duplicate)?).map_err(|error| {
            Error::Tool(format!(
                "survivor was updated but duplicate was not removed; inspect both entries: {error}"
            ))
        })?;
        Ok(json!({"merged":request.survivor,"removed":request.duplicate}))
    }

    pub fn new(data: &Path, root: &Path, authorizer: Arc<dyn Authorizer>) -> Result<Self> {
        let root = root.canonicalize()?;
        if !root.is_dir() {
            return Err(Error::Tool("memory workspace must be a directory".into()));
        }
        let hash = format!("{:x}", Sha256::digest(root.as_os_str().as_encoded_bytes()));
        let memory = Self {
            project: data.join("memory").join(hash),
            global: data.join("memory").join("global"),
            authorizer,
        };
        std::fs::create_dir_all(&memory.project)?;
        std::fs::create_dir_all(&memory.global)?;
        Ok(memory)
    }

    /// Same directories, a different authorizer (the dream run's memory-only one).
    pub fn with_authorizer(&self, authorizer: Arc<dyn Authorizer>) -> Self {
        Self {
            project: self.project.clone(),
            global: self.global.clone(),
            authorizer,
        }
    }

    pub fn directory(&self, scope: Scope) -> &Path {
        match scope {
            Scope::Project => &self.project,
            Scope::Global => &self.global,
        }
    }

    pub async fn authorize(&self, args: &MemoryArgs, cancel: CancellationToken) -> Result<()> {
        let effect = match args {
            MemoryArgs::Add { scope, .. }
            | MemoryArgs::Update { scope, .. }
            | MemoryArgs::Delete { scope, .. } => Effect::Write(self.directory(*scope).into()),
            _ => Effect::Read,
        };
        self.authorizer.authorize(effect, cancel).await
    }

    /// Authorizes an operator or background write into `scope`.
    pub async fn authorize_write(&self, scope: Scope, cancel: CancellationToken) -> Result<()> {
        self.authorizer
            .authorize(Effect::Write(self.directory(scope).into()), cancel)
            .await
    }

    fn path(&self, scope: Scope, id: &str) -> Result<PathBuf> {
        if !identifier(id) {
            return Err(Error::Tool("invalid memory ID".into()));
        }
        let path = self.directory(scope).join(format!("{id}.json"));
        if let Ok(meta) = std::fs::symlink_metadata(&path)
            && (!meta.is_file() || meta.file_type().is_symlink())
        {
            return Err(Error::Tool("memory must be a regular file".into()));
        }
        Ok(path)
    }

    fn read(&self, scope: Scope, id: &str) -> Result<Entry> {
        let path = self.path(scope, id)?;
        let mut entry: Entry = serde_json::from_str(&text(&path, 128 * 1024)?)?;
        if entry.version != 1 || entry.id != id {
            return Err(Error::Tool("memory identity/version mismatch".into()));
        }
        if entry.updated == 0 {
            entry.updated = std::fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |time| time.as_secs());
        }
        Ok(entry)
    }

    /// Cross-process write lock of one scope; waits up to five seconds.
    pub(crate) fn lock(&self, scope: Scope) -> Result<std::fs::File> {
        crate::persist::try_lock(
            &self.directory(scope).join(".lock"),
            std::time::Duration::from_secs(5),
            |err| Error::Tool(format!("memory scope is busy or cannot be locked: {err}")),
        )
    }

    fn restore_snapshot_locked(&self, backup: &Path, id: &str) -> Result<RestoreSnapshot> {
        let scope = Scope::Project;
        let current_path = self.path(scope, id)?;
        let backup_path = backup.join(format!("{id}.json"));
        let metadata = std::fs::symlink_metadata(&backup_path)?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(Error::Tool("backup entry must be a regular file".into()));
        }
        let backup_text = text(&backup_path, 128 * 1024)?;
        let entry: Entry = serde_json::from_str(&backup_text)?;
        if entry.version != 1 || entry.id != id {
            return Err(Error::Tool(
                "backup memory identity/version mismatch".into(),
            ));
        }
        let (current, current_hash) = if current_path.try_exists()? {
            let current_text = text(&current_path, 128 * 1024)?;
            let entry: Entry = serde_json::from_str(&current_text)?;
            if entry.version != 1 || entry.id != id {
                return Err(Error::Tool(
                    "current memory identity/version mismatch".into(),
                ));
            }
            (Some(entry), Some(content_hash(&current_text)))
        } else {
            (None, None)
        };
        Ok(RestoreSnapshot {
            entry,
            current,
            backup_hash: content_hash(&backup_text),
            current_hash,
        })
    }

    pub(crate) fn preview_restore_entry(&self, backup: &Path, id: &str) -> Result<RestoreSnapshot> {
        let _lock = self.lock(Scope::Project)?;
        self.restore_snapshot_locked(backup, id)
    }

    pub(crate) fn restore_entry(
        &self,
        backup: &Path,
        id: &str,
        preview: &RestoreSnapshot,
    ) -> std::result::Result<(), RestoreFailure> {
        let scope = Scope::Project;
        let _lock = self.lock(scope)?;
        let current = self.restore_snapshot_locked(backup, id)?;
        if current.backup_hash != preview.backup_hash
            || current.current_hash != preview.current_hash
        {
            return Err(
                Error::Tool("memory or backup changed since preview; review again".into()).into(),
            );
        }
        let entry = &current.entry;
        if entry.title.trim().is_empty()
            || entry.title.len() > 256
            || entry.content.trim().is_empty()
            || entry.content.len() > ENTRY_LIMIT
            || entry.source.trim().is_empty()
            || entry.source.len() > 1024
        {
            return Err(Error::Tool("backup memory exceeds limits or is invalid".into()).into());
        }
        screen(&entry.title)?;
        screen(&entry.content)?;
        let mut count = 0;
        let mut bytes = entry.content.len();
        for (scanned, file) in std::fs::read_dir(self.directory(scope))?.enumerate() {
            if scanned >= 512 {
                return Err(Error::Tool("memory directory exceeds 512 files".into()).into());
            }
            let path = file?.path();
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            let other_id = path
                .file_stem()
                .and_then(|name| name.to_str())
                .ok_or_else(|| Error::Tool("invalid memory filename".into()))?;
            let other = self.read(scope, other_id)?;
            if other_id != id {
                count += 1;
                bytes += other.content.len();
            }
        }
        if count >= ENTRIES_LIMIT || bytes > TOTAL_LIMIT {
            return Err(Error::Tool("restored memory would exceed scope limits".into()).into());
        }
        atomic_json(&self.path(scope, id)?, entry).map_err(RestoreFailure::Write)?;
        Ok(())
    }

    /// Every readable entry of `scope`, sorted by ID; unreadable files are skipped.
    pub fn entries(&self, scope: Scope) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        for (scanned, file) in std::fs::read_dir(self.directory(scope))?.enumerate() {
            if scanned >= 512 {
                return Err(Error::Tool("memory directory exceeds 512 files".into()));
            }
            let path = file?.path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if let Ok(entry) = self.read(scope, id) {
                entries.push(entry);
            }
            if entries.len() > ENTRIES_LIMIT {
                return Err(Error::Tool("memory scope exceeds 256 entries".into()));
            }
        }
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(entries)
    }

    /// Both scopes, project first.
    pub fn all(&self) -> Result<Vec<(Scope, Entry)>> {
        let mut all: Vec<(Scope, Entry)> = self
            .entries(Scope::Project)?
            .into_iter()
            .map(|entry| (Scope::Project, entry))
            .collect();
        all.extend(
            self.entries(Scope::Global)?
                .into_iter()
                .map(|entry| (Scope::Global, entry)),
        );
        Ok(all)
    }

    /// BM25 (CJK-aware) with recency decay over `scopes`; best first.
    pub fn search(
        &self,
        scopes: &[Scope],
        query: &str,
        limit: usize,
    ) -> Result<Vec<(Scope, Entry, f64)>> {
        let mut candidates = Vec::new();
        for scope in scopes {
            candidates.extend(self.entries(*scope)?.into_iter().map(|e| (*scope, e)));
        }
        let documents: Vec<(String, u64)> = candidates
            .iter()
            .map(|(_, entry)| {
                (
                    format!("{}\n{}\n{}", entry.title, entry.content, entry.source),
                    entry.updated,
                )
            })
            .collect();
        let ranked = crate::memory::recall::rank(&documents, query, crate::session::now());
        let mut slots: Vec<Option<(Scope, Entry)>> = candidates.into_iter().map(Some).collect();
        Ok(ranked
            .into_iter()
            .take(limit)
            .filter_map(|(index, score)| {
                slots[index]
                    .take()
                    .map(|(scope, entry)| (scope, entry, score))
            })
            .collect())
    }

    /// Resolves a full ID or a unique prefix (at least 4 characters) in either scope.
    pub fn find(&self, reference: &str) -> Result<(Scope, Entry)> {
        if reference.len() < 4 {
            return Err(Error::Tool(
                "memory ID prefix needs at least 4 characters".into(),
            ));
        }
        let matches: Vec<_> = self
            .all()?
            .into_iter()
            .filter(|(_, entry)| entry.id.starts_with(reference))
            .collect();
        match <[_; 1]>::try_from(matches) {
            Ok([one]) => Ok(one),
            Err(matches) if matches.is_empty() => Err(Error::Tool("no memory with that ID".into())),
            Err(_) => Err(Error::Tool("ambiguous memory ID prefix".into())),
        }
    }

    /// The full ID of the entry in `scope` that `id` names: the ID itself, or the
    /// unique prefix the memory index shows.
    pub(crate) fn resolve(&self, scope: Scope, id: &str) -> Result<String> {
        if self.path(scope, id).is_ok_and(|path| path.is_file()) {
            return Ok(id.to_owned());
        }
        if id.len() < 4 {
            return Err(Error::Tool(
                "memory ID prefix needs at least 4 characters".into(),
            ));
        }
        let matches: Vec<String> = self
            .entries(scope)?
            .into_iter()
            .map(|entry| entry.id)
            .filter(|full| full.starts_with(id))
            .collect();
        match matches.as_slice() {
            [one] => Ok(one.clone()),
            [] => Err(Error::Tool(format!(
                "no {} memory with ID {id}",
                scope.name()
            ))),
            many => Err(Error::Tool(format!(
                "ambiguous memory ID prefix {id}: {}",
                many.join(", ")
            ))),
        }
    }

    fn list(&self, scope: Scope, query: Option<&str>, cancel: &CancellationToken) -> Result<Value> {
        if query.is_some_and(|q| q.trim().is_empty() || q.len() > 256) {
            return Err(Error::Tool("memory query must be 1..256 bytes".into()));
        }
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        Ok(match query {
            None => json!(
                self.entries(scope)?
                    .into_iter()
                    .map(|entry| json!({"id":entry.id,"title":entry.title,"source":entry.source}))
                    .collect::<Vec<_>>()
            ),
            Some(query) => json!(
                self.search(&[scope], query, 20)?
                    .into_iter()
                    .map(|(_, entry, score)| json!({"id":entry.id,"title":entry.title,"source":entry.source,
                        "score":(score * 1000.0).round() / 1000.0}))
                    .collect::<Vec<_>>()
            ),
        })
    }

    pub fn execute(&self, args: MemoryArgs, cancel: &CancellationToken) -> Result<Value> {
        self.execute_as(args, cancel, "tool")
    }

    /// `execute` with the provenance kind of writes ("tool", "dream", ...).
    pub fn execute_as(
        &self,
        args: MemoryArgs,
        cancel: &CancellationToken,
        kind: &str,
    ) -> Result<Value> {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let tool = |source: &str| ProvenanceSource {
            kind: kind.into(),
            evidence: source.chars().take(256).collect(),
            ..ProvenanceSource::default()
        };
        match args {
            MemoryArgs::List { scope } => self.list(scope, None, cancel),
            MemoryArgs::Search { scope, query } => self.list(scope, Some(&query), cancel),
            MemoryArgs::Read { scope, id } => {
                let id = self.resolve(scope, &id)?;
                Ok(serde_json::to_value(self.read(scope, &id)?)?)
            }
            MemoryArgs::Delete { scope, id } => self.remove(scope, &self.resolve(scope, &id)?),
            MemoryArgs::Add {
                scope,
                title,
                content,
                source,
            } => {
                let provenance = tool(&source);
                self.save(scope, None, title, content, source, provenance)
            }
            MemoryArgs::Update {
                scope,
                id,
                title,
                content,
                source,
            } => {
                let provenance = tool(&source);
                let id = self.resolve(scope, &id)?;
                self.save(scope, Some(id), title, content, source, provenance)
            }
        }
    }

    pub fn remove(&self, scope: Scope, id: &str) -> Result<Value> {
        let _lock = self.lock(scope)?;
        self.read(scope, id)?;
        std::fs::remove_file(self.path(scope, id)?)?;
        Ok(json!({"deleted":id}))
    }

    /// Adds a new entry (`id` = `None`) or replaces one, under the scope lock.
    pub fn save(
        &self,
        scope: Scope,
        id: Option<String>,
        title: String,
        content: String,
        source: String,
        provenance: ProvenanceSource,
    ) -> Result<Value> {
        let _lock = self.lock(scope)?;
        let existing = self.entries(scope)?;
        let previous = match &id {
            Some(id) => Some(self.read(scope, id)?),
            None if existing.len() >= ENTRIES_LIMIT => {
                return Err(Error::Tool("memory scope is full".into()));
            }
            None => None,
        };
        let id = id.unwrap_or_else(new_id);
        let others: usize = existing
            .iter()
            .filter(|entry| entry.id != id)
            .map(|entry| entry.content.len())
            .sum();
        self.write(
            scope, previous, id, title, content, source, provenance, others,
        )
    }

    /// Append-only write used by automatic extraction: content for an existing title
    /// is appended to it (never replacing it); a new title becomes a new entry.
    /// Returns `None` when the content is already present.
    pub fn append(
        &self,
        scope: Scope,
        title: &str,
        content: &str,
        provenance: ProvenanceSource,
    ) -> Result<Option<String>> {
        let _lock = self.lock(scope)?;
        let existing = self.entries(scope)?;
        let others = |id: &str| -> usize {
            existing
                .iter()
                .filter(|entry| entry.id != id)
                .map(|entry| entry.content.len())
                .sum()
        };
        let source = format!("automatic {}", provenance.kind);
        if let Some(entry) = existing
            .iter()
            .find(|entry| entry.title.trim().eq_ignore_ascii_case(title.trim()))
        {
            if entry.content.contains(content.trim()) {
                return Ok(None);
            }
            let merged = format!("{}\n\n{}", entry.content.trim_end(), content.trim());
            let id = entry.id.clone();
            let total = others(&id);
            self.write(
                scope,
                Some(entry.clone()),
                id.clone(),
                entry.title.clone(),
                merged,
                entry.source.clone(),
                provenance,
                total,
            )?;
            return Ok(Some(id));
        }
        if existing.len() >= ENTRIES_LIMIT {
            return Err(Error::Tool("memory scope is full".into()));
        }
        let id = new_id();
        let total = others(&id);
        self.write(
            scope,
            None,
            id.clone(),
            title.into(),
            content.trim().into(),
            source,
            provenance,
            total,
        )?;
        Ok(Some(id))
    }

    #[allow(clippy::too_many_arguments)]
    fn write(
        &self,
        scope: Scope,
        previous: Option<Entry>,
        id: String,
        title: String,
        content: String,
        source: String,
        mut provenance: ProvenanceSource,
        others: usize,
    ) -> Result<Value> {
        if title.trim().is_empty()
            || title.len() > 256
            || content.trim().is_empty()
            || content.len() > ENTRY_LIMIT
            || source.trim().is_empty()
            || source.len() > 1024
        {
            return Err(Error::Tool(
                "memory requires title (<=256), content (<=25 KiB), and source (<=1024)".into(),
            ));
        }
        if others + content.len() > TOTAL_LIMIT {
            return Err(Error::Tool(
                "memory scope would exceed 300 KiB; remove or consolidate entries first".into(),
            ));
        }
        screen(&title)?;
        screen(&content)?;
        let now = crate::session::now();
        provenance.at = now;
        provenance.content_hash = content_hash(&content);
        provenance.evidence = crate::text::clip(&provenance.evidence, 4096, crate::text::TRUNCATED);
        if provenance.evidence_type.is_none() {
            provenance.evidence_type = match provenance.kind.as_str() {
                "operator" => Some(EvidenceType::UserStatement),
                "extraction" | "dream" => Some(EvidenceType::ModelInference),
                _ => None,
            };
        }
        provenance.scope = Some(scope);
        provenance.project = if scope == Scope::Project {
            self.project
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
        } else {
            None
        };
        let (created, mut sources) = previous
            .map(|entry| (entry.created, entry.provenance))
            .unwrap_or((now, Vec::new()));
        sources.push(provenance);
        if sources.len() > SOURCES_KEPT {
            sources.drain(..sources.len() - SOURCES_KEPT);
        }
        let entry = Entry {
            version: 1,
            id,
            title,
            content,
            source,
            created: if created == 0 { now } else { created },
            updated: now,
            provenance: sources,
        };
        atomic_json(&self.path(scope, &entry.id)?, &entry)?;
        Ok(json!({"saved":entry.id,"source":entry.source}))
    }
}
