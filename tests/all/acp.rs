use crate::common;
use serde_json::{Value, json};
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::oneshot,
    task::JoinHandle,
};

struct Running {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    _root: tempfile::TempDir,
    _data: tempfile::TempDir,
}

impl Running {
    async fn start(root: tempfile::TempDir, data: tempfile::TempDir, base_url: &str) -> Self {
        Self::start_inner(root, data, base_url, "bypass", false, "mock-model").await
    }

    async fn start_with_permission(
        root: tempfile::TempDir,
        data: tempfile::TempDir,
        base_url: &str,
        permission: &str,
    ) -> Self {
        Self::start_inner(root, data, base_url, permission, true, "mock-model").await
    }

    async fn start_inner(
        root: tempfile::TempDir,
        data: tempfile::TempDir,
        base_url: &str,
        permission: &str,
        needs_shell: bool,
        model: &str,
    ) -> Self {
        let mut command = Command::new(common::exe());
        command
            .args([
                "--acp",
                "--provider",
                "openai",
                "--model",
                model,
                "--base-url",
                base_url,
                "--permission",
                permission,
                "--timeout",
                "20",
            ])
            .arg("--cwd")
            .arg(root.path())
            .arg("--data-dir")
            .arg(data.path())
            .env("COVE_API_KEY", "test-only-not-a-real-key")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if needs_shell {
            command.env("COVE_SHELL", "powershell");
        }
        let mut child = command.spawn().unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            input: Some(input),
            output,
            _root: root,
            _data: data,
        }
    }

    async fn send(&mut self, message: Value) {
        self.write_raw(format!("{message}\n").as_bytes()).await;
    }

    async fn write_raw(&mut self, bytes: &[u8]) {
        let input = self.input.as_mut().expect("stdin is still open");
        input.write_all(bytes).await.unwrap();
        input.flush().await.unwrap();
    }

    /// Closes stdin, as an editor does when it goes away.
    fn close_input(&mut self) {
        self.input = None;
    }

    async fn next(&mut self) -> Value {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(30), self.output.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert!(!line.is_empty(), "ACP stdout closed unexpectedly");
        serde_json::from_str(&line).unwrap_or_else(|error| {
            panic!("ACP stdout contained non-JSON-RPC output: {line:?}: {error}")
        })
    }

    /// Closes stdin and expects the server to end by itself (it is killed only so a
    /// failure does not leave it running).
    async fn stop(mut self) -> (tempfile::TempDir, tempfile::TempDir) {
        self.close_input();
        match tokio::time::timeout(Duration::from_secs(20), self.child.wait()).await {
            Ok(status) => assert!(status.unwrap().success(), "ACP server failed on exit"),
            Err(_) => {
                self.child.kill().await.unwrap();
                panic!("ACP server did not exit after stdin closed");
            }
        }
        (self._root, self._data)
    }
}

async fn mock_stalled_first() -> (String, JoinHandle<()>, oneshot::Receiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (seen, first_seen) = oneshot::channel();
    let task = tokio::spawn(async move {
        let (mut stalled, _) = listener.accept().await.unwrap();
        let _first_request = read_http_request(&mut stalled).await;
        let _ = seen.send(());
        let (mut second, _) = tokio::time::timeout(Duration::from_secs(30), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let _second_request = read_http_request(&mut second).await;
        let response = text_response("恢复后的任务完成。");
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            response.len()
        );
        second.write_all(header.as_bytes()).await.unwrap();
        second.write_all(response.as_bytes()).await.unwrap();
        second.shutdown().await.unwrap();
    });
    (format!("http://{address}/v1"), task, first_seen)
}

async fn read_http_request(socket: &mut tokio::net::TcpStream) -> Value {
    let mut request = Vec::new();
    let body_start;
    loop {
        let mut chunk = [0_u8; 4096];
        let size = socket.read(&mut chunk).await.unwrap();
        assert!(size > 0);
        request.extend_from_slice(&chunk[..size]);
        if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
            body_start = end + 4;
            break;
        }
    }
    let headers = std::str::from_utf8(&request[..body_start]).unwrap();
    let length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap();
    while request.len() < body_start + length {
        let mut chunk = [0_u8; 4096];
        let size = socket.read(&mut chunk).await.unwrap();
        assert!(size > 0);
        request.extend_from_slice(&chunk[..size]);
    }
    serde_json::from_slice(&request[body_start..body_start + length]).unwrap()
}

async fn mock_model(responses: Vec<String>) -> (String, JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let mut requests = Vec::new();
        for response in responses {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(30), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut request = Vec::new();
            let body_start;
            loop {
                let mut chunk = [0_u8; 4096];
                let size = socket.read(&mut chunk).await.unwrap();
                assert!(size > 0);
                request.extend_from_slice(&chunk[..size]);
                if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                    body_start = end + 4;
                    break;
                }
            }
            let headers = std::str::from_utf8(&request[..body_start]).unwrap();
            let length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            while request.len() < body_start + length {
                let mut chunk = [0_u8; 4096];
                let size = socket.read(&mut chunk).await.unwrap();
                assert!(size > 0);
                request.extend_from_slice(&chunk[..size]);
            }
            requests
                .push(serde_json::from_slice(&request[body_start..body_start + length]).unwrap());
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.len()
            );
            socket.write_all(header.as_bytes()).await.unwrap();
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        }
        requests
    });
    (format!("http://{address}/v1"), task)
}

