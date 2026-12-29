mod mcp;
mod permission;
mod rpc;
mod updates;

use std::{collections::HashMap, path::PathBuf, sync::Arc};

use serde_json::{Value, json};
use tokio::{
    sync::{Mutex, Semaphore, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use crate::{
    app::{Application, Frontend},
    config::{Cli, Settings},
    domain::{Block, Error, Event, Role},
    session::{Lease, Store},
};

struct Controller {
    cli: Cli,
    sessions: Mutex<HashMap<String, Arc<Mutex<Application>>>>,
    inputs: Mutex<HashMap<String, Arc<permission::AcpInput>>>,
    workspace_leases: Mutex<HashMap<String, Arc<Lease>>>,
    running: Mutex<HashMap<String, HashMap<String, CancellationToken>>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    task_slot: Arc<Semaphore>,
}

struct PromptTask {
    session_id: String,
    request_key: String,
    id: Value,
    prompt: String,
    app: Arc<Mutex<Application>>,
    input: Arc<permission::AcpInput>,
    outgoing: rpc::Outgoing,
    client: rpc::Client,
    cancel: CancellationToken,
}

impl Controller {
    fn new(cli: Cli) -> Self {
        Self {
            cli,
            sessions: Mutex::new(HashMap::new()),
            inputs: Mutex::new(HashMap::new()),
            workspace_leases: Mutex::new(HashMap::new()),
            running: Mutex::new(HashMap::new()),
            tasks: Mutex::new(Vec::new()),
            task_slot: Arc::new(Semaphore::new(1)),
        }
    }

    async fn create_session(
        &self,
        params: &Value,
        client: rpc::Client,
        resume: Option<&str>,
    ) -> anyhow::Result<(String, Arc<Mutex<Application>>)> {
        let cwd_text = params
            .get("cwd")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("cwd must be an absolute path"))?;
        let cwd = PathBuf::from(cwd_text);
        anyhow::ensure!(cwd.is_absolute(), "cwd must be an absolute path");
        let cwd = cwd
            .canonicalize()
            .map_err(|error| anyhow::anyhow!("invalid cwd: {error}"))?;
        anyhow::ensure!(cwd.is_dir(), "cwd must be a directory");

        let mut cli = self.cli.clone();
        cli.cwd = cwd.clone();
        cli.print = None;
        cli.prompt = None;
        cli.continue_task = false;
        cli.resume = resume.map(str::to_owned);
        cli.acp = true;
        let mut settings = Settings::load(cli)?;
        settings.interactive = false;
        settings.probe_local_window = false;

        let store = Store::open(&settings.data_dir)?;
        let workspace_key = crate::paths::key(&cwd);
        let workspace_lease = {
            let mut leases = self.workspace_leases.lock().await;
            match leases.get(&workspace_key) {
                Some(lease) => lease.clone(),
                None => {
                    let lease = Arc::new(store.acquire_workspace(&cwd)?);
                    leases.insert(workspace_key, lease.clone());
                    lease
                }
            }
        };
        let servers = mcp::servers(params.get("mcpServers"))?;
        let input = permission::AcpInput::new(client);
        let app = crate::app::assemble(
            settings,
            Frontend {
                input: Some(input.clone()),
                workspace_lease: Some(workspace_lease),
                mcp_servers: servers,
            },
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("ACP cannot use --dump-system-prompt"))?;
        let session_id = app.session.id.clone();
        input.set_session_id(session_id.clone());
        let app = Arc::new(Mutex::new(app));
        self.sessions
            .lock()
            .await
            .insert(session_id.clone(), app.clone());
        self.inputs.lock().await.insert(session_id.clone(), input);
        Ok((session_id, app))
    }

    async fn handle(
        self: &Arc<Self>,
        message: Value,
        outgoing: rpc::Outgoing,
        client: rpc::Client,
        initialized: &mut bool,
    ) -> anyhow::Result<()> {
        let Some(object) = message.as_object() else {
            return rpc::error(&outgoing, Value::Null, -32600, "Invalid Request");
        };
        let Some(method) = object.get("method").and_then(Value::as_str) else {
            if let Some(id) = object.get("id").cloned() {
                return rpc::error(&outgoing, id, -32600, "Invalid Request");
            }
            return Ok(());
        };
        let id = object.get("id").cloned();
        let params = object.get("params").cloned().unwrap_or_else(|| json!({}));
        if method == "initialize" {
            let Some(id) = id else {
                return Ok(());
            };
            if *initialized {
                return rpc::error(&outgoing, id, -32600, "initialize already received");
            }
            if params.get("protocolVersion").and_then(Value::as_u64) != Some(1) {
                return rpc::error(&outgoing, id, -32602, "unsupported protocolVersion");
            }
            *initialized = true;
            return rpc::reply(
                &outgoing,
                id,
                json!({
                    "protocolVersion":1,
                    "agentInfo":{"name":"cove","version":env!("CARGO_PKG_VERSION")},
                    "agentCapabilities":{
                        "loadSession":true,
                        "promptCapabilities":{"embeddedContext":true}
                    },
                    "authMethods":[]
                }),
            );
        }
        if method == "notifications/initialized" {
            return Ok(());
        }
        if !*initialized {
            return if let Some(id) = id {
                rpc::error(
                    &outgoing,
                    id,
                    -32600,
                    "initialize must be the first request",
                )
            } else {
                Ok(())
            };
        }

        match method {
            "session/new" | "session/load" => {
                let Some(id) = id else {
                    return Ok(());
                };
                let resume = if method == "session/load" {
                    Some(
                        params
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .ok_or_else(|| anyhow::anyhow!("sessionId is required"))?,
                    )
                } else {
                    None
                };
                let resume = resume.map(str::to_owned);
                // Assembly and replay take a while; stdin keeps being read meanwhile, so
                // other sessions can still cancel or answer approvals.
                let this = self.clone();
                let task = tokio::spawn(async move {
                    let created = this
                        .create_session(&params, client.clone(), resume.as_deref())
                        .await;
                    let _ = match created {
                        Ok((session_id, app)) => {
                            let replayed = if resume.is_some() {
                                replay(&app, &session_id, &outgoing).await
                            } else {
                                Ok(())
                            };
                            match replayed {
                                Ok(()) => {
                                    rpc::reply(&outgoing, id, json!({"sessionId":session_id}))
                                }
                                Err(error) => rpc::error(&outgoing, id, -32603, error.to_string()),
                            }
                        }
                        Err(error) => {
                            let code = if resume
                                .as_deref()
                                .is_some_and(|resume| missing_session(&this.cli, resume))
                            {
                                -32002
                            } else {
                                -32602
                            };
                            rpc::error(&outgoing, id, code, error.to_string())
                        }
                    };
                });
                self.tasks.lock().await.push(task);
                Ok(())
            }
            "session/prompt" => {
                let Some(id) = id else {
                    return Ok(());
                };
                let session_id = required_string(&params, "sessionId")?.to_owned();
                let prompt = prompt_text(&params)?;
                let Some(app) = self.sessions.lock().await.get(&session_id).cloned() else {
                    return rpc::error(&outgoing, id, -32002, "unknown session");
                };
                let Some(input) = self.inputs.lock().await.get(&session_id).cloned() else {
                    return rpc::error(&outgoing, id, -32603, "session input is unavailable");
                };
                let cancel = CancellationToken::new();
                let request_key = id
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| id.to_string());
                {
                    let mut running = self.running.lock().await;
                    running
                        .entry(session_id.clone())
                        .or_default()
                        .insert(request_key.clone(), cancel.clone());
                }
                let this = self.clone();
                let outgoing = outgoing.clone();
                let client = client.clone();
                let task = tokio::spawn(async move {
                    this.prompt_task(PromptTask {
                        session_id,
                        request_key,
                        id,
                        prompt,
                        app,
                        input,
                        outgoing,
                        client,
                        cancel,
                    })
                    .await;
                });
                self.tasks.lock().await.push(task);
                Ok(())
            }
            "session/cancel" => {
                let session_id = required_string(&params, "sessionId")?;
                if let Some(cancels) = self.running.lock().await.get(session_id) {
                    for cancel in cancels.values() {
                        cancel.cancel();
                    }
                }
                if let Some(id) = id {
                    rpc::reply(&outgoing, id, Value::Null)?;
                }
                Ok(())
            }
            "session/update" => {
                if let Some(id) = id {
                    rpc::reply(&outgoing, id, Value::Null)?;
                }
                Ok(())
            }
            _ => {
                if let Some(id) = id {
                    rpc::error(&outgoing, id, -32601, format!("Method not found: {method}"))
                } else {
                    Ok(())
                }
            }
        }
    }

    async fn prompt_task(self: Arc<Self>, task: PromptTask) {
        let PromptTask {
            session_id,
            request_key,
            id,
            prompt,
            app,
            input,
            outgoing,
            client,
            cancel,
        } = task;
        // Kept apart from `client`, which the event forwarding takes: whether the editor
        // went away decides how a cancelled prompt ends.
        let editor = client.clone();
        let permit = match self.task_slot.clone().try_acquire_owned() {
            Ok(permit) => Some(permit),
            Err(_) => {
                let _ = client.notify(
                    "session/update",
                    json!({"sessionId":session_id,"update":{
                        "sessionUpdate":"agent_message_chunk",
                        "content":{"type":"text","text":"另一个会话的任务正在执行，本任务排队等待…\n"}
                    }}),
                );
                tokio::select! {
                    permit = self.task_slot.clone().acquire_owned() => permit.ok(),
                    () = cancel.cancelled() => None,
                }
            }
        };
        let result = if permit.is_none() || cancel.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            let (events, mut receiver) = mpsc::channel::<Event>(64);
            // Read settings before spawning: the forwarder must never wait on the app
            // lock, which `execute_acp` holds while it blocks on a full channel.
            let (cwd, show_reasoning) = {
                let app = app.lock().await;
                (app.settings.cwd.clone(), app.settings.show_reasoning)
            };
            let session_for_events = session_id.clone();
            let updates_task = tokio::spawn(async move {
                let mut tools = HashMap::new();
                // The engine records active calls for approvals itself; this only
                // forwards. A closed writer ends forwarding; the sender is drained so the
                // engine never blocks on a full channel.
                let mut writer_open = true;
                while let Some(event) = receiver.recv().await {
                    if !writer_open {
                        continue;
                    }
                    for update in
                        updates::event(&session_for_events, event, show_reasoning, &mut tools, &cwd)
                    {
                        if client.notify("session/update", update).is_err() {
                            writer_open = false;
                            break;
                        }
                    }
                }
            });
            let result = app
                .lock()
                .await
                .execute_acp(prompt, events, cancel.clone())
                .await;
            input.clear_tools();
            let _ = updates_task.await;
            result
        };
        {
            let mut running = self.running.lock().await;
            if let Some(cancels) = running.get_mut(&session_id) {
                cancels.remove(&request_key);
                if cancels.is_empty() {
                    running.remove(&session_id);
                }
            }
        }
        drop(permit);
        let response = match result {
            Ok(()) => json!({"stopReason":"end_turn"}),
            // The editor going away cancels the prompt too: an approval it was waiting
            // on may fail before `shutdown` cancels the prompt's own token.
            Err(Error::Cancelled) if cancel.is_cancelled() || editor.is_closed() => {
                json!({"stopReason":"cancelled"})
            }
            Err(Error::Stopped(stopped)) => match stopped.stop {
                crate::engine::agent::Stop::Limit(_) => {
                    json!({"stopReason":"max_turn_requests"})
                }
                crate::engine::agent::Stop::Stalled(_) => {
                    json!({"stopReason":"end_turn"})
                }
            },
            Err(Error::Provider(message))
                if crate::model::provider::refused(&Error::Provider(message.clone())) =>
            {
                json!({"stopReason":"refusal"})
            }
            Err(_error) if cancel.is_cancelled() => json!({"stopReason":"cancelled"}),
            Err(error) => {
                let _ = rpc::error(&outgoing, id, -32603, error.to_string());
                return;
            }
        };
        let _ = rpc::reply(&outgoing, id, response);
    }

    async fn shutdown(&self) {
        for cancels in self.running.lock().await.values() {
            for cancel in cancels.values() {
                cancel.cancel();
            }
        }
        let tasks = std::mem::take(&mut *self.tasks.lock().await);
        for task in tasks {
            let _ = task.await;
        }
        let sessions = std::mem::take(&mut *self.sessions.lock().await);
        for (_, app) in sessions {
            let mut app = app.lock().await;
            let _ = crate::app::shutdown_acp(&mut app).await;
        }
    }
}

