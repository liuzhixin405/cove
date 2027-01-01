//! Sub-agent activity and lifecycle (`/status agents [verb id]`), plus the glue the REPL
//! calls between tasks: background notices, queued approvals and background spend.

use std::sync::Arc;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{
    agents::background::MAIN,
    agents::lifecycle::Kind,
    agents::subagent::{
        AgentHub, HubParts, ModelCatalog, SerialAuthorizer, SubAgentRun, SubAgentSettings,
        ToolScope, TypeRegistry,
    },
    app::ui::print_text,
    app::{Application, fresh, validate_identity},
    config::Settings,
    domain::{Error, Progress, Provider, Result, UserInput},
    engine::agent::Ledger,
    model::routing::{ModelPolicy, ModelRouter},
    safety::permission::Authorizer,
    session::workspace::Workspace,
    session::{SessionPersistence, State, Store},
    tools::extension_tools::ExtensionTools,
    tools::web::Web,
    tools::{LocalTools, ToolExecutor},
};

pub(crate) fn help_text() -> &'static str {
    crate::tr!("commands.agents_help")
}

/// The router's models for sub-agents: live main and fast model, prices by model, and
/// each model's own window (learned from overflow errors, else the built-in table).
struct RouterModels {
    router: Arc<ModelRouter>,
    cache: std::path::PathBuf,
    provider: String,
    base_url: String,
    learned: serde_json::Value,
}

impl RouterModels {
    /// The window of `model` as `Settings` finds the main model's: what the loopback
    /// server reported for the models it serves, capped by a window learned from an
    /// overflow error, unless `model_context_windows` names the model; otherwise the
    /// learned window (cache file, then `model_context_windows`), else the table.
    fn window(&self, model: &str) -> usize {
        let valid = |window: &u64| (8192..=10_000_000).contains(window);
        let explicit = self
            .learned
            .get(model.to_ascii_lowercase())
            .and_then(serde_json::Value::as_u64)
            .filter(valid);
        let learned = crate::persist::read_json::<serde_json::Value>(&self.cache)
            .ok()
            .and_then(|cache| {
                cache
                    .get(crate::config::model_context_cache_key(
                        &self.provider,
                        &self.base_url,
                        model,
                    ))?
                    .as_u64()
            })
            .filter(valid)
            .map(|window| window as usize);
        match self.router.served_window() {
            // A `model_context_windows` entry pins the window, as for the main model.
            Some(served) if explicit.is_none() => {
                crate::config::served_window_capped(served, learned)
            }
            _ => learned
                .or(explicit.map(|window| window as usize))
                .unwrap_or_else(|| crate::model::models::context_window(model)),
        }
    }

    fn budget_of(&self, model: &str) -> (usize, u32) {
        let window = self.window(model);
        let output = crate::model::models::max_output_tokens(model, window);
        (
            crate::model::models::context_budget(window, output).min(10_000_000),
            output,
        )
    }
}

impl ModelCatalog for RouterModels {
    fn main_model(&self) -> String {
        self.router.main_model()
    }

    fn fast_model(&self) -> Option<String> {
        let main = self.router.main_model();
        self.router.fast_model().filter(|fast| *fast != main)
    }

    fn task_model(&self) -> String {
        self.router.current_model()
    }

    fn prices(&self, model: &str) -> Option<crate::model::models::Prices> {
        ModelPolicy::prices(&*self.router, model)
    }

    fn budget(&self, model: &str) -> (usize, u32) {
        self.budget_of(model)
    }
}

/// The sub-agents' view of `router`.
pub(crate) fn catalog(settings: &Settings, router: Arc<ModelRouter>) -> Arc<dyn ModelCatalog> {
    Arc::new(RouterModels {
        router,
        cache: settings
            .data_dir
            .join(crate::config::MODEL_CONTEXT_WINDOWS_CACHE),
        provider: settings.provider.clone(),
        base_url: settings.base_url.clone(),
        learned: settings
            .file
            .get("model_context_windows")
            .cloned()
            .unwrap_or_default(),
    })
}

