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
        // A yes/no prompt without its own options (a background agent's approval)
        // gets the two answers it can take.
        let (items, kinds) = if prompt.option_kinds.is_empty() {
            (
                vec![
                    ("1".to_owned(), crate::tr!("app.allow_once").to_owned()),
                    ("2".to_owned(), crate::tr!("app.reject").to_owned()),
                ],
                vec![ApprovalOptionKind::AllowOnce, ApprovalOptionKind::Reject],
            )
        } else {
            (prompt.options.clone(), prompt.option_kinds.clone())
        };
        let options: Vec<Value> = items
            .iter()
            .enumerate()
            .map(|(index, (_, label))| {
                let kind = match kinds.get(index) {
                    Some(ApprovalOptionKind::AllowOnce) => "allow_once",
                    Some(ApprovalOptionKind::AllowSession | ApprovalOptionKind::AllowProject) => {
                        "allow_always"
                    }
                    Some(ApprovalOptionKind::Reject) | None => "reject_once",
                };
                json!({"optionId":index.to_string(),"name":label,"kind":kind})
            })
            .collect();
        // The terminal's key hint means nothing in an editor.
        let question = prompt.text.trim_end().trim_end_matches("[y/N]").trim_end();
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
                        || crate::text::visible(question),
                        |(_, title, _)| crate::text::visible(title)
                    ),
                    "kind":current_call.as_ref().map_or("other", |(_, _, kind)| *kind)
                },
                "options":options
            }),
            Some(cancel.clone()),
        );
        let response = request.await.map_err(|_| {
            // The editor going away is not the editor refusing.
            if cancel.is_cancelled() || self.client.is_closed() {
                Error::Cancelled
            } else {
                Error::Denied("The editor did not approve this action".into())
            }
        })?;
        let selected = response
            .pointer("/outcome/optionId")
            .and_then(Value::as_str);
        let outcome = response.pointer("/outcome/outcome").and_then(Value::as_str);
        if outcome != Some("selected") {
            return Err(Error::Denied(
                "The editor did not approve this action".into(),
            ));
        }
        let index = selected
            .and_then(|id| id.parse::<usize>().ok())
            .filter(|index| *index < kinds.len());
        match index.map(|index| kinds[index]) {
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

    /// The editor answers `session/request_permission` whenever it arrives.
    fn answers_anytime(&self) -> bool {
        true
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Asks `prompt` through an `AcpInput` whose editor picks the option of `kind`;
    /// returns the request the editor got and the answer the asker got.
    async fn ask_picking(prompt: Prompt, kind: &str) -> (Value, Result<String>) {
        let (outgoing, mut sent) = tokio::sync::mpsc::unbounded_channel();
        let client = super::super::rpc::Client::new(outgoing);
        let input = AcpInput::new(client.clone());
        input.set_session_id("session-1".into());
        let asking = tokio::spawn({
            let input = input.clone();
            async move { input.ask_prompt(prompt, CancellationToken::new()).await }
        });
        let request = sent.recv().await.expect("a permission request");
        let picked = request["params"]["options"]
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option["kind"] == kind)
            .unwrap()["optionId"]
            .clone();
        client
            .resolve(
                &request["id"],
                json!({"result":{"outcome":{"outcome":"selected","optionId":picked}}}),
            )
            .await;
        (request, asking.await.unwrap())
    }

    /// A background agent's yes/no approval carries no options of its own: the
    /// editor still gets "allow once" and "reject", and the terminal key hint is gone.
    #[tokio::test]
    async fn a_yes_no_approval_offers_allow_once_and_reject() {
        let prompt = || {
            Prompt::approval(
                "[agent ab12] 批准 cargo publish？[y/N] ",
                vec!['y'],
                Vec::new(),
            )
        };
        let (request, answer) = ask_picking(prompt(), "allow_once").await;
        assert_eq!(request["method"], "session/request_permission");
        assert_eq!(request["params"]["sessionId"], "session-1");
        assert_eq!(
            request["params"]["toolCall"]["title"],
            "[agent ab12] 批准 cargo publish？"
        );
        let kinds: Vec<&Value> = request["params"]["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|option| &option["kind"])
            .collect();
        assert_eq!(kinds, [&json!("allow_once"), &json!("reject_once")]);
        assert_eq!(answer.unwrap(), "y");
        let (_, answer) = ask_picking(prompt(), "reject_once").await;
        assert_eq!(answer.unwrap(), "n");
    }

    /// Once the editor closed stdin, an approval is cancelled, not refused: a
    /// background agent must not record that the user said no.
    #[tokio::test]
    async fn an_approval_after_the_editor_went_away_is_cancelled() {
        let (outgoing, _sent) = tokio::sync::mpsc::unbounded_channel();
        let client = super::super::rpc::Client::new(outgoing);
        let input = AcpInput::new(client.clone());
        input.set_session_id("session-1".into());
        client.close().await;
        let prompt = Prompt::approval("批准 cargo publish？[y/N] ", vec!['y'], Vec::new());
        let answer = input.ask_prompt(prompt, CancellationToken::new()).await;
        assert!(matches!(answer, Err(Error::Cancelled)), "{answer:?}");
    }
}