pub async fn run(settings: Settings) -> anyhow::Result<()> {
    anyhow::ensure!(
        !settings.dump_system_prompt,
        "--acp cannot be combined with --dump-system-prompt"
    );
    let controller = Arc::new(Controller::new(settings.cli.clone()));
    let mut initialized = false;
    let handler = {
        let controller = controller.clone();
        async move |message: Value, outgoing: rpc::Outgoing, client: rpc::Client| {
            let id = message.get("id").cloned();
            if let Err(error) = controller
                .handle(message, outgoing.clone(), client, &mut initialized)
                .await
                && let Some(id) = id
            {
                rpc::error(&outgoing, id, -32602, error.to_string())?;
            }
            Ok(())
        }
    };
    // The editor closed stdin: running prompts are cancelled and their sessions
    // wound down before the process ends.
    rpc::serve(handler, async || controller.shutdown().await).await
}

fn required_string<'a>(params: &'a Value, key: &str) -> anyhow::Result<&'a str> {
    params
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("{key} must be a string"))
}

fn prompt_text(params: &Value) -> anyhow::Result<String> {
    let content = params
        .get("prompt")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("prompt must be a content array"))?;
    let mut pieces = Vec::new();
    for item in content {
        match item.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    pieces.push(text.to_owned());
                }
            }
            Some("resource_link") => {
                let uri = required_string(item, "uri")?;
                pieces.push(format!("Resource link: {uri}"));
            }
            Some("resource") => {
                if let Some(text) = item.pointer("/resource/text").and_then(Value::as_str) {
                    let uri = item
                        .pointer("/resource/uri")
                        .and_then(Value::as_str)
                        .unwrap_or("embedded resource");
                    pieces.push(format!("Resource {uri}:\n{text}"));
                }
            }
            Some("image" | "audio" | "audio_chunk" | "embedded_context" | "diff") => {
                anyhow::bail!("unsupported ACP prompt content type");
            }
            Some(other) => anyhow::bail!("unsupported ACP prompt content type: {other}"),
            None => anyhow::bail!("prompt content item is missing type"),
        }
    }
    let prompt = pieces.join("\n");
    anyhow::ensure!(!prompt.trim().is_empty(), "prompt has no text content");
    Ok(prompt)
}