pub(crate) fn run_settings(settings: &Settings, catalog: Arc<dyn ModelCatalog>) -> SubAgentRun {
    SubAgentRun {
        max_turns: settings.subagent_max_turns,
        stall_rounds: settings.stall_rounds,
        compact_ahead: settings.compact_ahead(),
        max_output_tokens: settings.max_output_tokens,
        prices: settings.prices,
        context_tokens: settings.context_tokens,
        model: settings.model.clone(),
        protocol: format!("{:?}", settings.protocol),
        catalog,
        explore_fast: settings.explore_fast,
    }
}

/// Builds the sub-agent hub; tool factories re-root the file and shell tools per scope.
#[allow(clippy::too_many_arguments)]
pub(crate) fn hub(
    settings: &Settings,
    catalog: Arc<dyn ModelCatalog>,
    provider: Arc<dyn Provider>,
    bookkeeping_provider: Arc<dyn Provider>,
    tools: Arc<ExtensionTools>,
    authorizer: Arc<dyn Authorizer>,
    input: Option<Arc<dyn UserInput>>,
    ledger: Arc<Ledger>,
    progress: Arc<Progress>,
    workspace: Arc<Workspace>,
    store: Store,
    project_context: String,
    mode: crate::safety::permission::ModeSource,
) -> Result<Arc<AgentHub>> {
    let file = &settings.file;
    let types = TypeRegistry::from_config(file)?;
    let experimental = match file.get("experimental_tools") {
        None => false,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| Error::Session(crate::tr!("commands.agents_experimental").into()))?,
    };
    let max_background = match file.get("max_background_agents") {
        None => 4,
        Some(value) => value
            .as_u64()
            .filter(|count| (1..=16).contains(count))
            .ok_or_else(|| Error::Session(crate::tr!("commands.agents_max_background").into()))?
            as usize,
    };
    let regression_command = match file.get("regression_command") {
        None => None,
        Some(value) => Some(
            value
                .as_str()
                .filter(|command| command.contains("{filter}") && command.len() < 4096)
                .ok_or_else(|| Error::Session(crate::tr!("commands.agents_regression").into()))?
                .to_owned(),
        ),
    };
    let overlay_check = match file.get("overlay_check") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_str().map(str::trim) {
            Some("") => None,
            Some(command) if command.len() < 4096 => Some(command.to_owned()),
            _ => {
                return Err(Error::Session(crate::tr!("commands.agents_overlay").into()));
            }
        },
    };
    let mergiraf = match file.get("mergiraf_path") {
        None | Some(Value::Null) => which::which("mergiraf").ok(),
        Some(value) => {
            let path = value
                .as_str()
                .map(std::path::PathBuf::from)
                .filter(|path| path.is_absolute())
                .ok_or_else(|| Error::Session(crate::tr!("commands.agents_mergiraf").into()))?;
            Some(path)
        }
    };
    let web_search = settings.web_search.clone();
    let factory_tools = tools.clone();
    let job_dir = store.root().join("tool-outputs").join("shell");
    let factory = Arc::new(move |scope: ToolScope| -> Result<Arc<dyn ToolExecutor>> {
        let local_authorizer: Arc<dyn Authorizer> = if scope.readonly {
            Arc::new(crate::safety::permission::ReadonlyAuthorizer {
                parent: scope.authorizer.clone(),
            })
        } else {
            scope.authorizer.clone()
        };
        let mut local = LocalTools::new(scope.root.clone(), local_authorizer)?
            .with_progress(scope.progress)
            .with_job_dir(job_dir.clone());
        if let Some(workspace) = scope.workspace {
            local = local.with_workspace(workspace);
        }
        if let Some(stack) = scope.overlay {
            local = local.with_overlay(stack)?;
        }
        Ok(Arc::new(ExtensionTools {
            local: Arc::new(local),
            skills: factory_tools.skills.clone(),
            memory: factory_tools.memory.clone(),
            mcp: factory_tools.mcp.clone(),
            web: Arc::new(Web::new(web_search.clone(), scope.authorizer.clone())),
            authorizer: scope.authorizer,
        }))
    });
    AgentHub::new(HubParts {
        provider,
        bookkeeping_provider,
        factory,
        types,
        settings: SubAgentSettings {
            run: std::sync::Mutex::new(Arc::new(run_settings(settings, catalog))),
            project_context: Some(project_context),
            max_background,
            experimental,
            regression_command,
            overlay_check,
            mergiraf,
        },
        ledger,
        progress,
        root: settings.cwd.canonicalize()?,
        workspace,
        store,
        authorizer: Arc::new(SerialAuthorizer {
            inner: authorizer,
            lock: tokio::sync::Mutex::new(()),
        }),
        permission: mode,
        interactive: input.is_some(),
        input,
    })
}