async fn mock_model_fallback(
    responses: Vec<String>,
    fallback: String,
) -> (
    String,
    JoinHandle<()>,
    std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let task_requests = requests.clone();
    let task = tokio::spawn(async move {
        let mut index = 0;
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await;
            task_requests.lock().unwrap().push(request);
            let response = responses.get(index).unwrap_or(&fallback);
            index += 1;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.len()
            );
            socket.write_all(header.as_bytes()).await.unwrap();
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        }
    });
    (format!("http://{address}/v1"), task, requests)
}

fn text_response(text: &str) -> String {
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}]})
    )
}

fn tools_response(calls: &[(&str, &str, Value)]) -> String {
    let tool_calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, arguments))| {
            json!({
                "index":index,
                "id":id,
                "type":"function",
                "function":{"name":name,"arguments":arguments.to_string()}
            })
        })
        .collect();
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{"tool_calls":tool_calls},"finish_reason":"tool_calls"}]})
    )
}

fn init_request() -> Value {
    json!({
        "jsonrpc":"2.0",
        "id":1,
        "method":"initialize",
        "params":{"protocolVersion":1,"clientInfo":{"name":"acp-test","version":"1"}}
    })
}

async fn initialize(agent: &mut Running) -> Value {
    agent.send(init_request()).await;
    agent.next().await
}

