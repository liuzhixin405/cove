use std::{collections::HashMap, sync::Arc};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::{Mutex, mpsc, oneshot},
};

pub(super) type RpcId = Value;
pub(super) type Outgoing = mpsc::UnboundedSender<Value>;

fn id_key(id: &Value) -> String {
    serde_json::to_string(id).expect("JSON values always serialize")
}

#[derive(Clone)]
pub(super) struct Client {
    outgoing: Outgoing,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
    next_id: Arc<std::sync::atomic::AtomicU64>,
}

impl Client {
    pub fn new(outgoing: Outgoing) -> Self {
        Self {
            outgoing,
            pending: Arc::default(),
            next_id: Arc::default(),
        }
    }

    pub async fn request_cancelable(
        &self,
        method: &str,
        params: Value,
        cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> anyhow::Result<Value> {
        let id = Value::String(
            self.next_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                .to_string(),
        );
        let key = id_key(&id);
        let (send, receive) = oneshot::channel();
        self.pending.lock().await.insert(key.clone(), send);
        if self
            .outgoing
            .send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .is_err()
        {
            self.pending.lock().await.remove(&key);
            anyhow::bail!("ACP stdout writer closed");
        }
        let response = if let Some(cancel) = cancel {
            tokio::select! {
                response = receive => response?,
                () = cancel.cancelled() => {
                    self.pending.lock().await.remove(&key);
                    anyhow::bail!("ACP request cancelled");
                }
            }
        } else {
            receive.await?
        };
        if let Some(error) = response.get("error") {
            anyhow::bail!("ACP request failed: {error}");
        }
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }

    pub async fn resolve(&self, id: &Value, response: Value) {
        if let Some(sender) = self.pending.lock().await.remove(&id_key(id)) {
            let _ = sender.send(response);
        }
    }

    pub fn notify(&self, method: &str, params: Value) -> anyhow::Result<()> {
        self.outgoing
            .send(json!({"jsonrpc":"2.0","method":method,"params":params}))
            .map_err(|_| anyhow::anyhow!("ACP stdout writer closed"))
    }
}

pub(super) fn reply(outgoing: &Outgoing, id: RpcId, result: Value) -> anyhow::Result<()> {
    outgoing
        .send(json!({"jsonrpc":"2.0","id":id,"result":result}))
        .map_err(|_| anyhow::anyhow!("ACP stdout writer closed"))
}

pub(super) fn error(
    outgoing: &Outgoing,
    id: RpcId,
    code: i64,
    message: impl Into<String>,
) -> anyhow::Result<()> {
    outgoing
        .send(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message.into()}}))
        .map_err(|_| anyhow::anyhow!("ACP stdout writer closed"))
}

pub(super) async fn serve(
    mut handle: impl AsyncFnMut(Value, Outgoing, Client) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let (outgoing, mut messages) = mpsc::unbounded_channel::<Value>();
    let client = Client::new(outgoing.clone());
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(message) = messages.recv().await {
            let mut line = serde_json::to_vec(&message)?;
            line.push(b'\n');
            stdout.write_all(&line).await?;
            stdout.flush().await?;
        }
        Ok::<(), anyhow::Error>(())
    });
    let mut input = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = input.next_line().await? {
        let message = match serde_json::from_str::<Value>(&line) {
            Ok(message) => message,
            Err(parse_error) => {
                error(&outgoing, Value::Null, -32700, parse_error.to_string())?;
                continue;
            }
        };
        if let Some(id) = message.get("id").cloned()
            && message.get("method").is_none()
        {
            client.resolve(&id, message).await;
            continue;
        }
        handle(message, outgoing.clone(), client.clone()).await?;
    }
    drop(outgoing);
    writer
        .await
        .map_err(|error| anyhow::anyhow!("ACP stdout writer failed: {error}"))??;
    Ok(())
}
