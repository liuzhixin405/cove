use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

mod http;
pub mod oauth;

use rmcp::{
    RoleClient, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, PaginatedRequestParams, ReadResourceRequestParams,
        ReadResourceResponse, Tool,
    },
    service::RunningService,
    transport::async_rw::AsyncRwTransport,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::{
    domain::{Error, Result},
    extensions::{McpTransport, Registry, ServerConfig, Sourced},
    process::ManagedChild,
    safety::permission::{Authorizer, Effect},
    session::workspace::Workspace,
    tools::ToolOutput,
};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum McpArgs {
    Servers,
    Tools {
        server: String,
        tool: Option<String>,
        #[serde(default)]
        offset: usize,
    },
    Call {
        server: String,
        tool: String,
        arguments: serde_json::Map<String, Value>,
    },
    Resources {
        server: String,
    },
    Read {
        server: String,
        uri: String,
    },
}

struct Connection {
    diagnostic: crate::diagnostics::Diagnostic,
    client: RunningService<RoleClient, ()>,
    process: Option<ManagedChild>,
}
impl Connection {
    async fn close(&mut self) -> Result<()> {
        let closed = self.client.close_with_timeout(Duration::from_secs(3)).await;
        let stderr = match &mut self.process {
            Some(process) => process.stop().await?,
            None => String::new(),
        };
        if let Err(err) = closed {
            return Err(Error::Tool(format!(
                "MCP shutdown failed: {err}; stderr: {stderr}"
            )));
        }
        if closed.is_ok_and(|result| result.is_none()) {
            return Err(Error::Tool(format!(
                "MCP shutdown timed out; stderr: {stderr}"
            )));
        }
        if !stderr.trim().is_empty() {
            (self.diagnostic)(&crate::trf!("storage.mcp_stderr"))?;
        }
        Ok(())
    }
}

struct Server {
    config: Sourced<ServerConfig>,
    connection: Mutex<Option<Connection>>,
    /// The one automatic reconnect after a lost connection was used.
    reconnected: AtomicBool,
}

pub struct Mcp {
    diagnostic: crate::diagnostics::Diagnostic,
    servers: BTreeMap<String, Server>,
    /// Sign-ins of HTTP servers that require OAuth.
    oauth: Arc<oauth::OAuth>,
    root: PathBuf,
    host: PathBuf,
    trusted: bool,
    registry: Arc<Registry>,
    authorizer: Arc<dyn Authorizer>,
    workspace: Arc<Workspace>,
}

/// URL without credentials or query, safe to show (queries often carry tokens).
fn shown_url(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(url) => {
            format!(
                "{}://{}{}",
                url.scheme(),
                url.host_str().unwrap_or_default(),
                url.port().map(|p| format!(":{p}")).unwrap_or_default()
            ) + url.path()
        }
        Err(_) => "<invalid url>".into(),
    }
}

fn tools_output(tools: &[Tool], name: Option<&str>, offset: usize) -> Result<ToolOutput> {
    use crate::extensions::TEXT_LIMIT;

    let body = if let Some(name) = name {
        let Some(tool) = tools.iter().find(|tool| tool.name == name) else {
            return Ok(ToolOutput {
                failed: true,
                content: "This tool is not in the current list of allowed MCP tools. List them again with action=tools.".into(),
                ..Default::default()
            });
        };
        serde_json::to_string(tool)?
    } else {
        let all = serde_json::to_string(tools)?;
        if all.len() <= TEXT_LIMIT {
            all
        } else {
            let names: Vec<_> = tools.iter().map(|tool| tool.name.as_ref()).collect();
            json!({"names": names}).to_string()
        }
    };
    // Even the names alone or a single schema can exceed the extension limit.
    // JSON is already escaped, so quoting a fragment at most doubles its length.
    let page = if body.len() <= TEXT_LIMIT && offset == 0 {
        body
    } else {
        let rest = body
            .get(offset..)
            .filter(|rest| !rest.is_empty())
            .ok_or_else(|| Error::Tool("Invalid MCP list offset. List the tools again.".into()))?;
        let fragment = crate::text::head(rest, (TEXT_LIMIT - 128) / 2);
        let mut page = json!({"json_fragment": fragment});
        if fragment.len() < rest.len() {
            page["next_offset"] = json!(offset + fragment.len());
        }
        page.to_string()
    };
    Ok(ToolOutput {
        content: crate::tools::external::wrap("mcp tools", &page),
        ..Default::default()
    })
}