#[tokio::test]
async fn ac1_initialize_uses_protocol_v1_and_keeps_stdout_json_rpc_only() {
    let (url, model) = mock_model(Vec::new()).await;
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let mut agent = Running::start(root, data, &url).await;

    let response = initialize(&mut agent).await;

    assert_eq!(response["result"]["protocolVersion"], 1);
    assert_eq!(response["result"]["agentInfo"]["name"], "cove");
    assert_eq!(response["result"]["agentCapabilities"]["loadSession"], true);
    assert_eq!(
        response["result"]["agentCapabilities"]["promptCapabilities"]["image"],
        true
    );
    assert_eq!(
        response["result"]["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
        true
    );
    agent.stop().await;
    model.await.unwrap();
}

#[tokio::test]
async fn ac2_session_prompt_streams_agent_text_and_ends_the_turn() {
    let (url, model) = mock_model(vec![text_response("你好！")]).await;
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().to_path_buf();
    let data = tempfile::tempdir().unwrap();
    let mut agent = Running::start(root, data, &url).await;
    assert!(initialize(&mut agent).await.get("result").is_some());

    agent
        .send(json!({
            "jsonrpc":"2.0","method":"notifications/initialized"
        }))
        .await;
    agent
        .send(json!({
            "jsonrpc":"2.0",
            "id":2,
            "method":"session/new",
            "params":{"cwd":cwd,"mcpServers":[]}
        }))
        .await;
    let session = agent.next().await;
    let session_id = session["result"]["sessionId"].as_str().unwrap().to_owned();

    agent
        .send(json!({
            "jsonrpc":"2.0",
            "id":3,
            "method":"session/prompt",
            "params":{
                "sessionId":session_id,
                "prompt":[{"type":"text","text":"你好"}]
            }
        }))
        .await;
    let mut answer = String::new();
    loop {
        let message = agent.next().await;
        if message["method"] == "session/update"
            && message["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
            && let Some(text) = message["params"]["update"]["content"]["text"].as_str()
        {
            answer.push_str(text);
        }
        if message["id"] == 3 {
            assert_eq!(message["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert_eq!(answer, "你好！");
    agent.stop().await;
    model.await.unwrap();
}

#[tokio::test]
async fn acp_failed_verification_returns_the_check_and_records_an_interruption() {
    let mut replies = vec![tools_response(&[(
        "w",
        "write",
        json!({"path":"a.txt","content":"new"}),
    )])];
    replies.extend((0..8).map(|_| text_response("unchanged")));
    let (url, model) = mock_model(replies).await;
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().to_path_buf();
    let data = tempfile::tempdir().unwrap();
    let check = "git hash-object missing-timeout.txt";
    std::fs::write(
        data.path().join("config.json"),
        json!({"done_verify_commands":[check]}).to_string(),
    )
    .unwrap();
    let mut agent = Running::start(root, data, &url).await;
    initialize(&mut agent).await;
    agent
        .send(json!({
            "jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd,"mcpServers":[]}
        }))
        .await;
    let session = agent.next().await;
    agent.send(json!({
        "jsonrpc":"2.0","id":3,"method":"session/prompt",
        "params":{"sessionId":session["result"]["sessionId"],"prompt":[{"type":"text","text":"write a.txt"}]}
    })).await;
    let mut updates = Vec::new();
    loop {
        let message = agent.next().await;
        if message["id"] == 3 {
            assert!(
                message["error"]["message"]
                    .as_str()
                    .is_some_and(|s| s.contains(check)),
                "{message}; {updates:?}"
            );
            break;
        }
        updates.push(message);
    }
    let ledger = std::fs::read_to_string(agent._data.path().join("tasks.jsonl")).unwrap();
    let entry: Value = serde_json::from_str(ledger.trim()).unwrap();
    assert_eq!(entry["stop"], "verify");
    assert_eq!(entry["completed"], false);
    assert_eq!(entry["verification"], "failed");
    assert_eq!(entry["error_kind"], "E5009");
    assert_eq!(entry["failed_checks"], json!([check]));
    agent.stop().await;
    model.abort();
}

#[tokio::test]
async fn ac3_parallel_tool_calls_keep_their_ids_and_results() {
    let (url, model) = mock_model(vec![
        tools_response(&[
            ("read-a", "read", json!({"path":"a.txt"})),
            ("read-b", "read", json!({"path":"b.txt"})),
        ]),
        text_response("两个文件已读。"),
    ])
    .await;
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("a.txt"), "alpha-content").unwrap();
    std::fs::write(root.path().join("b.txt"), "beta-content").unwrap();
    let cwd = root.path().to_path_buf();
    let mut agent = Running::start(root, tempfile::tempdir().unwrap(), &url).await;
    initialize(&mut agent).await;
    agent
        .send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd}}))
        .await;
    let session_id = agent.next().await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    agent
        .send(json!({
            "jsonrpc":"2.0","id":3,"method":"session/prompt",
            "params":{"sessionId":session_id,"prompt":[{"type":"text","text":"读取这两个文件"}]}
        }))
        .await;

    let mut calls = std::collections::HashMap::<String, String>::new();
    let mut finished = std::collections::HashMap::<String, String>::new();
    loop {
        let message = agent.next().await;
        if message["method"] == "session/update" {
            let update = &message["params"]["update"];
            match update["sessionUpdate"].as_str() {
                Some("tool_call") => {
                    assert_eq!(update["kind"], "read");
                    calls.insert(
                        update["toolCallId"].as_str().unwrap().to_owned(),
                        update["rawInput"]["path"].as_str().unwrap().to_owned(),
                    );
                }
                Some("tool_call_update") => {
                    finished.insert(
                        update["toolCallId"].as_str().unwrap().to_owned(),
                        update["content"][0]["content"]["text"]
                            .as_str()
                            .unwrap()
                            .to_owned(),
                    );
                }
                _ => {}
            }
        }
        if message["id"] == 3 {
            assert_eq!(message["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert_eq!(calls.len(), 2);
    assert_eq!(finished.len(), 2);
    assert_ne!(calls.keys().next(), calls.keys().nth(1));
    for (id, path) in calls {
        let output = &finished[&id];
        assert!(output.contains(if path == "a.txt" {
            "alpha-content"
        } else {
            "beta-content"
        }));
    }
    agent.stop().await;
    model.await.unwrap();
}

#[tokio::test]
async fn ac7_todo_calls_emit_a_plan_without_cancelled_items() {
    let mut replies = vec![tools_response(&[(
        "todo-1",
        "todo",
        json!({"todos":[
            {"content":"keep this","status":"pending"},
            {"content":"active work","status":"in_progress"},
            {"content":"omit this","status":"cancelled"}
        ]}),
    )])];
    replies.extend((0..12).map(|index| text_response(&format!("计划已记录，第 {index} 次确认。"))));
    let (url, model) = mock_model(replies).await;
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().to_path_buf();
    let mut agent = Running::start(root, tempfile::tempdir().unwrap(), &url).await;
    initialize(&mut agent).await;
    agent
        .send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd}}))
        .await;
    let session_id = agent.next().await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    agent
        .send(json!({
            "jsonrpc":"2.0","id":3,"method":"session/prompt",
            "params":{"sessionId":session_id,"prompt":[{"type":"text","text":"列计划"}]}
        }))
        .await;
    let mut plan = Value::Null;
    let mut updates_seen = Vec::new();
    loop {
        let message = agent.next().await;
        if message["method"] == "session/update" {
            let update = &message["params"]["update"];
            updates_seen.push(update["sessionUpdate"].clone());
            if update["sessionUpdate"] == "plan" {
                plan = update.clone();
            }
        }
        if message["id"] == 3 {
            assert_eq!(
                message["result"]["stopReason"], "end_turn",
                "updates before prompt completion: {updates_seen:?}"
            );
            break;
        }
    }
    assert_eq!(plan["entries"].as_array().unwrap().len(), 2);
    assert_eq!(plan["entries"][0]["priority"], "medium");
    assert_eq!(plan["entries"][1]["status"], "in_progress");
    assert!(!plan.to_string().contains("omit this"));
    agent.stop().await;
    model.abort();
}

async fn exercise_permission_response(allow: bool, cancelled: bool) {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("acp-permission-test.txt");
    let command = format!(
        "Set-Content -NoNewline -Path '{}' -Value 'approved content'",
        target.to_string_lossy()
    );
    let mut replies = vec![tools_response(&[(
        "write-outside",
        "shell",
        json!({"command":command}),
    )])];
    replies.extend((0..12).map(|index| text_response(&format!("已处理，第 {index} 次确认。"))));
    let (url, model) = mock_model(replies).await;
    let mut agent =
        Running::start_with_permission(root, tempfile::tempdir().unwrap(), &url, "default").await;
    initialize(&mut agent).await;
    let cwd = agent._root.path().to_path_buf();
    agent
        .send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd}}))
        .await;
    let session_id = agent.next().await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    agent
        .send(json!({
            "jsonrpc":"2.0","id":3,"method":"session/prompt",
            "params":{"sessionId":session_id,"prompt":[{"type":"text","text":"写入外部文件"}]}
        }))
        .await;

    let permission = loop {
        let message = agent.next().await;
        if message["id"] == 3 && message.get("error").is_some() {
            panic!("prompt failed before requesting permission: {message}");
        }
        if message["method"] == "session/request_permission" {
            break message;
        }
    };
    let options = permission["params"]["options"].as_array().unwrap();
    assert!(options.iter().any(|option| option["kind"] == "allow_once"));
    assert!(options.iter().any(|option| option["kind"] == "reject_once"));
    let option_kind = if allow { "allow_once" } else { "reject_once" };
    let selected = options
        .iter()
        .find(|option| option["kind"] == option_kind)
        .unwrap()["optionId"]
        .clone();
    assert_eq!(
        permission["params"]["toolCall"]["toolCallId"],
        "write-outside"
    );
    let result = if allow {
        json!({"outcome":{"outcome":"selected","optionId":selected}})
    } else if cancelled {
        json!({"outcome":{"outcome":"cancelled"}})
    } else {
        json!({"outcome":{"outcome":"selected","optionId":selected}})
    };
    agent
        .send(json!({
            "jsonrpc":"2.0","id":permission["id"].clone(),"result":result
        }))
        .await;

    let mut tool_failed = false;
    loop {
        let message = agent.next().await;
        if message["method"] == "session/update"
            && message["params"]["update"]["sessionUpdate"] == "tool_call_update"
        {
            tool_failed = message["params"]["update"]["status"] == "failed";
        }
        if message["id"] == 3 {
            assert_eq!(message["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert_eq!(target.is_file(), allow);
    assert_eq!(tool_failed, !allow);
    agent.stop().await;
    model.abort();
}

#[tokio::test]
async fn ac4_permission_allow_once_runs_the_write_and_links_tool_call() {
    exercise_permission_response(true, false).await;
}

#[tokio::test]
async fn ac5_permission_rejection_and_cancellation_never_run_the_write() {
    exercise_permission_response(false, false).await;
    exercise_permission_response(false, true).await;
}

/// The editor goes away while an approval waits on it: the prompt ends as cancelled
/// (not as an error, and the write is not run), and the server exits.
#[tokio::test]
async fn closing_stdin_during_an_approval_cancels_the_prompt() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("acp-closed-approval.txt");
    let command = format!(
        "Set-Content -NoNewline -Path '{}' -Value 'approved content'",
        target.to_string_lossy()
    );
    let mut replies = vec![tools_response(&[(
        "write-outside",
        "shell",
        json!({"command":command}),
    )])];
    replies.extend((0..12).map(|index| text_response(&format!("已处理，第 {index} 次确认。"))));
    let (url, model) = mock_model(replies).await;
    let mut agent =
        Running::start_with_permission(root, tempfile::tempdir().unwrap(), &url, "default").await;
    initialize(&mut agent).await;
    let cwd = agent._root.path().to_path_buf();
    agent
        .send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd}}))
        .await;
    let session_id = agent.next().await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    agent
        .send(json!({
            "jsonrpc":"2.0","id":3,"method":"session/prompt",
            "params":{"sessionId":session_id,"prompt":[{"type":"text","text":"写入外部文件"}]}
        }))
        .await;
    loop {
        let message = agent.next().await;
        assert!(message["id"] != 3, "prompt ended before asking: {message}");
        if message["method"] == "session/request_permission" {
            break;
        }
    }
    agent.close_input();
    loop {
        let message = agent.next().await;
        if message["id"] == 3 {
            assert_eq!(message["result"]["stopReason"], "cancelled", "{message}");
            break;
        }
    }
    assert!(!target.exists());
    agent.stop().await;
    model.abort();
}

