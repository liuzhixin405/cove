//! Assembly root and terminal front end: builds the Application, runs the REPL and one-shot tasks, setup, launch/restart, UI, diagnostics.

pub mod acp;
pub mod blocks;
pub mod completion;
pub mod console;
pub mod diagnostics;
pub mod focus;
pub mod history;
pub mod launch;
pub mod locks;
pub mod onboarding;
pub mod paste;
pub mod render;
pub mod setup;
pub mod ui;

use std::{future::Future, io::IsTerminal, sync::Arc, time::Duration};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    agents::subagent::{AllowedTools, READ_TOOLS, WithSubAgent},
    app::ui::{ConsoleInput, ReplInput, consume_events, print_error, print_report, print_text},
    config::Settings,
    domain::{Block, Error, Message, Progress, Provider, Result, UserInput},
    engine::agent::{Agent, Ledger},
    extensions::hooks::{HookState, Hooks, Lifecycle},
    extensions::mcp::{Mcp, McpArgs},
    extensions::{Catalog, HookEvent, Registry},
    memory::store::Memory,
    model::routing::{ModelPolicy, Purpose},
    safety::permission::{Authorizer, Effect, Permissions},
    safety::verify::Verifier,
    session::workspace::Workspace,
    session::{CallState, Lease, Session, SessionPersistence, State, Store},
    tools::ToolExecutor,
    tools::extension_tools::ExtensionTools,
    tools::web::Web,
    tools::{LocalTools, ToolOutput},
};

pub async fn run(settings: Settings) -> anyhow::Result<()> {
    let input: Option<Arc<dyn UserInput>> = if settings.interactive
        && std::io::stdin().is_terminal()
        && std::io::stderr().is_terminal()
    {
        Some(Arc::new(ConsoleInput))
    } else {
        None
    };
    let Some(mut app) = assemble(settings, Frontend::terminal(input)).await? else {
        return Ok(());
    };
    run_application(&mut app).await
}

pub(crate) struct Frontend {
    controls: Controls,
    pub(crate) input: Option<Arc<dyn UserInput>>,
    pub(crate) workspace_lease: Option<Arc<Lease>>,
    pub(crate) mcp_servers: Vec<crate::extensions::Sourced<crate::extensions::ServerConfig>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Controls {
    Terminal,
    Acp,
}

impl Controls {
    fn install(self, agent: Agent) -> Agent {
        match self {
            Self::Terminal => agent
                .with_skip_checks(Some(console::skip_checks_signal()))
                .with_turn_hook(Arc::new(console::SteerHook))
                .with_steer(Arc::new(console::ConsoleSteer))
                .with_turn_hook(Arc::new(console::GoalHook)),
            Self::Acp => agent,
        }
    }
}

impl Frontend {
    fn terminal(input: Option<Arc<dyn UserInput>>) -> Self {
        Self {
            controls: Controls::Terminal,
            input,
            workspace_lease: None,
            mcp_servers: Vec::new(),
        }
    }
}

fn diagnostic(message: &str) -> std::io::Result<()> {
    print_text(&format!("{message}\n"), true)
}

pub(crate) async fn assemble(
    settings: Settings,
    frontend: Frontend,
) -> anyhow::Result<Option<Application>> {
    let session_permissions: Arc<std::sync::OnceLock<std::sync::Weak<Permissions>>> =
        Default::default();
    let input = frontend.input.map(|input| {
        let permissions = session_permissions.clone();
        let started = settings.permission;
        let mode: crate::safety::permission::ModeSource = Arc::new(move || {
            permissions
                .get()
                .and_then(std::sync::Weak::upgrade)
                .map_or(started, |permissions| permissions.chosen_mode())
        });
        Arc::new(crate::safety::unattended::Unattended::new(input, mode)) as Arc<dyn UserInput>
    });
    crate::process::set_lock_wait(Arc::new(crate::app::locks::ToolLocks {
        input: input.clone(),
    }));
    let store = Store::open(&settings.data_dir)?;
    // Always keep cove's own data directory (configuration, keys, sessions) out of
    // every tool's reach, including cross-directory reads outside the workspace.
    crate::safety::protected::protect(store.root());
    crate::safety::protected::protect(&settings.data_dir);
    if let Some(what) = crate::safety::protected::too_wide(&settings.cwd) {
        let what = match what {
            "a filesystem root" => "文件系统根目录",
            "your home directory" => "用户主目录",
            "a directory holding your home directory" => "用户主目录的上级目录",
            other => other,
        };
        print_text(
            &format!(
                "[warning] 当前工作区是{what}（{}）：文件工具能访问其下的所有内容，自动快照已关闭。日常使用请在项目目录里启动 cove（或加 --cwd <目录>）。\n",
                crate::paths::display(&settings.cwd)
            ),
            true,
        )?;
    }
    let workspace_lease = match frontend.workspace_lease {
        Some(lease) => lease,
        None => Arc::new(store.acquire_workspace(&settings.cwd)?),
    };
    // Before any tool or prompt text names the shell.
    if let Some(value) = settings
        .file
        .get("shell")
        .and_then(serde_json::Value::as_str)
    {
        crate::process::Shell::install(crate::process::Shell::from_setting(value)?);
    }
    let workspace = Arc::new(Workspace::new(settings.cwd.clone(), store.clone())?);
    if let Some(note) = workspace.recover_legacy_swap() {
        print_text(&format!("[warning] {note}\n"), true)?;
    }
    let remote = Arc::new(crate::workflows::remote::Hub::default());
    let permissions = Arc::new(
        Permissions::new(
            settings.permission,
            settings.cwd.clone(),
            vec![
                settings.cwd.clone(),
                store.root().to_path_buf(),
                settings.data_dir.clone(),
            ],
            input.clone(),
        )
        .with_policies(store.root().join("policies.json"))?,
    );
    let _ = session_permissions.set(Arc::downgrade(&permissions));
    let progress = Arc::new(Progress::with_diagnostic(diagnostic));
    let authorizer: Arc<dyn Authorizer> = Arc::new(crate::workflows::remote::RemoteAuthorizer {
        progress: progress.clone(),
        inner: permissions.clone(),
        hub: remote.clone(),
    });
    let diagnostics = Arc::new(
        crate::app::diagnostics::Diagnostics::new(store.root()).with_secret(&settings.api_key),
    );
    crate::commands::model::configure_process(&diagnostics, &settings);
    let router = crate::commands::model::new_router(&settings)?;
    // `purpose` is what the router assumes for a request that names no model.
    let traced = |inner: Arc<dyn Provider>, purpose: Purpose| -> Arc<dyn Provider> {
        let router = router.clone();
        Arc::new(crate::app::diagnostics::Traced {
            inner,
            unnamed_model: Arc::new(move || {
                router
                    .model_for(purpose)
                    .unwrap_or_else(|| router.main_model())
            }),
            diagnostics: diagnostics.clone(),
        })
    };
    // Every model call is metered into the usage ledger at this one boundary.
    let usage = Arc::new(crate::session::usage::UsageLedger::new(store.root()));
    let pricing: crate::session::usage::Pricing = {
        let router = router.clone();
        Arc::new(move |model: &str| crate::model::routing::ModelPolicy::prices(&*router, model))
    };
    let metered = |inner: Arc<dyn Provider>, source| -> Arc<dyn crate::domain::Provider> {
        Arc::new(crate::session::usage::Metered {
            inner,
            ledger: usage.clone(),
            provider: settings.provider.clone(),
            model: settings.model.clone(),
            pricing: pricing.clone(),
            source,
        })
    };
    let provider = metered(traced(router.clone(), Purpose::Task), "session");
    // One-off background calls (memory extraction, titles, web summaries, /init,
    // compaction): the `model_fast` model when set.
    let background = metered(
        traced(router.background(), Purpose::Background),
        "background",
    );
    let local = Arc::new(
        LocalTools::new(settings.cwd.clone(), authorizer.clone())?
            .with_user_input(input.clone())
            .with_workspace(workspace.clone())
            .with_progress(progress.clone())
            .with_job_dir(store.root().join("tool-outputs").join("shell")),
    );
    // The status row counts the session's background shell commands.
    if frontend.controls == Controls::Terminal {
        local.background_jobs().on_count(Arc::new(|running: usize| {
            if let Some(console) = console::active() {
                console.set_background(running);
            }
        }));
    }
    let registry = Arc::new(Registry::open(store.root())?);
    let extensions = crate::commands::extensions::assemble(&settings, store.root())?;
    let catalog = Catalog::load(extensions.config, &settings.extension_base, &registry)?;
    let (catalog, skills, plugins) = crate::commands::extensions::load(
        &settings,
        store.root(),
        catalog,
        extensions.hooks,
        registry.clone(),
    )?;
    let memory = Arc::new(Memory::new(
        store.root(),
        &settings.cwd,
        authorizer.clone(),
    )?);
    // The user's preferences (`<data dir>/preferences.md`), moved there from global
    // memory once before anything reads either.
    let preferences = crate::memory::preferences::Preferences::open(store.root());
    match crate::memory::preferences::migrate_language(store.root(), &memory, &preferences.file) {
        Ok(Some(notice)) => print_text(&notice, true)?,
        Ok(None) => {}
        Err(err) => print_text(
            &format!("[偏好] 没能把全局记忆里的语言偏好移到全局偏好，下次启动再试：{err}\n"),
            true,
        )?,
    }
    let mut mcp_servers = catalog.servers.clone();
    for server in frontend.mcp_servers {
        mcp_servers.retain(|configured| configured.id != server.id);
        mcp_servers.push(server);
    }
    let mcp = Mcp::new(
        mcp_servers,
        &settings.cwd,
        std::env::current_exe()?,
        settings.trust_extensions,
        registry.clone(),
        authorizer.clone(),
        workspace.clone(),
        store.root().join("mcp-oauth"),
    );
    let mcp = Arc::new(mcp.with_diagnostic(diagnostic));
    let hooks = Hooks::new(
        catalog.hooks.clone(),
        registry.clone(),
        authorizer.clone(),
        workspace.clone(),
        settings.cwd.clone(),
        settings.trust_extensions,
    );
    let hooks = Arc::new(hooks.with_progress(progress.clone()));
    let tools = Arc::new(ExtensionTools {
        local: local.clone(),
        skills: skills.clone(),
        memory: memory.clone(),
        mcp,
        web: Arc::new(
            Web::new(settings.web_search.clone(), authorizer.clone())
                .with_extractor(background.clone()),
        ),
        authorizer: authorizer.clone(),
    });
    // The project's rules (`.cove/rules.md`): written by extraction, dream and
    // `/rules`, read by the reviews and announced to the model as they are added.
    let rules = crate::memory::rules::RulesFile::for_workspace(&settings.cwd);
    let project_context = {
        let cwd = settings.cwd.clone();
        let index = skills.index()?;
        let listed = preferences.file.list().unwrap_or_default();
        tokio::task::spawn_blocking(move || {
            crate::engine::prompt::system_context(&cwd, &index, &listed)
        })
        .await
        .map_err(|err| Error::Tool(format!("project context failed: {err}")))?
    };
    let ledger = Arc::new(Ledger::default());
    let readonly: Arc<dyn ToolExecutor> = Arc::new(AllowedTools {
        inner: Arc::new(LocalTools::new(
            settings.cwd.clone(),
            Arc::new(crate::safety::permission::ReadonlyAuthorizer {
                parent: authorizer.clone(),
            }),
        )?),
        allowed: READ_TOOLS,
    });
    // The memories each task is given: recorded by recall, read by the task ledger.
    let injected = Arc::new(crate::memory::recall::Injected::default());
    let models = crate::commands::agents::catalog(&settings, router.clone());
    // Dream runs on the background model, whose window may differ from the main one's.
    let background_budget: Arc<dyn Fn() -> usize + Send + Sync> = {
        let router = router.clone();
        let models = models.clone();
        Arc::new(move || {
            let model = router
                .model_for(Purpose::Background)
                .unwrap_or_else(|| router.main_model());
            models.budget(&model).0
        })
    };
    let sessions = crate::commands::sessions::Services::start(
        &settings,
        &store,
        memory,
        authorizer.clone(),
        background.clone(),
        background_budget,
        usage.clone(),
        rules.clone(),
        preferences,
        injected.clone(),
    )
    .await;
    let gates = crate::safety::gates::Assembly::new(
        &settings,
        crate::safety::gates::Parts {
            snapshots: sessions.snapshots.clone(),
            permissions: permissions.clone(),
            input: input.clone(),
            workspace: workspace.clone(),
            authorizer: authorizer.clone(),
            progress: progress.clone(),
            tools: tools.clone(),
            // The built-in done review runs as its own agent: its requests must
            // not move the task to another model, and its dropped notices must
            // not use up the image-model notice.
            provider: metered(traced(router.detached(), Purpose::Task), "session"),
            background: background.clone(),
            readonly,
            ledger: ledger.clone(),
            project_context: Some(project_context.clone()),
            trust: Arc::new(crate::config::trust::StoreTrust),
            rules,
            injected: Some(injected),
        },
    );
    let browser_path = crate::commands::workflows::browser_path(&settings);
    let interactive_browser = Arc::new(crate::tools::browser::interactive::BrowserManager::new(
        settings.data_dir.clone(),
        browser_path.clone(),
    ));
    let workflow_tools = Arc::new(crate::tools::workflow_tools::WorkflowTools {
        inner: gates.tools.clone(),
        root: settings.cwd.clone(),
        workspace: workspace.clone(),
        authorizer: authorizer.clone(),
        web: tools.web.clone(),
        browser_path,
        interactive_browser: interactive_browser.clone(),
    });
    let agents = crate::commands::agents::hub(
        &settings,
        models.clone(),
        // Sub-agent calls are their own source in the usage ledger, and do not
        // move the main task to another model.
        metered(traced(router.sub_agents(), Purpose::Task), "agent"),
        // Their compaction (often detached, its notices dropped) also leaves the
        // image-model notice to callers whose notices are shown.
        metered(traced(router.detached(), Purpose::Task), "agent"),
        tools.clone(),
        authorizer.clone(),
        input.clone(),
        ledger.clone(),
        progress.clone(),
        workspace.clone(),
        store.clone(),
        project_context.clone(),
        permissions.source(),
    )?;
    let agent_tools = Arc::new(WithSubAgent {
        inner: workflow_tools,
        hub: agents.clone(),
    });
    let agent_tools = sessions.wrap_tools(agent_tools, settings.permission);
    let agent = Agent::new(
        provider.clone(),
        agent_tools,
        crate::commands::model::main_limits(&settings),
    )?
    .mark_foreground()
    // Compaction and diagnostic analysis are bookkeeping: an overloaded request
    // must not move the task to another model or use up its one fallback.
    .with_bookkeeping_provider(metered(
        traced(router.background(), Purpose::Background),
        "session",
    ))
    .with_work_tree(sessions.snapshots.clone().map(
        |snapshots| -> Arc<dyn crate::engine::progress::WorkTree> {
            Arc::new(crate::session::snapshot::SnapshotTree(snapshots))
        },
    ))
    .with_verifier(
        gates
            .verifier
            .clone()
            .map(|verifier| -> Arc<dyn Verifier> { verifier }),
    )
    .with_review(gates.review.clone())
    .with_ledger(ledger)
    .with_project_context(Some(project_context))
    .with_turn_note(Some(Arc::new(crate::engine::prompt::GitNote::new(
        settings.cwd.clone(),
    ))))
    .with_user_input(input.clone())
    .with_model_policy(router.clone())
    .with_turn_hook(Arc::new(crate::engine::subdir_hints::SubdirHints::new(
        settings.cwd.clone(),
    )))
    .with_hooks(hooks.clone())
    .with_turn_hook(Arc::new(crate::app::diagnostics::TraceHook::new(
        diagnostics.clone(),
    )))
    .with_turn_hook(Arc::new(crate::workflows::remote::SteerHook(
        remote.clone(),
    )))
    .with_steer(remote.clone());
    let mut agent = frontend
        .controls
        .install(agent)
        .with_turn_hook(Arc::new(crate::safety::unattended::AutoNote::new(
            permissions.source(),
        )))
        .with_retry_mode(permissions.source())
        .with_turn_hook(Arc::new(crate::agents::background::NoticeHook::new(
            agents.clone(),
        )))
        .with_turn_hook(Arc::new(crate::agents::overlay_plan::OverlayCleanup {
            hub: agents.clone(),
        }))
        .with_turn_hook(Arc::new(crate::agents::explore::ExploreHint::new(models)))
        .with_turn_hook(Arc::new(crate::engine::estimate::Estimates::new(
            settings.data_dir.clone(),
            settings.cwd.clone(),
            settings
                .file
                .get("split_suggest_minutes")
                .and_then(serde_json::Value::as_u64)
                .map_or(crate::engine::estimate::SPLIT_SUGGEST_MINUTES, |minutes| {
                    u32::try_from(minutes).unwrap_or(u32::MAX)
                }),
        )));
    let policy = crate::commands::model::configure_task(&mut agent, &settings, store.root())?;
    let data_dir = store.root().to_path_buf();
    tokio::task::spawn_blocking(move || {
        policy.prune();
        crate::agents::overlay_plan::prune_kept(&data_dir);
    });
    for hook in sessions.hooks() {
        agent = agent.with_turn_hook(hook);
    }
    for hook in gates.hooks {
        agent = agent.with_turn_hook(hook);
    }
    let agent = crate::commands::extensions::turn_hooks(agent, &settings, &skills);
    if settings.dump_system_prompt {
        print_text(&format!("{}\n", agent.system_prompt()), false)?;
        return Ok(None);
    }
    let (session, lease) = match &settings.resume {
        Some(id) => {
            let lease = store.acquire(id)?;
            (store.load(id)?, lease)
        }
        None => {
            let session = fresh(&settings);
            let lease = store.acquire(&session.id)?;
            (session, lease)
        }
    };
    let mut session = session;
    adopt(&mut session, &settings)?;
    store.save(&session)?;
    workspace.activate(session.current_checkpoint.as_deref())?;
    // The interactive console names the session in its banner instead.
    if frontend.controls == Controls::Terminal && (settings.one_shot || !console::supported()) {
        print_text(&format!("[session] {}\n", session.id), true)?;
    }
    let app = Application {
        controls: frontend.controls,
        tools,
        registry,
        catalog,
        plugins,
        hooks,
        settings,
        agent,
        store,
        workspace,
        authorizer,
        permissions,
        workflow: gates.workflow,
        input,
        session,
        lease,
        _workspace_lease: workspace_lease,
        progress,
        provider,
        diagnostics,
        remote,
        remote_server: None,
        browser: interactive_browser,
        sessions,
        models: crate::commands::model::ModelState {
            router,
            attachments: Vec::new(),
        },
        agents,
        background,
        commit_review: gates.commit_review,
        typed: None,
    };
    app.sessions.maintain(&app.store, &app.session.id);
    Ok(Some(app))
}

async fn run_application(app: &mut Application) -> anyhow::Result<()> {
    let outcome = app.interact().await;
    if let Err(err) = &outcome {
        app.record_failure("run", err);
    }
    if let Some(server) = app.remote_server.take() {
        server.stop().await;
    }
    app.sessions.shutdown().await;
    // Nobody could be asked: say where the proposals wait.
    if app.input.is_none()
        && let Some(notice) =
            crate::memory::preferences::unattended_notice(app.sessions.preferences.queued())
    {
        let _ = print_text(&notice, true);
    }
    app.apply_titles();
    crate::commands::agents::shutdown(app).await;
    let cleanup = app.close_session().await;
    match (outcome, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(err), Ok(())) | (Ok(()), Err(err)) => Err(err.into()),
        (Err(err), Err(cleanup)) => {
            Err(Error::Session(format!("{err}; shutdown: {cleanup}")).into())
        }
    }
}