async fn replay(
    app: &Arc<Mutex<Application>>,
    session_id: &str,
    outgoing: &rpc::Outgoing,
) -> anyhow::Result<()> {
    let app = app.lock().await;
    let history = app.store.history_messages(&app.session);
    for message in &history {
        if message.role == Role::User {
            let is_input = matches!(
                crate::session::turns::mark(message),
                crate::session::turns::Mark::Start { .. }
            );
            for block in &message.blocks {
                let update = match block {
                    Block::Text(text) if is_input => Some(json!({
                        "sessionUpdate":"user_message_chunk",
                        "content":{"type":"text","text":crate::text::visible(text)}
                    })),
                    Block::ToolResult {
                        id,
                        content,
                        is_error,
                    } => Some(json!({
                        "sessionUpdate":"tool_call_update",
                        "toolCallId":id,
                        "status":if *is_error {"failed"} else {"completed"},
                        "content":[{"type":"content","content":{"type":"text","text":crate::text::visible(content)}}]
                    })),
                    _ => None,
                };
                if let Some(update) = update {
                    rpc::Client::new(outgoing.clone()).notify(
                        "session/update",
                        json!({"sessionId":session_id,"update":update}),
                    )?;
                }
            }
        } else {
            for block in &message.blocks {
                let update = match block {
                    Block::Text(text) => Some(json!({
                        "sessionUpdate":"agent_message_chunk",
                        "content":{"type":"text","text":crate::text::visible(text)}
                    })),
                    Block::Reasoning(text) if app.settings.show_reasoning => Some(json!({
                        "sessionUpdate":"agent_thought_chunk",
                        "content":{"type":"text","text":crate::text::visible(text)}
                    })),
                    Block::ToolUse {
                        id, name, input, ..
                    } => Some(json!({
                        "sessionUpdate":"tool_call",
                        "toolCallId":id,
                        "title":crate::text::visible(&crate::app::render::tool_title(name, input)),
                        "name":name,
                        "kind":updates::kind(name),
                        "status":"in_progress",
                        "rawInput":updates::visible_json(input)
                    })),
                    Block::ToolResult {
                        id,
                        content,
                        is_error,
                    } => Some(json!({
                        "sessionUpdate":"tool_call_update",
                        "toolCallId":id,
                        "status":if *is_error {"failed"} else {"completed"},
                        "content":[{"type":"content","content":{"type":"text","text":crate::text::visible(content)}}]
                    })),
                    _ => None,
                };
                if let Some(update) = update {
                    rpc::Client::new(outgoing.clone()).notify(
                        "session/update",
                        json!({"sessionId":session_id,"update":update}),
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn missing_session(cli: &Cli, id: &str) -> bool {
    crate::session::valid_id(id)
        && crate::config::data_dir(cli).ok().is_some_and(|data_dir| {
            !data_dir
                .join("sessions")
                .join(format!("{id}.json"))
                .is_file()
        })
}