#[tokio::test]
async fn acp_invalid_prompt_structure_is_rejected_before_queueing() {
    let (url, model, first_seen) = mock_stalled_first().await;
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().to_path_buf();
    let mut agent = Running::start(root, tempfile::tempdir().unwrap(), &url).await;
    initialize(&mut agent).await;
    let mut sessions = Vec::new();
    for id in [2, 3] {
        agent
            .send(json!({"jsonrpc":"2.0","id":id,"method":"session/new","params":{"cwd":cwd}}))
            .await;
        sessions.push(agent.next().await["result"]["sessionId"].clone());
    }
    assert_ne!(sessions[0], sessions[1]);
    agent
        .send(json!({"jsonrpc":"2.0","id":4,"method":"session/prompt",
            "params":{"sessionId":sessions[0],"prompt":[{"type":"text","text":"占用名额"}]}}))
        .await;
    tokio::time::timeout(Duration::from_secs(20), first_seen)
        .await
        .unwrap()
        .unwrap();
    for blocks in [
        json!("not an array"),
        json!([]),
        json!([{"type":"text","text":"  "}]),
        json!([{"type":"text","text":123}]),
        json!([{"type":"resource_link"}]),
        json!([{"type":"image"}]),
        json!([{"type":"resource","resource":{"text":"x","blob":"YQ=="}}]),
        json!([{"type":"text","text":"x"},{"type":"audio"}]),
    ] {
        agent
            .send(json!({"jsonrpc":"2.0","id":5,"method":"session/prompt",
                "params":{"sessionId":sessions[1],"prompt":blocks}}))
            .await;
        loop {
            let reply = agent.next().await;
            if reply["params"]["sessionId"] == sessions[0] {
                continue;
            }
            assert_eq!(reply["id"], 5, "{reply}");
            assert_eq!(reply["error"]["code"], -32602, "{reply}");
            break;
        }
    }
    agent.stop().await;
    model.abort();
}