pub(crate) async fn shutdown_acp(app: &mut Application) -> Result<()> {
    if let Some(server) = app.remote_server.take() {
        server.stop().await;
    }
    app.sessions.shutdown().await;
    app.apply_titles();
    crate::commands::agents::shutdown(app).await;
    app.close_session().await
}

impl Application {
    async fn interact(&mut self) -> Result<()> {
        if self.settings.one_shot {
            if self.settings.continue_task {
                self.execute(None).await?;
            } else {
                let prompt = self.settings.prompt.take().ok_or_else(|| {
                    Error::Session("缺少单次运行的提示词：用 cove -p \"提示词\" 运行".into())
                })?;
                if prompt.starts_with('/') {
                    self.command(&prompt).await?;
                } else {
                    self.execute(Some(prompt)).await?;
                }
            }
        } else {
            if self.input.is_some() && crate::app::console::supported() {
                let history = self.settings.data_dir.join("input_history.jsonl");
                crate::app::console::start(
                    Some(history),
                    self.settings.cwd.clone(),
                    self.settings.data_dir.join("clipboard"),
                )?;
                if let Some(console) = crate::app::console::active() {
                    console.set_permissions(self.permissions.clone());
                }
            }
            let result = self.repl().await;
            crate::app::console::stop();
            result?;
            self.store.flush(&self.session)?;
        }
        Ok(())
    }

    async fn repl(&mut self) -> Result<()> {
        let mut reader = ReplInput::open();
        let panel = crate::app::console::active().map(|console| {
            let hub = self.agents.clone();
            let jobs = self.tools.local.jobs();
            // A command that ends leaves the panel at once, not at the next tick.
            let mut ended = jobs.as_ref().map(|jobs| jobs.watch());
            tokio::spawn(async move {
                loop {
                    let closed = tokio::select! {
                        () = console.panel_opened() => false,
                        () = tokio::time::sleep(std::time::Duration::from_secs(2)) => false,
                        open = async {
                            match ended.as_mut() {
                                Some(ended) => ended.changed().await.is_ok(),
                                None => std::future::pending().await,
                            }
                        } => !open,
                    };
                    if closed {
                        ended = None;
                    }
                    if console.panel_open() {
                        let running = jobs.as_ref().map(|jobs| jobs.panel_rows());
                        console.set_panel(hub.panel_lines(), running.unwrap_or_default());
                    }
                }
            })
        });
        let result = self.repl_loop(&mut reader).await;
        if let Some(panel) = panel {
            panel.abort();
        }
        result
    }

