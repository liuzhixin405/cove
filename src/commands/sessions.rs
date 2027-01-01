//! Session history, export, cost ledger, Git snapshots and memory commands:
//! `/resume …`, `/status cost …`, `/undo …`, `/diff`, `/config memory …`, plus the
//! bare-input shortcuts (`继续`/`continue`, a number after a history list).

use std::{path::PathBuf, sync::Arc, sync::Mutex, time::Duration};

use tokio_util::sync::CancellationToken;

use crate::{
    app::Application,
    app::ui::print_text,
    config::Settings,
    domain::{Block, Error, Message, Provider, Result, Role},
    engine::turn::TurnHook,
    memory::dream::Dreamer,
    memory::extract::{Extractor, is_local},
    memory::recall::{Embedder, EmbeddingConfig, INLINE_LIMIT, MemoryRecall},
    memory::store::{Memory, ProvenanceSource, Scope},
    safety::permission::{Authorizer, Effect, Mode},
    session::snapshot::{SnapshotInfo, Snapshots, Snapshotting},
    session::usage::{UsageLedger, aggregate, csv, parse_period, render},
    session::{
        CallState, MAX_SESSIONS, Session, SessionPersistence, SessionScope, State, Store,
        TitleSource, history_lines,
    },
    tools::ToolExecutor,
};

pub(crate) fn help_text() -> &'static str {
    crate::tr!("sessions.help")
}

/// A previewed snapshot restore waiting for `/undo confirm` (the token checks that the
/// workspace did not change since the preview); kept on disk so a later one-shot
/// invocation can confirm it.
#[derive(serde::Serialize, serde::Deserialize)]
struct PendingRestore {
    token: String,
    target: SnapshotInfo,
    paths: Vec<String>,
}

/// Area services shared by the commands and the agent hooks.
pub(crate) struct Services {
    pub(crate) ledger: Arc<UsageLedger>,
    pub(crate) snapshots: Option<Arc<Snapshots>>,
    pub(crate) snapshot_error: Option<String>,
    pub(crate) memory: Arc<Memory>,
    pub(crate) recall: Arc<MemoryRecall>,
    pub(crate) extractor: Arc<Extractor>,
    /// The project's rules (`.cove/rules.md`); `None` outside a project.
    pub(crate) rules: Option<Arc<crate::memory::rules::RulesFile>>,
    /// The user's preferences (`<data dir>/preferences.md`) and the proposals waiting
    /// for an answer.
    pub(crate) preferences: Arc<crate::memory::preferences::Preferences>,
    pub(crate) titler: Arc<crate::session::titles::Titler>,
    pub(crate) dreamer: Arc<Dreamer>,
    max_sessions: i64,
    last_list: Mutex<Option<Vec<String>>>,
}

/// Records the session that model calls are attributed to in the ledger.
struct LedgerSession(Arc<UsageLedger>);

impl TurnHook for LedgerSession {
    fn task_note<'a>(
        &'a self,
        session: &'a Session,
    ) -> futures_util::future::BoxFuture<'a, Option<String>> {
        self.0.set_session(&session.id);
        Box::pin(async { None })
    }
}

impl Services {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn start(
        settings: &Settings,
        store: &Store,
        memory: Arc<Memory>,
        authorizer: Arc<dyn Authorizer>,
        background: Arc<dyn Provider>,
        background_budget: Arc<dyn Fn() -> usize + Send + Sync>,
        ledger: Arc<UsageLedger>,
        rules: Option<Arc<crate::memory::rules::RulesFile>>,
        preferences: Arc<crate::memory::preferences::Preferences>,
        injected: Arc<crate::memory::recall::Injected>,
    ) -> Arc<Self> {
        // Snapshotting a home directory or a drive would stage everything on it.
        let (snapshots, snapshot_error) = match crate::safety::protected::too_wide(&settings.cwd) {
            Some(what) => (None, Some(crate::trf!("sessions.snapshots_off"))),
            None => match Snapshots::open(store.root(), &settings.cwd).await {
                Ok(snapshots) => (Some(snapshots), None),
                Err(err) => (None, Some(err.to_string())),
            },
        };
        let embedder = settings
            .file
            .get("memory_embedding")
            .cloned()
            .and_then(|value| serde_json::from_value::<EmbeddingConfig>(value).ok())
            .map(|config| Arc::new(Embedder::new(config, authorizer.clone())));
        let auto_off = if settings.no_auto {
            Some("--no-auto".to_owned())
        } else if is_local(&settings.base_url) {
            Some("local provider".to_owned())
        } else {
            None
        };
        let max_sessions = settings
            .file
            .get("max_sessions")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(MAX_SESSIONS);
        Arc::new(Self {
            snapshots,
            snapshot_error,
            recall: Arc::new(MemoryRecall::new(memory.clone(), embedder).with_record(injected)),
            extractor: Arc::new(
                Extractor::new(
                    memory.clone(),
                    rules.clone(),
                    background.clone(),
                    auto_off.clone(),
                )
                .with_preferences(preferences.clone(), settings.cwd.clone()),
            ),
            preferences,
            rules: rules.clone(),
            titler: {
                let titler = Arc::new(crate::session::titles::Titler::new(
                    background.clone(),
                    if settings.one_shot {
                        Some("-p".to_owned())
                    } else {
                        auto_off.clone()
                    },
                ));
                // New titles show at once: in an open history panel, and in the
                // window's title bar when it shows that session.
                titler.set_listener(Arc::new(|id: &str, title: &str| {
                    if let Some(console) = crate::app::console::active() {
                        console.retitle(id, title);
                    }
                }));
                titler
            },
            dreamer: Arc::new(
                Dreamer::new(
                    memory.clone(),
                    background,
                    store.clone(),
                    store.root().to_path_buf(),
                    settings.cwd.clone(),
                    settings.prices,
                    auto_off,
                )
                .with_rules(rules)
                .with_context_budget(background_budget),
            ),
            memory,
            ledger,
            max_sessions,
            last_list: Mutex::new(None),
        })
    }

    /// Snapshots before mutating tools, except in read-only mode (nothing can change).
    pub(crate) fn wrap_tools(
        &self,
        tools: Arc<dyn ToolExecutor>,
        mode: Mode,
    ) -> Arc<dyn ToolExecutor> {
        // Plan mode cannot change anything; every other mode is snapshotted.
        match (&self.snapshots, mode) {
            (Some(snapshots), mode) if mode != Mode::Plan => Arc::new(Snapshotting {
                inner: tools,
                snapshots: snapshots.clone(),
            }),
            _ => tools,
        }
    }

    /// Loop extensions in order: ledger attribution, snapshot task reset, memories,
    /// session notes, extraction, dream.
    pub(crate) fn hooks(&self) -> Vec<Arc<dyn TurnHook>> {
        let mut hooks: Vec<Arc<dyn TurnHook>> = vec![Arc::new(LedgerSession(self.ledger.clone()))];
        if let Some(snapshots) = &self.snapshots {
            hooks.push(snapshots.clone());
        }
        hooks.push(self.recall.clone());
        hooks.push(self.extractor.clone());
        if let Some(rules) = &self.rules {
            hooks.push(rules.clone());
        }
        hooks.push(self.preferences.file.clone());
        hooks.push(self.titler.clone());
        hooks.push(Arc::new(self.dreamer.clone()));
        hooks
    }

    /// Startup maintenance: ledger attribution and `max_sessions` pruning.
    pub(crate) fn maintain(&self, store: &Store, current: &str) {
        self.ledger.set_session(current);
        if let Ok(Some(report)) = store.prune(self.max_sessions, current)
            && report.sessions > 0
        {
            let _ = print_text(
                &crate::trf!("sessions.pruned", report.sessions, self.max_sessions),
                true,
            );
        }
    }

    /// Lets background extraction finish (bounded) and stops a running dream.
    pub(crate) async fn shutdown(&self) {
        self.extractor.wait(Duration::from_secs(10)).await;
        self.titler.wait(Duration::from_secs(10)).await;
        self.dreamer.shutdown(Duration::from_secs(5)).await;
        self.preferences.shutdown();
    }

    /// Puts titles the model finished in the background into their sessions: the
    /// one in use in memory (true: it needs saving), others in the store when no
    /// process holds them. A name the user gave is kept.
    pub(crate) fn apply_titles(&self, session: &mut Session, store: &Store) -> bool {
        let mut changed = false;
        for (id, title) in self.titler.take_all() {
            if id == session.id {
                if session.title_source != TitleSource::User {
                    session.title = Some(title);
                    session.title_source = TitleSource::Ai;
                    changed = true;
                }
                continue;
            }
            let Ok(_lease) = store.acquire(&id) else {
                continue;
            };
            if let Ok(mut other) = store.load(&id)
                && other.title_source != TitleSource::User
            {
                other.title = Some(title);
                other.title_source = TitleSource::Ai;
                let _ = store.save(&other);
            }
        }
        changed
    }

    fn remember_list(&self, ids: Option<Vec<String>>) {
        if let Ok(mut list) = self.last_list.lock() {
            *list = ids;
        }
    }
}

// ------------------------------------------------------------------ usage