#[tokio::test]
async fn ac6_cancel_completes_the_turn_and_the_session_can_run_again() {
    let (url, model, first_seen) = mock_stalled_first().await;
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().to_path_buf();
    let mut agent = Running::start(root, tempfile::tempdir().unwrap(), &url).await;
    initialize(&mut agent).await;
    agent
        .send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd}}))
        .await;
    let session_id = agent.next().await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    agent
        .send(json!({
            "jsonrpc":"2.0","id":3,"method":"session/prompt",
            "params":{"sessionId":session_id,"prompt":[{"type":"text","text":"第一条任务"}]}
        }))
        .await;
    tokio::time::timeout(Duration::from_secs(20), first_seen)
        .await
        .unwrap()
        .unwrap();
    agent
        .send(json!({
            "jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session_id}
        }))
        .await;
    loop {
        let message = agent.next().await;
        if message["id"] == 3 {
            assert_eq!(message["result"]["stopReason"], "cancelled");
            break;
        }
    }
    agent
        .send(json!({
            "jsonrpc":"2.0","id":4,"method":"session/prompt",
            "params":{"sessionId":session_id,"prompt":[{"type":"text","text":"下一条任务"}]}
        }))
        .await;
    loop {
        let message = agent.next().await;
        if message["id"] == 4 {
            assert_eq!(message["result"]["stopReason"], "end_turn");
            break;
        }
    }
    agent.stop().await;
    model.await.unwrap();
}

#[tokio::test]
async fn closing_stdin_ends_the_idle_server() {
    let (url, model) = mock_model(Vec::new()).await;
    let root = tempfile::tempdir().unwrap();
    let mut agent = Running::start(root, tempfile::tempdir().unwrap(), &url).await;
    initialize(&mut agent).await;
    agent.stop().await;
    model.abort();
}

/// The editor goes away mid-prompt: the prompt is cancelled (its reply still goes
/// out) and the server ends instead of running the task on.
#[tokio::test]
async fn closing_stdin_cancels_the_running_prompt() {
    let (url, model, first_seen) = mock_stalled_first().await;
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().to_path_buf();
    let mut agent = Running::start(root, tempfile::tempdir().unwrap(), &url).await;
    initialize(&mut agent).await;
    agent
        .send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd}}))
        .await;
    let session_id = agent.next().await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    agent
        .send(json!({
            "jsonrpc":"2.0","id":3,"method":"session/prompt",
            "params":{"sessionId":session_id,"prompt":[{"type":"text","text":"一条卡住的任务"}]}
        }))
        .await;
    tokio::time::timeout(Duration::from_secs(20), first_seen)
        .await
        .unwrap()
        .unwrap();
    agent.close_input();
    loop {
        let message = agent.next().await;
        if message["id"] == 3 {
            assert_eq!(message["result"]["stopReason"], "cancelled", "{message}");
            break;
        }
    }
    agent.stop().await;
    model.abort();
}

#[tokio::test]
async fn ac8_load_replays_user_tool_and_assistant_history_in_order() {
    let (url, model) = mock_model(vec![
        tools_response(&[("read-history", "read", json!({"path":"story.txt"}))]),
        text_response("历史已恢复。"),
    ])
    .await;
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("story.txt"), "story-content").unwrap();
    let cwd = root.path().to_path_buf();
    let data = tempfile::tempdir().unwrap();
    let mut agent = Running::start(root, data, &url).await;
    initialize(&mut agent).await;
    agent
        .send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd}}))
        .await;
    let session_id = agent.next().await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    agent
        .send(json!({
            "jsonrpc":"2.0","id":3,"method":"session/prompt",
            "params":{"sessionId":session_id,"prompt":[{"type":"text","text":"读故事"}]}
        }))
        .await;
    loop {
        if agent.next().await["id"] == 3 {
            break;
        }
    }
    let (root, data) = agent.stop().await;
    model.await.unwrap();

    let (url, model) = mock_model(Vec::new()).await;
    let mut restored = Running::start(root, data, &url).await;
    initialize(&mut restored).await;
    restored
        .send(json!({
            "jsonrpc":"2.0","id":2,"method":"session/load",
            "params":{"cwd":restored._root.path(),"sessionId":session_id,"mcpServers":[]}
        }))
        .await;
    let mut history = Vec::new();
    loop {
        let message = restored.next().await;
        if message["method"] == "session/update" {
            history.push(message["params"]["update"]["sessionUpdate"].clone());
        }
        if message["id"] == 2 {
            assert!(message.get("result").is_some());
            break;
        }
    }
    assert_eq!(
        history,
        [
            "user_message_chunk",
            "tool_call",
            "tool_call_update",
            "agent_message_chunk"
        ]
    );
    restored.stop().await;
    model.await.unwrap();
}