    async fn repl_loop(&mut self, reader: &mut ReplInput) -> Result<()> {
        // The banner carries its own styles; print_text would show them as text.
        crate::app::console::write(true, &self.banner())?;
        self.refresh_meter(true);
        self.show_place();
        self.show_window_title();
        if self.session.has_conversation() {
            crate::commands::sessions::show_conversation(&self.store, &self.session)?;
        } else if let Some(notice) = crate::commands::sessions::startup_notice(self) {
            print_text(&notice, true)?;
        }
        for frozen in crate::agents::freeze::in_project(self.store.root(), &self.agents.root) {
            print_text(
                &format!(
                    "[冻结] 会话 {} 的任务在 auto 模式下冻结了（{}），挂起了 {} 个子代理；cove 不会自动恢复，处理好后用 /continue 选择这个会话继续\n",
                    frozen.session_id.get(..8).unwrap_or(&frozen.session_id),
                    frozen.reason,
                    frozen.agents.len()
                ),
                true,
            )?;
        }
        if let Some(notice) = crate::commands::sessions::memory_notice(self) {
            print_text(&notice, true)?;
        }
        let result = self.repl_lines(reader).await;
        // `/restart` resumes the session by itself; "next time" would mislead.
        if self.session.has_conversation() && !crate::app::launch::restart_requested() {
            print_text(
                &format!(
                    "会话已保存。下次在这里输入“继续”，或用 cove --resume {} 启动。\n",
                    &self.session.id[..8]
                ),
                true,
            )?;
        }
        result
    }

    /// Who answers and where: model, provider, permission mode, directory and branch.
    fn banner(&self) -> String {
        let branch = crate::process::git::query(&self.settings.cwd, &["branch", "--show-current"])
            .map(|branch| branch.trim().to_owned())
            .filter(|branch| !branch.is_empty())
            .map_or(String::new(), |branch| format!(" ({branch})"));
        let cwd = crate::paths::display(&self.settings.cwd);
        if crate::app::console::rich() {
            return format!(
                "\x1b[1;36mcove\x1b[0m \x1b[2m{}\x1b[0m  {} \x1b[2m({}) · {} 模式\x1b[0m\n\x1b[2m{cwd}{branch} · 会话 {}\x1b[0m\n\x1b[2m/help 命令 · / 或 @ 补全 · 两次 Esc 中断 · ! 插话 · /exit 退出\x1b[0m\n",
                env!("CARGO_PKG_VERSION"),
                self.settings.model,
                self.settings.provider,
                self.permissions.mode().name(),
                &self.session.id[..8],
            );
        }
        format!(
            "cove {} · {}（{}）· 模式 {} · {cwd}{branch}\n/help 查看命令，输入 / 或 @ 可补全；按两次 Esc 或 Ctrl+C 停止任务；运行中输入文字自动插话、! 优先插话；/exit 保存并退出。\n",
            env!("CARGO_PKG_VERSION"),
            self.settings.model,
            self.settings.provider,
            self.permissions.mode().name(),
        )
    }

    async fn repl_lines(&mut self, reader: &mut ReplInput) -> Result<()> {
        // Tasks cove started by itself for background results since the user last
        // sent a line; bounded so that results starting new background work cannot loop.
        let mut automatic_runs = 0u32;
        // The last task or command ended without an error (not cancelled, failed or
        // stopped by a limit).
        let mut last_ended_cleanly = true;
        // A task the model service kept failing is continued by cove after a pause
        // (`resumes_after`): when, and how often in a row it did so.
        let mut resume_at: Option<tokio::time::Instant> = None;
        let mut resumed = 0u32;
        loop {
            crate::commands::agents::between_tasks(self).await?;
            self.apply_titles();
            // The task or a command may have switched the branch.
            self.show_place();
            let console = crate::app::console::active();
            // `/mode <mode> save` typed during the task switched at once; it is saved now.
            if let Some(mode) = console.and_then(|console| console.take_mode_save())
                && let Err(err) = crate::commands::safety::save_permission_mode(self, mode).await
            {
                print_error(&err.to_string())?;
            }
            // The line is cove's own: background results arrived while nobody typed.
            let mut automatic = false;
            // cove continues the interrupted task by itself (`resume_at` came).
            let mut resuming = false;
            // Steering the last task ended before taking runs as the next task.
            let line = if let Some(steer) = console.and_then(|console| console.take_steer()) {
                print_text("[steer] 任务已先结束，这条内容作为新消息发送\n", true)?;
                let (text, attachments, failures) = steer.into_next_line();
                for failure in failures {
                    print_text(&format!("[steer] {failure}\n"), true)?;
                }
                reader.attachments = attachments;
                format!("[sent while the previous task was running]\n{text}")
            } else if let Some(text) = self.typed.take() {
                text
            } else {
                // A broken queue file must not end the session. No question while
                // cove is about to continue a task by itself: nobody may be there.
                let typed = if resume_at.is_some() {
                    None
                } else {
                    self.ask_preference().await.unwrap_or_else(|err| {
                        let _ = print_error(&format!("[偏好] {err}"));
                        None
                    })
                };
                let read = match typed {
                    // Typed at the question: it is the next line.
                    Some(text) => Ok(Some(text)),
                    None => {
                        let agents = self.agents.clone();
                        let jobs = self.tools.local.jobs();
                        // Changes whenever a background command ends.
                        let mut ended = jobs.as_ref().map(|jobs| jobs.watch());
                        let read = reader.read(crate::commands::completer(self));
                        tokio::pin!(read);
                        // The first pass waits for nothing: it lets a line typed during the
                        // task come first, then checks for results that arrived before this
                        // watch was taken (after the last model call).
                        let mut first_pass = true;
                        loop {
                            tokio::select! {
                                // A line already typed always goes first.
                                biased;
                                line = &mut read => break line,
                                _ = std::future::ready(()), if first_pass => {}
                                () = tokio::time::sleep_until(
                                    resume_at.unwrap_or_else(tokio::time::Instant::now)
                                ), if resume_at.is_some() => {
                                    // Someone switched to a mode that expects them at the
                                    // terminal meanwhile: they decide when to go on.
                                    resume_at = None;
                                    if crate::safety::unattended::unattended(
                                        self.permissions.chosen_mode(),
                                    ) {
                                        // Giving up the read loses nothing: the line is empty.
                                        resuming = true;
                                        break Ok(Some(RESUMING_LINE.to_owned()));
                                    }
                                }
                                _ = agents.background.notify.notified() => {
                                    crate::commands::agents::print_idle(&agents);
                                }
                                open = command_ended(&mut ended) => {
                                    if !open {
                                        ended = None;
                                    }
                                }
                            }
                            // A cancelled or failed task stopped its commands itself; their
                            // results must not start a task the user just stopped.
                            let after_stopped_task = first_pass && !last_ended_cleanly;
                            first_pass = false;
                            match self.background_wake(automatic_runs, after_stopped_task) {
                                Wake::Nothing => {}
                                Wake::Hint => {
                                    if let Some(console) = console {
                                        console
                                            .set_hint("后台结果已到，会随你的下一条消息交给模型");
                                    }
                                }
                                // The interrupted task is about to be continued, and its
                                // continuation takes the results along.
                                Wake::Run if resume_at.is_some() => {}
                                Wake::Run => {
                                    // Giving up the read loses nothing: the input line is empty.
                                    automatic = true;
                                    break Ok(Some(AUTOMATIC_PROMPT.to_owned()));
                                }
                            }
                        }
                    }
                };
                match read {
                    Ok(Some(line)) => line,
                    Ok(None) | Err(Error::Cancelled | Error::InputClosed) => break,
                    Err(err) => return Err(err),
                }
            };
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            // A command that only shows something leaves a planned continuation (and
            // its count) in place: checking `/status` while cove waits out an outage
            // must not call the continuation off.
            let only_looks = resume_at.is_some() && !resuming && !automatic && view_only(line);
            if !only_looks {
                // Whatever comes next, the planned continuation is used up or dropped:
                // a line from the user replaces it.
                resume_at = None;
                // Only the user's own line starts the count of continuations afresh.
                if !resuming && !automatic {
                    resumed = 0;
                }
            }
            if automatic {
                automatic_runs += 1;
                print_text(
                    "\n[后台] 后台结果已到，cove 自动继续处理（连按两次 Esc 中断；设置 COVE_AUTO_CONTINUE=0 可关闭）\n",
                    true,
                )?;
            } else {
                automatic_runs = 0;
            }
            // A title finished while the line was typed is in place before it runs.
            self.apply_titles();
            if !automatic {
                self.models.attachments.append(&mut reader.attachments);
            }
            if let Some(console) = console {
                let shown_task = if automatic {
                    "处理后台结果"
                } else if resuming {
                    "自动继续中断的任务"
                } else {
                    line
                };
                console.set_busy(true);
                console.set_task(shown_task);
                console.set_plan(
                    &crate::tools::latest_todos(&self.session)
                        .map(|todos| crate::tools::render_todos(&todos))
                        .unwrap_or_default(),
                );
            }
            let before = (
                self.session.id.clone(),
                self.session.compactions,
                self.session.messages.len(),
            );
            let result = if automatic {
                self.execute(Some(line.into())).await.map(|_| false)
            } else if resuming {
                print_text("\n[自动继续] 继续被中断的任务\n", true)?;
                self.execute(None).await.map(|_| false)
            } else if line == "/" {
                // A bare `/` asks for the command list.
                self.command("/help").await
            } else if line.starts_with('/') {
                self.command(line).await
            } else if let Some(result) = crate::commands::sessions::intercept(self, line).await {
                result
            } else {
                self.execute(Some(line.into())).await.map(|_| false)
            };
            if !line.starts_with('/') && !automatic && !resuming {
                // A task the user asked for ran: the next prompt may ask about a
                // preference again.
                self.sessions.preferences.task_done();
            }
            if let Some(console) = console {
                console.set_busy(false);
            }
            if before.0 != self.session.id {
                self.show_window_title();
            }
            // Another session, a compaction or a shorter history: estimate again.
            self.refresh_meter(
                before.0 != self.session.id
                    || before.1 != self.session.compactions
                    || self.session.messages.len() < before.2,
            );
            if only_looks {
                // The failed task's state (and the continuation planned for it) stays.
                if let Err(err) = result {
                    self.record_failure("command", &err);
                    print_error(&err.to_string())?;
                }
                continue;
            }
            last_ended_cleanly = result.is_ok();
            match result {
                Ok(true) => break,
                Ok(false) => resumed = 0,
                // cove stopped the task: the closing line said why; only how to go on.
                Err(Error::Stopped(stopped)) => {
                    print_text(&format!("{}\n", stopped.stop.hint()), true)?
                }
                Err(err) => {
                    self.record_failure("command", &err);
                    print_error(&err.to_string())?;
                    if crate::agents::freeze::freezes_after(&err, self.permissions.chosen_mode()) {
                        self.freeze(&err).await?;
                    } else if resumes_after(
                        &err,
                        self.permissions.chosen_mode(),
                        automatic_continue_enabled(),
                        resumed,
                    ) {
                        resumed += 1;
                        resume_at = Some(tokio::time::Instant::now() + RESUME_PAUSE);
                        print_text(
                            &format!(
                                "[自动继续] 模型服务一直不可用，任务已中断；{}后自动继续（第 {resumed}/{RESUMES_AFTER_OUTAGE} 次；发消息或执行其他命令即取消，/status、/help 等查看命令不影响；设置 COVE_AUTO_CONTINUE=0 可关闭）\n",
                                crate::safety::unattended::wait_words(RESUME_PAUSE)
                            ),
                            true,
                        )?;
                    }
                }
            }
        }
        Ok(())
    }
}