/// `/status usage`: who pays, what this session cost and what it changed.
fn usage(app: &Application) -> String {
    let settings = &app.settings;
    let accounting = &app.session.accounting;
    let mut out = String::from(crate::tr!("sessions.account"));
    out.push_str(&row(
        crate::tr!("sessions.authentication"),
        &auth_method(&settings.provider, &settings.key_source),
    ));
    out.push_str(&row(
        crate::tr!("sessions.model"),
        &format!("{} ({})", settings.model, settings.base_url),
    ));
    out.push_str(&crate::trf!("sessions.usage", &app.session.id[..8]));
    let cost = accounting.cost.map_or(
        crate::tr!("sessions.cost_unavailable").to_owned(),
        crate::app::render::usd,
    );
    out.push_str(&row(crate::tr!("sessions.total_cost"), &cost));
    out.push_str(&row(
        crate::tr!("sessions.api_time"),
        &duration(std::time::Duration::from_millis(accounting.api_ms)),
    ));
    let wall = crate::session::now().saturating_sub(app.session.created);
    out.push_str(&row(
        crate::tr!("sessions.wall_time"),
        &crate::trf!(
            "sessions.elapsed",
            duration(std::time::Duration::from_secs(wall))
        ),
    ));
    out.push_str(&row(
        crate::tr!("sessions.code_changes"),
        &crate::trf!(
            "sessions.file_changes",
            accounting.lines_added,
            accounting.lines_removed
        ),
    ));
    out.push_str(&row(
        crate::tr!("sessions.model_calls"),
        &accounting.model_calls.to_string(),
    ));
    out.push_str(crate::tr!("sessions.per_model"));
    if accounting.by_model.is_empty() {
        out.push_str(crate::tr!("sessions.no_usage"));
    }
    for (model, spend) in &accounting.by_model {
        let cost = spend.cost.map_or(
            crate::tr!("sessions.cost_unknown").to_owned(),
            crate::app::render::usd,
        );
        out.push_str(&crate::trf!(
            "sessions.spend",
            tokens(spend.usage.input),
            tokens(spend.usage.output),
            tokens(spend.usage.cache_read),
            tokens(spend.usage.cache_write),
            spend.calls
        ));
    }
    out
}

fn row(label: &str, value: &str) -> String {
    let width = crate::text::width(label);
    format!(
        "  {label}{}{value}\n",
        " ".repeat(16usize.saturating_sub(width))
    )
}

/// The provider as a person would name it, and where its key came from.
fn auth_method(provider: &str, key_source: &str) -> String {
    let name = crate::config::provider_label(provider);
    match key_source {
        "config" => crate::trf!("sessions.config_key"),
        "" => name.to_owned(),
        variable => crate::trf!("sessions.env_key"),
    }
}

/// `3h 23m 47s`, `5m 2s`, `12s`.
fn duration(duration: std::time::Duration) -> String {
    let seconds = duration.as_secs();
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    match (hours, minutes) {
        (0, 0) => format!("{seconds}s"),
        (0, _) => format!("{minutes}m {seconds}s"),
        _ => format!("{hours}h {minutes}m {seconds}s"),
    }
}

/// `950`, `3.8k`, `319.5M`.
fn tokens(count: u64) -> String {
    match count {
        0..1_000 => count.to_string(),
        1_000..1_000_000 => format!("{:.1}k", count as f64 / 1e3),
        _ => format!("{:.1}M", count as f64 / 1e6),
    }
}

fn say(text: &str) -> Result<()> {
    print_text(text, false)?;
    Ok(())
}

/// Bare input shortcuts; `None` when `line` is an ordinary prompt.
pub(crate) async fn intercept(app: &mut Application, line: &str) -> Option<Result<bool>> {
    let listed = app
        .sessions
        .last_list
        .lock()
        .ok()
        .and_then(|mut list| list.take());
    let trimmed = line.trim();
    if let (Some(ids), Ok(number)) = (&listed, trimmed.parse::<usize>()) {
        let Some(id) = number.checked_sub(1).and_then(|index| ids.get(index)) else {
            return Some(Err(Error::Session(crate::trf!("sessions.invalid_item"))));
        };
        let id = id.clone();
        return Some(resume(app, &id, true).await);
    }
    let continuing = CONTINUE_WORDS.contains(&trimmed.to_lowercase().as_str());
    if continuing && app.session.unfinished() {
        return Some(app.execute(None).await.map(|_| false));
    }
    if app.session.has_conversation() {
        return None;
    }
    // A fresh session: "继续" goes back to this workspace's most relevant task, and a
    // request retyped from an unfinished task continues that task.
    let target = if continuing {
        most_relevant(app)
    } else {
        listed_sessions(app, false)
            .into_iter()
            .enumerate()
            .find(|(_, session)| {
                session.unfinished()
                    && session
                        .first_request()
                        .is_some_and(|first| same_request(first, trimmed))
            })
            .map(|(index, session)| (index + 1, session))
    };
    let (number, session) = target?;
    // Its conversation can no longer be compacted: resuming it fails at once again,
    // the way `/new` and "继续" once led back to the same error (0097). A retyped
    // request starts over here; "继续" has nothing to start, so it only explains.
    if let State::Interrupted(reason) = &session.state
        && crate::engine::context::cannot_compact(reason)
    {
        let title = latest_task_title(&session);
        if continuing {
            return Some(say(&crate::trf!("sessions.cannot_resume")).map(|()| false));
        }
        return match say(&crate::trf!("sessions.cannot_repeat")) {
            Ok(()) => None,
            Err(err) => Some(Err(err)),
        };
    }
    let note = if continuing {
        crate::trf!("sessions.returning", latest_task_title(&session))
    } else {
        crate::trf!("sessions.continuing")
    };
    Some(
        async {
            say(&note)?;
            if resume(app, &session.id, true).await? {
                return Ok(true);
            }
            if app.session.unfinished() {
                app.execute(None).await?;
            } else if continuing {
                app.execute(Some(line.to_owned())).await?;
            }
            Ok(false)
        }
        .await,
    )
}

pub(crate) async fn handle(
    app: &mut Application,
    line: &str,
    args: &[&str],
) -> Result<Option<bool>> {
    app.sessions.ledger.set_session(&app.session.id);
    let first = args.first().copied().unwrap_or_default();
    if first != "/resume" && first != "/continue" && first != "/replay" {
        app.sessions.remember_list(None);
    }
    match args {
        ["/continue"] => continue_sessions(app, None).await?,
        ["/continue", reference] => continue_sessions(app, Some(*reference)).await?,
        ["/rename", ..] => rename(app, line)?,
        ["/handoff", ..] => {
            let focus = line
                .trim()
                .strip_prefix("/handoff")
                .unwrap_or_default()
                .trim();
            app.handoff(Some(focus).filter(|focus| !focus.is_empty()))
                .await?
        }
        ["/back"] => {
            if back(app).await? {
                return Ok(Some(true));
            }
        }
        ["/turns"] => browse_turns(app, None)?,
        ["/turns", number] => browse_turns(app, Some(number))?,
        ["/resume", rest @ ..] => {
            if history(app, line, rest).await? {
                return Ok(Some(true));
            }
        }
        ["/replay"] => replay(app, None).await?,
        ["/replay", reference] => replay(app, Some(*reference)).await?,
        ["/suggestions", rest @ ..] => suggestions(app, rest).await?,
        ["/status", "cost", rest @ ..] => cost(app, rest).await?,
        ["/status", "usage"] => say(&usage(app))?,
        // Without snapshots the file-tool rollback answers `/undo` and `/undo confirm`.
        ["/undo"] | ["/undo", "confirm"] if app.sessions.snapshots.is_none() => return Ok(None),
        ["/undo"] => undo_overview(app).await?,
        ["/undo", "confirm"] => undo_apply(app).await?,
        ["/undo", "files", target, files @ ..] if !files.is_empty() => {
            undo_preview(app, target, files.iter().map(|f| f.to_string()).collect()).await?
        }
        ["/undo", target] => undo_preview(app, target, Vec::new()).await?,
        ["/diff"] => {
            let Some(text) = task_diff(app).await? else {
                return Ok(None);
            };
            say(&text)?;
        }
        ["/config", "memory", sub, ..] if !sub.starts_with('{') => {
            memory(app, line, &args[2..]).await?
        }
        ["/config", "memory"] => memory(app, line, &["list"]).await?,
        _ => return Ok(None),
    }
    Ok(Some(false))
}

/// One turn as plain text: the request and the conclusion.
fn turn_text(index: usize, turn: &crate::session::TurnRecord) -> String {
    let reply = if turn.reply.is_empty() {
        crate::tr!("sessions.no_reply")
    } else {
        turn.reply.as_str()
    };
    crate::trf!(
        "sessions.turn",
        index + 1,
        if turn.archived {
            crate::tr!("sessions.archived")
        } else {
            ""
        },
        turn.input.trim(),
        reply.trim()
    )
}

/// The numbered requests of a session, for plain output.
fn turn_list(turns: &[crate::session::TurnRecord]) -> String {
    let mut text = String::from(crate::tr!("sessions.turn_list"));
    for (index, turn) in turns.iter().enumerate() {
        let title = crate::session::title_from(&turn.input).unwrap_or_else(|| {
            crate::text::clip(&turn.input, 60, crate::tr!("sessions.truncated"))
        });
        text.push_str(&format!(
            "{}. {title}{}\n",
            index + 1,
            if turn.archived {
                crate::tr!("sessions.archived")
            } else {
                ""
            }
        ));
    }
    text
}

/// `/turns`: each turn's request and conclusion, also turns a compaction removed.
/// The console opens the reader on the current session.
fn browse_turns(app: &Application, number: Option<&str>) -> Result<()> {
    let summary = app.store.summary(&app.session);
    if summary.turns.is_empty() {
        return say(crate::tr!("sessions.no_turns"));
    }
    if let Some(number) = number {
        let index = number
            .parse::<usize>()
            .ok()
            .and_then(|number| number.checked_sub(1))
            .filter(|index| *index < summary.turns.len())
            .ok_or_else(|| {
                Error::Session(crate::trf!("sessions.invalid_turn", summary.turns.len()))
            })?;
        return say(&turn_text(index, &summary.turns[index]));
    }
    if let Some(console) = crate::app::console::active() {
        let turns = summary.turns.clone();
        let entry = crate::app::history::HistoryEntry {
            summary,
            command: String::new(),
            current: true,
        };
        let view = crate::app::history::HistoryView::new(
            crate::tr!("sessions.current_session"),
            vec![entry],
            false,
            console.color(),
        )
        .reading_alone();
        if console.browse_history(view) {
            return Ok(());
        }
        return say(&turn_list(&turns));
    }
    say(&turn_list(&summary.turns))
}