impl Mcp {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        configs: Vec<Sourced<ServerConfig>>,
        root: &Path,
        host: PathBuf,
        trusted: bool,
        registry: Arc<Registry>,
        authorizer: Arc<dyn Authorizer>,
        workspace: Arc<Workspace>,
        oauth_dir: PathBuf,
    ) -> Self {
        Self {
            diagnostic: |_| Ok(()),
            oauth: Arc::new(oauth::OAuth::new(oauth_dir)),
            servers: configs
                .into_iter()
                .map(|config| {
                    (
                        config.id.clone(),
                        Server {
                            config,
                            connection: Mutex::new(None),
                            reconnected: AtomicBool::new(false),
                        },
                    )
                })
                .collect(),
            root: root.into(),
            host,
            trusted,
            registry,
            authorizer,
            workspace,
        }
    }

    pub fn with_diagnostic(mut self, diagnostic: crate::diagnostics::Diagnostic) -> Self {
        self.diagnostic = diagnostic;
        self
    }

    /// Signs in to the HTTP server `id` through the browser (`say` reports progress)
    /// and reconnects it with the new token.
    pub async fn login(&self, id: &str, say: &(dyn Fn(&str) + Sync)) -> Result<()> {
        let url = self.http_url(id)?;
        self.authorizer
            .authorize(
                Effect::Network(crate::trf!("storage.mcp_login", shown_url(&url))),
                CancellationToken::new(),
            )
            .await?;
        self.oauth.login(&url, say).await?;
        self.close(None, Some(id)).await
    }

    /// Forgets the sign-in of the HTTP server `id`; false when there was none.
    pub async fn logout(&self, id: &str) -> Result<bool> {
        let url = self.http_url(id)?;
        let removed = self.oauth.logout(&url)?;
        self.close(None, Some(id)).await?;
        Ok(removed)
    }

    fn http_url(&self, id: &str) -> Result<String> {
        let server = self
            .servers
            .get(id)
            .ok_or_else(|| Error::Tool(crate::trf!("storage.mcp_unknown")))?;
        if server.config.value.transport == McpTransport::Stdio {
            return Err(Error::Tool(crate::trf!("storage.mcp_local")));
        }
        Ok(server.config.value.url.clone().unwrap_or_default())
    }

    pub fn ids(&self) -> Vec<String> {
        self.servers.keys().cloned().collect()
    }

    pub async fn close(&self, plugin: Option<&str>, server: Option<&str>) -> Result<()> {
        let closings = self
            .servers
            .values()
            .filter(|entry| {
                plugin.is_none_or(|p| entry.config.plugin.as_deref() == Some(p))
                    && server.is_none_or(|id| entry.config.id == id)
            })
            .map(|entry| async {
                if let Some(mut connection) = entry.connection.lock().await.take() {
                    connection.close().await?;
                }
                Ok::<_, Error>(())
            });
        let errors = futures_util::future::join_all(closings)
            .await
            .into_iter()
            .filter_map(|result| result.err().map(|err| err.to_string()))
            .collect::<Vec<_>>();
        if !errors.is_empty() {
            return Err(Error::Tool(errors.join("; ")));
        }
        Ok(())
    }

    fn effect(config: &Sourced<ServerConfig>, what: &str) -> Effect {
        match config.value.transport {
            // A host process, not a shell line: rules and modes treat it as Process.
            McpTransport::Stdio => Effect::Process(format!(
                "{what} MCP {}: {} {:?}",
                config.id, config.value.command, config.value.args
            )),
            _ => Effect::Network(format!(
                "{what} MCP {}: {}",
                config.id,
                shown_url(config.value.url.as_deref().unwrap_or_default())
            )),
        }
    }

    async fn connect(
        &self,
        config: &Sourced<ServerConfig>,
        cancel: &CancellationToken,
    ) -> Result<Connection> {
        self.authorizer
            .authorize(Self::effect(config, "start"), cancel.clone())
            .await?;
        if config.value.transport != McpTransport::Stdio {
            let url = config.value.url.clone().unwrap_or_default();
            let auth = http::Auth {
                oauth: self.oauth.clone(),
                server: url.clone(),
                name: config.id.clone(),
            };
            let transport = http::HttpTransport::connect(
                config.value.transport,
                &url,
                Duration::from_secs(config.value.timeout_seconds),
                auth,
                self.diagnostic,
            )
            .await
            .map_err(|err| Error::Tool(format!("MCP connect {}: {err}", config.id)))?;
            // Initialization only: no tool was called, so nothing can have taken effect.
            let client = tokio::select! {
                _ = cancel.cancelled() => return Err(Error::Cancelled),
                client = ().serve(transport) => client
                    .map_err(|err| Error::Tool(format!("MCP initialize {}: {err}", config.id)))?,
            };
            return Ok(Connection {
                diagnostic: self.diagnostic,
                client,
                process: None,
            });
        }
        self.workspace.note_shell_if_active()?;
        let mut process = ManagedChild::spawn_with(
            &self.host,
            &self.root,
            &config.value.command,
            &config.value.args,
            &config.value.env,
            &config.value.env_values,
            cancel,
        )
        .await?;
        let read = process
            .stdout
            .take()
            .ok_or_else(|| Error::Tool("missing MCP stdout".into()))?;
        let write = process
            .stdin
            .take()
            .ok_or_else(|| Error::Tool("missing MCP stdin".into()))?;
        let transport = AsyncRwTransport::new_client(read, write).with_max_line_length(1024 * 1024);
        let client = match ().serve(transport).await {
            Ok(client) => client,
            // Initialization only: no tool was called. A server that was stopped
            // leaves nothing behind; one that could not be stopped may still be
            // running, which needs a look.
            Err(err) => {
                return Err(match process.stop().await {
                    Ok(stderr) => Error::Tool(format!(
                        "MCP initialize {}: {err}; stderr: {stderr}",
                        config.id
                    )),
                    Err(cleanup) => Error::Uncertain(format!(
                        "MCP initialize {}: {err}; cleanup: {cleanup}",
                        config.id
                    )),
                });
            }
        };
        Ok(Connection {
            diagnostic: self.diagnostic,
            client,
            process: Some(process),
        })
    }

    fn allowed(config: &ServerConfig, tool: &str) -> bool {
        config.all_tools || config.tools.iter().any(|name| name == tool)
    }

    /// All allowed tools of a live connection (paginated).
    async fn list_tools(
        &self,
        server: &Server,
        client: &RunningService<RoleClient, ()>,
    ) -> Result<Vec<Tool>> {
        let mut cursor = None;
        let mut tools = Vec::new();
        let mut cursors = std::collections::HashSet::new();
        for _ in 0..16 {
            let params = Some(PaginatedRequestParams::default().with_cursor(cursor));
            let page = client
                .list_tools(params)
                .await
                .map_err(|err| Error::Uncertain(format!("MCP discovery failed: {err}")))?;
            tools.extend(
                page.tools
                    .into_iter()
                    .filter(|tool| Self::allowed(&server.config.value, tool.name.as_ref())),
            );
            if tools.len() > 256 {
                return Err(Error::Tool("MCP discovery exceeds 256 entries".into()));
            }
            let Some(next) = page.next_cursor else {
                return Ok(tools);
            };
            if !cursors.insert(next.clone()) {
                return Err(Error::Tool("MCP returned a repeated cursor".into()));
            }
            cursor = Some(next);
        }
        Err(Error::Tool("MCP pagination exceeds 16 pages".into()))
    }

    fn checked(&self, id: &str, for_model: bool) -> Result<&Server> {
        let server = self.servers.get(id).ok_or_else(|| {
            let message = if for_model {
                "unknown MCP server"
            } else {
                crate::tr!("storage.server_unknown")
            };
            Error::Tool(message.into())
        })?;
        if !self
            .registry
            .active("mcp", id, server.config.plugin.as_deref())?
        {
            let message = if for_model {
                "MCP server is disabled"
            } else {
                crate::tr!("storage.server_disabled")
            };
            return Err(Error::Tool(message.into()));
        }
        // Not something the user can approve on the spot, so a plain tool failure: the
        // model reads it and tells the user, and the turn finishes.
        if !self.trusted && !server.config.value.trusted_client {
            return Err(Error::Tool(
                if for_model {
                    "This project is not trusted. MCP servers will not start. Run /config trust, then /restart (or start with --trust-extensions)."
                } else {
                    crate::tr!("storage.mcp_trust")
                }.into(),
            ));
        }
        Ok(server)
    }

    /// `/config mcp connect`: (re)connects and lists tools; resets the reconnect allowance.
    pub async fn connect_now(&self, id: &str, cancel: CancellationToken) -> Result<Vec<String>> {
        let server = self.checked(id, false)?;
        let mut guard = server.connection.lock().await;
        if let Some(mut old) = guard.take() {
            old.close().await?;
        }
        server.reconnected.store(false, Ordering::SeqCst);
        // A server that accepts the connection but never answers initialization must not
        // hang the explicit connect command; the tools/list timeout covers connect too.
        let connection = match tokio::select! {
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            connection = tokio::time::timeout(
                Duration::from_secs(server.config.value.timeout_seconds),
                self.connect(&server.config, &cancel),
            ) => connection,
        } {
            Ok(connection) => connection?,
            Err(_) => return Err(Error::Tool(crate::tr!("storage.mcp_timeout").into())),
        };
        let tools = tokio::time::timeout(
            Duration::from_secs(server.config.value.timeout_seconds),
            self.list_tools(server, &connection.client),
        )
        .await
        .map_err(|_| Error::Tool(crate::tr!("storage.mcp_tools_timeout").into()))??;
        *guard = Some(connection);
        Ok(tools.into_iter().map(|t| t.name.to_string()).collect())
    }

    pub async fn execute(&self, args: McpArgs, cancel: CancellationToken) -> Result<ToolOutput> {
        if let McpArgs::Servers = args {
            let mut entries = Vec::new();
            for server in self.servers.values() {
                let value = &server.config.value;
                let connected = server
                    .connection
                    .try_lock()
                    .map(|c| c.as_ref().is_some_and(|c| !c.client.is_closed()))
                    .unwrap_or(true);
                // Env values are secrets: only their names are ever shown.
                entries.push(json!({"server":server.config.id,"plugin":server.config.plugin,
                    "transport":value.transport,
                    "url":value.url.as_deref().map(shown_url),
                    "env":value.env.iter().cloned().chain(value.env_values.iter().map(|(k, _)| k.clone())).collect::<Vec<_>>(),
                    "connected":connected,
                    "signed_in":value.url.as_deref().map(|url| self.oauth.signed_in(url)),
                    "enabled":self.registry.active("mcp",&server.config.id,server.config.plugin.as_deref())?,
                    "tools_allowlist":if value.all_tools { json!("all") } else { json!(value.tools) }}));
            }
            return Ok(ToolOutput {
                content: crate::tools::json_output(json!(entries))?,
                failed: false,
                ..Default::default()
            });
        }
        let id = match &args {
            McpArgs::Tools { server, .. }
            | McpArgs::Call { server, .. }
            | McpArgs::Resources { server }
            | McpArgs::Read { server, .. } => server.clone(),
            McpArgs::Servers => unreachable!(),
        };
        let server = self.checked(&id, true)?;
        if let McpArgs::Call {
            tool, arguments, ..
        } = &args
        {
            if !Self::allowed(&server.config.value, tool) {
                return Err(Error::Tool(format!(
                    "MCP tool {tool} is not allowed (only tools declared by the server are available). The call did not run."
                )));
            }
            if serde_json::to_vec(arguments)?.len() > 64 * 1024 {
                return Err(Error::Tool("MCP arguments exceed 64 KiB".into()));
            }
        }
        if let McpArgs::Read { uri, .. } = &args
            && (uri.is_empty() || uri.len() > 8192)
        {
            return Err(Error::Tool("invalid resource URI".into()));
        }
        self.authorizer
            .authorize(
                Self::effect(
                    &server.config,
                    "operation on (server annotations do not confer read-only trust)",
                ),
                cancel.clone(),
            )
            .await?;
        if server.config.value.transport == McpTransport::Stdio {
            self.workspace.note_shell()?;
        }
        let mut guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            guard = server.connection.lock() => guard,
        };
        let mut refused = false;
        let operation = async {
            if guard.as_ref().is_some_and(|c| c.client.is_closed())
                && let Some(mut old) = guard.take()
            {
                let _ = old.close().await;
                // One automatic reconnect per lost connection; after that, the operator decides.
                if server.reconnected.swap(true, Ordering::SeqCst) {
                    return Err(Error::Tool(format!(
                        "MCP {id} connection lost again after an automatic reconnect; use /config mcp connect {id}"
                    )));
                }
            }
            if guard.is_none() {
                *guard = Some(self.connect(&server.config, &cancel).await?);
            }
            let connection = guard
                .as_ref()
                .ok_or_else(|| Error::Tool("MCP connection missing".into()))?;
            let client = &connection.client;
            match args {
                McpArgs::Call {
                    server: server_name,
                    tool,
                    arguments,
                } => {
                    let result = client
                        .call_tool_once(
                            CallToolRequestParams::new(tool.clone()).with_arguments(arguments),
                        )
                        .await
                        .map_err(|err| call_error(err, &mut refused))?;
                    let CallToolResponse::Complete(result) = result else {
                        return Err(Error::Uncertain(
                            "MCP returned a background task or requested input. This is not supported and will not be followed up automatically.".into(),
                        ));
                    };
                    let is_error = result.is_error.unwrap_or(false);
                    let formatted = format_call_result(serde_json::to_value(result)?, is_error)?;
                    Ok(ToolOutput {
                        failed: is_error,
                        content: crate::tools::external::wrap(
                            &format!("mcp {server_name}/{tool}"),
                            &formatted,
                        ),
                        meta: Some(crate::tools::ToolResultMeta::Mcp {
                            server: server_name,
                            tool,
                            is_error,
                        }),
                        ..Default::default()
                    })
                }
                McpArgs::Read { uri, .. } => {
                    let result = client
                        .read_resource_once(ReadResourceRequestParams::new(uri))
                        .await
                        .map_err(|err| {
                            Error::Uncertain(format!("MCP resource read failed: {err}"))
                        })?;
                    let ReadResourceResponse::Complete(result) = result else {
                        return Err(Error::Tool(
                            "MCP resource requires unsupported client input".into(),
                        ));
                    };
                    Ok(ToolOutput {
                        failed: false,
                        content: crate::tools::external::wrap(
                            "mcp resource",
                            &crate::tools::json_output(serde_json::to_value(result)?)?,
                        ),
                        ..Default::default()
                    })
                }
                McpArgs::Tools { tool, offset, .. } => {
                    let tools = self.list_tools(server, client).await?;
                    tools_output(&tools, tool.as_deref(), offset)
                }
                McpArgs::Resources { .. } => {
                    let mut cursor = None;
                    let mut entries = Vec::new();
                    let mut cursors = std::collections::HashSet::new();
                    for _ in 0..16 {
                        let params = Some(PaginatedRequestParams::default().with_cursor(cursor));
                        let page = client.list_resources(params).await.map_err(|err| {
                            Error::Uncertain(format!("MCP resources failed: {err}"))
                        })?;
                        entries.extend(
                            page.resources
                                .into_iter()
                                .map(serde_json::to_value)
                                .collect::<std::result::Result<Vec<_>, _>>()?,
                        );
                        if entries.len() > 256 {
                            return Err(Error::Tool("MCP discovery exceeds 256 entries".into()));
                        }
                        let Some(next) = page.next_cursor else {
                            return Ok(ToolOutput {
                                failed: false,
                                content: crate::tools::external::wrap(
                                    "mcp resources",
                                    &crate::tools::json_output(json!(entries))?,
                                ),
                                ..Default::default()
                            });
                        };
                        if !cursors.insert(next.clone()) {
                            return Err(Error::Tool("MCP returned a repeated cursor".into()));
                        }
                        cursor = Some(next);
                    }
                    Err(Error::Tool("MCP pagination exceeds 16 pages".into()))
                }
                McpArgs::Servers => unreachable!(),
            }
        };
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Error::Cancelled),
            result = tokio::time::timeout(Duration::from_secs(server.config.value.timeout_seconds), operation) =>
                result.map_err(|_| Error::Tool(TIMED_OUT.into())).and_then(|r| r),
        };
        // A call the server refused leaves the connection as healthy as it was; any
        // other failure may leave it mid-operation, so it is closed.
        if result.is_err()
            && !refused
            && let Some(mut connection) = guard.take()
        {
            connection.close().await.map_err(|cleanup| {
                Error::Uncertain(format!(
                    "MCP operation failed: {}; cleanup: {}",
                    result
                        .as_ref()
                        .err()
                        .map_or(String::new(), crate::tools::model_error),
                    crate::tools::model_error(&cleanup)
                ))
            })?;
        }
        result
    }
}