#[tokio::test]
async fn ac11_protocol_errors_do_not_terminate_the_connection() {
    let (url, model) = mock_model(Vec::new()).await;
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().to_path_buf();
    let mut agent = Running::start(root, tempfile::tempdir().unwrap(), &url).await;

    agent
        .send(json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{}}))
        .await;
    assert_eq!(agent.next().await["error"]["code"], -32600);
    agent.write_raw(b"{broken json\n").await;
    assert_eq!(agent.next().await["error"]["code"], -32700);
    assert!(initialize(&mut agent).await.get("result").is_some());
    agent
        .send(json!({"jsonrpc":"2.0","id":4,"method":"unknown/method","params":{}}))
        .await;
    assert_eq!(agent.next().await["error"]["code"], -32601);
    agent
        .send(json!({
            "jsonrpc":"2.0","id":5,"method":"session/new",
            "params":{"cwd":"relative/path"}
        }))
        .await;
    assert_eq!(agent.next().await["error"]["code"], -32602);
    agent
        .send(json!({
            "jsonrpc":"2.0","id":6,"method":"session/load",
            "params":{"cwd":cwd,"sessionId":"00000000000000000000000000000000"}
        }))
        .await;
    assert_eq!(agent.next().await["error"]["code"], -32002);
    agent
        .send(json!({
            "jsonrpc":"2.0","id":7,"method":"session/prompt",
            "params":{
                "sessionId":"00000000000000000000000000000000",
                "prompt":[{"type":"text","text":"not found"}]
            }
        }))
        .await;
    assert_eq!(agent.next().await["error"]["code"], -32002);
    agent.stop().await;
    model.await.unwrap();
}

#[tokio::test]
async fn acp_rejects_invalid_protocol_versions() {
    let mut agent = Running::start(
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        "http://127.0.0.1:1",
    )
    .await;
    for version in [json!(65536), json!(-1), json!("1"), json!(1.5), Value::Null] {
        let mut request = init_request();
        request["params"]["protocolVersion"] = version;
        agent.send(request).await;
        assert_eq!(agent.next().await["error"]["code"], -32602);
    }
    agent.stop().await;
}

#[tokio::test]
async fn acp_negotiates_uint16_protocol_versions() {
    for version in [0, 1, 2, 65535] {
        let mut agent = Running::start(
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            "http://127.0.0.1:1",
        )
        .await;
        let mut request = init_request();
        request["params"]["protocolVersion"] = json!(version);
        agent.send(request).await;
        assert_eq!(agent.next().await["result"]["protocolVersion"], 1);
        agent.stop().await;
    }
}

const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

async fn prompt(agent: &mut Running, session: &Value, blocks: Value) -> Value {
    agent
        .send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt",
        "params":{"sessionId":session,"prompt":blocks}}))
        .await;
    loop {
        let message = agent.next().await;
        if message["id"] == 3 {
            return message;
        }
    }
}

#[tokio::test]
async fn acp_images_and_blobs_reach_vision_and_replay_as_placeholders() {
    let (url, model) = mock_model(vec![text_response("收到"); 3]).await;
    let mut agent = Running::start_inner(
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        &url,
        "bypass",
        false,
        "gpt-4o",
    )
    .await;
    initialize(&mut agent).await;
    agent.send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":agent._root.path()}})).await;
    let session = agent.next().await["result"]["sessionId"].clone();
    let image = json!({"type":"image","mimeType":"image/jpeg","data":PNG});
    for blocks in [
        json!([{"type":"text","text":"看图"},image]),
        json!([image]),
        json!([{"type":"resource","resource":{"uri":"file:///pixel.png","blob":PNG}},
            {"type":"resource","resource":{"uri":"file:///note","blob":"aGVsbG8="}}]),
    ] {
        let reply = prompt(&mut agent, &session, blocks).await;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    }
    let requests = model.await.unwrap();
    for (request, expected) in requests.iter().zip([
        "看图",
        "See the attached files.",
        "Resource file:///pixel.png",
    ]) {
        let parts = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["role"] == "user")
            .unwrap()["content"]
            .as_array()
            .unwrap();
        assert!(
            parts
                .iter()
                .any(|part| part["image_url"]["url"] == format!("data:image/png;base64,{PNG}"))
        );
        assert!(parts.iter().any(|part| {
            part["text"]
                .as_str()
                .is_some_and(|text| text.contains(expected))
        }));
    }
    assert!(
        requests[2]["messages"]
            .to_string()
            .contains("file:///note:\\nhello")
    );
    let (root, data) = agent.stop().await;
    let mut restored = Running::start(root, data, &url).await;
    initialize(&mut restored).await;
    restored.send(json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"cwd":restored._root.path(),"sessionId":session}})).await;
    let mut count = 0;
    loop {
        let message = restored.next().await;
        assert!(!message.to_string().contains(PNG));
        if message["id"] == 2 {
            assert!(message.get("result").is_some());
            break;
        }
        if message["params"]["update"]["content"]["text"] == "[图片 image/png]" {
            count += 1;
        }
    }
    assert_eq!(count, 3);
    restored.stop().await;
}