async fn suggestions(app: &Application, args: &[&str]) -> Result<()> {
    use crate::session::suggestions::{SuggestionState, SuggestionStore};
    let store = SuggestionStore::open(app.store.root(), &app.session.id)?;
    let target = app
        .store
        .root()
        .join("suggestions")
        .join(format!("{}.json", app.session.id));
    let value = match args {
        [] | ["list"] => serde_json::to_value(store.list()?)?,
        ["analyze"] => {
            app.authorizer
                .authorize(Effect::Write(target), CancellationToken::new())
                .await?;
            serde_json::to_value(store.generate(&app.session)?)?
        }
        [action @ ("accept" | "reject"), id] => {
            app.authorizer
                .authorize(Effect::Write(target), CancellationToken::new())
                .await?;
            let next = if *action == "accept" {
                SuggestionState::Accepted
            } else {
                SuggestionState::Rejected
            };
            serde_json::to_value(store.decide(
                &app.session,
                id,
                SuggestionState::Candidate,
                next,
                "",
            )?)?
        }
        ["revoke", id, reason @ ..] if !reason.is_empty() => {
            app.authorizer
                .authorize(Effect::Write(target), CancellationToken::new())
                .await?;
            serde_json::to_value(store.decide(
                &app.session,
                id,
                SuggestionState::Accepted,
                SuggestionState::Revoked,
                &reason.join(" "),
            )?)?
        }
        _ => {
            return Err(Error::Session(
                crate::tr!("sessions.suggestions_usage").into(),
            ));
        }
    };
    say(&format!("{}\n", crate::tools::json_output(value)?))
}

// ---------------------------------------------------------------- history

/// `/rename <name>`: the user's name for the session; model titles no longer replace it.
fn rename(app: &mut Application, line: &str) -> Result<()> {
    let name = line
        .trim()
        .strip_prefix("/rename")
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if name.is_empty() {
        return Err(Error::Session(crate::trf!(
            "sessions.rename_usage",
            app.session.display_title()
        )));
    }
    let name: String = name.chars().take(crate::session::TITLE_CHARS).collect();
    app.session.title = Some(name.clone());
    app.session.title_source = TitleSource::User;
    app.store.save(&app.session)?;
    if let Some(console) = crate::app::console::active() {
        console.set_window_title(&app.session.id, &name, true);
    }
    say(&crate::trf!("sessions.renamed"))
}

/// The sessions every history list shows, newest first: this workspace's (or all
/// workspaces'), without the session in use and without empty ones. Numbers typed
/// after a list (`/resume 2`, `/continue 1`, `#1` in the startup line) count here.
fn listed_sessions(app: &Application, all: bool) -> Vec<Session> {
    let scope = if all {
        SessionScope::everywhere()
    } else {
        SessionScope::workspace(&app.settings.cwd)
    };
    app.store.sessions(&scope.excluding(&app.session.id))
}

/// What `/continue` offers: the session in use first while its task is unfinished
/// (continuing it is what `/continue` is mostly for), then the listed sessions.
fn continue_candidates(app: &Application) -> Vec<Session> {
    let mut sessions = Vec::new();
    if app.session.unfinished() && app.session.has_conversation() {
        sessions.push(app.session.clone());
    }
    sessions.extend(listed_sessions(app, false));
    sessions
}

/// Shows `sessions` as the console's history panel; false without a console (the
/// caller prints the text list instead). `command` is what choosing one runs.
fn offer_history(
    app: &Application,
    title: &str,
    sessions: &[Session],
    command: &str,
    all: bool,
    note: Option<String>,
) -> bool {
    let Some(console) = crate::app::console::active() else {
        return false;
    };
    let entries: Vec<_> = sessions
        .iter()
        .map(|session| crate::app::history::HistoryEntry {
            summary: app.store.summary(session),
            command: format!("{command} {}", session.id),
            current: session.id == app.session.id,
        })
        .collect();
    let title = if all {
        title.to_owned()
    } else {
        let workspace = app
            .settings
            .cwd
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!("{title} · {workspace}")
    };
    let other = if all { "/resume" } else { "/resume all" };
    let view = crate::app::history::HistoryView::new(&title, entries, all, console.color())
        .with_note(note)
        .with_other_scope(other);
    if !console.browse_history(view) {
        return false;
    }
    // Listed sessions still titled by their first request get a model title now.
    let others: Vec<Session> = sessions
        .iter()
        .filter(|session| session.id != app.session.id)
        .cloned()
        .collect();
    app.sessions.titler.backfill(app.store.clone(), &others);
    true
}

/// The latest session of this workspace, with its number in `/resume`'s list.
fn most_relevant(app: &Application) -> Option<(usize, Session)> {
    listed_sessions(app, false)
        .into_iter()
        .next()
        .map(|session| (1, session))
}

fn latest_task_title(session: &Session) -> String {
    crate::session::title_from(&session.current_request)
        .or_else(|| {
            session
                .turns()
                .iter()
                .rev()
                .find_map(|turn| crate::session::title_from(turn.input))
        })
        .unwrap_or_else(|| session.display_title())
}

fn turns(count: usize) -> String {
    crate::trf!("sessions.turns")
}

/// The line shown at startup when a memory scope of this workspace is near its limits.
pub(crate) fn memory_notice(app: &Application) -> Option<String> {
    let entries = app.sessions.memory.all().ok()?;
    let mut text = String::new();
    for (scope, name) in [
        (Scope::Project, crate::tr!("sessions.project")),
        (Scope::Global, crate::tr!("sessions.global")),
    ] {
        let usage = crate::memory::store::Usage::of(
            entries.iter().filter(|(s, _)| *s == scope).map(|(_, e)| e),
        );
        if usage.near_full() {
            let command = if scope == Scope::Global {
                "/config memory review global"
            } else {
                "/config memory review"
            };
            text.push_str(&crate::trf!("sessions.near_full", usage.summary()));
        }
    }
    (!text.is_empty()).then_some(text)
}

/// The line shown at startup when this workspace has work to go back to.
pub(crate) fn startup_notice(app: &Application) -> Option<String> {
    if app.session.has_conversation() {
        return None;
    }
    let (number, session) = most_relevant(app)?;
    let state = if session.unfinished() {
        crate::tr!("sessions.unfinished")
    } else {
        crate::tr!("sessions.completed")
    };
    Some(crate::trf!(
        "sessions.startup",
        latest_task_title(&session),
        turns(app.store.history(&session).len()),
        crate::session::time::ago(session.updated)
    ))
}

/// Lists a short, workspace-local history for `/continue`, then resumes the
/// selected session. Completed sessions restore context without an automatic turn.
async fn continue_sessions(app: &mut Application, reference: Option<&str>) -> Result<()> {
    if let Some(reference) = reference {
        // A number counts in `/continue`'s own list when none was shown.
        let unlisted = app
            .sessions
            .last_list
            .lock()
            .map(|list| list.is_none())
            .unwrap_or(true);
        let id = match reference.parse::<usize>() {
            Ok(number) if unlisted && reference.len() < 6 => continue_candidates(app)
                .get(number.wrapping_sub(1))
                .map(|session| session.id.clone())
                .ok_or_else(|| Error::Session(crate::trf!("sessions.invalid_candidate")))?,
            _ => pick(app, reference)?,
        };
        if id != app.session.id {
            resume(app, &id, false).await?;
        }
        if app.session.unfinished() {
            app.execute(None).await?;
        } else {
            say(crate::tr!("sessions.restored_context"))?;
        }
        return Ok(());
    }

    let sessions = continue_candidates(app);
    if sessions.is_empty() {
        say(crate::tr!("sessions.no_candidates"))?;
        return Ok(());
    }
    app.sessions.remember_list(Some(
        sessions.iter().map(|session| session.id.clone()).collect(),
    ));
    // The console shows the panel; plain output prints the list (never both).
    if !offer_history(
        app,
        crate::tr!("sessions.continue_title"),
        &sessions,
        "/continue",
        false,
        None,
    ) {
        let summaries: Vec<_> = sessions.iter().map(|s| app.store.summary(s)).collect();
        say(&crate::trf!(
            "sessions.continue_list",
            history_lines(&summaries, Some(&app.session.id), false)
        ))?;
    }
    Ok(())
}

const CONTINUE_WORDS: [&str; 6] = ["继续", "继续吧", "接着做", "continue", "go on", "resume"];

/// Same request text, ignoring case and spacing.
fn same_request(a: &str, b: &str) -> bool {
    let normal = |text: &str| {
        text.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    normal(a) == normal(b)
}

/// Resolves `#`-less numbers against the last list (else this project's list) and IDs
/// or unique ID prefixes against every session.
fn pick(app: &Application, reference: &str) -> Result<String> {
    if let Ok(number) = reference.parse::<usize>()
        && reference.len() < 6
    {
        let ids: Vec<String> = app
            .sessions
            .last_list
            .lock()
            .ok()
            .and_then(|list| list.clone())
            .unwrap_or_else(|| {
                listed_sessions(app, false)
                    .into_iter()
                    .map(|session| session.id)
                    .collect()
            });
        return number
            .checked_sub(1)
            .and_then(|index| ids.get(index).cloned())
            .ok_or_else(|| {
                Error::Session(if ids.is_empty() {
                    crate::tr!("sessions.no_local").to_owned()
                } else {
                    crate::trf!("sessions.invalid_number", ids.len(), ids.len())
                })
            });
    }
    if reference.len() < 4 || !reference.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Session(
            crate::tr!("sessions.invalid_reference").into(),
        ));
    }
    let matches: Vec<String> = app
        .store
        .list_lenient()
        .0
        .into_iter()
        .map(|session| session.id)
        .filter(|id| id.starts_with(&reference.to_ascii_lowercase()))
        .collect();
    match matches.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err(Error::Session(crate::tr!("sessions.missing_id").into())),
        many => Err(Error::Session(crate::trf!(
            "sessions.ambiguous_id",
            many.iter()
                .map(|id| &id[..id.len().min(8)])
                .collect::<Vec<_>>()
                .join(crate::tr!("sessions.list_separator"))
        ))),
    }
}