/// Background spend recorded since the last tool round goes into the session.
pub(crate) fn absorb(app: &mut Application) -> Result<()> {
    if let Some(spent) = app.agents.ledger.take_background() {
        app.session.accounting.add_spend(&spent);
        app.store.save(&app.session)?;
    }
    Ok(())
}

pub(crate) fn before_task(app: &mut Application) -> Result<()> {
    absorb(app)?;
    app.agents.plan.seed(&app.session.messages);
    Ok(())
}

fn print_notices(hub: &AgentHub) {
    for notice in hub.notices_for_user() {
        let _ = print_text(&format!("\n{notice}\n"), true);
    }
}

/// While the REPL waits for a line: show notices, and point at waiting approvals.
pub(crate) fn print_idle(hub: &AgentHub) {
    print_notices(hub);
    let approvals = hub.approvals.descriptions();
    if !approvals.is_empty() {
        let _ = print_text(
            &crate::trf!("commands.agents_waiting", approvals.join("; ")),
            true,
        );
    }
}

/// Between tasks: absorb background spend, show notices, ask queued approvals.
pub(crate) async fn between_tasks(app: &mut Application) -> Result<()> {
    absorb(app)?;
    print_notices(&app.agents);
    for mut approval in app.agents.approvals.take_all() {
        // Refused meanwhile, while earlier ones were asked (nobody took it up in time
        // in an unattended session), or its agent ended.
        if approval.abandoned() {
            continue;
        }
        let Some(input) = &app.input else {
            approval.answer(false);
            continue;
        };
        let asking = CancellationToken::new();
        let mut prompt = crate::domain::Prompt::approval(
            crate::trf!(
                "commands.agents_approve",
                approval.agent,
                approval.description
            ),
            vec!['y'],
            Vec::new(),
        );
        // The agent has been waiting since it queued the request, not since now.
        prompt.countdown = Some(approval.countdown.clone());
        let answer = input.ask_or_fallback(
            prompt,
            crate::tr!("commands.agents_denied").into(),
            asking.clone(),
        );
        tokio::pin!(answer);
        let answer = tokio::select! {
            answer = &mut answer => answer,
            // The agent stopped waiting first: the question is withdrawn rather than
            // taking an answer nobody would receive.
            () = approval.given_up() => {
                asking.cancel();
                let _ = answer.await;
                continue;
            }
        };
        let approved = answer.is_ok_and(|answer| {
            answer.is_some_and(|answer| crate::safety::permission::approves(&answer))
        });
        approval.answer(approved);
    }
    Ok(())
}

/// One-shot runs wait for their background agents; the REPL interrupts them (resumable).
pub(crate) async fn shutdown(app: &mut Application) {
    let hub = app.agents.clone();
    if hub.running_count() > 0 {
        if app.settings.one_shot {
            let _ = print_text(
                &crate::trf!(
                    "commands.agents_wait",
                    hub.running_count(),
                    app.settings
                        .timeout
                        .map(|limit| crate::trf!("commands.agents_deadline", limit.as_secs()))
                        .unwrap_or_default()
                ),
                true,
            );
            hub.wait_all(app.settings.timeout, |notice| {
                let _ = print_text(&format!("\n{notice}\n"), true);
            })
            .await;
        } else {
            hub.stop_all().await;
            let _ = print_text(crate::tr!("commands.agents_interrupted"), true);
        }
    }
    print_notices(&hub);
    let _ = absorb(app);
}