#[tokio::test]
async fn acp_bad_blocks_reject_the_entire_prompt_before_nonvision_fallback() {
    let (url, model) = mock_model(vec![text_response("收到")]).await;
    let mut agent = Running::start(
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        &url,
    )
    .await;
    initialize(&mut agent).await;
    agent.send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":agent._root.path()}})).await;
    let session = agent.next().await["result"]["sessionId"].clone();
    for bad in [
        json!({"type":"image","data":"%%%"}),
        json!({"type":"image","data":"aGVsbG8="}),
        json!({"type":"image","data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwC"}),
        json!({"type":"resource","resource":{"uri":"file:///bad","blob":"YQBi"}}),
        json!({"type":"resource","resource":{"uri":"file:///bad","blob":"/w=="}}),
        json!({"type":"resource","resource":{"uri":"file:///bad"}}),
        json!({"type":"audio"}),
    ] {
        let reply = prompt(
            &mut agent,
            &session,
            json!([{"type":"text","text":"DO-NOT-SEND"},bad]),
        )
        .await;
        assert_eq!(reply["error"]["code"], -32602, "{reply}");
        let reason = reply["error"]["message"].as_str().unwrap();
        assert!(
            reason.contains('2') && reason.contains(bad["type"].as_str().unwrap()),
            "{reason}"
        );
        if bad["type"] == "resource" {
            assert!(reason.contains("file:///bad"));
        }
        assert!(!model.is_finished());
    }
    let reply = prompt(
        &mut agent,
        &session,
        json!([{"type":"image","data":PNG,"mimeType":"image/png"}]),
    )
    .await;
    assert_eq!(reply["result"]["stopReason"], "end_turn");
    let messages = model.await.unwrap()[0]["messages"].to_string();
    assert!(
        messages.contains("image omitted")
            && !messages.contains(PNG)
            && !messages.contains("DO-NOT-SEND")
    );
    agent.stop().await;
}

#[tokio::test]
async fn ac12_resource_links_and_embedded_text_reach_the_model() {
    let (url, model) = mock_model(vec![text_response("资源已收到。")]).await;
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().to_path_buf();
    std::fs::write(cwd.join("local.txt"), "MUST-NOT-ATTACH").unwrap();
    let mut agent = Running::start(root, tempfile::tempdir().unwrap(), &url).await;
    initialize(&mut agent).await;
    agent
        .send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd}}))
        .await;
    let session_id = agent.next().await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    agent
        .send(json!({
            "jsonrpc":"2.0","id":3,"method":"session/prompt",
            "params":{
                "sessionId":session_id,
                "prompt":[
                    {"type":"resource_link","uri":"https://example.test/guide"},
                    {"type":"resource","resource":{"uri":"file:///embedded.txt","text":"embedded payload @local.txt"}}
                ]
            }
        }))
        .await;
    loop {
        let message = agent.next().await;
        if message["id"] == 3 {
            assert_eq!(message["result"]["stopReason"], "end_turn");
            break;
        }
    }
    let requests = model.await.unwrap();
    let serialized = requests[0]["messages"].to_string();
    assert!(serialized.contains("https://example.test/guide"));
    assert!(serialized.contains("embedded payload @local.txt"));
    assert!(!serialized.contains("MUST-NOT-ATTACH"));
    agent.stop().await;
}

#[tokio::test]
async fn ac10_sessions_in_one_workspace_keep_separate_model_contexts() {
    let (url, model) = mock_model(vec![
        text_response("第一条会话完成。"),
        text_response("第二条会话完成。"),
    ])
    .await;
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().to_path_buf();
    let mut agent = Running::start(root, tempfile::tempdir().unwrap(), &url).await;
    initialize(&mut agent).await;
    agent
        .send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd}}))
        .await;
    let first = agent.next().await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    agent
        .send(json!({"jsonrpc":"2.0","id":3,"method":"session/new","params":{"cwd":cwd}}))
        .await;
    let second = agent.next().await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(first, second);

    agent
        .send(json!({
            "jsonrpc":"2.0","id":4,"method":"session/prompt",
            "params":{"sessionId":first,"prompt":[{"type":"text","text":"FIRST-SESSION-ONLY"}]}
        }))
        .await;
    agent
        .send(json!({
            "jsonrpc":"2.0","id":5,"method":"session/prompt",
            "params":{"sessionId":second,"prompt":[{"type":"text","text":"SECOND-SESSION-ONLY"}]}
        }))
        .await;
    let mut completed = std::collections::HashSet::new();
    while completed.len() < 2 {
        let message = agent.next().await;
        if message["id"] == 4 || message["id"] == 5 {
            assert_eq!(message["result"]["stopReason"], "end_turn");
            completed.insert(message["id"].as_i64().unwrap());
        }
    }
    let requests = model.await.unwrap();
    assert_eq!(requests.len(), 2);
    let request_text: Vec<String> = requests
        .iter()
        .map(|request| request["messages"].to_string())
        .collect();
    assert!(
        request_text
            .iter()
            .any(|text| text.contains("FIRST-SESSION-ONLY"))
    );
    assert!(
        request_text
            .iter()
            .any(|text| text.contains("SECOND-SESSION-ONLY"))
    );
    for text in &request_text {
        assert!(!(text.contains("FIRST-SESSION-ONLY") && text.contains("SECOND-SESSION-ONLY")));
    }
    agent.stop().await;
}