/// Switches to session `id`; `Ok(true)` when the program restarts to do so.
async fn resume(app: &mut Application, id: &str, show_continue_hint: bool) -> Result<bool> {
    if id == app.session.id {
        say(crate::tr!("sessions.in_use"))?;
        return Ok(false);
    }
    let lease = app.store.acquire(id)?;
    let session = app.store.load(id)?;
    if session.cwd != app.settings.cwd {
        drop(lease);
        return resume_elsewhere(app, &session);
    }
    crate::app::validate_identity(&session, &app.settings)?;
    app.close_session().await?;
    app.store.save(&app.session)?;
    app.workspace
        .activate(session.current_checkpoint.as_deref())?;
    app.session = session;
    app.lease = lease;
    app.sessions.ledger.set_session(&app.session.id);
    say(&format!(
        "[session] {} {}\n",
        app.session.id,
        app.session.display_title()
    ))?;
    show_conversation(&app.store, &app.session)?;
    if show_continue_hint && matches!(app.session.state, State::Interrupted(_)) {
        say(crate::tr!("sessions.interrupted_hint"))?;
    }
    Ok(false)
}

/// `/back`: the session this one was handed over from (`/handoff`).
async fn back(app: &mut Application) -> Result<bool> {
    let Some(origin) = app.session.handoff_from.clone() else {
        return Err(Error::Session(crate::tr!("sessions.no_origin").into()));
    };
    resume(app, &origin, true).await
}

/// A session of another workspace resumes in a restart there, the way `/cd` switches:
/// the tools, checkpoints and permissions of a workspace belong to its process.
fn resume_elsewhere(app: &mut Application, session: &Session) -> Result<bool> {
    let cwd = crate::paths::display(&session.cwd);
    let command = format!("cove --cwd \"{cwd}\" --resume {}", session.id);
    if app.settings.one_shot {
        return Err(Error::Session(crate::trf!("sessions.one_shot_workspace")));
    }
    if !session.cwd.is_dir() {
        return Err(Error::Session(crate::trf!(
            "sessions.missing_workspace",
            &session.id[..session.id.len().min(8)]
        )));
    }
    if app.store.root().starts_with(&session.cwd) {
        return Err(Error::Session(crate::trf!("sessions.nested_data")));
    }
    app.store.save(&app.session)?;
    let original: Vec<_> = std::env::args_os().skip(1).collect();
    crate::app::launch::request_restart(crate::app::launch::restart_args(
        &original,
        true,
        &[
            "--cwd".into(),
            session.cwd.clone().into_os_string(),
            "--resume".into(),
            session.id.clone().into(),
        ],
    ));
    print_text(
        &crate::trf!(
            "sessions.restart",
            &session.id[..session.id.len().min(8)],
            &app.session.id[..app.session.id.len().min(8)],
            crate::paths::display(&app.settings.cwd)
        ),
        true,
    )?;
    Ok(true)
}

/// The last turns of a resumed session, as requests and conclusions (the tool
/// calls in between are left out); the turn count includes compacted turns.
pub(crate) fn show_conversation(store: &Store, session: &Session) -> Result<()> {
    const TURNS: usize = 3;
    let records = store.history(session);
    if records.is_empty() {
        return Ok(());
    }
    let mut text = String::new();
    for turn in &records[records.len().saturating_sub(TURNS)..] {
        text.push_str(&format!(
            "\n> {}\n",
            crate::text::clip(turn.input.trim(), 800, crate::tr!("sessions.truncated"))
        ));
        if !turn.reply.is_empty() {
            text.push_str(&format!(
                "{}\n",
                crate::text::clip(&turn.reply, 2000, crate::tr!("sessions.truncated"))
            ));
        }
    }
    let shown = if records.len() > TURNS {
        crate::trf!("sessions.recent_turns", records.len())
    } else {
        turns(records.len())
    };
    // Which turn "继续" picks up must be visible, not inferred.
    if session.unfinished() {
        text.push_str(crate::tr!("sessions.unfinished_hint"));
    }
    print_text(&crate::trf!("sessions.conversation"), true)?;
    Ok(())
}

/// `Ok(true)` when resuming restarts the program in another workspace.
async fn history(app: &mut Application, line: &str, rest: &[&str]) -> Result<bool> {
    match rest {
        [] | ["list"] | ["all"] => {
            let all = rest == ["all"];
            let sessions = listed_sessions(app, all);
            let scope = if all {
                SessionScope::everywhere()
            } else {
                SessionScope::workspace(&app.settings.cwd)
            }
            .excluding(&app.session.id);
            let empty = app.store.sessions(&scope.with_empty()).len() - sessions.len();
            let hidden = if all {
                0
            } else {
                listed_sessions(app, true).len() - sessions.len()
            };
            let mut notes = Vec::new();
            if empty > 0 {
                notes.push(crate::trf!("sessions.empty_hidden"));
            }
            if hidden > 0 {
                notes.push(crate::trf!("sessions.other_hidden"));
            }
            app.sessions
                .remember_list(Some(sessions.iter().map(|s| s.id.clone()).collect()));
            let note =
                (!notes.is_empty()).then(|| notes.join(crate::tr!("sessions.note_separator")));
            let title = if all {
                crate::tr!("sessions.resume_all")
            } else {
                crate::tr!("sessions.resume")
            };
            if !offer_history(app, title, &sessions, "/resume", all, note) {
                let summaries: Vec<_> = sessions.iter().map(|s| app.store.summary(s)).collect();
                let mut text = history_lines(&summaries, None, all);
                for note in &notes {
                    text.push_str(&crate::trf!("sessions.note"));
                }
                if sessions.is_empty() {
                    text.push_str(crate::tr!("sessions.no_history"));
                } else {
                    text.push_str(crate::tr!("sessions.detail_hint"));
                }
                say(&text)?;
            }
        }
        ["search", words @ ..] if !words.is_empty() => {
            let query = words.join(" ");
            let sessions = listed_sessions(app, true);
            let documents: Vec<(String, u64)> = sessions
                .iter()
                .map(|session| (search_text(session), session.updated))
                .collect();
            let found: Vec<Session> =
                crate::memory::recall::rank(&documents, &query, crate::session::now())
                    .into_iter()
                    .take(20)
                    .map(|(index, _)| sessions[index].clone())
                    .collect();
            app.sessions
                .remember_list(Some(found.iter().map(|s| s.id.clone()).collect()));
            let title = crate::trf!("sessions.search");
            if found.is_empty() {
                say(crate::tr!("sessions.no_matches"))?;
            } else if !offer_history(app, &title, &found, "/resume", true, None) {
                let summaries: Vec<_> = found.iter().map(|s| app.store.summary(s)).collect();
                let mut text = history_lines(&summaries, None, true);
                text.push_str(crate::tr!("sessions.resume_hint"));
                say(&text)?;
            }
        }
        ["rename", reference, name @ ..] if !name.is_empty() => {
            let id = pick(app, reference)?;
            let name: String = name
                .join(" ")
                .chars()
                .take(crate::session::TITLE_CHARS)
                .collect();
            if id == app.session.id {
                app.session.title = Some(name.clone());
                app.session.title_source = TitleSource::User;
                app.store.save(&app.session)?;
                if let Some(console) = crate::app::console::active() {
                    console.set_window_title(&app.session.id, &name, true);
                }
            } else {
                let _lease = app.store.acquire(&id)?;
                let mut session = app.store.load(&id)?;
                session.title = Some(name.clone());
                session.title_source = TitleSource::User;
                app.store.save(&session)?;
            }
            say(&crate::trf!("sessions.renamed_id", &id[..id.len().min(8)]))?;
        }
        ["detail", reference] => {
            let id = pick(app, reference)?;
            let session = if id == app.session.id {
                app.session.clone()
            } else {
                app.store.load(&id)?
            };
            say(&detail(&app.store, &session))?;
        }
        ["delete", reference] => {
            let id = pick(app, reference)?;
            if id == app.session.id {
                return Err(Error::Session(crate::tr!("sessions.delete_active").into()));
            }
            let lease = app.store.acquire(&id)?;
            let session = app.store.load(&id)?;
            authorize_store(app).await?;
            app.store.remove(&session)?;
            drop(lease);
            say(&crate::trf!(
                "sessions.deleted",
                &id[..8],
                session.display_title()
            ))?;
        }
        ["clear", flags @ ..] => {
            let all = flags.contains(&"all");
            let confirm = flags.contains(&"confirm");
            if flags.iter().any(|flag| !matches!(*flag, "all" | "confirm")) {
                return Err(Error::Session(crate::tr!("sessions.clear_usage").into()));
            }
            // Empty sessions are not listed, but clearing removes them too.
            let targets: Vec<Session> = app
                .store
                .list_lenient()
                .0
                .into_iter()
                .filter(|session| all || session.cwd == app.settings.cwd)
                .filter(|session| session.id != app.session.id)
                .collect();
            if !confirm {
                say(&crate::trf!(
                    "sessions.clear_confirm",
                    targets.len(),
                    if all {
                        crate::tr!("sessions.all_workspaces")
                    } else {
                        crate::tr!("sessions.this_workspace")
                    },
                    if all { " all" } else { "" }
                ))?;
                return Ok(false);
            }
            authorize_store(app).await?;
            let (mut removed, mut busy) = (0, 0);
            for session in targets {
                match app.store.acquire(&session.id) {
                    Ok(_lease) => {
                        app.store.remove(&session)?;
                        removed += 1;
                    }
                    Err(_) => busy += 1,
                }
            }
            say(&crate::trf!("sessions.cleared"))?;
        }
        ["clean"] => {
            authorize_store(app).await?;
            let report = app.store.clean(&app.session.id)?;
            let mut text = crate::trf!(
                "sessions.cleaned",
                report.scanned,
                report.titles_fixed,
                report.quarantined.len(),
                report.in_use
            );
            for item in &report.quarantined {
                text.push_str(&crate::trf!(
                    "sessions.moved",
                    crate::text::clip(item, 300, crate::tr!("sessions.truncated"))
                ));
            }
            if let Some(backup) = report.backup {
                text.push_str(&crate::trf!(
                    "sessions.backup",
                    crate::paths::display(&backup)
                ));
            }
            say(&text)?;
        }
        ["export", ..] => {
            let file = line
                .trim()
                .strip_prefix("/resume")
                .and_then(|rest| rest.trim_start().strip_prefix("export"))
                .map(|rest| rest.trim().trim_matches('"'))
                .filter(|rest| !rest.is_empty());
            let path = match file {
                Some(file) => {
                    let path = PathBuf::from(file);
                    if path.is_absolute() {
                        path
                    } else {
                        app.settings.cwd.join(path)
                    }
                }
                None => app
                    .store
                    .root()
                    .join("exports")
                    .join(format!("{}.md", app.session.id)),
            };
            app.authorizer
                .authorize(Effect::Write(path.clone()), CancellationToken::new())
                .await?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, markdown(&app.session))?;
            say(&crate::trf!(
                "sessions.exported",
                crate::paths::display(&path)
            ))?;
        }
        [reference] => {
            let id = pick(app, reference)?;
            return resume(app, &id, true).await;
        }
        _ => {
            return Err(Error::Session(crate::tr!("sessions.resume_usage").into()));
        }
    }
    Ok(false)
}

