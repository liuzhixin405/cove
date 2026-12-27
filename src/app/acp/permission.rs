use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::domain::{ApprovalOptionKind, Error, Prompt, PromptKind, Result, UserInput};

pub(super) struct AcpInput {
    client: super::rpc::Client,
    session_id: std::sync::RwLock<String>,
    active_calls: std::sync::Mutex<std::collections::HashMap<String, (String, &'static str)>>,
}

impl AcpInput {
    pub fn new(client: super::rpc::Client) -> Arc<Self> {
        Arc::new(Self {
            client,
            session_id: std::sync::RwLock::new(String::new()),
            active_calls: std::sync::Mutex::new(std::collections::HashMap::new()),
        })
    }

    pub fn set_session_id(&self, session_id: String) {
        if let Ok(mut current) = self.session_id.write() {
            *current = session_id;
        }
    }

    pub fn tool_started(&self, id: String, title: String, kind: &'static str) {
        if let Ok(mut calls) = self.active_calls.lock() {
            calls.insert(id, (title, kind));
        }
    }

    pub fn tool_finished(&self, id: &str) {
        if let Ok(mut calls) = self.active_calls.lock() {
            calls.remove(id);
        }
    }

    pub fn clear_tools(&self) {
        if let Ok(mut calls) = self.active_calls.lock() {
            calls.clear();
        }
    }

    async fn permission(&self, prompt: Prompt, cancel: CancellationToken) -> Result<String> {
        let session_id = self
            .session_id
            .read()
            .map_err(|_| Error::InputClosed)?
            .clone();
        // The call whose execution asks; without one (approval outside a tool call),
        // a lone active call is the only one it can belong to.
        let current_call =
            self.active_calls.lock().ok().and_then(
                |calls| match crate::domain::current_tool_call() {
                    Some(id) => calls
                        .get(&id)
                        .map(|(title, kind)| (id.clone(), title.clone(), *kind)),
                    None => (calls.len() == 1).then(|| {
                        let (id, (title, kind)) = calls.iter().next().expect("one active tool");
                        (id.clone(), title.clone(), *kind)
                    }),
                },
            );
        let options: Vec<Value> = prompt
            .options
            .iter()
            .enumerate()
            .map(|(index, (_, label))| {
                let kind = match prompt.option_kinds.get(index) {
                    Some(ApprovalOptionKind::AllowOnce) => "allow_once",
                    Some(ApprovalOptionKind::AllowSession | ApprovalOptionKind::AllowProject) => {
                        "allow_always"
                    }
                    Some(ApprovalOptionKind::Reject) | None => "reject_once",
                };
                json!({"optionId":index.to_string(),"name":label,"kind":kind})
            })
            .collect();
        let request = self.client.request_cancelable(
            "session/request_permission",
            json!({
                "sessionId":session_id,
                "toolCall":{
                    "toolCallId":current_call.as_ref().map_or_else(
                        || uuid::Uuid::new_v4().simple().to_string(),
                        |(id, _, _)| id.clone()
                    ),
                    "title":current_call.as_ref().map_or_else(
                        || crate::text::visible(&prompt.text),
                        |(_, title, _)| crate::text::visible(title)
                    ),
                    "kind":current_call.as_ref().map_or("other", |(_, _, kind)| *kind)
                },
                "options":options
            }),
            Some(cancel.clone()),
        );
        let response = request.await.map_err(|_| {
            if cancel.is_cancelled() {
                Error::Cancelled
            } else {
                Error::Denied("编辑器未批准此操作".into())
            }
        })?;
        let selected = response
            .pointer("/outcome/optionId")
            .and_then(Value::as_str);
        let outcome = response.pointer("/outcome/outcome").and_then(Value::as_str);
        if outcome != Some("selected") {
            return Err(Error::Denied("编辑器未批准此操作".into()));
        }
        let index = selected
            .and_then(|id| id.parse::<usize>().ok())
            .filter(|index| *index < prompt.option_kinds.len());
        match index.map(|index| prompt.option_kinds[index]) {
            Some(ApprovalOptionKind::AllowOnce) => Ok("y".into()),
            Some(ApprovalOptionKind::AllowSession) => Ok("s".into()),
            Some(ApprovalOptionKind::AllowProject) => Ok("a".into()),
            Some(ApprovalOptionKind::Reject) | None => Ok("n".into()),
        }
    }
}

impl UserInput for AcpInput {
    fn allows_questions(&self) -> bool {
        false
    }

    fn tool_call_started(&self, id: &str, name: &str, input: &Value) {
        self.tool_started(
            id.to_owned(),
            crate::app::render::tool_title(name, input),
            super::updates::kind(name),
        );
    }

    fn tool_call_finished(&self, id: &str) {
        self.tool_finished(id);
    }

    fn ask_prompt(
        &self,
        prompt: Prompt,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            if prompt.kind != PromptKind::Approval {
                return Err(Error::InputClosed);
            }
            self.permission(prompt, cancel).await
        })
    }

    fn answer(&self, _prompt: String, _cancel: CancellationToken) -> BoxFuture<'_, Result<String>> {
        Box::pin(async { Err(Error::InputClosed) })
    }
}