/// What cove sends the model when it starts a task by itself for background results;
/// the results themselves come with it (agent reports) or right after it (commands).
const AUTOMATIC_PROMPT: &str = "[cove: background work this session started finished while waiting for the user; this is not a new request from the user]\nRead the background results delivered with this message and finish the earlier task: tell the user what they show, in the user's language. Do not start work the user did not ask for.";

/// Tasks cove starts by itself in a row, with no line from the user in between.
const AUTOMATIC_RUNS: u32 = 3;

/// The line the REPL reads when cove continues an interrupted task by itself; never
/// shown or run as typed (see `resuming`).
const RESUMING_LINE: &str = "/continue";

/// `COVE_AUTO_CONTINUE=0` keeps background results for the user's next line.
fn automatic_continue_enabled() -> bool {
    std::env::var("COVE_AUTO_CONTINUE").map_or(true, |value| value.trim() != "0")
}

/// Whether `line` is a command that only shows something (no session switch, no
/// setting, no file written), so it can run while a continuation is planned.
fn view_only(line: &str) -> bool {
    let args: Vec<&str> = line.split_whitespace().collect();
    match args.as_slice() {
        ["/"] | ["/help", ..] | ["/diff", ..] | ["/expand", ..] => true,
        ["/model"] | ["/model", "list"] | ["/mode"] | ["/skills"] | ["/usage"] => true,
        ["/config"] | ["/turns"] => true,
        ["/status"] | ["/status", "usage" | "limits" | "acceptance"] => true,
        // `export` writes a CSV file.
        ["/status", "cost", rest @ ..] | ["/cost", rest @ ..] => !rest.contains(&"export"),
        ["/status", "agents"] | ["/status", "agents", "show", ..] => true,
        _ => false,
    }
}

/// How many times in a row cove continues, by itself, a task the model service kept
/// failing (the task's retry window ran out).
const RESUMES_AFTER_OUTAGE: u32 = 2;

/// How long cove waits before it continues such a task.
const RESUME_PAUSE: std::time::Duration = std::time::Duration::from_secs(60);

/// Whether cove continues, by itself, a task that ended on `err`: the model service
/// was unavailable for the whole retry window, nobody is expected at the terminal
/// (`mode`), `COVE_AUTO_CONTINUE` allows it, and it has not done so
/// `RESUMES_AFTER_OUTAGE` times in a row already.
fn resumes_after(
    err: &Error,
    mode: crate::safety::permission::Mode,
    enabled: bool,
    resumed: u32,
) -> bool {
    enabled
        && resumed < RESUMES_AFTER_OUTAGE
        && crate::safety::unattended::unattended(mode)
        && crate::model::provider::transient(err)
}