/// Title and user requests (bounded) of a session, for `/resume search`.
fn search_text(session: &Session) -> String {
    let mut text = session.display_title();
    for turn in session.turns() {
        text.push('\n');
        text.push_str(&crate::text::clip(turn.input, 1024, crate::text::TRUNCATED));
        if text.len() > 8 * 1024 {
            break;
        }
    }
    text
}

async fn authorize_store(app: &Application) -> Result<()> {
    app.authorizer
        .authorize(
            Effect::Write(app.store.root().join("sessions")),
            CancellationToken::new(),
        )
        .await
}

fn detail(store: &Store, session: &Session) -> String {
    let state = match &session.state {
        State::Idle => crate::tr!("sessions.idle").to_owned(),
        State::Running => crate::tr!("sessions.running").to_owned(),
        State::Completed => crate::tr!("sessions.completed").to_owned(),
        State::Interrupted(reason) => crate::trf!("sessions.interrupted"),
    };
    let mut out = crate::trf!(
        "sessions.detail",
        session.display_title(),
        session.id,
        state,
        crate::paths::display(&session.cwd),
        session.model,
        session.protocol,
        crate::session::time::stamp(session.created),
        crate::session::time::stamp(session.updated),
        session.messages.len(),
        store.history(session).len(),
        session.compactions,
        session.accounting.model_calls,
        session.accounting.usage.input,
        session.accounting.usage.output,
        session
            .accounting
            .cost
            .map_or(crate::tr!("sessions.unknown").into(), |cost| format!(
                "${cost:.4}"
            ))
    );
    let requests: Vec<String> = session
        .turns()
        .iter()
        .filter_map(|turn| crate::session::title_from(turn.input))
        .collect();
    if !requests.is_empty() {
        out.push_str(crate::tr!("sessions.requests"));
        for request in requests.iter().rev().take(5).rev() {
            out.push_str(&format!("  - {request}\n"));
        }
    }
    out
}

/// `/replay`: renders a session as a standalone HTML timeline report in the data
/// directory and prints its path.
async fn replay(app: &mut Application, reference: Option<&str>) -> Result<()> {
    let session = match reference {
        None => app.session.clone(),
        Some(reference) => {
            let id = pick(app, reference)?;
            if id == app.session.id {
                app.session.clone()
            } else {
                app.store.load(&id)?
            }
        }
    };
    let path = app
        .store
        .root()
        .join("replay")
        .join(format!("{}.html", session.id));
    app.authorizer
        .authorize(Effect::Write(path.clone()), CancellationToken::new())
        .await?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, replay_html(&session))?;
    say(&crate::trf!(
        "sessions.replay_saved",
        crate::paths::display(&path)
    ))
}

/// Markdown transcript including tool calls and (bounded) results; no secrets are
/// stored in sessions, so none can be exported.
pub fn markdown(session: &Session) -> String {
    let mut out = crate::trf!(
        "sessions.md_header",
        session.display_title(),
        session.id,
        crate::paths::display(&session.cwd),
        session.model,
        session.protocol,
        crate::session::time::stamp(session.created),
        crate::session::time::stamp(session.updated),
        session.accounting.model_calls,
        session.accounting.usage.input,
        session.accounting.usage.output,
        session
            .accounting
            .cost
            .map_or(crate::tr!("sessions.unknown").into(), |cost| format!(
                "${cost:.4}"
            ))
    );
    let fence = |text: &str, lang: &str| {
        let ticks = if text.contains("```") { "````" } else { "```" };
        format!("{ticks}{lang}\n{}\n{ticks}\n\n", text.trim_end())
    };
    for message in &session.messages {
        // Turns are told apart by the shared rule: what the user wrote is shown on
        // its own; context the program attached to it (memories, notes, environment)
        // is left out, and the program's notices are labeled as such.
        let mark = crate::session::turns::mark(message);
        let user_input = match &mark {
            crate::session::turns::Mark::Start { input, .. } => Some(*input),
            _ => None,
        };
        out.push_str(match (message.role, &mark) {
            (Role::User, crate::session::turns::Mark::Start { .. }) => {
                crate::tr!("sessions.md_user")
            }
            (Role::User, crate::session::turns::Mark::Summary { .. })
                if crate::engine::handoff::is_handoff(message) =>
            {
                crate::tr!("sessions.md_handoff")
            }
            (Role::User, crate::session::turns::Mark::Summary { .. }) => {
                crate::tr!("sessions.md_compaction")
            }
            (Role::User, _) if matches!(message.blocks.first(), Some(Block::Text(_))) => {
                crate::tr!("sessions.md_system")
            }
            (Role::User, _) => "",
            (Role::Assistant, _) => crate::tr!("sessions.md_assistant"),
        });
        for (index, block) in message.blocks.iter().enumerate() {
            match block {
                Block::Text(_) if user_input.is_some() && index > 0 => {}
                Block::Text(text) => {
                    let text = match user_input {
                        Some(input) if index == 0 => input,
                        _ => text,
                    };
                    out.push_str(text.trim());
                    out.push_str("\n\n");
                }
                Block::ToolUse { name, input, .. } => {
                    out.push_str(&crate::trf!("sessions.md_call"));
                    out.push_str(&fence(
                        &serde_json::to_string_pretty(input).unwrap_or_default(),
                        "json",
                    ));
                }
                Block::ToolResult {
                    content, is_error, ..
                } => {
                    out.push_str(if *is_error {
                        crate::tr!("sessions.md_error")
                    } else {
                        crate::tr!("sessions.md_result")
                    });
                    out.push_str(&fence(
                        &crate::text::clip(content, 8 * 1024, crate::tr!("sessions.truncated")),
                        "text",
                    ));
                }
                Block::Image { media_type, .. } => {
                    out.push_str(&crate::trf!("sessions.md_image"));
                }
                Block::Reasoning(_) | Block::Thinking(_) => {}
            }
        }
    }
    for call in &session.pending {
        out.push_str(&crate::trf!(
            "sessions.md_pending",
            call.name,
            match call.state {
                CallState::Planned => crate::tr!("sessions.planned"),
                CallState::Executing => crate::tr!("sessions.executing"),
                CallState::Uncertain => crate::tr!("sessions.uncertain"),
                CallState::Finished => crate::tr!("sessions.finished"),
            }
        ));
    }
    out
}

// ---------------------------------------------------------------- replay

/// HTML-escapes every dynamic string that goes into the report.
fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// The one-line gist of a tool call: the most telling argument, else compact JSON.
fn param_summary(input: &serde_json::Value) -> String {
    const KEYS: [&str; 6] = ["path", "file", "command", "query", "pattern", "url"];
    for key in KEYS {
        if let Some(value) = input.get(key).and_then(serde_json::Value::as_str) {
            return crate::text::clip(value, 120, crate::tr!("sessions.truncated"));
        }
    }
    crate::text::clip(
        &serde_json::to_string(input).unwrap_or_default(),
        120,
        crate::tr!("sessions.truncated"),
    )
}

/// The marker the agent loop prefixes automatic-verification failures with.
const VERIFY_FAILED_PREFIX: &str = "[automatic verification failed";

