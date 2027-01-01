use std::{collections::HashMap, sync::Arc};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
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
    /// The editor closed stdin: nobody will answer a request any more.
    closed: Arc<std::sync::atomic::AtomicBool>,
}

impl Client {
    pub fn new(outgoing: Outgoing) -> Self {
        Self {
            outgoing,
            pending: Arc::default(),
            next_id: Arc::default(),
            closed: Arc::default(),
        }
    }

    /// Whether the editor went away; a request that failed then was not refused by it.
    pub fn is_closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Fails every request waiting for the editor, and those sent from now on.
    pub(super) async fn close(&self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        self.pending.lock().await.clear();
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
        // Checked after inserting: `close` either sees this request and drops it, or
        // has already set the flag seen here.
        if self.is_closed() {
            self.pending.lock().await.remove(&key);
            anyhow::bail!(crate::tr!("app.acp_closed"));
        }
        if self
            .outgoing
            .send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .is_err()
        {
            self.pending.lock().await.remove(&key);
            anyhow::bail!(crate::tr!("app.acp_stdout"));
        }
        let response = if let Some(cancel) = cancel {
            tokio::select! {
                response = receive => response?,
                () = cancel.cancelled() => {
                    self.pending.lock().await.remove(&key);
                    anyhow::bail!(crate::tr!("app.acp_cancelled"));
                }
            }
        } else {
            receive.await?
        };
        if let Some(error) = response.get("error") {
            anyhow::bail!(crate::trf!("app.acp_error"));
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
            .map_err(|_| anyhow::anyhow!(crate::tr!("app.acp_stdout")))
    }
}

pub(super) fn reply(outgoing: &Outgoing, id: RpcId, result: Value) -> anyhow::Result<()> {
    outgoing
        .send(json!({"jsonrpc":"2.0","id":id,"result":result}))
        .map_err(|_| anyhow::anyhow!(crate::tr!("app.acp_stdout")))
}

pub(super) fn error(
    outgoing: &Outgoing,
    id: RpcId,
    code: i64,
    message: impl Into<String>,
) -> anyhow::Result<()> {
    outgoing
        .send(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message.into()}}))
        .map_err(|_| anyhow::anyhow!(crate::tr!("app.acp_stdout")))
}

/// Reads JSON-RPC messages from stdin until it closes, writing replies to stdout.
///
/// When stdin ends (the editor went away) or reading fails, `on_close` runs while the
/// writer still works, so it can stop running prompts and their final replies still
/// go out; then the writer sends what is queued and stops. It does not wait for every
/// sender to go away: sessions keep clones of the client until they are torn down.
pub(super) async fn serve(
    mut handle: impl AsyncFnMut(Value, Outgoing, Client) -> anyhow::Result<()>,
    on_close: impl AsyncFnOnce(),
) -> anyhow::Result<()> {
    let (outgoing, messages) = mpsc::unbounded_channel::<Value>();
    let client = Client::new(outgoing.clone());
    let closing = tokio_util::sync::CancellationToken::new();
    let writer = tokio::spawn(write_messages(messages, closing.clone()));
    let read = read_messages(&mut handle, &outgoing, &client).await;
    // Nobody can answer requests to the editor any more: fail them now (as cancelled,
    // not refused), so a prompt waiting on an approval ends instead of keeping
    // `on_close` waiting.
    client.close().await;
    on_close().await;
    closing.cancel();
    drop(outgoing);
    let written = writer
        .await
        .map_err(|error| anyhow::anyhow!(crate::trf!("app.acp_write")))?;
    read.and(written)
}

async fn read_messages(
    handle: &mut impl AsyncFnMut(Value, Outgoing, Client) -> anyhow::Result<()>,
    outgoing: &Outgoing,
    client: &Client,
) -> anyhow::Result<()> {
    // Leave room for a base64-encoded 32 MiB attachment and the JSON envelope.
    const MAX_LINE: u64 = 48 * 1024 * 1024;
    let mut input = BufReader::new(tokio::io::stdin());
    loop {
        let mut line = Vec::new();
        let size = (&mut input)
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut line)
            .await?;
        if size == 0 {
            break;
        }
        if size as u64 > MAX_LINE {
            while !line.ends_with(b"\n") {
                line.clear();
                if (&mut input).take(8192).read_until(b'\n', &mut line).await? == 0 {
                    break;
                }
            }
            error(outgoing, Value::Null, -32600, crate::tr!("app.acp_large"))?;
            continue;
        }
        let message = match serde_json::from_slice::<Value>(&line) {
            Ok(message) => message,
            Err(parse_error) => {
                error(outgoing, Value::Null, -32700, parse_error.to_string())?;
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
    Ok(())
}

/// Writes each message as one line until `closing` is cancelled, then writes what is
/// already queued and stops.
async fn write_messages(
    mut messages: mpsc::UnboundedReceiver<Value>,
    closing: tokio_util::sync::CancellationToken,
) -> anyhow::Result<()> {
    let mut stdout = tokio::io::stdout();
    loop {
        let message = tokio::select! {
            message = messages.recv() => message,
            () = closing.cancelled() => break,
        };
        let Some(message) = message else {
            return Ok(());
        };
        write_line(&mut stdout, &message).await?;
    }
    while let Ok(message) = messages.try_recv() {
        write_line(&mut stdout, &message).await?;
    }
    Ok(())
}

async fn write_line(stdout: &mut tokio::io::Stdout, message: &Value) -> anyhow::Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    stdout.write_all(&line).await?;
    stdout.flush().await?;
    Ok(())
}