fn main_line(app: &Application) -> String {
    let state = match &app.session.state {
        State::Running => crate::tr!("commands.agents_running"),
        State::Interrupted(_) => crate::tr!("commands.agents_paused"),
        State::Completed => crate::tr!("commands.agents_finished"),
        State::Idle => crate::tr!("commands.agents_idle"),
    };
    let pad = " ".repeat(11usize.saturating_sub(crate::text::width(state)));
    crate::trf!(
        "commands.agents_main",
        crate::text::head(&app.session.id, 8),
        app.session.pending.len(),
        app.session
            .accounting
            .cost
            .map_or(crate::tr!("commands.cost_unknown").into(), |cost| format!(
                "${cost:.4}"
            )),
        crate::text::short(&app.session.current_request, 60)
    )
}

fn is_main(app: &Application, id: &str) -> bool {
    id == MAIN || (id.len() >= 4 && app.session.id.starts_with(id))
}

async fn park_main(app: &mut Application) -> Result<String> {
    if app.session.messages.is_empty() {
        return Err(Error::Session(
            crate::tr!("commands.agents_nothing_to_park").into(),
        ));
    }
    let record = app.agents.park_main(&app.session)?;
    app.close_session().await?;
    app.store.save(&app.session)?;
    let session = fresh(&app.settings);
    let lease = app.store.acquire(&session.id)?;
    app.store.save(&session)?;
    app.workspace.activate(None)?;
    app.session = session;
    app.lease = lease;
    Ok(crate::trf!(
        "commands.agents_parked",
        record.short(),
        app.session.id,
        record.short()
    ))
}

/// Continues the foreground session, optionally with a message.
async fn run_main(app: &mut Application, message: Option<String>) -> Result<()> {
    match app.session.state {
        State::Interrupted(_) | State::Running => {
            if let Some(message) = message {
                app.agents.inbox.push(MAIN, message);
            }
            app.execute(None).await
        }
        State::Completed | State::Idle => match message {
            Some(message) => app.execute(Some(message)).await,
            None => {
                print_text(crate::tr!("commands.agents_already_done"), false)?;
                Ok(())
            }
        },
    }
}

async fn wake_main(app: &mut Application, id: &str, message: Option<String>) -> Result<()> {
    let record = app.agents.find_record(id)?;
    if record.session_id != app.session.id {
        if !app.session.pending.is_empty()
            || matches!(app.session.state, State::Interrupted(_) | State::Running)
        {
            return Err(Error::Session(
                crate::tr!("commands.agents_unfinished").into(),
            ));
        }
        let lease = app.store.acquire(&record.session_id)?;
        let session = app.store.load(&record.session_id)?;
        validate_identity(&session, &app.settings)?;
        app.close_session().await?;
        app.store.save(&app.session)?;
        app.workspace
            .activate(session.current_checkpoint.as_deref())?;
        app.session = session;
        app.lease = lease;
    }
    app.agents.wake_main(&record.id)?;
    print_text(
        &crate::trf!("commands.agents_resumed", app.session.id),
        false,
    )?;
    run_main(app, message).await
}