/// A standalone, dependency-free HTML timeline of a session: goal, rounds with tool
/// calls (results behind <details>) and a usage summary. Everything dynamic is
/// HTML-escaped and no external resource is referenced.
pub fn replay_html(session: &Session) -> String {
    // Tool results arrive in later user messages; index them by call id first.
    let mut results: std::collections::HashMap<&str, (bool, &str)> =
        std::collections::HashMap::new();
    for message in &session.messages {
        for block in &message.blocks {
            if let Block::ToolResult {
                id,
                content,
                is_error,
            } = block
            {
                results.insert(id, (*is_error, content));
            }
        }
    }

    let goal = session
        .first_request()
        .and_then(|request| request.lines().next())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .unwrap_or(crate::tr!("sessions.no_request"));

    let mut timeline = String::new();
    let mut round = 0usize;
    let mut items: Vec<String> = Vec::new();
    let mut verify_failures = 0u32;
    let flush = |round: usize, items: &mut Vec<String>, timeline: &mut String| {
        if round == 0 && items.is_empty() {
            return;
        }
        timeline.push_str(&format!(
            "<section class=\"round\"><h2>{}</h2>\n",
            crate::trf!("sessions.round")
        ));
        for item in items.drain(..) {
            timeline.push_str(&item);
        }
        timeline.push_str("</section>\n");
    };
    for message in &session.messages {
        match message.role {
            Role::User => {
                // The shared turn rule decides where a round starts; what the program
                // attached to a request (memories, notes, environment) is not shown.
                let input = match crate::session::turns::mark(message) {
                    crate::session::turns::Mark::Start { input, .. } => Some(input),
                    _ => None,
                };
                let real = input.is_some();
                if real {
                    flush(round, &mut items, &mut timeline);
                    round += 1;
                }
                for (index, block) in message.blocks.iter().enumerate() {
                    match block {
                        Block::Text(_) if real && index > 0 => {}
                        Block::Text(text) => {
                            if text.starts_with(VERIFY_FAILED_PREFIX) {
                                verify_failures += 1;
                            }
                            let (class, label, text) = match input {
                                Some(input) => ("user", crate::tr!("sessions.user"), input),
                                None => ("system", crate::tr!("sessions.system"), text.as_str()),
                            };
                            items.push(format!(
                                "<div class=\"msg {class}\"><div class=\"role\">{label}</div><pre>{}</pre></div>\n",
                                html_escape(text.trim())
                            ));
                        }
                        // Tool results render with their call, not as messages.
                        Block::ToolResult { .. } => {}
                        Block::Image { media_type, .. } => items.push(format!(
                            "<div class=\"msg user\"><div class=\"role\">{}</div><p class=\"note\">{}</p></div>\n",
                            crate::tr!("sessions.user"),
                            crate::trf!("sessions.image", html_escape(media_type))
                        )),
                        _ => {}
                    }
                }
            }
            Role::Assistant => {
                for block in &message.blocks {
                    match block {
                        Block::Text(text) => items.push(format!(
                            "<div class=\"msg assistant\"><div class=\"role\">{}</div><pre>{}</pre></div>\n",
                            crate::tr!("sessions.assistant"),
                            html_escape(text.trim())
                        )),
                        Block::ToolUse { id, name, input, .. } => {
                            let (class, badge, detail) = match results.get(id.as_str()) {
                                Some((failed, content)) => {
                                    let (class, badge, label) = if *failed {
                                        ("err", crate::tr!("sessions.failure"), crate::tr!("sessions.error_result"))
                                    } else {
                                        ("ok", crate::tr!("sessions.success"), crate::tr!("sessions.result"))
                                    };
                                    let content = crate::text::clip(content, 8 * 1024, crate::tr!("sessions.truncated"));
                                    let detail = format!(
                                        "<details><summary>{label}</summary><pre>{}</pre></details>",
                                        html_escape(&content)
                                    );
                                    (class, badge, detail)
                                }
                                None => ("pending", crate::tr!("sessions.pending"), String::new()),
                            };
                            items.push(format!(
                                "<div class=\"tool\"><span class=\"badge {class}\">{badge}</span> <code>{}</code> <span class=\"args\">{}</span>{detail}</div>\n",
                                html_escape(name),
                                html_escape(&param_summary(input))
                            ));
                        }
                        Block::Image { media_type, .. } => items.push(format!(
                            "<p class=\"note\">{}</p>\n",
                            crate::trf!("sessions.image", html_escape(media_type))
                        )),
                        // Results render with their call; reasoning stays internal.
                        Block::ToolResult { .. }
                        | Block::Reasoning(_)
                        | Block::Thinking(_) => {}
                    }
                }
            }
        }
    }
    flush(round, &mut items, &mut timeline);
    if timeline.is_empty() {
        timeline.push_str(&format!(
            "<p class=\"note\">{}</p>\n",
            crate::tr!("sessions.empty_replay")
        ));
    }

    let cost = session.accounting.cost.map_or(
        crate::tr!("sessions.unknown").to_owned(),
        crate::app::render::usd,
    );
    let mut summary = format!(
        "<table><tr><th>{}</th><td>{}</td></tr>\
         <tr><th>Token</th><td>{}</td></tr>\
         <tr><th>{}</th><td>{cost}</td></tr>",
        crate::tr!("sessions.model_calls"),
        crate::trf!("sessions.call_count", session.accounting.model_calls),
        crate::trf!(
            "sessions.token_usage",
            session.accounting.usage.input,
            session.accounting.usage.output
        ),
        crate::tr!("sessions.estimated_cost"),
    );
    if verify_failures > 0 {
        summary.push_str(&format!(
            "<tr><th>{}</th><td>{}</td></tr>",
            crate::tr!("sessions.verification"),
            crate::trf!("sessions.failures"),
        ));
    }
    summary.push_str("</table>\n");

    let lang = if crate::i18n::is_zh() { "zh-CN" } else { "en" };
    let replay = crate::tr!("sessions.replay");
    format!(
        "<!DOCTYPE html>\n<html lang=\"{lang}\">\n<head>\n<meta charset=\"utf-8\">\n\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
<title>{replay} - {}</title>\n<style>{CSS}</style>\n</head>\n<body>\n\
<header><h1>{replay}</h1>\n<table class=\"meta\">\
<tr><th>{}</th><td><code>{}</code></td></tr>\
<tr><th>{}</th><td>{}</td></tr>\
<tr><th>{}</th><td>{}</td></tr>\
<tr><th>{}</th><td>{}</td></tr>\
<tr><th>{}</th><td>{}</td></tr></table>\n</header>\n\
<section class=\"goal\"><h2>{}</h2><p>{}</p></section>\n\
{timeline}\
<section class=\"summary\"><h2>{}</h2>{summary}</section>\n\
</body>\n</html>\n",
        html_escape(&session.display_title()),
        crate::tr!("sessions.session"),
        html_escape(&session.id),
        crate::tr!("sessions.workspace_label"),
        html_escape(&crate::paths::display(&session.cwd)),
        crate::tr!("sessions.model"),
        crate::trf!(
            "sessions.model_name",
            html_escape(&session.model),
            html_escape(&session.protocol)
        ),
        crate::tr!("sessions.created"),
        crate::session::time::stamp(session.created),
        crate::tr!("sessions.updated"),
        crate::session::time::stamp(session.updated),
        crate::tr!("sessions.goal"),
        html_escape(goal),
        crate::tr!("sessions.summary")
    )
}

/// Dark, self-contained report styling; no external fonts or scripts.
const CSS: &str = "\
body{background:#1e1e2e;color:#cdd6f4;font-family:system-ui,sans-serif;max-width:60rem;margin:0 auto;padding:1.5rem;line-height:1.6}\
h1{font-size:1.4rem}h2{font-size:1.1rem;color:#89b4fa;margin-bottom:.4rem}\
table{border-collapse:collapse}th{text-align:left;color:#a6adc8;font-weight:normal;padding:.15rem 1rem .15rem 0;vertical-align:top}\
code,pre{font-family:ui-monospace,Consolas,monospace}\
pre{background:#181825;border-radius:6px;padding:.6rem .8rem;overflow-x:auto;white-space:pre-wrap;word-break:break-word;margin:.3rem 0}\
.goal p{background:#313244;border-left:3px solid #89b4fa;border-radius:4px;padding:.6rem .8rem}\
.round{border-top:1px solid #45475a;padding-top:.6rem;margin-top:1rem}\
.msg{margin:.5rem 0}\
.role{font-size:.8rem;color:#a6adc8}\
.msg.system pre{color:#a6adc8;font-size:.85rem}\
.tool{margin:.4rem 0;padding:.3rem .6rem;background:#181825;border-radius:6px}\
.args{color:#a6adc8;font-size:.85rem}\
.badge{display:inline-block;border-radius:4px;padding:0 .4rem;font-size:.75rem}\
.badge.ok{background:#1e3a2f;color:#a6e3a1}\
.badge.err{background:#3a1e24;color:#f38ba8}\
.badge.pending{background:#3a3324;color:#f9e2af}\
details{margin-top:.3rem}summary{cursor:pointer;color:#89b4fa;font-size:.85rem}\
.note{color:#a6adc8;font-style:italic}\
";

// ---------------------------------------------------------------- cost

async fn cost(app: &Application, rest: &[&str]) -> Result<()> {
    let (period_arg, export) = match rest {
        [] => (None, None),
        ["export", file @ ..] => (None, Some(file.first().copied())),
        [period] => (Some(*period), None),
        [period, "export", file @ ..] => (Some(*period), Some(file.first().copied())),
        _ => {
            return Err(Error::Tool(crate::tr!("sessions.cost_usage").into()));
        }
    };
    let period = parse_period(period_arg, crate::session::now())?;
    let entries = app.sessions.ledger.load(period.from, period.to)?;
    let (rows, total) = aggregate(&entries);
    let mut text = render(&period, &rows, &total);
    if let Some(line) = crate::session::usage::by_source(&entries) {
        text.push_str(&line);
    }
    if let Some(file) = export {
        let path = match file {
            Some(file) if PathBuf::from(file).is_absolute() => PathBuf::from(file),
            Some(file) => app.settings.cwd.join(file),
            None => app.sessions.ledger.dir().join(format!(
                "export-{}.csv",
                period.label.replace([' ', '(', ')'], "")
            )),
        };
        app.authorizer
            .authorize(Effect::Write(path.clone()), CancellationToken::new())
            .await?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, csv(&entries))?;
        text.push_str(&crate::trf!(
            "sessions.calls_exported",
            entries.len(),
            crate::paths::display(&path)
        ));
    }
    text.push_str(&crate::trf!(
        "sessions.ledger",
        crate::paths::display(app.sessions.ledger.dir())
    ));
    say(&text)
}

// ---------------------------------------------------------------- undo / diff

fn snapshots(app: &Application) -> Result<Arc<Snapshots>> {
    app.sessions.snapshots.clone().ok_or_else(|| {
        Error::Workspace(crate::trf!(
            "sessions.snapshots_unavailable",
            app.sessions
                .snapshot_error
                .as_deref()
                .unwrap_or(crate::tr!("sessions.not_started"))
        ))
    })
}

/// Restore points shown by `/undo`; older ones are still reachable as `#n`.
const UNDO_SHOWN: usize = 15;

async fn undo_overview(app: &Application) -> Result<()> {
    let snapshots = snapshots(app)?;
    let list = snapshots.list(crate::session::snapshot::KEEP).await?;
    let mut text = String::from(crate::tr!("sessions.restore_points"));
    for (index, info) in list.iter().take(UNDO_SHOWN).enumerate() {
        text.push_str(&format!(
            "  #{:<2} {}  {}\n",
            index + 1,
            crate::session::time::stamp(info.time),
            info.label.trim_start_matches("[cove] ")
        ));
    }
    if list.len() > UNDO_SHOWN {
        text.push_str(&crate::trf!(
            "sessions.older",
            list.len() - UNDO_SHOWN,
            UNDO_SHOWN + 1,
            list.len()
        ));
    }
    if list.is_empty() {
        text.push_str(crate::tr!("sessions.no_points"));
    }
    text.push_str(crate::tr!("sessions.undo_hint"));
    say(&text)
}