/// An MCP operation that did not answer in time. The model gets it as a failed call
/// and checks for itself, rather than the task stopping for a person to look.
const TIMED_OUT: &str = "MCP operation timed out. It may have run remotely. Use a read-only check to verify its effects before deciding whether to retry.";

/// How a failed `tools/call` is reported. A JSON-RPC error with "method not found"
/// or "invalid params" means the server could not route the call (an unknown tool,
/// bad arguments), so nothing ran and the model can correct it. Anything else, a
/// lost connection or an internal error, may have come after the tool started.
fn call_error(err: rmcp::ServiceError, refused: &mut bool) -> Error {
    match &err {
        rmcp::ServiceError::McpError(data)
            if data.code == rmcp::model::ErrorCode::METHOD_NOT_FOUND
                || data.code == rmcp::model::ErrorCode::INVALID_PARAMS =>
        {
            *refused = true;
            Error::Tool(format!(
                "The MCP server refused this call; nothing ran: {err}"
            ))
        }
        _ => Error::Uncertain(format!("MCP call failed (no automatic retry): {err}")),
    }
}

/// Formats an MCP `CallToolResult` without duplicating `structuredContent` and `content[0].text`
/// when both carry the same payload, and extracts plain error/text messages cleanly.
fn format_call_result(mut value: Value, is_error: bool) -> Result<String> {
    if let Some(map) = value.as_object_mut() {
        if map.get("isError") == Some(&Value::Bool(false)) {
            map.remove("isError");
        }
        let single_text = map
            .get("content")
            .and_then(Value::as_array)
            .filter(|items| items.len() == 1)
            .and_then(|items| items.first())
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("text"))
            .and_then(|item| item.get("text").and_then(Value::as_str))
            .map(str::to_owned);
        if let Some(structured) = map.get("structuredContent").filter(|v| !v.is_null()) {
            let duplicated = match &single_text {
                None => map
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty),
                Some(text) => {
                    serde_json::from_str::<Value>(text).is_ok_and(|parsed| &parsed == structured)
                }
            };
            if duplicated {
                return crate::tools::json_output(structured.clone());
            }
        } else if let Some(text) = single_text {
            if is_error {
                return Ok(crate::extensions::bounded(text));
            }
            if let Ok(parsed @ (Value::Object(_) | Value::Array(_))) =
                serde_json::from_str::<Value>(&text)
            {
                return crate::tools::json_output(parsed);
            }
            return Ok(crate::extensions::bounded(text));
        }
    }
    crate::tools::json_output(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_mcp_schema_pages_reassemble_even_across_unicode() {
        let schema = json!({"type":"object","description":"说明\"".repeat(8000)});
        let tools: Vec<Tool> = serde_json::from_value(json!([
            {"name":"large","inputSchema":schema}
        ]))
        .unwrap();
        let mut offset = 0;
        let mut assembled = String::new();
        loop {
            let result = tools_output(&tools, Some("large"), offset).unwrap();
            let content = crate::tools::external::unwrap_display(&result.content);
            assert!(content.len() <= crate::extensions::TEXT_LIMIT);
            let page: Value = serde_json::from_str(content).unwrap();
            assembled.push_str(page["json_fragment"].as_str().unwrap());
            let Some(next) = page["next_offset"].as_u64() else {
                break;
            };
            assert!(next > offset as u64);
            offset = next as usize;
        }
        assert_eq!(
            serde_json::from_str::<Value>(&assembled).unwrap()["inputSchema"],
            schema
        );
    }

    #[test]
    fn urls_are_shown_without_secrets() {
        assert_eq!(
            shown_url("https://user:pw@mcp.example:8443/v1/mcp?token=abc"),
            "https://mcp.example:8443/v1/mcp"
        );
    }

    #[test]
    fn top_level_servers_parse_types_and_keep_env_values_private() {
        let servers = crate::extensions::top_level_servers(&json!({"mcp_servers":{
            "a":{"command":"npx","args":["x"],"env":{"TOKEN":"secret"}},
            "b":{"type":"streamable_http","url":"https://h/mcp"},
            "c":{"url":"http://127.0.0.1:9/mcp"},
            "d":{"type":"sse","url":"https://h/sse"}}}))
        .unwrap();
        assert_eq!(servers["a"].transport, McpTransport::Stdio);
        assert_eq!(
            servers["a"].env_values,
            [("TOKEN".to_owned(), "secret".to_owned())]
        );
        assert!(servers["a"].all_tools);
        assert_eq!(servers["b"].transport, McpTransport::Http);
        assert_eq!(servers["c"].transport, McpTransport::Http);
        assert_eq!(servers["d"].transport, McpTransport::Sse);
        assert!(
            crate::extensions::top_level_servers(&json!({"mcp_servers":{"x":{"type":"ws"}}}))
                .is_err()
        );
    }
}