/// Waits until the next background command ends; `false` when the commands are gone
/// (the watch is then dropped). Never returns without one.
async fn command_ended(ended: &mut Option<tokio::sync::watch::Receiver<u64>>) -> bool {
    match ended {
        Some(ended) => ended.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

/// What the idle REPL knows when background work ends; see [`Wake::decide`].
struct WakeFacts {
    /// A background command ended, or an agent reported, and the model has not had it.
    results_waiting: bool,
    /// `COVE_AUTO_CONTINUE` is not `0`.
    enabled: bool,
    /// Nothing typed, attached or open on the input line.
    input_idle: bool,
    /// A background agent asks for an approval, which the user answers first.
    approvals_waiting: bool,
    /// The previous task was cancelled, failed or stopped, and nothing ended since:
    /// what it left (commands it stopped on its way out) waits for the user.
    after_stopped_task: bool,
    automatic_runs: u32,
}

#[derive(Debug, PartialEq, Eq)]
enum Wake {
    Nothing,
    /// Say the results go with the next line.
    Hint,
    /// Start a task for the results now.
    Run,
}

impl Wake {
    fn decide(facts: WakeFacts) -> Self {
        if !facts.results_waiting {
            return Self::Nothing;
        }
        let may_run = facts.enabled
            && facts.input_idle
            && !facts.approvals_waiting
            && !facts.after_stopped_task
            && facts.automatic_runs < AUTOMATIC_RUNS;
        if may_run { Self::Run } else { Self::Hint }
    }
}

pub(crate) fn fresh(settings: &Settings) -> Session {
    Session::new(
        settings.cwd.clone(),
        format!("{:?}", settings.protocol),
        settings.model.clone(),
        settings.prices,
    )
}

/// A session belongs to its workspace; it may continue on another model or provider
/// (each request is accounted to the model that served it).
pub(crate) fn validate_identity(session: &Session, settings: &Settings) -> Result<()> {
    if session.cwd != settings.cwd {
        return Err(Error::Session(format!(
            "该会话属于另一个工作区（{}）；请在那个目录启动 cove 再恢复它，或用 /new 在当前目录开新会话",
            crate::paths::display(&session.cwd)
        )));
    }
    Ok(())
}

/// `validate_identity`, then records the provider and model now in use.
pub(crate) fn adopt(session: &mut Session, settings: &Settings) -> Result<()> {
    validate_identity(session, settings)?;
    session.protocol = format!("{:?}", settings.protocol);
    session.model = settings.model.clone();
    Ok(())
}

pub(crate) struct Application {
    controls: Controls,
    pub(crate) tools: Arc<ExtensionTools>,
    pub(crate) registry: Arc<Registry>,
    pub(crate) catalog: Catalog,
    /// Plugins in `<data_dir>/plugins` (commands, skills).
    pub(crate) plugins: crate::extensions::plugins::Plugins,
    pub(crate) hooks: Arc<Hooks>,
    pub(crate) settings: Settings,
    pub(crate) agent: Agent,
    pub(crate) store: Store,
    pub(crate) workspace: Arc<Workspace>,
    pub(crate) authorizer: Arc<dyn Authorizer>,
    /// The live mode and rules behind `authorizer` (`/mode`).
    pub(crate) permissions: Arc<Permissions>,
    /// Review/once workflow state (`/mode review|once|direct`).
    pub(crate) workflow: Arc<crate::safety::gates::plan::Workflow>,
    pub(crate) input: Option<Arc<dyn UserInput>>,
    pub(crate) session: Session,
    pub(crate) lease: Lease,
    pub(crate) _workspace_lease: Arc<Lease>,
    pub(crate) progress: Arc<Progress>,
    /// Main model provider (trace-decorated).
    #[allow(dead_code)] // For commands that call the main model directly.
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) diagnostics: Arc<crate::app::diagnostics::Diagnostics>,
    /// Remote supervision state, shared with the authorizer and the steer hook.
    pub(crate) remote: Arc<crate::workflows::remote::Hub>,
    pub(crate) remote_server: Option<crate::workflows::remote::Server>,
    /// Session-scoped interactive browser shared between the `browser` tool and `/browser`.
    pub(crate) browser: Arc<crate::tools::browser::interactive::BrowserManager>,
    pub(crate) sessions: Arc<crate::commands::sessions::Services>,
    pub(crate) agents: Arc<crate::agents::subagent::AgentHub>,
    pub(crate) models: crate::commands::model::ModelState,
    /// The cheap background provider, traced and metered like every other call.
    pub(crate) background: Arc<dyn Provider>,
    /// The review before `/commit`; `None` when there is none at commits.
    pub(crate) commit_review: Option<Arc<crate::safety::gates::review::CommitReview>>,
    /// Text typed at a question that was not its answer (`/rules pending`): the REPL
    /// runs it as the next line.
    pub(crate) typed: Option<String>,
}

impl Application {
    /// Applies session titles the model finished in the background (`session::titles`).
    pub(crate) fn apply_titles(&mut self) {
        if self.sessions.apply_titles(&mut self.session, &self.store) {
            let _ = self.store.save(&self.session);
            self.show_window_title();
        }
        self.announce_rules();
    }

    /// One question about a proposed cross-project preference: before the next
    /// line is read, at most one between two tasks and a few per run. Returns text
    /// typed at the question that was not an answer: the next line.
    async fn ask_preference(&self) -> Result<Option<String>> {
        if self.input.is_none() {
            return Ok(None);
        }
        match self.sessions.preferences.next_question(true, false) {
            Some(candidate) => self.answer_preference(&candidate).await,
            None => Ok(None),
        }
    }

    /// Asks about `candidate` and acts on the answer: yes writes the preference, no
    /// keeps it a project rule for good, anything else asks again in a later run;
    /// other text than an answer is returned, to run as a task.
    pub(crate) async fn answer_preference(
        &self,
        candidate: &crate::memory::preferences::Candidate,
    ) -> Result<Option<String>> {
        use crate::memory::preferences::{Reply, answer, question};
        let preferences = &self.sessions.preferences;
        let Some(input) = &self.input else {
            preferences.later(candidate);
            return Ok(None);
        };
        let cwd = &self.settings.cwd;
        let here =
            crate::paths::display(&crate::process::git::git_root(cwd).unwrap_or(cwd.clone()));
        let reply = input
            .ask_prompt(
                crate::domain::Prompt::line(question(candidate, &here)),
                CancellationToken::new(),
            )
            .await;
        let reply = reply.ok().map_or(Reply::Later, |text| answer(&text));
        let mut typed = None;
        let text = match reply {
            Reply::Yes => match preferences.accept(candidate) {
                Ok(text) => text,
                Err(err) => format!("[偏好] 没有记成全局偏好：{err}\n"),
            },
            Reply::No => {
                preferences.decline(candidate)?;
                if candidate.rules.is_some() {
                    "[偏好] 只留在项目规则里，以后不再问这一条。\n".to_owned()
                } else {
                    "[偏好] 不记成全局偏好，以后不再问这一条。\n".to_owned()
                }
            }
            Reply::Later => {
                preferences.later(candidate);
                "[偏好] 以后再问；也可以用 /rules pending 处理。\n".to_owned()
            }
            Reply::Task(text) => {
                preferences.later(candidate);
                typed = Some(text);
                "[偏好] 以后再问（/rules pending 可以处理）；刚才输入的内容作为任务执行。\n"
                    .to_owned()
            }
        };
        print_text(&text, true)?;
        Ok(typed)
    }

    /// One line for each project rule learned in the background since the last one.
    fn announce_rules(&self) {
        let Some(rules) = &self.sessions.rules else {
            return;
        };
        for rule in rules.take_unseen() {
            let _ = print_text(
                &format!(
                    "[项目规则] 记下一条：{}（/rules 查看或删除）\n",
                    crate::text::visible_row(&rule)
                ),
                true,
            );
        }
    }

    /// What an idle REPL does after a background command ended or a background agent
    /// reported: nothing when the model has had every result, else run a task for
    /// them when nobody is busy on the input line, else point at them.
    /// `after_stopped_task`: the check right after a cancelled or failed task.
    fn background_wake(&self, automatic_runs: u32, after_stopped_task: bool) -> Wake {
        let jobs_ended = self
            .tools
            .local
            .jobs()
            .is_some_and(|jobs| jobs.undelivered() > 0);
        let console = crate::app::console::active();
        Wake::decide(WakeFacts {
            results_waiting: jobs_ended || self.agents.has_unread_report(),
            enabled: automatic_continue_enabled(),
            input_idle: console.is_some_and(|console| console.input_is_idle()),
            approvals_waiting: !self.agents.approvals.descriptions().is_empty(),
            after_stopped_task,
            automatic_runs,
        })
    }

    /// Which project this window works in, on the row above the input and in the
    /// window title: the directory's name with the current branch, and its full path.
    /// Asks git each time it is called, so it is called between tasks, not per redraw.
    pub(crate) fn show_place(&self) {
        let Some(console) = crate::app::console::active() else {
            return;
        };
        let cwd = &self.settings.cwd;
        let name = cwd
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| crate::paths::display(cwd));
        let place = match crate::process::git::git_branch(cwd) {
            Some(branch) => format!("{name} ({branch})"),
            None => name,
        };
        console.set_place(&place, &crate::paths::display(cwd));
    }

    /// The session's title in the terminal window's title bar.
    pub(crate) fn show_window_title(&self) {
        if let Some(console) = crate::app::console::active() {
            let title = if self.session.has_conversation() {
                self.session.display_title()
            } else {
                String::new()
            };
            console.set_window_title(
                &self.session.id,
                &title,
                self.session.title_source == crate::session::TitleSource::User,
            );
        }
    }

    /// Updates the console's usage row. `rebuilt`: the history changed in a way the
    /// last model call does not reflect (start, compaction, another session), so the
    /// context is estimated: messages, system prompt and tool definitions.
    pub(crate) fn refresh_meter(&self, rebuilt: bool) {
        let Some(console) = crate::app::console::active() else {
            return;
        };
        let context = rebuilt.then(|| self.context_estimate(&self.session.messages) as u64);
        let thinking = if matches!(self.settings.protocol, crate::config::Protocol::Openai) {
            "默认".to_owned()
        } else if matches!(self.settings.protocol, crate::config::Protocol::Anthropic)
            && self.settings.thinking == Some(crate::model::provider::Thinking::Disabled)
        {
            "关闭".to_owned()
        } else {
            self.settings
                .effort
                .clone()
                .unwrap_or_else(|| "默认".into())
        };
        let usage = &self.session.accounting.usage;
        // Set before the meter, whose update redraws the row.
        console.set_handoff_at(self.agent.handoff_hint_at() as u64);
        console.set_meter(
            context,
            self.settings.context_window as u64,
            (self.agent.context_limit() * 9 / 10) as u64,
            usage.input + usage.output,
            self.session.accounting.cost,
            thinking,
        );
    }

    /// Provider for cheap background calls (summaries, `/init`): the `model_fast` model
    /// when configured, else the main model; traced and recorded in the usage ledger.
    pub(crate) fn background_provider(&self) -> Arc<dyn Provider> {
        self.background.clone()
    }

    /// Feeds `errors.log`. Model and task failures are logged where they happen
    /// (trace provider and hook); a mistyped command is not a failure.
    pub(crate) fn record_failure(&self, source: &str, err: &Error) {
        let logged = matches!(
            err,
            Error::Provider(_)
                | Error::Limit(_)
                | Error::Stopped(_)
                | Error::Verification { .. }
                | Error::Cancelled
        ) || matches!(err, Error::Session(text)
                if text.starts_with("未知命令") || text.contains("的参数不对")
                    || text.starts_with("unknown command") || text.starts_with("invalid arguments"));
        if !logged {
            self.diagnostics.error(source, &err.to_string());
        }
    }

    /// Stops the session's background shell commands, saying so when there were any.
    async fn stop_background(&self, why: &'static str, reason: &str) {
        let stopped = match self.tools.local.jobs() {
            Some(jobs) => jobs.close(why).await,
            None => Vec::new(),
        };
        if !stopped.is_empty() {
            let _ = print_text(
                &format!(
                    "[后台] {reason}，已停止 {} 个后台命令：{}\n",
                    stopped.len(),
                    stopped.join("、")
                ),
                true,
            );
        }
    }

    pub(crate) async fn close_session(&mut self) -> Result<()> {
        let hook = tokio::time::timeout(
            Duration::from_secs(10),
            self.hooks.run(
                HookEvent::SessionEnd,
                &mut self.session,
                &self.store,
                serde_json::json!({}),
                CancellationToken::new(),
            ),
        )
        .await
        .map_err(|_| {
            Error::Session(
                "SessionEnd 钩子 10 秒内未结束；会话已保存，可用 /config hooks 查看运行记录".into(),
            )
        })
        .and_then(|r| r);
        let mcp = self.tools.mcp.close(None, None).await;
        self.browser.shutdown().await;
        // Background shell commands belong to the session.
        self.stop_background("stopped: the session ended", "会话结束")
            .await;
        let save = self.store.flush(&self.session);
        let errors = [hook, mcp, save]
            .into_iter()
            .filter_map(|result| result.err().map(|err| err.to_string()))
            .collect::<Vec<_>>();
        if !errors.is_empty() {
            return Err(Error::Session(errors.join("; ")));
        }
        Ok(())
    }

    async fn install_plugin(&mut self, path: &std::path::Path) -> Result<()> {
        let path = path.canonicalize()?;
        let manifest = Catalog::validate_plugin(&path)?;
        if self.catalog.plugins.contains_key(&manifest.name)
            || self
                .registry
                .snapshot()?
                .installed
                .contains_key(&manifest.name)
        {
            return Err(Error::Tool(format!(
                "插件 {0} 已注册；如需重新安装，先执行 /config plugins uninstall {0}",
                manifest.name
            )));
        }
        self.authorizer
            .authorize(
                Effect::Write(self.registry.path().into()),
                CancellationToken::new(),
            )
            .await?;
        self.registry.change(|state| {
            if state.installed.len() >= 32 {
                return Err(Error::Tool(
                    "最多安装 32 个插件；先用 /config plugins uninstall <name> 卸载不用的".into(),
                ));
            }
            state.disabled.remove(&format!("plugin:{}", manifest.name));
            state.installed.insert(manifest.name, path);
            Ok(())
        })?;
        print_text(
            "本地插件清单已登记，/restart 后加载；可执行扩展仍需 --trust-extensions 并在运行时授权。源文件没有被复制或执行。\n",
            false,
        )?;
        Ok(())
    }

    async fn configure(&mut self, args: &[&str]) -> Result<()> {
        let value = match args {
            [] => {
                print_text(
                    &format!(
                        "/config 的子命令：\n{}扩展进程：{}\n",
                        crate::commands::config_usage(None),
                        if self.settings.trust_extensions {
                            "已信任"
                        } else {
                            "未信任；可执行的扩展需要 /config trust（信任此项目）或 --trust-extensions"
                        }
                    ),
                    false,
                )?;
                return Ok(());
            }
            ["skills"] => self
                .tools
                .skills
                .execute(crate::extensions::skills::SkillArgs::List)?,
            ["mcp"] => {
                let result = self
                    .tools
                    .mcp
                    .execute(McpArgs::Servers, CancellationToken::new())
                    .await?;
                print_text(&format!("{}\n", result.content), false)?;
                return Ok(());
            }
            ["hooks"] => {
                let mut list = Vec::new();
                for hook in &self.catalog.hooks {
                    list.push(serde_json::json!({"id":hook.id,"event":hook.value.event,"plugin":hook.plugin,
                        "enabled":self.registry.active("hook",&hook.id,hook.plugin.as_deref())?}));
                }
                serde_json::json!({"configured":list,"recent_runs":self.session.hook_runs})
            }
            ["plugins"] => {
                let mut plugins = self.catalog.plugins.clone();
                plugins.extend(self.registry.snapshot()?.installed);
                let mut list = Vec::new();
                for (id, path) in plugins {
                    list.push(serde_json::json!({"id":id,"source":path,"loaded":self.catalog.plugins.contains_key(&id),
                        "enabled":self.registry.active("plugin",&id,None)?}));
                }
                serde_json::json!(list)
            }
            ["hooks", "resolve", id] => {
                self.authorizer
                    .authorize(
                        Effect::Write(
                            self.store
                                .root()
                                .join("sessions")
                                .join(format!("{}.json", self.session.id)),
                        ),
                        CancellationToken::new(),
                    )
                    .await?;
                let run = self
                    .session
                    .hook_runs
                    .iter_mut()
                    .find(|run| run.id == *id)
                    .ok_or_else(|| {
                        Error::Session(format!(
                            "找不到钩子运行记录 {id}；/config hooks 列出最近的运行及其 ID"
                        ))
                    })?;
                if !matches!(run.state, HookState::Running | HookState::Uncertain) {
                    return Err(Error::Session(
                        "这次钩子运行已有结果，无需处理；/config hooks 查看状态".into(),
                    ));
                }
                run.state = HookState::Acknowledged;
                run.outcome.push_str("\nOperator acknowledged effects; not evidence of success. Hook will not be retried.");
                self.store.save(&self.session)?;
                serde_json::json!({"acknowledged":id,"warning":"不会重放或验证该钩子；如有结果不确定的工具调用，请另行用 /resolve 处理。"})
            }
            ["plugins", "uninstall", id] => {
                if !self.registry.snapshot()?.installed.contains_key(*id) {
                    return Err(Error::Tool(format!(
                        "插件 {id} 不是用 /config plugins install 安装的；可用 /config plugins disable {id} 停用，或从配置文件的扩展设置里删掉它"
                    )));
                }
                self.authorizer
                    .authorize(
                        Effect::Write(self.registry.path().into()),
                        CancellationToken::new(),
                    )
                    .await?;
                self.registry.change(|state| {
                    state.installed.remove(*id);
                    state.disabled.insert(format!("plugin:{id}"));
                    Ok(())
                })?;
                self.tools.mcp.close(Some(id), None).await?;
                serde_json::json!({"uninstalled":id,"source_files_preserved":true})
            }
            [kind, action, id] if matches!(*action, "enable" | "disable") => {
                let category = match *kind {
                    "skills" if self.tools.skills.contains(id) => "skill",
                    "mcp" if self.catalog.servers.iter().any(|s| s.id == *id) => "mcp",
                    "hooks" if self.catalog.hooks.iter().any(|h| h.id == *id) => "hook",
                    "plugins"
                        if self.catalog.plugins.contains_key(*id)
                            || self.registry.snapshot()?.installed.contains_key(*id) =>
                    {
                        "plugin"
                    }
                    _ => {
                        return Err(Error::Tool(format!(
                            "没有这个扩展：{kind} {id}；可用 /config skills|mcp|hooks|plugins 列出可用的 ID"
                        )));
                    }
                };
                self.authorizer
                    .authorize(
                        Effect::Write(self.registry.path().into()),
                        CancellationToken::new(),
                    )
                    .await?;
                self.registry.change(|state| {
                    let key = format!("{category}:{id}");
                    if *action == "disable" {
                        state.disabled.insert(key);
                    } else {
                        state.disabled.remove(&key);
                    }
                    Ok(())
                })?;
                if *action == "disable" {
                    if category == "mcp" {
                        self.tools.mcp.close(None, Some(id)).await?;
                    }
                    if category == "plugin" {
                        self.tools.mcp.close(Some(id), None).await?;
                    }
                }
                serde_json::json!({"id":id,"action":action,"note":"已加载的条目立即生效；新登记的插件需 /restart 后生效。"})
            }
            [subcommand, ..] => {
                // A known subcommand with a missing or wrong argument gets its own usage.
                let usage = crate::commands::config_usage(Some(subcommand));
                return Err(Error::Tool(if usage.is_empty() {
                    "无法识别的 /config 用法；输入 /config 查看全部子命令".into()
                } else {
                    format!("参数缺少或不对。用法：\n{}", usage.trim_end())
                }));
            }
        };
        print_text(&format!("{}\n", crate::tools::json_output(value)?), false)?;
        Ok(())
    }

    /// Interrupted calls that need no operator: side-effect-free tools (reads,
    /// searches, questions, the plan) run again, and a file edit counts as done or
    /// not done when the file holds the intended or the earlier content.
    fn settle_interrupted(&mut self) -> Result<()> {
        if !matches!(self.session.state, State::Interrupted(_)) {
            return Ok(());
        }
        let mut changed = false;
        for index in 0..self.session.pending.len() {
            let call = &self.session.pending[index];
            if !matches!(call.state, CallState::Executing | CallState::Uncertain) {
                continue;
            }
            let replayable = crate::tools::meta::replay_on_interrupt(&call.name)
                || (ToolExecutor::concurrent(self.tools.as_ref(), &call.name, &call.input)
                    && !ToolExecutor::metered(self.tools.as_ref(), &call.name));
            if replayable {
                self.session.pending[index].state = CallState::Planned;
                changed = true;
                continue;
            }
            if !matches!(call.name.as_str(), "write" | "edit") {
                continue;
            }
            let Some(path) = ["path", "file_path", "filePath"]
                .iter()
                .find_map(|key| call.input.get(*key))
                .and_then(serde_json::Value::as_str)
                .map(std::path::PathBuf::from)
            else {
                continue;
            };
            match self.workspace.settle_edit(&path) {
                Some(true) => {
                    let call = &mut self.session.pending[index];
                    call.state = CallState::Finished;
                    call.result = Some(ToolOutput {
                        content: "The previous process stopped right after this edit; the file holds the intended content.".into(),
                        failed: false,
                        ..Default::default()
                    });
                    changed = true;
                }
                Some(false) => {
                    self.session.pending[index].state = CallState::Planned;
                    changed = true;
                }
                None => {}
            }
        }
        if changed {
            self.store.save(&self.session)?;
        }
        Ok(())
    }

    /// Continuing lets the Agent inspect unresolved effects, but never replays them.
    fn continue_uncertain(&mut self) -> Result<()> {
        let mut changed = false;
        for call in &mut self.session.pending {
            if !matches!(call.state, CallState::Executing | CallState::Uncertain) {
                continue;
            }
            call.state = CallState::Finished;
            call.result = Some(ToolOutput {
                content: format!(
                    "Outcome unknown: the previous process stopped while {} was running. This call was not replayed. Inspect its effects before deciding whether to retry.",
                    call.name
                ),
                failed: true,
                ..Default::default()
            });
            changed = true;
        }
        if changed {
            self.store.save(&self.session)?;
        }
        Ok(())
    }

    /// The user moved on from an unfinished task: its open calls are closed with what
    /// is known about them, so the conversation goes on instead of refusing the
    /// message. Nothing is replayed.
    fn close_unfinished(&mut self) -> Result<()> {
        let mut unknown = Vec::new();
        for call in &mut self.session.pending {
            let text = match call.state {
                CallState::Finished => continue,
                CallState::Planned => "Not run: the user sent a new message instead.".to_owned(),
                CallState::Executing | CallState::Uncertain => {
                    unknown.push(call.name.clone());
                    "Outcome unknown: the previous process stopped while this ran. Inspect its effects before relying on them; do not repeat it blindly.".to_owned()
                }
            };
            call.state = CallState::Finished;
            call.result = Some(ToolOutput {
                content: text,
                failed: true,
                ..Default::default()
            });
        }
        self.session.finish_batch()?;
        self.session.state = State::Idle;
        self.store.save(&self.session)?;
        if !unknown.is_empty() {
            print_text(
                &format!(
                    "[note] 上一个任务在执行 {} 时中断，其效果未知；已如实告知模型。可用 /diff 查看改动，/undo 回滚。\n",
                    unknown.join(", ")
                ),
                true,
            )?;
        }
        Ok(())
    }

    /// Freezes the task that ended on `err` in auto mode (`agents::freeze`): parks
    /// the running background agents and records them for the task's continuation.
    async fn freeze(&mut self, err: &Error) -> Result<()> {
        let root = self.store.root().to_path_buf();
        // Agents an earlier freeze of this session parked that `/continue` could not
        // wake still wait; the new record keeps them.
        let agents: Vec<String> = crate::agents::freeze::load(&root, &self.session.id)
            .map(|earlier| earlier.agents)
            .unwrap_or_default()
            .into_iter()
            .filter(|id| self.agents.is_parked(id))
            .collect();
        let running = self.agents.running_ids();
        let mut frozen = crate::agents::freeze::Frozen {
            session_id: self.session.id.clone(),
            project: self.agents.root.clone(),
            reason: crate::text::short(&err.to_string(), 200),
            agents: agents.iter().chain(&running).cloned().collect(),
            at: crate::session::now(),
        };
        // The record is written before anything is parked: an agent parked without
        // one would wait until the user found and woke it by hand.
        if let Err(save_err) = crate::agents::freeze::save(&root, &frozen) {
            print_error(&format!(
                "[冻结] 冻结记录写入失败（{save_err}），没有挂起子代理，它们仍在运行；任务已停下，处理好后输入 /continue 或“继续”接着做"
            ))?;
            return Ok(());
        }
        self.agents
            .park_all(&running, &CancellationToken::new())
            .await;
        // The record keeps what is parked now and what is still stopping (its park
        // completes once it stops); an agent that finished meanwhile drops out.
        let recorded = frozen.agents.len();
        frozen
            .agents
            .retain(|id| self.agents.is_parked(id) || self.agents.is_live(id));
        if frozen.agents.len() < recorded {
            // Should this write fail, the first record stays: thaw wakes only the
            // agents still parked, so the extra names in it do no harm.
            if let Err(save_err) = crate::agents::freeze::save(&root, &frozen) {
                print_error(&format!("[冻结] 冻结记录更新失败：{save_err}"))?;
            }
        }
        let parked = running
            .iter()
            .filter(|id| self.agents.is_parked(id))
            .count();
        print_text(
            &format!(
                "[冻结] auto 模式：{}，不再重试，任务已冻结并保存{}。cove 不会自动恢复；处理好后输入 /continue 或“继续”，会先恢复子代理再接着做\n",
                crate::agents::freeze::cause(err),
                if parked == 0 {
                    String::new()
                } else {
                    format!("，已挂起 {parked} 个运行中的子代理")
                }
            ),
            true,
        )?;
        Ok(())
    }

    /// Wakes what a freeze of this session parked, as the task continues. A new
    /// request instead leaves the agents parked and says how to wake them. Only the
    /// agents still parked are woken: one the user woke by hand since, or that
    /// finished or was discarded, is left alone (resuming a finished agent would run
    /// it again). Agents that could not be woken and are still parked stay in the
    /// record, so the next continuation tries them again.
    async fn thaw(&mut self, continuing: bool) -> Result<()> {
        let root = self.store.root().to_path_buf();
        let Some(mut frozen) = crate::agents::freeze::load(&root, &self.session.id) else {
            return Ok(());
        };
        let parked: Vec<String> = frozen
            .agents
            .iter()
            .filter(|id| self.agents.is_parked(id))
            .cloned()
            .collect();
        if !continuing {
            crate::agents::freeze::remove(&root, &self.session.id);
            if !parked.is_empty() {
                print_text(
                    &format!(
                        "[冻结] 冻结时挂起的 {} 个子代理仍保持挂起，可用 /status agents resume <id> 唤醒\n",
                        parked.len()
                    ),
                    true,
                )?;
            }
            return Ok(());
        }
        let mut woken = 0;
        let mut still_parked = Vec::new();
        for id in &parked {
            match self.agents.resume_frozen(id).await {
                Ok(_) => woken += 1,
                Err(err) => {
                    print_error(&format!("[解冻] 子代理 {id} 没有恢复：{err}"))?;
                    if self.agents.is_parked(id) {
                        still_parked.push(id.clone());
                    }
                }
            }
        }
        let total = parked.len();
        let mut retry_note = String::new();
        if still_parked.is_empty() {
            crate::agents::freeze::remove(&root, &self.session.id);
        } else {
            retry_note = format!(
                "；没恢复的 {} 个仍挂起，下次 /continue 再试",
                still_parked.len()
            );
            frozen.agents = still_parked;
            if let Err(save_err) = crate::agents::freeze::save(&root, &frozen) {
                print_error(&format!("[解冻] 冻结记录更新失败：{save_err}"))?;
                retry_note = "；没恢复的仍挂起，可用 /status agents resume <id> 唤醒".into();
            }
        }
        print_text(
            &format!(
                "[解冻] 继续冻结的任务（冻结原因：{}）；恢复了 {woken}/{total} 个子代理{retry_note}\n",
                frozen.reason
            ),
            true,
        )?;
        Ok(())
    }

    pub(crate) async fn execute(&mut self, prompt: Option<String>) -> Result<()> {
        let (prompt, attachments) = match prompt {
            Some(prompt) => {
                let (text, blocks) = self.take_attachments(&prompt)?;
                (Some(text), blocks)
            }
            None => (None, Vec::new()),
        };
        self.execute_with(prompt, attachments, None).await
    }

    async fn execute_with(
        &mut self,
        prompt: Option<String>,
        attachments: Vec<Block>,
        event_sink: Option<(mpsc::Sender<crate::domain::Event>, CancellationToken)>,
    ) -> Result<()> {
        let acp_frontend = self.controls == Controls::Acp;
        if acp_frontend && event_sink.is_none() {
            return Err(Error::Session("ACP 缺少任务事件通道".into()));
        }
        crate::process::set_lock_wait(Arc::new(crate::app::locks::ToolLocks {
            input: self.input.clone(),
        }));
        // Continuing a frozen task wakes what the freeze parked before it runs; a new
        // request does so below, once the request is known to start.
        if prompt.is_none() {
            self.thaw(true).await?;
        }
        let prompt = prompt.map(|text| {
            if text.trim().is_empty() && !attachments.is_empty() {
                "See the attached files.".to_owned()
            } else {
                text
            }
        });
        crate::commands::agents::before_task(self)?;
        // Interrupted calls whose outcome can be told from the workspace (or that have
        // no effects) are settled; a new message closes what is left of the old batch.
        self.settle_interrupted()?;
        if prompt.is_none() {
            self.continue_uncertain()?;
        }
        if prompt.is_some() && self.session.unfinished() {
            self.close_unfinished()?;
        }
        if let Some(prompt) = &prompt {
            for secret in crate::safety::permission::safety::secrets(prompt) {
                print_text(
                    &format!(
                        "[safety] 警告：你的消息里似乎有密钥（{secret}），它会发送给模型服务商并保存在会话中。\n"
                    ),
                    true,
                )?;
            }
        }
        if prompt.is_some() {
            if !self.session.pending.is_empty()
                || matches!(self.session.state, State::Running | State::Interrupted(_))
            {
                return Err(Error::Session(
                    "上一个任务还没结束：用 /continue 选择要继续的会话，或用 /new 开新会话".into(),
                ));
            }
            // A new request leaves what a freeze parked waiting, and says how to wake it.
            self.thaw(false).await?;
            if self.session.title.is_none() {
                self.session.title = prompt.as_deref().and_then(crate::session::title_from);
            }
            let checkpoint = self.workspace.begin()?;
            self.session.checkpoints.push(checkpoint.clone());
            self.session.current_checkpoint = Some(checkpoint);
            self.store.save(&self.session)?;
            // Refusals tighten scripts only within their task.
            self.permissions.begin_task();
        }
        let (events, consumer, cancel) = match event_sink {
            Some((events, cancel)) => (events, None, cancel),
            None => {
                let cancel = CancellationToken::new();
                let (events, receiver) = mpsc::channel(64);
                let consumer = tokio::spawn(consume_events(receiver, cancel.clone()));
                (events, Some(consumer), cancel)
            }
        };
        let acp_events = acp_frontend.then(|| events.clone());
        self.remote.set_scope(&self.session.id, &self.settings.cwd);
        self.remote.task_started(&cancel);
        self.progress.attach(Some(events.clone()));
        let result = drive(
            self.controls,
            self.agent.run_with(
                &mut self.session,
                prompt,
                attachments,
                &self.store,
                events,
                cancel.clone(),
            ),
            cancel,
            self.settings.timeout,
        )
        .await;
        // The consumer ends only when every sender, including this one, is gone.
        self.progress.attach(None);
        self.remote.task_ended();
        if let Some(consumer) = consumer {
            consumer
                .await
                .map_err(|err| Error::Session(format!("输出线程异常退出：{err}")))??;
        }
        // The task is over, however it ended: show the window to whoever started it.
        if !acp_frontend && !self.settings.one_shot && std::io::stdin().is_terminal() {
            focus::bring_terminal_forward();
        }
        let (added, removed) = self.workspace.take_line_changes();
        let accounting = &mut self.session.accounting;
        accounting.lines_added = accounting.lines_added.saturating_add(added);
        accounting.lines_removed = accounting.lines_removed.saturating_add(removed);
        // The task's journal folds into the snapshot: files at rest are complete.
        let flushed = self.store.flush(&self.session);
        let report = match result {
            Err(Error::Verification { report, checks }) => {
                flushed?;
                if !acp_frontend {
                    print_report(&report)?;
                }
                return Err(Error::Verification { report, checks });
            }
            // cove stopped the task (call quota, no progress): the summary still shows
            // what was done, and the stop is the outcome (`-p` exits non-zero).
            Err(Error::Stopped(stopped)) => {
                flushed?;
                if !acp_frontend {
                    print_report(&stopped.report)?;
                } else if matches!(&stopped.stop, crate::engine::agent::Stop::Stalled(_))
                    && let Some(events) = &acp_events
                {
                    events
                        .send(crate::domain::Event::Notice(
                            "任务因连续无进展而提前停止，尚未完成。".into(),
                        ))
                        .await
                        .map_err(|_| Error::Session("ACP event receiver closed".into()))?;
                }
                return Err(Error::Stopped(stopped));
            }
            result => result?,
        };
        flushed?;
        if !acp_frontend {
            print_report(&report)?;
        }
        if report.unrecovered_tool_failure && self.settings.one_shot {
            return Err(Error::Tool(format!(
                "任务过程中有 {} 个工具调用失败，最终结果仍需核对；可用 /doctor trace 查看失败记录，或 /expand <n> 查看工具输出",
                report.tools_failed
            )));
        }
        Ok(())
    }

    /// The context a request of `messages` carries, estimated: the messages, the
    /// system prompt and the tool definitions.
    pub(crate) fn context_estimate(&self, messages: &[Message]) -> usize {
        use crate::engine::context::{text_tokens, tokens};
        let tools: usize = self
            .tools
            .definitions()
            .iter()
            .map(|tool| text_tokens(&tool.description) + text_tokens(&tool.schema.to_string()))
            .sum();
        tokens(messages) + text_tokens(&self.agent.system_prompt_for(&self.session)) + tools
    }

    /// `/handoff [focus]`: the model writes a handoff note on
    /// this conversation's prefix, cove adds the facts it recorded, and the work goes
    /// on in a new session that starts from them. This session stays as it is;
    /// `/back` returns to it. Workspace, tools and MCP servers stay as they are, so
    /// unlike `/new` no `SessionEnd` hook runs.
    pub(crate) async fn handoff(&mut self, focus: Option<&str>) -> Result<()> {
        let before = self.context_estimate(&self.session.messages);
        // The model the last task ran on, where its prompt cache is; a model the
        // configuration no longer has gives way to the router's.
        let router = &self.models.router;
        let model = self
            .session
            .task_model
            .clone()
            .filter(|model| {
                *model == router.main_model() || router.fast_model().as_ref() == Some(model)
            })
            .unwrap_or_else(|| router.current_model());
        let model = Some(model);
        let cancel = CancellationToken::new();
        let (events, receiver) = mpsc::channel(64);
        let consumer = tokio::spawn(consume_events(receiver, cancel.clone()));
        let result = drive(
            self.controls,
            self.agent.write_handoff(
                &mut self.session,
                model,
                focus,
                &self.store,
                events,
                cancel.clone(),
            ),
            cancel,
            self.settings.timeout,
        )
        .await;
        consumer
            .await
            .map_err(|err| Error::Session(format!("输出线程异常退出：{err}")))??;
        let note = match result {
            Ok(note) => note,
            Err(err) => {
                self.diagnostics.trace.write(
                    "handoff",
                    serde_json::json!({"ok": false, "before": before, "error": err.to_string()}),
                );
                return Err(err);
            }
        };
        let facts = crate::engine::handoff::facts(&self.session.messages, &self.settings.cwd);
        let status = {
            let cwd = self.settings.cwd.clone();
            tokio::task::spawn_blocking(move || {
                crate::process::git::git_root(&cwd)?;
                crate::process::git::query(&cwd, &["status", "--short"])
            })
            .await
            .unwrap_or(None)
        };
        let mut next = fresh(&self.settings);
        next.handoff_from = Some(self.session.id.clone());
        next.messages.push(crate::engine::handoff::assemble(
            &note,
            &facts,
            status.as_deref(),
            &self.session.id,
        ));
        let lease = self.store.acquire(&next.id)?;
        self.store.save(&next)?;
        self.session.handoff_to = Some(next.id.clone());
        self.store.flush(&self.session)?;
        // The old session's background commands are not handed over: the new session
        // would never hear of their ends.
        self.stop_background("stopped: the session was handed off", "交接到新会话")
            .await;
        self.workspace.activate(None)?;
        let origin = std::mem::replace(&mut self.session, next);
        self.lease = lease;
        self.sessions.ledger.set_session(&self.session.id);
        let after = self.context_estimate(&self.session.messages);
        self.diagnostics.trace.write(
            "handoff",
            serde_json::json!({
                "ok": true, "before": before, "after": after,
                "files": facts.files.len(), "commits": facts.commits.len(),
            }),
        );
        // On stdout like `/new` and `/resume`: the id a script continues with.
        print_text(&format!("[session] {}\n", self.session.id), false)?;
        print_text(
            &format!(
                "已交接到新会话 {}：上下文约 {before} -> 约 {after} tokens（{}）。原会话 {} 保留，输入 /back 回到原会话。\n",
                crate::text::head(&self.session.id, 8),
                if facts.files.is_empty() {
                    "本会话没有用文件工具改过文件".to_owned()
                } else {
                    format!("带上了改过的 {} 个文件", facts.files.len())
                },
                crate::text::head(&origin.id, 8),
            ),
            false,
        )?;
        Ok(())
    }

    pub(crate) async fn command(&mut self, line: &str) -> Result<bool> {
        if let Some(exit) = crate::commands::dispatch(self, line).await? {
            return Ok(exit);
        }
        if let Some(json) = line.strip_prefix("/config memory ") {
            let output = self
                .tools
                .execute(
                    "memory".into(),
                    serde_json::from_str(json)?,
                    CancellationToken::new(),
                )
                .await?;
            if output.failed {
                return Err(Error::Tool(output.content));
            }
            print_text(&format!("{}\n", output.content), false)?;
            return Ok(false);
        }
        if let Some(path) = line.strip_prefix("/config plugins install ") {
            self.install_plugin(std::path::Path::new(path.trim().trim_matches('"')))
                .await?;
            return Ok(false);
        }
        let args: Vec<_> = line.split_whitespace().collect();
        match args.as_slice() {
            ["/help"] => print_text(
                &format!(
                    "/help  /status  /new  /resume [id]  /continue  /compact  /diff  /undo [confirm]  /resolve <call-id> executed|not-run  /config [skills|mcp|hooks|plugins|memory]  /exit\n{}前台任务用 Ctrl+C 停止；命令在任务之间执行。未知的斜杠命令不会发给模型。\n",
                    crate::commands::help()
                ),
                false,
            )?,
            ["/exit"] => {
                self.store.save(&self.session)?;
                return Ok(true);
            }
            ["/status"] => {
                let state = match &self.session.state {
                    State::Idle => "空闲".to_owned(),
                    State::Running => "运行中".to_owned(),
                    State::Interrupted(reason) => format!("已中断（{reason}）"),
                    State::Completed => "已完成".to_owned(),
                };
                let protocol = match self.settings.protocol {
                    crate::config::Protocol::Anthropic => "Anthropic",
                    crate::config::Protocol::Openai => "OpenAI 兼容",
                    crate::config::Protocol::Responses => "OpenAI Responses",
                };
                let call_state = |state: &CallState| match state {
                    CallState::Planned => "未开始",
                    CallState::Executing => "执行中",
                    CallState::Uncertain => "结果不明",
                    CallState::Finished => "已完成",
                };
                print_text(
                    &format!(
                        "会话 {}  状态 {}\n工作区 {}\n供应商 {}  协议 {}  模型 {}  API 地址 {}  配置档 {}  配置文件 {}  代理 {}\n消息 {} 条  上下文 ~{}/{} tokens（窗口 {}）  压缩 {} 次\n模型调用 {} 次  输入 {} tokens  输出 {} tokens  预估费用 {}\n待处理调用 {}\n构建 {}\n",
                        self.session.id,
                        state,
                        crate::paths::display(&self.session.cwd),
                        self.settings.provider,
                        protocol,
                        self.settings.model,
                        self.settings.base_url,
                        self.settings.profile.as_deref().unwrap_or("-"),
                        self.settings
                            .config_path
                            .as_ref()
                            .map_or("-".into(), |path| crate::paths::display(path)),
                        crate::model::net::describe(),
                        self.session.messages.len(),
                        crate::engine::context::tokens(&self.session.messages),
                        self.agent.context_limit() * 9 / 10,
                        self.settings.context_window,
                        self.session.compactions,
                        self.session.accounting.model_calls,
                        self.session.accounting.usage.input,
                        self.session.accounting.usage.output,
                        self.session
                            .accounting
                            .cost
                            .map_or("未知".into(), crate::app::render::usd),
                        if self.session.pending.is_empty() {
                            "无".to_owned()
                        } else {
                            self.session
                                .pending
                                .iter()
                                .map(|call| {
                                    format!("{}:{}:{}", call.id, call.name, call_state(&call.state))
                                })
                                .collect::<Vec<_>>()
                                .join(", ")
                        },
                        crate::build_id::label(),
                    ),
                    false,
                )?;
            }
            ["/new"] => {
                self.close_session().await?;
                self.store.save(&self.session)?;
                let session = fresh(&self.settings);
                let lease = self.store.acquire(&session.id)?;
                self.store.save(&session)?;
                self.workspace.activate(None)?;
                self.session = session;
                self.lease = lease;
                print_text(&format!("[session] {}\n", self.session.id), false)?;
            }
            ["/resume"] => {
                for session in self.store.list()? {
                    if session.cwd == self.settings.cwd {
                        print_text(
                            &format!("{} {:?} {}\n", session.id, session.state, session.model),
                            false,
                        )?;
                    }
                }
            }
            ["/resume", id] => {
                if *id == self.session.id {
                    print_text("已经在使用这个会话。\n", false)?;
                    return Ok(false);
                }
                let lease = self.store.acquire(id)?;
                let mut session = self.store.load(id)?;
                adopt(&mut session, &self.settings)?;
                self.close_session().await?;
                self.store.save(&self.session)?;
                self.workspace
                    .activate(session.current_checkpoint.as_deref())?;
                self.session = session;
                self.lease = lease;
                print_text(&format!("[session] {}\n", self.session.id), false)?;
            }
            ["/config", rest @ ..] => self.configure(rest).await?,
            ["/compact"] => {
                let cancel = CancellationToken::new();
                let (events, receiver) = mpsc::channel(64);
                let consumer = tokio::spawn(consume_events(receiver, cancel.clone()));
                let result = drive(
                    self.controls,
                    self.agent
                        .compact(&mut self.session, &self.store, events, cancel.clone()),
                    cancel,
                    self.settings.timeout,
                )
                .await;
                consumer
                    .await
                    .map_err(|err| Error::Session(format!("输出线程异常退出：{err}")))??;
                result?;
            }
            ["/diff"] => print_text(&self.workspace.diff()?, false)?,
            ["/undo"] => print_text(
                &format!(
                    "Git 快照不可用（{}），只能回滚上一个任务的文件工具编辑（write/edit，不含 Shell 的影响）；/undo confirm 执行：\n{}",
                    self.sessions.snapshot_error.as_deref().unwrap_or("未启动"),
                    self.workspace.undo_preview()?
                ),
                false,
            )?,
            ["/undo", "confirm"] => {
                if !self.session.pending.is_empty() {
                    return Err(Error::Session(
                        "还有未完成的工具调用，暂不能回滚；先 /continue 完成任务，或用 /resolve <call-id> executed|not-run 处理（/status 列出待处理调用）".into(),
                    ));
                }
                print_text(&self.workspace.undo_preview()?, false)?;
                self.authorizer
                    .authorize(
                        Effect::Write(self.settings.cwd.clone()),
                        CancellationToken::new(),
                    )
                    .await?;
                self.session.messages.push(Message::notice("Operator requested a file-tool checkpoint rollback. Checkpoint journal is authoritative; inspect files before further editing."));
                self.store.save(&self.session)?;
                self.workspace.undo()?;
                self.session.checkpoints.pop();
                self.session.current_checkpoint = self.session.checkpoints.last().cloned();
                self.session.messages.push(Message::notice("File-tool rollback completed; prior file/verification evidence is stale. Shell effects were not rolled back."));
                self.session.state = State::Completed;
                self.store.save(&self.session)?;
                self.workspace
                    .activate(self.session.current_checkpoint.as_deref())?;
                print_text(
                    "已回滚文件工具的改动。之前的验证结果已失效；shell 命令的效果没有还原。\n",
                    false,
                )?;
            }
            ["/resolve", id, decision] if matches!(*decision, "executed" | "not-run") => {
                if !matches!(self.session.state, State::Interrupted(_)) {
                    return Err(Error::Session(
                        "当前没有被中断的任务，无需 /resolve；直接发消息或 /continue 即可".into(),
                    ));
                }
                let call = self
                    .session
                    .pending
                    .iter_mut()
                    .find(|call| call.id == *id)
                    .ok_or_else(|| {
                        Error::Session(format!(
                            "没有待处理调用 {id}；/status 的“待处理调用”一行列出可用的 ID"
                        ))
                    })?;
                if call.state != CallState::Uncertain {
                    return Err(Error::Session(
                        "只有结果不确定（Uncertain）的调用需要 /resolve；其余调用 /continue 会自动处理"
                            .into(),
                    ));
                }
                // A file call without a path touched no file: nothing to settle in the
                // workspace journal.
                if matches!(call.name.as_str(), "write" | "edit")
                    && let Some(path) = ["path", "file_path", "filePath"]
                        .iter()
                        .find_map(|key| call.input.get(*key))
                        .and_then(serde_json::Value::as_str)
                {
                    self.workspace
                        .resolve_edit(std::path::Path::new(path), *decision == "executed")?;
                }
                if *decision == "not-run" {
                    call.state = CallState::Planned;
                } else {
                    call.state = CallState::Finished;
                    call.result = Some(ToolOutput { content: "Operator confirmed execution, but no original output/exit code was recovered. Inspect the effects; this is NOT verification evidence. Do not blindly repeat the operation.".into(), failed: true, ..Default::default() });
                    self.session.task_failures += 1;
                    self.session.task_sticky_failure = true;
                }
                self.store.save(&self.session)?;
                print_text(
                    "已记录处理结果；/continue 继续任务，已确认执行的调用不会重放。\n",
                    false,
                )?;
            }
            _ => {
                // `/mcp`, `/memory`, `/usage`, `/cost` …: short names other agents use for
                // our commands (a skill of that name wins).
                if let Some(config) = crate::commands::shortcut(line) {
                    return Box::pin(self.command(&config)).await;
                }
                // Built-in suggestions first, then skills and plugin commands.
                let extra = crate::commands::extensions::did_you_mean(self, line);
                return Err(match crate::commands::unknown_command(line) {
                    // One suggestion: skills and plugin commands only when no built-in fits.
                    Error::Session(text) if !text.contains("你是不是想输入") => {
                        Error::Session(format!("{text}{extra}"))
                    }
                    err => err,
                });
            }
        }
        Ok(false)
    }
}