async fn undo_preview(app: &Application, target: &str, paths: Vec<String>) -> Result<()> {
    let snapshots = snapshots(app)?;
    match std::fs::remove_file(pending_path(app)) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let target = snapshots.resolve(target).await?;
    let paths: Vec<String> = paths
        .into_iter()
        .map(|path| path.replace('\\', "/").trim_start_matches("./").to_owned())
        .collect();
    let (planned, token) = snapshots.plan(&target.hash, &paths).await?;
    let mut text = crate::trf!(
        "sessions.preview",
        target.short(),
        if paths.is_empty() {
            crate::tr!("sessions.workspace")
        } else {
            crate::tr!("sessions.selection")
        },
        crate::session::time::stamp(target.time),
        target.label
    );
    for item in planned.iter().take(200) {
        text.push_str(&format!("  {:<8} {}\n", item.action, item.path));
    }
    if planned.len() > 200 {
        text.push_str(&crate::trf!("sessions.more_items", planned.len() - 200));
    }
    if planned.is_empty() {
        text.push_str(crate::tr!("sessions.unchanged"));
        say(&text)?;
        return Ok(());
    }
    if let Err(err) = app
        .workspace
        .check_restore(&app.session.checkpoints, &planned)
    {
        say(&text)?;
        return Err(err);
    }
    text.push_str(crate::tr!("sessions.confirm_hint"));
    crate::persist::atomic_json(
        &pending_path(app),
        &PendingRestore {
            token,
            target,
            paths,
        },
    )?;
    say(&text)
}

fn pending_path(app: &Application) -> PathBuf {
    app.store
        .root()
        .join("checkpoints")
        .join(format!("undo-pending-{}.json", app.session.id))
}

async fn undo_apply(app: &mut Application) -> Result<()> {
    let snapshots = snapshots(app)?;
    let path = pending_path(app);
    let pending = crate::persist::read_json::<PendingRestore>(&path)
        .ok()
        .ok_or_else(|| Error::Workspace(crate::tr!("sessions.no_preview").into()))?;
    if !app.session.pending.is_empty() {
        return Err(Error::Session(crate::tr!("sessions.pending_tools").into()));
    }
    let (planned, current) = snapshots.plan(&pending.target.hash, &pending.paths).await?;
    if current != pending.token {
        return Err(Error::Workspace(crate::trf!(
            "sessions.changed",
            if pending.paths.is_empty() {
                format!("/undo {}", pending.target.short())
            } else {
                format!(
                    "/undo files {} {}",
                    pending.target.short(),
                    pending.paths.join(" ")
                )
            }
        )));
    }
    app.authorizer
        .authorize(
            Effect::Write(app.settings.cwd.clone()),
            CancellationToken::new(),
        )
        .await?;
    let checks = app
        .workspace
        .check_restore(&app.session.checkpoints, &planned)?;
    app.session.messages.push(Message::notice(format!(
        "Operator requested a Git snapshot restore to {}. Inspect files before further editing.",
        pending.target.short()
    )));
    app.store.save(&app.session)?;
    let _ = std::fs::remove_file(&path);
    let backup = snapshots
        .restore(&pending.target, &pending.paths, &pending.token)
        .await?;
    let recorded = app.workspace.record_restore(checks);
    let scope = if pending.paths.is_empty() {
        "the whole work tree (file and Shell effects)".to_owned()
    } else {
        format!("{} files", pending.paths.len())
    };
    app.session.messages.push(Message::notice(format!(
        "Workspace restored: {scope} from snapshot {}; prior file and verification evidence is stale. The pre-restore state is snapshot {}.",
        pending.target.short(),
        &backup[..10]
    )));
    app.session.state = State::Completed;
    app.store.save(&app.session)?;
    recorded
        .map_err(|err| Error::Workspace(crate::trf!("sessions.checkpoint_error", &backup[..10])))?;
    say(&crate::trf!(
        "sessions.restored",
        pending.target.short(),
        if pending.paths.is_empty() {
            crate::tr!("sessions.workspace").to_owned()
        } else {
            crate::trf!("sessions.file_count", pending.paths.len())
        },
        &backup[..10]
    ))
}

async fn task_diff(app: &Application) -> Result<Option<String>> {
    let Some(snapshots) = &app.sessions.snapshots else {
        return Ok(None);
    };
    let Some(first) = snapshots.task_first() else {
        return Ok(None);
    };
    let diff = snapshots.diff(&first).await?;
    Ok(Some(crate::trf!(
        "sessions.diff",
        &first[..10],
        if diff.trim().is_empty() {
            crate::tr!("sessions.no_changes").into()
        } else {
            diff
        }
    )))
}

// ---------------------------------------------------------------- memory

fn scope_of(word: &str) -> Option<Scope> {
    match word {
        "project" => Some(Scope::Project),
        "global" => Some(Scope::Global),
        _ => None,
    }
}

async fn blocking<T: Send + 'static>(
    job: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(job)
        .await
        .map_err(|err| Error::Tool(crate::trf!("sessions.memory_failed")))?
}