#[tokio::test]
async fn ac9_client_mcp_runs_with_private_environment_without_persisting_it() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("acp_mcp_server.rs");
    let helper = root.path().join(if cfg!(windows) {
        "acp-mcp-server.exe"
    } else {
        "acp-mcp-server"
    });
    std::fs::write(&source, include_str!("../fixtures/acp_mcp_server.rs")).unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let compilation = Command::new(rustc)
        .arg(&source)
        .arg("-o")
        .arg(&helper)
        .output()
        .await
        .unwrap();
    assert!(
        compilation.status.success(),
        "could not compile MCP fixture: {}",
        String::from_utf8_lossy(&compilation.stderr)
    );

    let secret = "acp-mcp-env-value-must-not-leak";
    let replies = vec![
        tools_response(&[(
            "mcp-list",
            "mcp",
            json!({"action":"tools","server":"fixture"}),
        )]),
        tools_response(&[(
            "mcp-call",
            "mcp",
            json!({
                "action":"call",
                "server":"fixture",
                "tool":"get_secret",
                "arguments":{}
            }),
        )]),
        text_response("客户端 MCP 已调用。"),
    ];
    let (url, model, observed) = mock_model_fallback(replies, text_response("验证已完成。")).await;
    let data = tempfile::tempdir().unwrap();
    let cwd = root.path().to_path_buf();
    let mut agent = Running::start(root, data, &url).await;
    initialize(&mut agent).await;
    agent
        .send(json!({
            "jsonrpc":"2.0","id":2,"method":"session/new",
            "params":{
                "cwd":cwd,
                "mcpServers":[{
                    "type":"stdio",
                    "name":"fixture",
                    "command":helper.to_string_lossy(),
                    "args":[],
                    "env":[{"name":"ACP_MCP_SECRET","value":secret}]
                }]
            }
        }))
        .await;
    let session_id = agent.next().await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    agent
        .send(json!({
            "jsonrpc":"2.0","id":3,"method":"session/prompt",
            "params":{"sessionId":session_id,"prompt":[{"type":"text","text":"调用 MCP 工具"}]}
        }))
        .await;
    loop {
        let message = agent.next().await;
        assert!(
            !message.to_string().contains(secret),
            "MCP environment secret appeared in ACP stdout"
        );
        if message["id"] == 3 {
            assert_eq!(message["result"]["stopReason"], "end_turn");
            break;
        }
    }
    model.abort();
    let _ = model.await;
    let requests = observed.lock().unwrap().clone();
    assert!(requests.len() >= 3);
    let request_text: Vec<String> = requests
        .iter()
        .map(|request| request["messages"].to_string())
        .collect();
    assert!(request_text.iter().any(|text| text.contains("get_secret")));
    assert!(
        request_text
            .iter()
            .any(|text| text.contains("mcp-result-with-environment"))
    );
    assert!(
        !requests
            .iter()
            .any(|request| request.to_string().contains(secret))
    );
    let (root, data) = agent.stop().await;
    assert_no_secret_in_files(root.path(), secret);
    assert_no_secret_in_files(data.path(), secret);
}

#[tokio::test]
async fn acp_stall_emits_an_explanation_and_finishes_the_prompt_turn() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(
        data.path().join("config.json"),
        json!({"stall_rounds":2}).to_string(),
    )
    .unwrap();
    let repeated_calls: Vec<String> = (0..12)
        .map(|index| {
            tools_response(&[(
                &format!("stalled-read-{index}"),
                "read",
                json!({"path":"missing-acp-file.txt"}),
            )])
        })
        .collect();
    let (url, model, _) =
        mock_model_fallback(repeated_calls, text_response("任务已停下并总结。")).await;
    let cwd = root.path().to_path_buf();
    let mut agent = Running::start(root, data, &url).await;
    initialize(&mut agent).await;
    agent
        .send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd}}))
        .await;
    let session_id = agent.next().await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    agent
        .send(json!({
            "jsonrpc":"2.0","id":3,"method":"session/prompt",
            "params":{"sessionId":session_id,"prompt":[{"type":"text","text":"重复读取缺失文件"}]}
        }))
        .await;
    let mut saw_stall_notice = false;
    loop {
        let message = agent.next().await;
        if message["method"] == "session/update"
            && message["params"]["update"]["content"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("连续无进展"))
        {
            saw_stall_notice = true;
        }
        if message["id"] == 3 {
            assert_eq!(message["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert!(saw_stall_notice);
    model.abort();
    let _ = model.await;
    agent.stop().await;
}

fn assert_no_secret_in_files(directory: &std::path::Path, secret: &str) {
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            assert_no_secret_in_files(&path, secret);
        } else {
            let contents = std::fs::read(&path).unwrap();
            assert!(
                !String::from_utf8_lossy(&contents).contains(secret),
                "MCP environment secret persisted to a file"
            );
        }
    }
}
