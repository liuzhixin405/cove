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
        MAX_SESSIONS, Session, SessionPersistence, SessionScope, State, Store, TitleSource,
        history_lines,
    },
    tools::ToolExecutor,
};

pub(crate) const HELP: &str = "\
/resume [list|all|search <words>|<n|id>|detail <n|id>|rename <n|id> <名字>|delete <n|id>|clear [all] [confirm]|clean|export [file]]  会话历史（列表后直接输入编号即可恢复；新会话中输入 继续 回到上一个任务）
/continue [<n|id>]  列出当前工作区的会话供选择，或直接恢复指定会话；未完成任务会继续运行
/rename <名字>  给当前会话改名（AI 生成的标题不会再覆盖它）
/handoff [重点]  换话题时交接：模型在原上下文上写一份交接摘要（做了什么、定了什么、没做完什么），cove 附上改过的文件、提交和未提交的改动，在新会话里从这份摘要接着做；原会话原样保留
/back  回到交接前的原会话（交接出来的会话里可用）
/turns [<n>]  查看当前会话每一轮的提问和结论；交互终端打开阅读器
/replay [<n|id>]  会话回放：把会话渲染成零依赖的单文件 HTML 时间线报告（缺省为当前会话），写入数据目录 replay/ 并打印路径
/suggestions [list|analyze|accept <hash>|reject <hash>|revoke <hash> <reason>]  当前会话的人工审核建议
/status usage  本会话：账户、花费、API 与实际耗时、代码改动、各模型 token
/status cost [month|YYYY-MM|30d|24h|today|all] [export [file]]  按服务商/模型统计用量；export 导出 CSV
/usage  同 /status usage
/cost [month|YYYY-MM|30d|24h|today|all] [export [file]]  同 /status cost
/undo [<#n|hash>|files <#n|hash> <file…>|confirm]  列出回滚点；/undo #n 预览恢复，/undo confirm 执行（含 Shell 的影响）
/config memory [list|add [global] <text>|remove <id>|search <query>|stats|review [project|global]|source <id>|dream [status|run|backups|show <backup>|preview <backup> <id>|restore <token>]]  长期记忆：查看、添加、删除、搜索、清理建议、整理";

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
            Some(what) => (None, Some(format!("自动快照已关闭：工作区是 {what}"))),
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
                &format!(
                    "[history] 已清理 {} 个旧会话（max_sessions={}）\n",
                    report.sessions, self.max_sessions
                ),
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
    let mut out = String::from("账户\n");
    out.push_str(&row(
        "认证方式",
        &auth_method(&settings.provider, &settings.key_source),
    ));
    out.push_str(&row(
        "模型",
        &format!("{} ({})", settings.model, settings.base_url),
    ));
    out.push_str(&format!("\n用量（会话 {}）\n", &app.session.id[..8]));
    let cost = accounting.cost.map_or(
        "未知（缺少用量、价格或请求结果）".to_owned(),
        crate::app::render::usd,
    );
    out.push_str(&row("总花费", &cost));
    out.push_str(&row(
        "API 耗时",
        &duration(std::time::Duration::from_millis(accounting.api_ms)),
    ));
    let wall = crate::session::now().saturating_sub(app.session.created);
    out.push_str(&row(
        "实际耗时",
        &format!(
            "自会话开始 {}",
            duration(std::time::Duration::from_secs(wall))
        ),
    ));
    out.push_str(&row(
        "代码改动",
        &format!(
            "新增 {} 行，删除 {} 行（文件工具）",
            accounting.lines_added, accounting.lines_removed
        ),
    ));
    out.push_str(&row("模型调用", &accounting.model_calls.to_string()));
    out.push_str("\n各模型用量\n");
    if accounting.by_model.is_empty() {
        out.push_str("  暂无\n");
    }
    for (model, spend) in &accounting.by_model {
        let cost = spend
            .cost
            .map_or("花费未知".to_owned(), crate::app::render::usd);
        out.push_str(&format!(
            "  {model}\n    输入 {}，输出 {}，缓存读取 {}，缓存写入 {}，{} 次调用（{cost}）\n",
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
    // CJK characters take two columns.
    let width: usize = label
        .chars()
        .map(|c| if c.is_ascii() { 1 } else { 2 })
        .sum();
    format!(
        "  {label}{}{value}\n",
        " ".repeat(16usize.saturating_sub(width))
    )
}

/// The provider as a person would name it, and where its key came from.
fn auth_method(provider: &str, key_source: &str) -> String {
    let name = match provider {
        "bedrock" => "Amazon Bedrock",
        "anthropic" | "claude" => "Anthropic API",
        "openai" => "OpenAI API",
        "openai-responses" => "OpenAI Responses",
        "deepseek" => "DeepSeek",
        "openrouter" => "OpenRouter",
        "openai-compatible" => "OpenAI 兼容端点",
        other => other,
    };
    match key_source {
        "config" => format!("{name}（密钥来自配置文件）"),
        "" => name.to_owned(),
        variable => format!("{name}（密钥来自 {variable}）"),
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
            return Some(Err(Error::Session(format!(
                "上次列表中没有第 {number} 项；输入 /resume 重新列出会话"
            ))));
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
            return Some(
                say(&format!(
                    "[resume] 任务 #{number}（{title}）因上下文无法压缩而中断，回到它会同样失败，所以没有回去；请直接描述接着要做的事，在这个新会话里从头开始（确实要回去，输入 /resume {number}）\n"
                ))
                .map(|()| false),
            );
        }
        return match say(&format!(
            "[resume] 这个请求就是任务 #{number}，但它因上下文无法压缩而中断，回去会同样失败；在这个新会话里从头开始\n"
        )) {
            Ok(()) => None,
            Err(err) => Some(Err(err)),
        };
    }
    let note = if continuing {
        format!(
            "[resume] 回到任务 #{number}：{}\n",
            latest_task_title(&session)
        )
    } else {
        format!("[resume] 这个请求就是未完成的任务 #{number}；接着做，不从头开始\n")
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
        "（这一轮没有文字回复）"
    } else {
        turn.reply.as_str()
    };
    format!(
        "第 {} 轮{}：\n用户：\n{}\n\n结论：\n{}\n",
        index + 1,
        if turn.archived { "（已压缩）" } else { "" },
        turn.input.trim(),
        reply.trim()
    )
}

/// The numbered requests of a session, for plain output.
fn turn_list(turns: &[crate::session::TurnRecord]) -> String {
    let mut text = String::from("当前对话（输入 /turns <编号> 查看这一轮的提问和结论）：\n");
    for (index, turn) in turns.iter().enumerate() {
        let title = crate::session::title_from(&turn.input)
            .unwrap_or_else(|| crate::text::clip(&turn.input, 60, crate::text::TRUNCATED));
        text.push_str(&format!(
            "{}. {title}{}\n",
            index + 1,
            if turn.archived { "（已压缩）" } else { "" }
        ));
    }
    text
}

/// `/turns`: each turn's request and conclusion, also turns a compaction removed.
/// The console opens the reader on the current session.
fn browse_turns(app: &Application, number: Option<&str>) -> Result<()> {
    let summary = app.store.summary(&app.session);
    if summary.turns.is_empty() {
        return say("当前会话没有可浏览的对话。\n");
    }
    if let Some(number) = number {
        let index = number
            .parse::<usize>()
            .ok()
            .and_then(|number| number.checked_sub(1))
            .filter(|index| *index < summary.turns.len())
            .ok_or_else(|| {
                Error::Session(format!("对话编号须在 1..{} 之间", summary.turns.len()))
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
        let view =
            crate::app::history::HistoryView::new("当前会话", vec![entry], false, console.color())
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
        _ => return Err(Error::Session(
            "用法：/suggestions [list|analyze|accept <hash>|reject <hash>|revoke <hash> <reason>]"
                .into(),
        )),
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
        return Err(Error::Session(format!(
            "用法：/rename <名字>（当前标题：{}）",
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
    say(&format!("会话已改名为：{name}\n"))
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
    format!("{count} 轮")
}

/// The line shown at startup when a memory scope of this workspace is near its limits.
pub(crate) fn memory_notice(app: &Application) -> Option<String> {
    let entries = app.sessions.memory.all().ok()?;
    let mut text = String::new();
    for (scope, name) in [(Scope::Project, "项目"), (Scope::Global, "全局")] {
        let usage = crate::memory::store::Usage::of(
            entries.iter().filter(|(s, _)| *s == scope).map(|(_, e)| e),
        );
        if usage.near_full() {
            let command = if scope == Scope::Global {
                "/config memory review global"
            } else {
                "/config memory review"
            };
            text.push_str(&format!(
                "{name}记忆快满了：{}。满了以后自动提取和 dream 都写不进去；{command} 列出最久没用到的条目。\n",
                usage.summary()
            ));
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
        "未完成"
    } else {
        "已完成"
    };
    Some(format!(
        "上次在这里的任务：#{number} {}（{}，{state}，{}）。输入 /continue 选择会话，/resume 查看全部。\n",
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
                .ok_or_else(|| {
                    Error::Session(format!(
                        "没有第 {number} 个可继续的会话；输入 /continue 查看列表"
                    ))
                })?,
            _ => pick(app, reference)?,
        };
        if id != app.session.id {
            resume(app, &id, false).await?;
        }
        if app.session.unfinished() {
            app.execute(None).await?;
        } else {
            say("已恢复会话上下文；可以直接继续对话。\n")?;
        }
        return Ok(());
    }

    let sessions = continue_candidates(app);
    if sessions.is_empty() {
        say("没有可继续的历史会话。\n")?;
        return Ok(());
    }
    app.sessions.remember_list(Some(
        sessions.iter().map(|session| session.id.clone()).collect(),
    ));
    // The console shows the panel; plain output prints the list (never both).
    if !offer_history(app, "继续会话", &sessions, "/continue", false, None) {
        let summaries: Vec<_> = sessions.iter().map(|s| app.store.summary(s)).collect();
        say(&format!(
            "最近会话（输入 /continue <编号> 选择）：\n{}\n",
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
                    "这里还没有可恢复的会话；/resume all 查看其他工作区的会话".to_owned()
                } else {
                    format!(
                        "没有编号为 {number} 的会话（列表共 {} 个，编号 1..{}）；输入 /resume 重新查看",
                        ids.len(),
                        ids.len()
                    )
                })
            });
    }
    if reference.len() < 4 || !reference.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Session(
            "请使用 /resume 列表中的编号，或会话 ID（至少 4 位十六进制前缀）".into(),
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
        [] => Err(Error::Session(
            "没有这个 ID 的会话；输入 /resume all 查看所有会话".into(),
        )),
        many => Err(Error::Session(format!(
            "会话 ID 前缀 {reference} 匹配到多个会话（{}）；请多输入几位",
            many.iter()
                .map(|id| &id[..id.len().min(8)])
                .collect::<Vec<_>>()
                .join("、")
        ))),
    }
}

/// Switches to session `id`; `Ok(true)` when the program restarts to do so.
async fn resume(app: &mut Application, id: &str, show_continue_hint: bool) -> Result<bool> {
    if id == app.session.id {
        say("已经在使用这个会话。\n")?;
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
        say("这个会话有被中断的任务：输入 /continue 恢复，或直接发送新消息。\n")?;
    }
    Ok(false)
}

/// `/back`: the session this one was handed over from (`/handoff`).
async fn back(app: &mut Application) -> Result<bool> {
    let Some(origin) = app.session.handoff_from.clone() else {
        return Err(Error::Session(
            "当前会话不是用 /handoff 交接出来的，没有可回去的原会话；/resume 列出本目录的会话"
                .into(),
        ));
    };
    resume(app, &origin, true).await
}

/// A session of another workspace resumes in a restart there, the way `/cd` switches:
/// the tools, checkpoints and permissions of a workspace belong to its process.
fn resume_elsewhere(app: &mut Application, session: &Session) -> Result<bool> {
    let cwd = crate::paths::display(&session.cwd);
    let command = format!("cove --cwd \"{cwd}\" --resume {}", session.id);
    if app.settings.one_shot {
        return Err(Error::Session(format!(
            "该会话属于另一个工作区 {cwd}；单次运行不能切换目录，请运行：{command}"
        )));
    }
    if !session.cwd.is_dir() {
        return Err(Error::Session(format!(
            "该会话的工作区 {cwd} 已不存在，无法在那里恢复；/resume detail {} 可查看它的内容",
            &session.id[..session.id.len().min(8)]
        )));
    }
    if app.store.root().starts_with(&session.cwd) {
        return Err(Error::Session(format!(
            "该会话的工作区 {cwd} 包含数据目录，不能在这里切换过去；请退出后运行：{command}"
        )));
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
        &format!(
            "[resume] 注意：会话 {} 属于另一个工作区 {cwd}；正在切换到该目录重启并恢复它。当前会话 {} 已保存，回来用 /cd {}。
",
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
            crate::text::clip(turn.input.trim(), 800, crate::text::TRUNCATED)
        ));
        if !turn.reply.is_empty() {
            text.push_str(&format!(
                "{}\n",
                crate::text::clip(&turn.reply, 2000, crate::text::TRUNCATED)
            ));
        }
    }
    let shown = if records.len() > TURNS {
        format!("共 {} 轮，显示最后 {TURNS} 轮", records.len())
    } else {
        turns(records.len())
    };
    // Which turn "继续" picks up must be visible, not inferred.
    if session.unfinished() {
        text.push_str("（这一轮没做完：输入“继续”接着做；要做别的事，先用 /new 开新会话）\n");
    }
    print_text(
        &format!(
            "── 之前的对话（{shown}；/turns 查看全部）──{text}── 之前的对话到此结束；模型保有完整上下文 ──\n"
        ),
        true,
    )?;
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
                notes.push(format!("{empty} 个空会话未列出"));
            }
            if hidden > 0 {
                notes.push(format!(
                    "另有 {hidden} 个其他工作区的会话未显示，/resume all 可列出"
                ));
            }
            app.sessions
                .remember_list(Some(sessions.iter().map(|s| s.id.clone()).collect()));
            let note = (!notes.is_empty()).then(|| notes.join("；"));
            let title = if all {
                "恢复会话 · 全部工作区"
            } else {
                "恢复会话"
            };
            if !offer_history(app, title, &sessions, "/resume", all, note) {
                let summaries: Vec<_> = sessions.iter().map(|s| app.store.summary(s)).collect();
                let mut text = history_lines(&summaries, None, all);
                for note in &notes {
                    text.push_str(&format!("{note}。\n"));
                }
                if sessions.is_empty() {
                    text.push_str("这里还没有会话记录；直接输入请求即可开始。\n");
                } else {
                    text.push_str("输入编号即可恢复，或用 /resume detail <n> 查看详情。\n");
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
            let title = format!("搜索：{query}");
            if found.is_empty() {
                say("没有找到匹配的会话；换个关键词再试，或用 /resume all 列出全部。\n")?;
            } else if !offer_history(app, &title, &found, "/resume", true, None) {
                let summaries: Vec<_> = found.iter().map(|s| app.store.summary(s)).collect();
                let mut text = history_lines(&summaries, None, true);
                text.push_str("输入编号即可恢复。\n");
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
            say(&format!(
                "会话 {} 已改名为：{name}\n",
                &id[..id.len().min(8)]
            ))?;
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
                return Err(Error::Session(
                    "不能删除当前会话；请先 /new 开新会话，再删除它".into(),
                ));
            }
            let lease = app.store.acquire(&id)?;
            let session = app.store.load(&id)?;
            authorize_store(app).await?;
            app.store.remove(&session)?;
            drop(lease);
            say(&format!(
                "已删除会话 {}（{}）。\n",
                &id[..8],
                session.display_title()
            ))?;
        }
        ["clear", flags @ ..] => {
            let all = flags.contains(&"all");
            let confirm = flags.contains(&"confirm");
            if flags.iter().any(|flag| !matches!(*flag, "all" | "confirm")) {
                return Err(Error::Session("用法：/resume clear [all] [confirm]".into()));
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
                say(&format!(
                    "将删除 {} 个会话（{}），保留当前会话。确认请运行 /resume clear{} confirm。\n",
                    targets.len(),
                    if all {
                        "所有工作区"
                    } else {
                        "本工作区"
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
            say(&format!(
                "已删除 {removed} 个会话；{busy} 个正被其他进程使用，已保留。\n"
            ))?;
        }
        ["clean"] => {
            authorize_store(app).await?;
            let report = app.store.clean(&app.session.id)?;
            let mut text = format!(
                "历史已整理：扫描 {} 个，修复标题 {} 个，移走不可读的 {} 个，跳过使用中的 {} 个。\n",
                report.scanned,
                report.titles_fixed,
                report.quarantined.len(),
                report.in_use
            );
            for item in &report.quarantined {
                text.push_str(&format!(
                    "  已移走：{}\n",
                    crate::text::clip(item, 300, crate::text::TRUNCATED)
                ));
            }
            if let Some(backup) = report.backup {
                text.push_str(&format!("备份：{}\n", crate::paths::display(&backup)));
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
            say(&format!(
                "对话记录已导出到 {}\n",
                crate::paths::display(&path)
            ))?;
        }
        [reference] => {
            let id = pick(app, reference)?;
            return resume(app, &id, true).await;
        }
        _ => {
            return Err(Error::Session(
                "用法：/resume [list|all|search <words>|<n|id>|detail <n|id>|rename <n|id> <名字>|delete <n|id>|clear [all] [confirm]|clean|export [file]]".into(),
            ));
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
    let mut out = format!(
        "{}\nid={} state={:?}\nworkspace={}\nmodel={} ({})\ncreated={} updated={}\nmessages={} user_turns={} compactions={} model_calls={} input_tokens={} output_tokens={} estimated_cost={}\n",
        session.display_title(),
        session.id,
        session.state,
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
            .map_or("unknown".into(), |cost| format!("${cost:.4}"))
    );
    let requests: Vec<String> = session
        .turns()
        .iter()
        .filter_map(|turn| crate::session::title_from(turn.input))
        .collect();
    if !requests.is_empty() {
        out.push_str("最近的请求：\n");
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
    say(&format!(
        "会话回放已生成：{}\n",
        crate::paths::display(&path)
    ))
}

/// Markdown transcript including tool calls and (bounded) results; no secrets are
/// stored in sessions, so none can be exported.
pub fn markdown(session: &Session) -> String {
    let mut out = format!(
        "# {}\n\n- 会话：`{}`\n- 工作区：`{}`\n- 模型：{}（{}）\n- 创建：{}，更新：{}\n- 模型调用：{} 次，token 输入/输出：{}/{}，预估花费：{}\n\n---\n\n",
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
            .map_or("unknown".into(), |cost| format!("${cost:.4}"))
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
            (Role::User, crate::session::turns::Mark::Start { .. }) => "## 用户\n\n",
            (Role::User, crate::session::turns::Mark::Summary { .. })
                if crate::engine::handoff::is_handoff(message) =>
            {
                "## 交接摘要\n\n"
            }
            (Role::User, crate::session::turns::Mark::Summary { .. }) => "## 压缩摘要\n\n",
            (Role::User, _) if matches!(message.blocks.first(), Some(Block::Text(_))) => {
                "## 系统提示\n\n"
            }
            (Role::User, _) => "",
            (Role::Assistant, _) => "## 助手\n\n",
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
                    out.push_str(&format!("**工具调用 `{name}`**\n\n"));
                    out.push_str(&fence(
                        &serde_json::to_string_pretty(input).unwrap_or_default(),
                        "json",
                    ));
                }
                Block::ToolResult {
                    content, is_error, ..
                } => {
                    out.push_str(if *is_error {
                        "**工具结果（失败）**\n\n"
                    } else {
                        "**工具结果**\n\n"
                    });
                    out.push_str(&fence(
                        &crate::text::clip(content, 8 * 1024, crate::text::TRUNCATED),
                        "text",
                    ));
                }
                Block::Image { media_type, .. } => {
                    out.push_str(&format!("*[图片附件：{media_type}]*\n\n"));
                }
                Block::Reasoning(_) | Block::Thinking(_) => {}
            }
        }
    }
    for call in &session.pending {
        out.push_str(&format!(
            "> 待处理的工具调用 `{}`（{:?}）——不属于已完成的历史。\n\n",
            call.name, call.state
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
            return crate::text::clip(value, 120, crate::text::TRUNCATED);
        }
    }
    crate::text::clip(
        &serde_json::to_string(input).unwrap_or_default(),
        120,
        crate::text::TRUNCATED,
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
        .unwrap_or("（没有用户请求）");

    let mut timeline = String::new();
    let mut round = 0usize;
    let mut items: Vec<String> = Vec::new();
    let mut verify_failures = 0u32;
    let flush = |round: usize, items: &mut Vec<String>, timeline: &mut String| {
        if round == 0 && items.is_empty() {
            return;
        }
        timeline.push_str(&format!(
            "<section class=\"round\"><h2>第 {round} 轮</h2>\n"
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
                                Some(input) => ("user", "用户", input),
                                None => ("system", "系统", text.as_str()),
                            };
                            items.push(format!(
                                "<div class=\"msg {class}\"><div class=\"role\">{label}</div><pre>{}</pre></div>\n",
                                html_escape(text.trim())
                            ));
                        }
                        // Tool results render with their call, not as messages.
                        Block::ToolResult { .. } => {}
                        Block::Image { media_type, .. } => items.push(format!(
                            "<div class=\"msg user\"><div class=\"role\">用户</div><p class=\"note\">[图片附件：{}]</p></div>\n",
                            html_escape(media_type)
                        )),
                        _ => {}
                    }
                }
            }
            Role::Assistant => {
                for block in &message.blocks {
                    match block {
                        Block::Text(text) => items.push(format!(
                            "<div class=\"msg assistant\"><div class=\"role\">助手</div><pre>{}</pre></div>\n",
                            html_escape(text.trim())
                        )),
                        Block::ToolUse { id, name, input, .. } => {
                            let (badge, detail) = match results.get(id.as_str()) {
                                Some((false, content)) => (
                                    "<span class=\"badge ok\">成功</span>",
                                    format!(
                                        "<details><summary>结果</summary><pre>{}</pre></details>",
                                        html_escape(&crate::text::clip(content, 8 * 1024, crate::text::TRUNCATED))
                                    ),
                                ),
                                Some((true, content)) => (
                                    "<span class=\"badge err\">失败</span>",
                                    format!(
                                        "<details><summary>结果（失败）</summary><pre>{}</pre></details>",
                                        html_escape(&crate::text::clip(content, 8 * 1024, crate::text::TRUNCATED))
                                    ),
                                ),
                                None => (
                                    "<span class=\"badge pending\">无结果</span>",
                                    String::new(),
                                ),
                            };
                            items.push(format!(
                                "<div class=\"tool\">{badge} <code>{}</code> <span class=\"args\">{}</span>{detail}</div>\n",
                                html_escape(name),
                                html_escape(&param_summary(input))
                            ));
                        }
                        Block::Image { media_type, .. } => items.push(format!(
                            "<p class=\"note\">[图片附件：{}]</p>\n",
                            html_escape(media_type)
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
        timeline.push_str("<p class=\"note\">这个会话还没有对话内容。</p>\n");
    }

    let cost = session
        .accounting
        .cost
        .map_or("未知".to_owned(), crate::app::render::usd);
    let mut summary = format!(
        "<table><tr><th>模型调用</th><td>{} 次</td></tr>\
         <tr><th>Token</th><td>输入 {} / 输出 {}</td></tr>\
         <tr><th>预估花费</th><td>{cost}</td></tr>",
        session.accounting.model_calls,
        session.accounting.usage.input,
        session.accounting.usage.output
    );
    if verify_failures > 0 {
        summary.push_str(&format!(
            "<tr><th>验证结论</th><td>自动验证曾未通过 {verify_failures} 次</td></tr>"
        ));
    }
    summary.push_str("</table>\n");

    format!(
        "<!DOCTYPE html>\n<html lang=\"zh-CN\">\n<head>\n<meta charset=\"utf-8\">\n\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
<title>会话回放 - {}</title>\n<style>{CSS}</style>\n</head>\n<body>\n\
<header><h1>会话回放</h1>\n<table class=\"meta\">\
<tr><th>会话</th><td><code>{}</code></td></tr>\
<tr><th>工作区</th><td>{}</td></tr>\
<tr><th>模型</th><td>{}（{}）</td></tr>\
<tr><th>创建</th><td>{} UTC</td></tr>\
<tr><th>更新</th><td>{} UTC</td></tr></table>\n</header>\n\
<section class=\"goal\"><h2>任务目标</h2><p>{}</p></section>\n\
{timeline}\
<section class=\"summary\"><h2>收尾</h2>{summary}</section>\n\
</body>\n</html>\n",
        html_escape(&session.display_title()),
        html_escape(&session.id),
        html_escape(&crate::paths::display(&session.cwd)),
        html_escape(&session.model),
        html_escape(&session.protocol),
        crate::session::time::stamp(session.created),
        crate::session::time::stamp(session.updated),
        html_escape(goal)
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
            return Err(Error::Tool(
                "用法：/status cost [month|YYYY-MM|30d|24h|today|all] [export [file]]".into(),
            ));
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
        text.push_str(&format!(
            "已导出 {} 次调用到 {}\n",
            entries.len(),
            crate::paths::display(&path)
        ));
    }
    text.push_str(&format!(
        "账本：{}（每次调用一行 JSON，保留 13 个月）\n",
        crate::paths::display(app.sessions.ledger.dir())
    ));
    say(&text)
}

// ---------------------------------------------------------------- undo / diff

fn snapshots(app: &Application) -> Result<Arc<Snapshots>> {
    app.sessions.snapshots.clone().ok_or_else(|| {
        Error::Workspace(format!(
            "Git 快照不可用（{}）；/undo 只能回滚上一个任务的文件工具编辑（/undo 预览，/undo confirm 执行）",
            app.sessions.snapshot_error.as_deref().unwrap_or("未启动")
        ))
    })
}

/// Restore points shown by `/undo`; older ones are still reachable as `#n`.
const UNDO_SHOWN: usize = 15;

async fn undo_overview(app: &Application) -> Result<()> {
    let snapshots = snapshots(app)?;
    let list = snapshots.list(crate::session::snapshot::KEEP).await?;
    let mut text = String::from(
        "回滚点（最新在前；每个任务开始改动前一个，会改东西的 Shell 和子代理前各一个；恢复包含 Shell 的影响）：\n",
    );
    for (index, info) in list.iter().take(UNDO_SHOWN).enumerate() {
        text.push_str(&format!(
            "  #{:<2} {}  {}\n",
            index + 1,
            crate::session::time::stamp(info.time),
            info.label.trim_start_matches("[cove] ")
        ));
    }
    if list.len() > UNDO_SHOWN {
        text.push_str(&format!(
            "  ……还有 {} 个更早的（#{}–#{}）\n",
            list.len() - UNDO_SHOWN,
            UNDO_SHOWN + 1,
            list.len()
        ));
    }
    if list.is_empty() {
        text.push_str("  还没有回滚点（任务第一次改动前自动创建）\n");
    }
    text.push_str(
        "/undo #n 预览恢复整个工作区；/undo files #n <文件…> 只恢复指定文件；预览后 /undo confirm 执行。\n",
    );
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
    let mut text = format!(
        "从快照 {} 恢复{}（{}，{}）：\n",
        target.short(),
        if paths.is_empty() {
            "整个工作区（文件和 Shell 的影响）"
        } else {
            "所选文件"
        },
        crate::session::time::stamp(target.time),
        target.label
    );
    for item in planned.iter().take(200) {
        text.push_str(&format!("  {:<8} {}\n", item.action, item.path));
    }
    if planned.len() > 200 {
        text.push_str(&format!("  ……另有 {} 项\n", planned.len() - 200));
    }
    if planned.is_empty() {
        text.push_str("  没有差异，无需恢复。\n");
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
    text.push_str(
        "恢复前会先为当前状态创建快照，所以这次恢复本身也能撤销。\n运行 /undo confirm 执行（在此之前工作区若有变化会被拒绝）。\n",
    );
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
        .ok_or_else(|| {
            Error::Workspace(
                "没有待确认的恢复；先用 /undo #n 预览（/undo 列出回滚点），再 /undo confirm".into(),
            )
        })?;
    if !app.session.pending.is_empty() {
        return Err(Error::Session(
            "有待处理的工具调用；请先 /continue 完成，或用 /resolve <call-id> executed|not-run 确认，再恢复".into(),
        ));
    }
    let (planned, current) = snapshots.plan(&pending.target.hash, &pending.paths).await?;
    if current != pending.token {
        return Err(Error::Workspace(format!(
            "预览之后工作区发生了变化；请重新预览：{}",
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
    recorded.map_err(|err| {
        Error::Workspace(format!(
            "已恢复，但未能更新检查点：{err}；恢复前的状态已保存为快照 {}，请手动核对",
            &backup[..10]
        ))
    })?;
    say(&format!(
        "已从快照 {} 恢复{}。之前的验证结果已失效。\n撤销这次恢复：/undo {}（恢复前的快照）。\n",
        pending.target.short(),
        if pending.paths.is_empty() {
            "整个工作区（文件和 Shell 的影响）".to_owned()
        } else {
            format!(" {} 个文件", pending.paths.len())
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
    Ok(Some(format!(
        "自本任务第一个快照 {} 以来的改动（整个工作区，包含 Shell 的影响）：\n{}",
        &first[..10],
        if diff.trim().is_empty() {
            "没有改动\n".into()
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
        .map_err(|err| Error::Tool(format!("记忆操作失败：{err}")))?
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
                text.push_str(&format!(
                    "{} [{}] {}  ({} bytes, {})\n",
                    &entry.id[..8],
                    scope.name(),
                    entry.title,
                    entry.content.len(),
                    crate::session::time::stamp(entry.updated)
                ));
            }
            if entries.is_empty() {
                text.push_str("还没有记忆；/config memory add <text> 可添加。\n");
            }
            say(&text)
        }
        ["add", rest @ ..] if !rest.is_empty() => {
            let (scope, content) = match scope_of(rest[0]) {
                Some(scope) => (scope, text_after(rest[0])),
                None => (Scope::Project, text_after("add")),
            };
            if content.is_empty() {
                return Err(Error::Tool("用法：/config memory add [global] <text>".into()));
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
            say(&format!(
                "已保存记忆 {} [{}]\n",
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
            say(&format!(
                "已删除记忆 {} [{}] {}\n",
                &entry.id[..8],
                scope.name(),
                entry.title
            ))
        }
        ["search", ..] => {
            let query = text_after("search");
            if query.is_empty() {
                return Err(Error::Tool("用法：/config memory search <query>".into()));
            }
            let hits = blocking(move || memory.search(&[Scope::Project, Scope::Global], &query, 10))
                .await?;
            let mut text = String::new();
            for (scope, entry, score) in &hits {
                text.push_str(&format!(
                    "{score:>6.3}  {} [{}] {}\n        {}\n",
                    &entry.id[..8],
                    scope.name(),
                    entry.title,
                    crate::text::clip(&entry.content.replace('\n', " "), 160, crate::text::TRUNCATED)
                ));
            }
            if hits.is_empty() {
                text.push_str("没有匹配的记忆。\n");
            }
            say(&text)
        }
        ["review", rest @ ..] if rest.len() <= 1 => {
            let scope = match rest.first() {
                None => Scope::Project,
                Some(word) => scope_of(word).ok_or_else(|| {
                    Error::Tool("用法：/config memory review [project|global]".into())
                })?,
            };
            let data_dir = app.store.root().to_path_buf();
            let text = blocking(move || {
                let entries = memory.entries(scope)?;
                let (injected, since) = crate::safety::gates::tasks::last_injected(&data_dir);
                let name = if scope == Scope::Global { "全局" } else { "项目" };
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
            let mut text = format!(
                "项目：{project} 条，{project_bytes} 字节，已用 {:.0}%（{}）\n全局：{global} 条，{global_bytes} 字节，已用 {:.0}%（{}）\n限制：每条 25 KiB，每个范围 300 KiB、{} 条；用到 80% 时可用 /config memory review 找出可删的条目\n注入方式：{}\n",
                used(Scope::Project),
                crate::paths::display(app.sessions.memory.directory(Scope::Project)),
                used(Scope::Global),
                crate::paths::display(app.sessions.memory.directory(Scope::Global)),
                crate::memory::store::ENTRIES_LIMIT,
                if total <= INLINE_LIMIT {
                    "全部记忆直接注入（<= 8 KiB）".to_owned()
                } else {
                    format!(
                        "全局记忆全文 + 每个任务最相关的 {} 条 + 按时间排序的索引",
                        crate::memory::recall::TOP_K
                    )
                }
            );
            text.push_str(&format!(
                "向量检索：{}\n",
                if app.sessions.recall.embedder.is_some() {
                    "已配置 memory_embedding（与 BM25 按 0.5 混合）"
                } else {
                    "关闭（仅 BM25）"
                }
            ));
            text.push_str(&app.sessions.extractor.status());
            text.push_str(&app.sessions.titler.status());
            say(&text)
        }
        ["source", id] => {
            let reference = id.to_string();
            let (scope, entry) = blocking(move || memory.find(&reference)).await?;
            let mut text = format!(
                "{} [{}] {}\n来源：{}\n创建 {}，更新 {}\n",
                entry.id,
                scope.name(),
                entry.title,
                entry.source,
                crate::session::time::stamp(entry.created),
                crate::session::time::stamp(entry.updated)
            );
            if entry.provenance.is_empty() {
                text.push_str("没有出处记录（旧条目或外部写入的条目）\n");
            }
            let current = crate::memory::store::content_hash(&entry.content);
            for source in &entry.provenance {
                text.push_str(&format!(
                    "- {} 于 {}{}{}{}{}\n",
                    source.kind,
                    crate::session::time::stamp(source.at),
                    if source.session.is_empty() {
                        String::new()
                    } else {
                        format!("，会话 {}", &source.session[..source.session.len().min(8)])
                    },
                    source
                        .messages
                        .map_or(String::new(), |(a, b)| format!("，消息 {a}-{b}")),
                    if source.transcript_hash.is_empty() {
                        String::new()
                    } else {
                        format!("，对话记录 {}", &source.transcript_hash[..12.min(source.transcript_hash.len())])
                    },
                    if source.content_hash == current {
                        "，与当前内容一致"
                    } else {
                        "，内容此后已改变"
                    }
                ));
                text.push_str(&format!(
                    "    证据类型：{}；范围：{}；环境：{}；验证时间：{}\n",
                    match source.evidence_type {
                        Some(crate::memory::store::EvidenceType::UserStatement) => "用户陈述",
                        Some(crate::memory::store::EvidenceType::ModelInference) => "模型推断",
                        None => "未知",
                    },
                    source.scope.map_or("未知", Scope::name),
                    source.environment.as_deref().unwrap_or("未知"),
                    source.verified_at.map_or("未知".into(), crate::session::time::stamp),
                ));
                if !source.evidence.is_empty() {
                    for line in source.evidence.lines().take(12) {
                        text.push_str(&format!("    {line}\n"));
                    }
                }
            }
            text.push_str("出处只记录输入来源，不代表内容属实；依赖前请先核实。\n");
            say(&text)
        }
        ["dream", "backups"] => {
            let dreamer = app.sessions.dreamer.clone();
            let backups = blocking(move || dreamer.backups()).await?;
            if backups.is_empty() { say("没有可验证的当前项目备份。\n") } else { say(&format!("{}\n", backups.join("\n"))) }
        }
        ["dream", "show", backup] => {
            let dreamer = app.sessions.dreamer.clone();
            let backup = backup.to_string();
            let entries = blocking(move || dreamer.backup_entries(&backup)).await?;
            let text = entries.into_iter().map(|(id, title)| format!("{id} {title}\n")).collect::<String>();
            say(if text.is_empty() { "备份没有项目记忆。\n" } else { &text })
        }
        ["dream", "preview", backup, id] => {
            let dreamer = app.sessions.dreamer.clone();
            let backup = backup.to_string();
            let id = id.to_string();
            let (token, preview) = blocking(move || dreamer.preview_restore(&backup, &id)).await?;
            say(&format!("{preview}\n确认恢复：/config memory dream restore {token}\n"))
        }
        ["dream", "restore", token] => {
            memory.authorize_write(Scope::Project, CancellationToken::new()).await?;
            let dreamer = app.sessions.dreamer.clone();
            let token = token.to_string();
            let id = blocking(move || dreamer.restore(&token)).await?;
            say(&format!("已恢复项目记忆 {id}。\n"))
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
                            Ok(_) => "\n[dream] 记忆整理完成；/config memory dream status 查看摘要。\n".into(),
                            Err(err) => format!("\n[dream] {err}\n"),
                        },
                        true,
                    );
                });
                say("已在后台开始整理记忆（只使用记忆工具，最长 5 分钟）；/config memory dream status 查看进度。\n")
            }
        }
        _ => Err(Error::Tool(
            "用法：/config memory [list [project|global]|add [global] <text>|remove <id>|search <query>|stats|review [project|global]|source <id>|dream [status|run|backups|show <backup>|preview <backup> <id>|restore <token>]] 或 /config memory <tool JSON>".into(),
        )),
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
            lines.contains("  1. ") && lines.contains("Fix the bug") && lines.contains("(current)")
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