pub(crate) async fn handle(
    app: &mut Application,
    line: &str,
    args: &[&str],
) -> Result<Option<bool>> {
    if args.get(..2) != Some(&["/status", "agents"][..]) {
        return Ok(None);
    }
    let hub = app.agents.clone();
    let cancel = CancellationToken::new();
    // Free text after "<verb> <id> [confirm]", with its original spacing.
    let rest = |skip: usize| -> Option<String> {
        let mut text = line.trim_start();
        for _ in 0..skip {
            text = text
                .trim_start()
                .split_once(char::is_whitespace)
                .map_or("", |(_, rest)| rest);
        }
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_owned())
    };
    let output = match &args[2..] {
        [] => hub.status_text(Some(main_line(app))).await,
        [verb, id, ..] => {
            let main = is_main(app, id);
            match (*verb, main) {
                ("show", true) => {
                    return Err(Error::Session(
                        crate::tr!("commands.agents_no_report").into(),
                    ));
                }
                ("show", false) => hub.report_text(id)?,
                ("stop", true) => crate::tr!("commands.agents_stop_main").into(),
                ("park", true) => park_main(app).await?,
                ("resume" | "send", true) => {
                    run_main(app, rest(4)).await?;
                    return Ok(Some(false));
                }
                ("merge" | "discard", true) => {
                    return Err(Error::Session(
                        crate::tr!("commands.agents_main_changes").into(),
                    ));
                }
                ("stop", false) => hub.stop_agent(id, false).await?,
                ("park", false) => hub.park_agent(id, &cancel).await?,
                ("resume", false) => {
                    let confirm = args.get(4) == Some(&"confirm");
                    let message = rest(if confirm { 5 } else { 4 });
                    if hub.find_record(id)?.kind == Kind::Main {
                        wake_main(app, id, message).await?;
                        return Ok(Some(false));
                    }
                    hub.resume_agent(id, message, confirm).await?
                }
                ("send", false) => {
                    let Some(message) = rest(4) else {
                        return Err(Error::Session(
                            crate::tr!("commands.agents_send_usage").into(),
                        ));
                    };
                    if hub.find_record(id)?.kind == Kind::Main {
                        wake_main(app, id, Some(message)).await?;
                        return Ok(Some(false));
                    }
                    hub.send_agent(id, message).await?
                }
                ("merge", false) => hub.merge_agent(id, &cancel).await?,
                ("discard", false) => hub.discard_agent(id, &cancel).await?,
                _ => {
                    return Err(Error::Session(crate::trf!(
                        "commands.agents_unknown_action",
                        help_text()
                    )));
                }
            }
        }
        _ => {
            return Err(Error::Session(crate::trf!(
                "commands.agents_usage",
                help_text()
            )));
        }
    };
    print_text(&format!("{}\n", output.trim_end()), false)?;

    Ok(Some(false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sub_agent_model_gets_its_own_window() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(
            crate::model::provider::HttpProvider::new(
                crate::config::Protocol::Openai,
                "http://127.0.0.1:9/v1",
                "claude-opus-5-5".into(),
                "test-only-not-a-real-key",
            )
            .unwrap(),
        );
        let router = Arc::new(ModelRouter::new(
            provider,
            Some("claude-haiku-4-5".into()),
            None,
        ));
        let cache = dir.path().join("windows.json");
        let models = RouterModels {
            router,
            cache: cache.clone(),
            provider: "openai".into(),
            base_url: "http://127.0.0.1:9/v1".into(),
            learned: serde_json::json!({"learned-model": 50_000}),
        };
        assert_eq!(models.fast_model().as_deref(), Some("claude-haiku-4-5"));
        // The fast model's window is Haiku's 200K, not the main model's 1M.
        let (haiku, _) = models.budget("claude-haiku-4-5");
        let (opus, _) = models.budget("claude-opus-5-5");
        assert!(haiku <= 200_000 * 85 / 100, "{haiku}");
        assert!(opus > 500_000, "{opus}");
        assert_eq!(models.window("learned-model"), 50_000);
        let key = crate::config::model_context_cache_key(
            "openai",
            "http://127.0.0.1:9/v1",
            "claude-haiku-4-5",
        );
        std::fs::write(
            &cache,
            serde_json::json!({ key.clone(): 120_000 }).to_string(),
        )
        .unwrap();
        assert_eq!(models.window("claude-haiku-4-5"), 120_000);

        // A local server's own report covers every model it serves, and a provider
        // switch forgets it until it is probed again.
        models.router.set_served_window(Some(65_536));
        assert_eq!(models.window("claude-haiku-4-5"), 65_536);
        // A `model_context_windows` entry still pins its model, as for the main one.
        assert_eq!(models.window("learned-model"), 50_000);
        // An overflow showed the real window is smaller than the report: it caps it.
        std::fs::write(
            &cache,
            serde_json::json!({ key.clone(): 32_768 }).to_string(),
        )
        .unwrap();
        assert_eq!(models.window("claude-haiku-4-5"), 32_768);
        std::fs::write(&cache, serde_json::json!({ key: 120_000 }).to_string()).unwrap();
        models.router.replace(provider_for_replace(), None, None);
        assert_eq!(models.window("claude-haiku-4-5"), 120_000);
    }

    fn provider_for_replace() -> Arc<crate::model::provider::HttpProvider> {
        Arc::new(
            crate::model::provider::HttpProvider::new(
                crate::config::Protocol::Openai,
                "http://127.0.0.1:9/v1",
                "claude-opus-5-5".into(),
                "test-only-not-a-real-key",
            )
            .unwrap(),
        )
    }
}