async fn drive<T>(
    controls: Controls,
    future: impl Future<Output = Result<T>>,
    cancel: CancellationToken,
    timeout: Option<Duration>,
) -> Result<T> {
    tokio::pin!(future);
    // Only a deadline the user set: by default a task runs until it ends, makes no
    // progress, or is interrupted (0092).
    let deadline = async {
        match timeout {
            Some(timeout) => tokio::time::sleep(timeout).await,
            None => std::future::pending().await,
        }
    };
    let reason = tokio::select! {
        result = &mut future => return result,
        signal = console::interrupted(), if controls == Controls::Terminal => {
            signal.map_or_else(Error::Io, |()| Error::Cancelled)
        },
        () = deadline => Error::Limit(format!(
            "任务超过时限（{}）；输入 /continue，或调高 --timeout / max_turn_minutes",
            crate::app::diagnostics::duration(
                timeout.unwrap_or_default().as_millis() as u64
            )
        )),
    };
    cancel.cancel();
    match tokio::time::timeout(Duration::from_secs(10), &mut future).await {
        Ok(Err(Error::Cancelled)) | Ok(Ok(_)) => Err(reason),
        Ok(Err(err)) => Err(err),
        Err(_) => Err(Error::Limit(
            "停止任务后的清理超过 10 秒；状态已保存，用 /status 查看待处理调用，/continue 继续"
                .into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_only_commands() {
        for line in [
            "/",
            "/status",
            "/status cost 7d",
            "/cost 30d",
            "/status agents",
            "/status agents show x",
            "/help mode",
            "/diff --stat",
            "/model",
            "/mode",
        ] {
            assert!(view_only(line), "{line}");
        }
        for line in [
            "/status agents merge x",
            "/status cost export a.csv",
            "/model x",
            "/mode auto",
            "/new",
            "/continue",
            "继续",
        ] {
            assert!(!view_only(line), "{line}");
        }
    }

    #[test]
    fn only_an_unattended_task_the_service_kept_failing_is_continued_and_at_most_twice() {
        use crate::safety::permission::Mode;
        let outage = Error::Provider("no response headers within the idle timeout".into());
        assert!(resumes_after(&outage, Mode::Auto, true, 0));
        assert!(resumes_after(&outage, Mode::Bypass, true, 1));
        // Twice in a row at most.
        assert!(!resumes_after(
            &outage,
            Mode::Auto,
            true,
            RESUMES_AFTER_OUTAGE
        ));
        // COVE_AUTO_CONTINUE=0.
        assert!(!resumes_after(&outage, Mode::Auto, false, 0));
        // Someone is expected at the terminal.
        assert!(!resumes_after(&outage, Mode::Default, true, 0));
        assert!(!resumes_after(&outage, Mode::Plan, true, 0));
        // A lasting error or a cancellation is not an outage.
        assert!(!resumes_after(
            &Error::Provider("HTTP 401 Unauthorized".into()),
            Mode::Auto,
            true,
            0
        ));
        assert!(!resumes_after(&Error::Cancelled, Mode::Auto, true, 0));
    }

    #[tokio::test]
    async fn only_a_set_deadline_stops_a_task() {
        // No deadline: the task's own result comes back, however long it took.
        let slow = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            Ok::<_, Error>(7)
        };
        assert_eq!(
            drive(Controls::Terminal, slow, CancellationToken::new(), None)
                .await
                .unwrap(),
            7
        );
        // A set deadline still stops it, and the task is cancelled.
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let stuck = async move {
            token.cancelled().await;
            Err::<(), _>(Error::Cancelled)
        };
        let error = drive(
            Controls::Acp,
            stuck,
            cancel.clone(),
            Some(Duration::from_millis(20)),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("任务超过时限"), "{error}");
        assert!(cancel.is_cancelled());
    }

    fn facts() -> WakeFacts {
        WakeFacts {
            results_waiting: true,
            enabled: true,
            input_idle: true,
            approvals_waiting: false,
            after_stopped_task: false,
            automatic_runs: 0,
        }
    }

    #[test]
    fn background_results_start_a_task_only_when_nobody_is_busy_on_the_input() {
        assert_eq!(Wake::decide(facts()), Wake::Run);
        let without_results = WakeFacts {
            results_waiting: false,
            ..facts()
        };
        assert_eq!(Wake::decide(without_results), Wake::Nothing);
        // Each of these keeps the results for the user's next line instead.
        let typing = WakeFacts {
            input_idle: false,
            ..facts()
        };
        let turned_off = WakeFacts {
            enabled: false,
            ..facts()
        };
        let approval = WakeFacts {
            approvals_waiting: true,
            ..facts()
        };
        let too_many = WakeFacts {
            automatic_runs: AUTOMATIC_RUNS,
            ..facts()
        };
        // The user just stopped the task whose commands left these results.
        let stopped = WakeFacts {
            after_stopped_task: true,
            ..facts()
        };
        for kept in [typing, turned_off, approval, too_many, stopped] {
            assert_eq!(Wake::decide(kept), Wake::Hint);
        }
        let below_the_limit = WakeFacts {
            automatic_runs: AUTOMATIC_RUNS - 1,
            ..facts()
        };
        assert_eq!(Wake::decide(below_the_limit), Wake::Run);
    }
}