async fn memory(app: &mut Application, line: &str, args: &[&str]) -> Result<()> {
    let memory = app.sessions.memory.clone();
    let text_after = |word: &str| -> String {
        line.split_once(word)
            .map(|(_, rest)| rest.trim().to_owned())
            .unwrap_or_default()
    };
    match args {
        ["list", rest @ ..] => {
            let scopes: Vec<Scope> = match rest.first().and_then(|word| scope_of(word)) {
                Some(scope) => vec![scope],
                None => vec![Scope::Project, Scope::Global],
            };
            let entries = blocking(move || {
                let mut all = Vec::new();
                for scope in scopes {
                    all.extend(memory.entries(scope)?.into_iter().map(|e| (scope, e)));
                }
                Ok(all)
            })
            .await?;
            let mut text = String::new();
            for (scope, entry) in &entries {
                text.push_str(&crate::trf!(
                    "sessions.memory_item",
                    &entry.id[..8],
                    scope.name(),
                    entry.title,
                    entry.content.len(),
                    crate::session::time::stamp(entry.updated)
                ));
            }
            if entries.is_empty() {
                text.push_str(crate::tr!("sessions.no_memory"));
            }
            say(&text)
        }
        ["add", rest @ ..] if !rest.is_empty() => {
            let (scope, content) = match scope_of(rest[0]) {
                Some(scope) => (scope, text_after(rest[0])),
                None => (Scope::Project, text_after("add")),
            };
            if content.is_empty() {
                return Err(Error::Tool(crate::tr!("sessions.add_usage").into()));
            }
            memory
                .authorize_write(scope, CancellationToken::new())
                .await?;
            let title: String = content
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(60)
                .collect();
            let session = app.session.id.clone();
            let saved = blocking(move || {
                memory.save(
                    scope,
                    None,
                    title,
                    content,
                    "operator via /config memory add".into(),
                    ProvenanceSource {
                        kind: "operator".into(),
                        session,
                        ..ProvenanceSource::default()
                    },
                )
            })
            .await?;
            say(&crate::trf!(
                "sessions.memory_saved",
                saved["saved"].as_str().unwrap_or_default(),
                scope.name()
            ))
        }
        ["remove" | "delete", id] => {
            let reference = id.to_string();
            let lookup = memory.clone();
            let (scope, entry) = blocking(move || lookup.find(&reference)).await?;
            memory
                .authorize_write(scope, CancellationToken::new())
                .await?;
            let id = entry.id.clone();
            blocking(move || memory.remove(scope, &id)).await?;
            say(&crate::trf!(
                "sessions.memory_deleted",
                &entry.id[..8],
                scope.name(),
                entry.title
            ))
        }
        ["search", ..] => {
            let query = text_after("search");
            if query.is_empty() {
                return Err(Error::Tool(crate::tr!("sessions.search_usage").into()));
            }
            let hits =
                blocking(move || memory.search(&[Scope::Project, Scope::Global], &query, 10))
                    .await?;
            let mut text = String::new();
            for (scope, entry, score) in &hits {
                text.push_str(&format!(
                    "{score:>6.3}  {} [{}] {}\n        {}\n",
                    &entry.id[..8],
                    scope.name(),
                    entry.title,
                    crate::text::clip(
                        &entry.content.replace('\n', " "),
                        160,
                        crate::tr!("sessions.truncated")
                    )
                ));
            }
            if hits.is_empty() {
                text.push_str(crate::tr!("sessions.no_memory_matches"));
            }
            say(&text)
        }
        ["review", rest @ ..] if rest.len() <= 1 => {
            let scope = match rest.first() {
                None => Scope::Project,
                Some(word) => scope_of(word)
                    .ok_or_else(|| Error::Tool(crate::tr!("sessions.review_usage").into()))?,
            };
            let data_dir = app.store.root().to_path_buf();
            let text = blocking(move || {
                let entries = memory.entries(scope)?;
                let (injected, since) = crate::safety::gates::tasks::last_injected(&data_dir);
                let name = if scope == Scope::Global {
                    crate::tr!("sessions.global")
                } else {
                    crate::tr!("sessions.project")
                };
                Ok(crate::memory::cleanup::render(
                    name,
                    &entries,
                    &injected,
                    since,
                    crate::session::now(),
                ))
            })
            .await?;
            say(&text)
        }
        ["stats"] => {
            let entries = blocking(move || memory.all()).await?;
            let bytes = |scope: Scope| -> (usize, usize) {
                let list: Vec<_> = entries.iter().filter(|(s, _)| *s == scope).collect();
                (list.len(), list.iter().map(|(_, e)| e.content.len()).sum())
            };
            let (project, project_bytes) = bytes(Scope::Project);
            let (global, global_bytes) = bytes(Scope::Global);
            let total = project_bytes + global_bytes;
            let used = |scope: Scope| {
                crate::memory::store::Usage::of(
                    entries.iter().filter(|(s, _)| *s == scope).map(|(_, e)| e),
                )
                .ratio()
                    * 100.0
            };
            let mut text = crate::trf!(
                "sessions.stats",
                used(Scope::Project),
                crate::paths::display(app.sessions.memory.directory(Scope::Project)),
                used(Scope::Global),
                crate::paths::display(app.sessions.memory.directory(Scope::Global)),
                crate::memory::store::ENTRIES_LIMIT,
                if total <= INLINE_LIMIT {
                    crate::tr!("sessions.inline").to_owned()
                } else {
                    crate::trf!("sessions.ranked", crate::memory::recall::TOP_K)
                }
            );
            text.push_str(&crate::trf!(
                "sessions.vector",
                if app.sessions.recall.embedder.is_some() {
                    crate::tr!("sessions.vector_enabled")
                } else {
                    crate::tr!("sessions.vector_disabled")
                }
            ));
            text.push_str(&app.sessions.extractor.status());
            text.push_str(&app.sessions.titler.status());
            say(&text)
        }
        ["source", id] => {
            let reference = id.to_string();
            let (scope, entry) = blocking(move || memory.find(&reference)).await?;
            let mut text = crate::trf!(
                "sessions.source",
                entry.id,
                scope.name(),
                entry.title,
                entry.source,
                crate::session::time::stamp(entry.created),
                crate::session::time::stamp(entry.updated)
            );
            if entry.provenance.is_empty() {
                text.push_str(crate::tr!("sessions.no_source"));
            }
            let current = crate::memory::store::content_hash(&entry.content);
            for source in &entry.provenance {
                text.push_str(&crate::trf!(
                    "sessions.provenance",
                    source.kind,
                    crate::session::time::stamp(source.at),
                    if source.session.is_empty() {
                        String::new()
                    } else {
                        crate::trf!(
                            "sessions.source_session",
                            &source.session[..source.session.len().min(8)]
                        )
                    },
                    source.messages.map_or(String::new(), |(a, b)| crate::trf!(
                        "sessions.source_messages"
                    )),
                    if source.transcript_hash.is_empty() {
                        String::new()
                    } else {
                        crate::trf!(
                            "sessions.source_transcript",
                            &source.transcript_hash[..12.min(source.transcript_hash.len())]
                        )
                    },
                    if source.content_hash == current {
                        crate::tr!("sessions.source_same")
                    } else {
                        crate::tr!("sessions.source_changed")
                    }
                ));
                text.push_str(&crate::trf!(
                    "sessions.evidence",
                    match source.evidence_type {
                        Some(crate::memory::store::EvidenceType::UserStatement) =>
                            crate::tr!("sessions.user_statement"),
                        Some(crate::memory::store::EvidenceType::ModelInference) =>
                            crate::tr!("sessions.model_inference"),
                        None => crate::tr!("sessions.unknown"),
                    },
                    source
                        .scope
                        .map_or(crate::tr!("sessions.unknown"), Scope::name),
                    source
                        .environment
                        .as_deref()
                        .unwrap_or(crate::tr!("sessions.unknown")),
                    source.verified_at.map_or(
                        crate::tr!("sessions.unknown").into(),
                        crate::session::time::stamp
                    ),
                ));
                if !source.evidence.is_empty() {
                    for line in source.evidence.lines().take(12) {
                        text.push_str(&format!("    {line}\n"));
                    }
                }
            }
            text.push_str(crate::tr!("sessions.disclaimer"));
            say(&text)
        }
        ["dream", "backups"] => {
            let dreamer = app.sessions.dreamer.clone();
            let backups = blocking(move || dreamer.backups()).await?;
            if backups.is_empty() {
                say(crate::tr!("sessions.no_backups"))
            } else {
                say(&format!("{}\n", backups.join("\n")))
            }
        }
        ["dream", "show", backup] => {
            let dreamer = app.sessions.dreamer.clone();
            let backup = backup.to_string();
            let entries = blocking(move || dreamer.backup_entries(&backup)).await?;
            let text = entries
                .into_iter()
                .map(|(id, title)| format!("{id} {title}\n"))
                .collect::<String>();
            say(if text.is_empty() {
                crate::tr!("sessions.backup_empty")
            } else {
                &text
            })
        }
        ["dream", "preview", backup, id] => {
            let dreamer = app.sessions.dreamer.clone();
            let backup = backup.to_string();
            let id = id.to_string();
            let (token, preview) = blocking(move || dreamer.preview_restore(&backup, &id)).await?;
            say(&crate::trf!("sessions.confirm_memory"))
        }
        ["dream", "restore", token] => {
            memory
                .authorize_write(Scope::Project, CancellationToken::new())
                .await?;
            let dreamer = app.sessions.dreamer.clone();
            let token = token.to_string();
            let id = blocking(move || dreamer.restore(&token)).await?;
            say(&crate::trf!("sessions.memory_restored"))
        }
        ["dream"] | ["dream", "status"] => say(&app.sessions.dreamer.status()),
        ["dream", "run"] => {
            let dreamer = app.sessions.dreamer.clone();
            if app.settings.one_shot {
                let summary = dreamer.run("manual").await?;
                say(&format!("{summary}\n"))
            } else {
                tokio::spawn(async move {
                    let outcome = dreamer.run("manual").await;
                    let _ = print_text(
                        &match outcome {
                            Ok(_) => crate::tr!("sessions.dream_done").into(),
                            Err(err) => format!("\n[dream] {err}\n"),
                        },
                        true,
                    );
                });
                say(crate::tr!("sessions.dream_started"))
            }
        }
        _ => Err(Error::Tool(crate::tr!("sessions.memory_usage").into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_show_each_request_and_its_conclusion() {
        let mut session = Session::new("/w".into(), "Openai".into(), "m".into(), None);
        let long_answer = "long answer\n".repeat(100);
        session.messages.push(Message::human("first request"));
        session.messages.push(Message {
            role: Role::Assistant,
            blocks: vec![Block::Text(long_answer.clone())],
            origin: crate::domain::Origin::Unknown,
        });
        session.messages.push(Message::human("second request"));
        session.messages.push(Message::user(
            "[sent while the previous task was running]\nverify again",
        ));
        let turns: Vec<_> = session.turns().iter().map(|turn| turn.record()).collect();
        assert_eq!(turns.len(), 3);
        let list = turn_list(&turns);
        assert!(
            list.contains("1. first request\n") && list.contains("3. verify again\n"),
            "{list}"
        );
        let first = turn_text(0, &turns[0]);
        assert!(first.contains("用户：\nfirst request") && first.contains(long_answer.trim()));
        assert!(turn_text(2, &turns[2]).contains("（这一轮没有文字回复）"));
    }

    #[test]
    fn markdown_export_includes_tool_calls_and_results() {
        let mut session = Session::new("/w".into(), "Openai".into(), "m".into(), None);
        session.messages.push(Message::user("Fix the bug"));
        session.messages.push(Message {
            role: Role::Assistant,
            blocks: vec![
                Block::Text("Looking.".into()),
                Block::ToolUse {
                    id: "1".into(),
                    name: "read".into(),
                    input: serde_json::json!({"path":"a.rs"}),
                    extra: None,
                },
            ],
            origin: crate::domain::Origin::Unknown,
        });
        session.messages.push(Message {
            role: Role::User,
            blocks: vec![Block::ToolResult {
                id: "1".into(),
                content: "fn main() {} ```".into(),
                is_error: true,
            }],
            origin: crate::domain::Origin::Unknown,
        });
        let text = markdown(&session);
        assert!(text.starts_with("# Fix the bug\n"));
        assert!(text.contains("**工具调用 `read`**\n\n```json\n{\n  \"path\": \"a.rs\"\n}\n```"));
        assert!(text.contains("**工具结果（失败）**\n\n````text\nfn main() {} ```\n````"));
        let lines = history_lines(
            &[crate::session::SessionSummary::live(&session)],
            Some(&session.id),
            false,
        );
        assert!(
            lines.contains("  1. ") && lines.contains("Fix the bug") && lines.contains("（当前）")
        );
    }

    #[test]
    fn replay_html_escapes_content_and_shows_goal_tools_and_summary() {
        let mut session = Session::new("/w".into(), "Openai".into(), "m".into(), Some((1.0, 2.0)));
        session
            .messages
            .push(Message::user("修复 <bug> 导致的崩溃\n详细步骤见下"));
        session.messages.push(Message {
            role: Role::Assistant,
            blocks: vec![
                Block::Text("我先看看 <main>。".into()),
                Block::ToolUse {
                    id: "t1".into(),
                    name: "read".into(),
                    input: serde_json::json!({"path": "src/<x>.rs"}),
                    extra: None,
                },
            ],
            origin: crate::domain::Origin::Unknown,
        });
        session.messages.push(Message {
            role: Role::User,
            blocks: vec![Block::ToolResult {
                id: "t1".into(),
                content: "fn main() { println!(\"<hi>\"); }".into(),
                is_error: false,
            }],
            origin: crate::domain::Origin::Unknown,
        });
        session.accounting.model_calls = 1;
        session.accounting.usage.input = 120;
        session.accounting.usage.output = 34;
        let html = replay_html(&session);
        assert!(html.contains("<html lang=\"zh-CN\">"), "{html}");
        assert!(!html.contains(" UTC</td>"), "{html}");
        // The goal is the escaped first line of the first request.
        assert!(
            html.contains("<p>修复 &lt;bug&gt; 导致的崩溃</p>"),
            "{html}"
        );
        assert!(html.contains("第 1 轮"), "{html}");
        assert!(html.contains("我先看看 &lt;main&gt;。"), "{html}");
        assert!(html.contains("<code>read</code>"), "{html}");
        assert!(html.contains("src/&lt;x&gt;.rs"), "{html}");
        assert!(html.contains(">成功</span>"), "{html}");
        assert!(html.contains("<details><summary>结果</summary>"), "{html}");
        assert!(html.contains("println!(&quot;&lt;hi&gt;&quot;)"), "{html}");
        assert!(
            html.contains("模型调用") && html.contains("输入 120 / 输出 34"),
            "{html}"
        );
        // Nothing dynamic may survive unescaped, and no external resource is referenced.
        assert!(!html.contains("<bug>") && !html.contains("<hi>"), "{html}");
        assert!(
            !html.contains("<script")
                && !html.contains("<link")
                && !html.contains("http://")
                && !html.contains("https://"),
            "{html}"
        );
    }
}
