//! Model capabilities through the CLI: routing, fallback, key pool, live
//! switching, attachments, images, caching and context-overflow recovery.

use crate::common;
use std::{path::Path, time::Duration};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    process::Command,
};

struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: String,
}

fn ok(body: String) -> Reply {
    Reply {
        status: 200,
        headers: Vec::new(),
        body,
    }
}

fn status(status: u16, body: &str) -> Reply {
    Reply {
        status,
        headers: Vec::new(),
        body: body.into(),
    }
}

/// The server reads the request and closes the connection without answering.
const RESET: u16 = 0;

fn reset() -> Reply {
    status(RESET, "")
}

struct Seen {
    headers: String,
    body: Value,
}

async fn mock_server(replies: Vec<Reply>) -> (String, tokio::task::JoinHandle<Vec<Seen>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let mut seen = Vec::new();
        for reply in replies {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(30), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut request = Vec::new();
            let body_start;
            loop {
                let mut chunk = [0_u8; 8192];
                let size = socket.read(&mut chunk).await.unwrap();
                assert!(size > 0);
                request.extend_from_slice(&chunk[..size]);
                if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                    body_start = end + 4;
                    break;
                }
            }
            let headers = std::str::from_utf8(&request[..body_start])
                .unwrap()
                .to_ascii_lowercase();
            let length: usize = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    (name == "content-length").then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            while request.len() < body_start + length {
                let mut chunk = [0_u8; 8192];
                let size = socket.read(&mut chunk).await.unwrap();
                assert!(size > 0);
                request.extend_from_slice(&chunk[..size]);
            }
            seen.push(Seen {
                headers,
                body: serde_json::from_slice(&request[body_start..body_start + length]).unwrap(),
            });
            if reply.status == RESET {
                drop(socket);
                continue;
            }
            let content_type = if reply.status == 200 {
                "text/event-stream"
            } else {
                "application/json"
            };
            let mut head = format!(
                "HTTP/1.1 {} X\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
                reply.status,
                reply.body.len()
            );
            for (name, value) in &reply.headers {
                head.push_str(&format!("{name}: {value}\r\n"));
            }
            head.push_str("\r\n");
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(reply.body.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        }
        seen
    });
    (format!("http://{address}/v1"), task)
}

fn openai(delta: Value, reason: &str) -> String {
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"delta":delta,"finish_reason":reason}]}),
        json!({"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":10}})
    )
}

fn text(content: &str) -> Reply {
    ok(openai(json!({"content":content}), "stop"))
}

fn call(name: &str, arguments: Value) -> Reply {
    ok(openai(
        json!({"tool_calls":[{"index":0,"id":name,"type":"function",
            "function":{"name":name,"arguments":arguments.to_string()}}]}),
        "tool_calls",
    ))
}

/// A cove command with an isolated data directory and no inherited settings.
fn cove(root: &Path, data: &Path) -> Command {
    let mut command = Command::new(common::exe());
    command
        .args(["--permission", "auto", "--timeout", "30"])
        .arg("--cwd")
        .arg(root)
        .arg("--data-dir")
        .arg(data);
    for name in [
        "COVE_API_KEY",
        "COVE_MODEL",
        "COVE_PROVIDER",
        "COVE_BASE_URL",
        "COVE_PROFILE",
        "COVE_CONFIG",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "DEEPSEEK_API_KEY",
    ] {
        command.env_remove(name);
    }
    command.env("COVE_NO_SETUP", "1");
    command.kill_on_drop(true);
    command
}

fn write_config(data: &Path, config: Value) {
    std::fs::write(data.join("config.json"), config.to_string()).unwrap();
}

#[tokio::test]
async fn responses_round_trip_preserves_order_and_parallel_call_ids() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("a.txt"), "first-probe").unwrap();
    std::fs::write(root.path().join("b.txt"), "second-probe").unwrap();
    let message = |text: &str| {
        json!({
            "type":"message","role":"assistant","content":[{"type":"output_text","text":text}]
        })
    };
    let call = |id: &str, path: &str| {
        json!({
            "type":"function_call","id":format!("fc_{id}"),"call_id":id,"name":"read",
            "arguments":json!({"path":path}).to_string(),"status":"completed"
        })
    };
    let reply = |output: Value, text: &str| {
        let delta = json!({"type":"response.output_text.delta","output_index":0,"delta":text});
        let terminal = json!({"type":"response.completed","response":{
            "status":"completed","output":output,"usage":{"input_tokens":100,"output_tokens":7,
            "input_tokens_details":{"cached_tokens":64}}
        }});
        ok(format!(
            "data: {delta}\n\nevent: response.completed\ndata: {terminal}\n\n"
        ))
    };
    let (url, server) = mock_server(vec![
        reply(
            json!([
                message("checking"),
                {"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"opaque"},
                call("one","a.txt"),call("two","b.txt"),message("waiting")
            ]),
            "checking",
        ),
        reply(json!([message("done-probe")]), "done-probe"),
    ])
    .await;
    write_config(
        data.path(),
        json!({
            "provider":{"name":"openai-responses","base_url":format!("{url}/responses"),"api_key":"test-key"},
            "model":"gpt-6.3-astra","effort":"high"
        }),
    );
    let mut command = cove(root.path(), data.path());
    command.args(["-p", "Read a.txt and b.txt"]);
    let output = run(command, None).await;
    assert_success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("done-probe"));
    let seen = server.await.unwrap();
    assert!(seen[0].headers.starts_with("post /v1/responses "));
    assert!(seen[0].headers.contains("authorization: bearer test-key"));
    let body = &seen[0].body;
    assert_eq!(body["store"], false);
    assert_eq!(body["stream"], true);
    assert_eq!(body["reasoning"]["effort"], "high");
    assert!(body["instructions"].is_string() && body["max_output_tokens"].is_number());
    for key in ["messages", "max_tokens", "max_completion_tokens"] {
        assert!(body.get(key).is_none());
    }
    let tools = body["tools"].as_array().unwrap();
    assert!(
        !tools.is_empty()
            && tools
                .iter()
                .all(|t| t["strict"] == false && t["name"].is_string())
    );
    let input = seen[1].body["input"].as_array().unwrap();
    let start = input
        .iter()
        .position(|item| item["content"] == "checking")
        .unwrap();
    let items = &input[start..];
    assert_eq!(
        items[1],
        json!({"type":"reasoning","summary":[],"encrypted_content":"opaque"})
    );
    assert_eq!(items[4]["content"], "waiting");
    for (n, id, text) in [(0, "one", "first-probe"), (1, "two", "second-probe")] {
        assert_eq!(items[2 + n]["type"], "function_call");
        assert_eq!(items[2 + n]["call_id"], id);
        assert_eq!(items[5 + n]["type"], "function_call_output");
        assert_eq!(items[5 + n]["call_id"], id);
        assert!(items[5 + n]["output"].as_str().unwrap().contains(text));
    }
}

#[tokio::test]
async fn million_window_compaction_handles_stream_truncation_and_success() {
    use cove::{
        domain::{Block, Message, Role},
        session::{Session, Store},
    };

    for protocol in ["openai", "anthropic"] {
        let root = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let mut session = Session::new(
            root.path().canonicalize().unwrap(),
            protocol.into(),
            "mock-model".into(),
            None,
        );
        session.current_request = "Keep the exact current requirement".into();
        let old_text = "context ".repeat(1000);
        for index in 0..240 {
            session.messages.push(Message {
                role: if index % 2 == 0 {
                    Role::User
                } else {
                    Role::Assistant
                },
                blocks: vec![Block::Text(old_text.clone())],
                origin: cove::domain::Origin::Unknown,
            });
        }
        session
            .messages
            .push(Message::user(session.current_request.clone()));
        session.messages.push(Message {
            role: Role::Assistant,
            blocks: vec![Block::Text("recent response".into())],
            origin: cove::domain::Origin::Unknown,
        });
        let store = Store::open(data.path()).unwrap();
        store.flush(&session).unwrap();
        let summary = "summary ".repeat(1500);
        let replies = if protocol == "anthropic" {
            let stream = |content: &str, reason: &str| {
                [
                json!({"type":"message_start","message":{"usage":{"input_tokens":640000}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":content}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":reason},"usage":{"output_tokens":4096}}),
                json!({"type":"message_stop"}),
            ].iter().map(|value| format!("data: {value}\n\n")).collect::<String>()
            };
            vec![
                ok(stream("partial summary", "max_tokens")),
                ok(stream(&summary, "end_turn")),
            ]
        } else {
            vec![
                ok(openai(json!({"content":"partial summary"}), "length")),
                text(&summary),
            ]
        };
        let (url, server) = mock_server(replies).await;
        let mut command = cove(root.path(), data.path());
        command.args([
            "--provider",
            protocol,
            "--model",
            "mock-model",
            "--base-url",
            &url,
            "--context-window",
            "1000000",
            "--max-output-tokens",
            "64000",
            "--resume",
            &session.id,
        ]);
        command.env("COVE_API_KEY", "test-only-not-a-real-key");
        command.env("ANTHROPIC_API_KEY", "test-only-not-a-real-key");
        let output = run(command, Some("/compact\n/compact\n/exit\n")).await;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert!(format!("{stdout}\n{stderr}").contains("输出上限 8192"));
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests
                .iter()
                .all(|request| request.body["max_tokens"] == 8192)
        );
        assert!(requests[0].body.to_string().len() > 1_800_000);
        let saved = store.load(&session.id).unwrap();
        assert_eq!(saved.compactions, 1);
        assert!(saved.messages.iter().any(|message| message.blocks.iter().any(|block| matches!(block, Block::Text(text) if text.contains(&summary) && text.contains("Keep the exact current requirement")))));
    }
}

async fn run(mut command: Command, stdin: Option<&str>) -> std::process::Output {
    command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    if let Some(text) = stdin {
        input.write_all(text.as_bytes()).await.unwrap();
    }
    drop(input);
    tokio::time::timeout(Duration::from_secs(60), child.wait_with_output())
        .await
        .unwrap()
        .unwrap()
}

fn assert_success(output: &std::process::Output) {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn png(width: u32, height: u32) -> Vec<u8> {
    let image = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
        width,
        height,
        image::Rgb([1, 2, 3]),
    ));
    let mut bytes = Vec::new();
    image
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
    bytes
}

fn routed_config(url: &str) -> Value {
    json!({
        "model": "premium-model",
        "model_fast": "fast-model",
        "provider": {"name": "openai", "api_key": "k-test", "base_url": url}
    })
}

#[tokio::test]
async fn simple_tasks_route_to_the_fast_model_and_complex_ones_to_premium() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let (url, server) = mock_server(vec![text("listed"), text("refactored")]).await;
    write_config(data.path(), routed_config(&url));
    let output = run(
        cove(root.path(), data.path()),
        Some("list the files\nrefactor the parser module\n/exit\n"),
    )
    .await;
    assert_success(&output);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("简单任务，交给快速模型 fast-model"),
        "{stderr}"
    );
    assert!(!stderr.contains("交给快速模型 premium-model"), "{stderr}");
    let seen = server.await.unwrap();
    assert_eq!(seen[0].body["model"], "fast-model");
    assert_eq!(seen[1].body["model"], "premium-model");
}

#[tokio::test]
async fn a_missing_fast_model_falls_back_to_the_main_model() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let (url, server) = mock_server(vec![
        status(
            404,
            r#"{"error":{"message":"model fast-model does not exist"}}"#,
        ),
        text("answered by premium"),
    ])
    .await;
    write_config(data.path(), routed_config(&url));
    let mut command = cove(root.path(), data.path());
    command.args(["-p", "say hi"]);
    let output = run(command, None).await;
    assert_success(&output);
    assert!(String::from_utf8_lossy(&output.stderr).contains("改用 premium-model 继续"));
    let seen = server.await.unwrap();
    assert_eq!(seen[0].body["model"], "fast-model");
    assert_eq!(seen[1].body["model"], "premium-model");
}

#[tokio::test]
async fn the_key_pool_skips_rejected_and_rate_limited_keys() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let (url, server) = mock_server(vec![
        status(401, r#"{"error":{"message":"invalid key"}}"#),
        Reply {
            status: 429,
            headers: vec![("retry-after", "30".into())],
            body: r#"{"error":{"message":"slow down"}}"#.into(),
        },
        text("third key works"),
    ])
    .await;
    write_config(
        data.path(),
        json!({"model":"m","provider":{"name":"openai","api_keys":["key-one","key-two","key-three"],"base_url":url}}),
    );
    let mut command = cove(root.path(), data.path());
    command.args(["-p", "hello"]);
    let started = std::time::Instant::now();
    let output = run(command, None).await;
    assert_success(&output);
    // No 30 s wait: the rate-limited key rests while another key is used.
    assert!(started.elapsed() < Duration::from_secs(25));
    let seen = server.await.unwrap();
    assert!(seen[0].headers.contains("authorization: bearer key-one"));
    assert!(seen[1].headers.contains("authorization: bearer key-two"));
    assert!(seen[2].headers.contains("authorization: bearer key-three"));
}

#[tokio::test]
async fn failed_request_can_continue_and_keeps_its_cost() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let (url, server) = mock_server(vec![
        status(401, r#"{"error":{"message":"request rejected"}}"#),
        text("task continued"),
    ])
    .await;
    let mut command = cove(root.path(), data.path());
    command
        .args([
            "--provider",
            "openai",
            "--model",
            "test-model",
            "--base-url",
            &url,
            "--input-price",
            "1000",
            "--output-price",
            "1000",
            "--no-auto",
        ])
        .env("COVE_API_KEY", "test-key");
    let output = run(
        command,
        Some("original task\n/continue 1\n/status usage\n/exit\n"),
    )
    .await;
    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("总花费") && stdout.contains("$0.03"),
        "{stdout}"
    );
    assert!(stdout.contains("task continued"), "{stdout}");
    let seen = server.await.unwrap();
    assert_eq!(seen.len(), 2);
    assert!(seen[1].body.to_string().contains("original task"));
}

#[tokio::test]
async fn live_model_and_config_changes_apply_and_are_saved() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let (url, server) = mock_server(vec![text("one"), text("two")]).await;
    let mut command = cove(root.path(), data.path());
    command
        .args([
            "--provider",
            "openai",
            "--model",
            "start-model",
            "--base-url",
            &url,
        ])
        .env("COVE_API_KEY", "env-key-123456789");
    let output = run(
        command,
        Some("/model other-model\nfirst\n/config max_output_tokens 321\n/config system Prefer tabs.\n/config api_key\nsecond\n/model\n/exit\n"),
    )
    .await;
    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("env-****6789"), "{stdout}");
    assert!(!stdout.contains("env-key-123456789"));
    let seen = server.await.unwrap();
    assert_eq!(seen[0].body["model"], "other-model");
    assert_eq!(seen[1].body["max_tokens"], 321);
    assert!(seen[1].body.to_string().contains("Prefer tabs."));
    let saved: Value =
        serde_json::from_slice(&std::fs::read(data.path().join("config.json")).unwrap()).unwrap();
    assert_eq!(saved["model"], "other-model");
    assert_eq!(saved["max_output_tokens"], 321);
    assert_eq!(saved["system_prompt"], "Prefer tabs.");
    assert_eq!(saved["provider"]["name"], "openai");
    // The environment key is never written to the file.
    assert!(saved["provider"].get("api_key").is_none());
}

#[tokio::test]
async fn system_prompt_updates_its_existing_scope() {
    for has_override in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let mut profile =
            json!({"model":"mock-model", "provider":{"name":"openai", "api_key":"test-key"}});
        if has_override {
            profile["system_prompt"] = json!("profile instruction");
        }
        write_config(
            data.path(),
            json!({
                "active_profile":"a",
                "system_prompt":"shared instruction",
                "profiles":{"a":profile}
            }),
        );
        let output = run(
            cove(root.path(), data.path()),
            Some("/config system updated instruction\n/exit\n"),
        )
        .await;
        assert_success(&output);
        let saved: Value =
            serde_json::from_slice(&std::fs::read(data.path().join("config.json")).unwrap())
                .unwrap();
        if has_override {
            assert_eq!(saved["system_prompt"], "shared instruction");
            assert_eq!(
                saved["profiles"]["a"]["system_prompt"],
                "updated instruction"
            );
        } else {
            assert_eq!(saved["system_prompt"], "updated instruction");
            assert!(saved["profiles"]["a"].get("system_prompt").is_none());
        }
    }
}

#[tokio::test]
async fn saved_profile_inherits_values_equal_to_root() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let (url, server) = mock_server(vec![text("inherited")]).await;
    write_config(
        data.path(),
        json!({
            "model": "original-model",
            "provider": {"name": "openai", "api_key": "test-key", "base_url": url},
            "system_prompt": "original instruction",
            "show_reasoning": false
        }),
    );
    let output = run(
        cove(root.path(), data.path()),
        Some("/model profile save copy\n/exit\n"),
    )
    .await;
    assert_success(&output);
    let mut saved: Value =
        serde_json::from_slice(&std::fs::read(data.path().join("config.json")).unwrap()).unwrap();
    assert_eq!(saved["profiles"]["copy"], json!({}));
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("会跟随根配置变化"),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    saved["model"] = json!("updated-model");
    saved["system_prompt"] = json!("updated instruction");
    write_config(data.path(), saved);
    let output = run(
        cove(root.path(), data.path()),
        Some("/model profile switch copy\nhello\n/exit\n"),
    )
    .await;
    assert_success(&output);
    let seen = server.await.unwrap();
    assert_eq!(seen[0].body["model"], "updated-model");
    assert!(seen[0].body.to_string().contains("updated instruction"));
    assert!(!seen[0].body.to_string().contains("original instruction"));
}

#[tokio::test]
async fn saved_profile_keeps_profile_specific_global_settings() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    write_config(
        data.path(),
        json!({"active_profile":"a", "profiles":{"a":{
            "model":"mock-model",
            "provider":{"name":"openai", "api_key":"test-key"},
            "mcp_servers":{"remote":{"type":"http", "url":"https://example.com"}},
            "model_context_windows":{"mock-model":123456},
            "done_verify_commands":[]
        }}}),
    );
    let output = run(
        cove(root.path(), data.path()),
        Some("/model profile save copy\n/exit\n"),
    )
    .await;
    assert_success(&output);
    let saved: Value =
        serde_json::from_slice(&std::fs::read(data.path().join("config.json")).unwrap()).unwrap();
    assert_eq!(saved["profiles"]["copy"], saved["profiles"]["a"]);
    assert!(saved.get("mcp_servers").is_none());
}

#[tokio::test]
async fn profile_turn_limit_controls_the_second_request_cold_and_live() {
    for (cold, switch, override_turns, has_tools) in [
        (false, false, None, true),
        (true, false, None, false),
        (false, true, None, false),
        (false, true, Some("0"), true),
    ] {
        let root = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let (url, server) =
            mock_server(vec![call("glob", json!({"pattern":"*.rs"})), text("done")]).await;
        write_config(
            data.path(),
            json!({
                "provider":{"name":"openai","api_key":"test","base_url":url},
                "model":"base-model","max_iterations":5,
                "profiles":{"short":{"model":"short-model","max_iterations":1,
                    "max_background_agents":2}}
            }),
        );
        let mut command = cove(root.path(), data.path());
        if cold {
            command.args(["--profile", "short"]);
        }
        if let Some(turns) = override_turns {
            command.args(["--max-turns", turns]);
        }
        let input = if switch {
            "/model profile switch short\nlist files\n/exit\n"
        } else {
            "list files\n/exit\n"
        };
        let output = run(command, Some(input)).await;
        assert_success(&output);
        if switch {
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.contains("重启") && stdout.contains("max_background_agents"),
                "{stdout}"
            );
        }
        let seen = server.await.unwrap();
        assert_eq!(
            seen[0].body["model"],
            if cold || switch {
                "short-model"
            } else {
                "base-model"
            }
        );
        let tools = |request: &Seen| {
            request.body["tools"]
                .as_array()
                .is_some_and(|tools| !tools.is_empty())
        };
        assert!(tools(&seen[0]));
        assert_eq!(
            tools(&seen[1]),
            has_tools,
            "cold={cold} switch={switch} override={override_turns:?}"
        );
    }
}

#[tokio::test]
async fn profile_switch_updates_new_explore_agents_model_and_limit() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let (url, server) = mock_server(vec![
        call(
            "agent",
            json!({"description":"find files","prompt":"find Rust files","type":"explore"}),
        ),
        call("glob", json!({"pattern":"*.rs"})),
        text("no files"),
        text("done"),
    ])
    .await;
    write_config(
        data.path(),
        json!({
            "provider":{"name":"openai","api_key":"test","base_url":url},
            "model":"base-model","model_fast":"cheap-model","subagent_max_iterations":5,
            "profiles":{"short":{"model":"main-model","subagent_max_iterations":1,"explore_model":"main"}}
        }),
    );
    let output = run(
        cove(root.path(), data.path()),
        Some("/model profile switch short\n/model next main\nfind Rust files\n/exit\n"),
    )
    .await;
    assert_success(&output);
    let seen = server.await.unwrap();
    assert_eq!(seen[1].body["model"], "main-model");
    assert!(
        seen[1].body["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty())
    );
    assert!(seen[2].body["tools"].as_array().is_none_or(Vec::is_empty));
    assert!(
        seen[3].body["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty())
    );
}

#[tokio::test]
async fn profiles_can_be_saved_switched_and_shown_redacted() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let (url, server) = mock_server(vec![text("from work")]).await;
    write_config(
        data.path(),
        json!({
            "model": "home-model",
            "provider": {"name": "openai", "api_key": "secret-key-0123456789", "base_url": url},
            "profiles": {"work": {"model": "work-model", "provider": {"name": "openai", "api_key": "work-key-0123456789", "base_url": url}}}
        }),
    );
    let output = run(
        cove(root.path(), data.path()),
        Some("/model profile save copy\n/model profile show work\n/model profile switch work\n/model profile list\nhello\n/exit\n"),
    )
    .await;
    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("work****6789") && !stdout.contains("work-key-0123456789"),
        "{stdout}"
    );
    assert!(stdout.contains("* work"), "{stdout}");
    let seen = server.await.unwrap();
    assert_eq!(seen[0].body["model"], "work-model");
    assert!(seen[0].headers.contains("bearer work-key-0123456789"));
    let saved: Value =
        serde_json::from_slice(&std::fs::read(data.path().join("config.json")).unwrap()).unwrap();
    assert_eq!(saved["active_profile"], "work");
    assert_eq!(saved["profiles"]["copy"], json!({}));
}

#[tokio::test]
async fn attachments_send_images_and_text_files_once() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("shot.png"), png(4, 4)).unwrap();
    std::fs::write(root.path().join("notes.txt"), "remember the milk").unwrap();
    let (url, server) = mock_server(vec![text("seen"), text("plain")]).await;
    let mut command = cove(root.path(), data.path());
    command
        .args([
            "--provider",
            "openai",
            "--model",
            "gpt-4o",
            "--base-url",
            &url,
        ])
        .env("COVE_API_KEY", "k");
    let output = run(
        command,
        Some("describe @shot.png please @notes.txt\nand again\n/exit\n"),
    )
    .await;
    assert_success(&output);
    let seen = server.await.unwrap();
    let user = &seen[0].body["messages"][1];
    let parts = user["content"].as_array().unwrap();
    assert!(
        parts[0]["text"]
            .as_str()
            .unwrap()
            .starts_with("describe please")
    );
    let all = user.to_string();
    assert!(all.contains("remember the milk"));
    assert!(all.contains("data:image/png;base64,"));
    // Attachments are consumed by the message they were sent with.
    let last = seen[1].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert!(last["content"].as_str().unwrap().starts_with("and again"));
}

#[tokio::test]
async fn non_vision_models_get_a_note_and_the_read_tool_returns_images() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("chart.png"), png(8, 8)).unwrap();
    let call = ok(openai(
        json!({"tool_calls":[{"index":0,"id":"r1","type":"function","function":{"name":"read","arguments":"{\"path\":\"chart.png\"}"}}]}),
        "tool_calls",
    ));
    let (url, server) = mock_server(vec![call, text("a chart"), text("no vision")]).await;
    let mut command = cove(root.path(), data.path());
    command
        .args([
            "--provider",
            "openai",
            "--model",
            "gpt-4o",
            "--base-url",
            &url,
        ])
        .env("COVE_API_KEY", "k");
    let output = run(
        command,
        Some("look at the chart\n/model deepseek-v4-pro\nagain\n/exit\n"),
    )
    .await;
    assert_success(&output);
    let seen = server.await.unwrap();
    let messages = seen[1].body["messages"].as_array().unwrap();
    let tool = messages.iter().position(|m| m["role"] == "tool").unwrap();
    assert_eq!(messages[tool + 1]["role"], "user");
    assert!(
        messages[tool + 1]
            .to_string()
            .contains("data:image/png;base64,")
    );
    // deepseek-v4-pro cannot see images and no vision model is configured.
    let later = seen[2].body.to_string();
    assert!(!later.contains("data:image/png"));
    assert!(later.contains("image omitted"));
}

#[tokio::test]
async fn anthropic_requests_use_prompt_caching_and_bill_cache_reads() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let frames = [
        json!({"type":"message_start","message":{"usage":{"input_tokens":100,"cache_read_input_tokens":900000,"cache_creation_input_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"hi"}}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":0}}),
        json!({"type":"message_stop"}),
    ];
    let body: String = frames.iter().map(|v| format!("data: {v}\n\n")).collect();
    let (url, server) = mock_server(vec![ok(body)]).await;
    write_config(
        data.path(),
        json!({"model":"claude-sonnet-4-5","thinking":"adaptive","effort":"medium",
               "provider":{"name":"anthropic","api_key":"k","base_url":url}}),
    );
    let output = run(
        cove(root.path(), data.path()),
        Some("hello\n/model\n/exit\n"),
    )
    .await;
    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    // 900k cache reads at $0.30/M plus 100 plain at $3/M, not 900k at $3/M.
    assert!(stdout.contains("cost=$0.2703"), "{stdout}");
    let seen = server.await.unwrap();
    assert!(
        seen[0]
            .headers
            .contains("anthropic-beta: token-efficient-tools-2025-11-18,prompt-caching-2024-07-31")
    );
    assert_eq!(
        seen[0].body["system"][0]["cache_control"]["type"],
        "ephemeral"
    );
    assert_eq!(seen[0].body["thinking"]["type"], "adaptive");
    assert_eq!(seen[0].body["output_config"]["effort"], "medium");
}

#[tokio::test]
async fn effort_is_changed_from_the_console_and_saved() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let frames = [
        json!({"type":"message_start","message":{"usage":{"input_tokens":10}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"hi"}}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
        json!({"type":"message_stop"}),
    ];
    let body: String = frames.iter().map(|v| format!("data: {v}\n\n")).collect();
    let (url, server) = mock_server(vec![ok(body.clone()), ok(body)]).await;
    write_config(
        data.path(),
        json!({"model":"claude-sonnet-4-5","effort":"high",
               "provider":{"name":"anthropic","api_key":"k","base_url":url}}),
    );
    let output = run(
        cove(root.path(), data.path()),
        Some("/config effort medium\nfirst\n/config effort\n/config effort fast\n/config effort default\nsecond\n/exit\n"),
    )
    .await;
    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("effort=medium"), "{stdout}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("low|medium|high|xhigh|max|default"),
        "{stderr}"
    );
    let seen = server.await.unwrap();
    assert_eq!(seen[0].body["output_config"]["effort"], "medium");
    assert!(
        seen[1].body.get("output_config").is_none(),
        "{}",
        seen[1].body
    );
    let saved: Value =
        serde_json::from_slice(&std::fs::read(data.path().join("config.json")).unwrap()).unwrap();
    assert!(saved.get("effort").is_none(), "{saved}");
}

/// An Anthropic stream bills its input at `message_start`. When it is cut off after
/// that and sent again, both attempts are counted: in the session's cost and in the
/// usage ledger, not only the attempt that answered.
#[tokio::test]
async fn a_stream_cut_after_its_usage_still_counts_that_usage() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let frames = |input: u64, whole: bool| -> String {
        let mut frames = vec![
            json!({"type":"message_start","message":{"usage":{"input_tokens":input}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"hi"}}),
        ];
        if whole {
            frames.push(json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":0}}));
            frames.push(json!({"type":"message_stop"}));
        }
        frames.iter().map(|v| format!("data: {v}\n\n")).collect()
    };
    let (url, server) =
        mock_server(vec![ok(frames(1_000_000, false)), ok(frames(100, true))]).await;
    write_config(
        data.path(),
        json!({"model":"claude-sonnet-4-5",
               "provider":{"name":"anthropic","api_key":"k","base_url":url}}),
    );
    let output = run(
        cove(root.path(), data.path()),
        Some("hello\n/model\n/exit\n"),
    )
    .await;
    assert_success(&output);
    assert_eq!(server.await.unwrap().len(), 2);
    // 1M input of the cut attempt at $3/M plus 100 of the whole one.
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("cost=$3.0003"), "{stdout}");
    let ledger: Vec<Value> = std::fs::read_dir(data.path().join("usage"))
        .unwrap()
        .flat_map(|file| {
            std::fs::read_to_string(file.unwrap().path())
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect::<Vec<Value>>()
        })
        .collect();
    let mut inputs: Vec<u64> = ledger
        .iter()
        .filter(|entry| entry["source"] == "session")
        .map(|entry| entry["in"].as_u64().unwrap())
        .collect();
    inputs.sort_unstable();
    assert_eq!(inputs, [100, 1_000_000], "{ledger:?}");
}

#[tokio::test]
async fn a_reply_stream_cut_off_midway_is_requested_again() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let cut = format!(
        "data: {}\n\n",
        json!({"choices":[{"delta":{"content":"partial"},"finish_reason":null}]})
    );
    let (url, server) = mock_server(vec![ok(cut), text("whole answer")]).await;
    let mut command = cove(root.path(), data.path());
    command
        .args([
            "--provider",
            "openai",
            "--model",
            "mock-model",
            "--base-url",
            &url,
        ])
        .env("COVE_API_KEY", "k");
    let output = run(command, Some("hello\n/exit\n")).await;
    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("whole answer"), "{stdout}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("模型服务暂时不可用") && stderr.contains("第 1 次重试"),
        "{stderr}"
    );
    assert_eq!(server.await.unwrap().len(), 2);
}

/// A connection the server closes without a reply fails at once and was never
/// retried: the task ended on the first network blip (2026-12-14 trace).
#[tokio::test]
async fn a_reset_connection_is_requested_again() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let (url, server) = mock_server(vec![reset(), text("whole answer")]).await;
    let mut command = cove(root.path(), data.path());
    command
        .args([
            "--provider",
            "openai",
            "--model",
            "mock-model",
            "--base-url",
            &url,
        ])
        .env("COVE_API_KEY", "k");
    let output = run(command, Some("hello\n/exit\n")).await;
    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("whole answer"), "{stdout}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("模型服务暂时不可用") && stderr.contains("第 1 次重试"),
        "{stderr}"
    );
    assert_eq!(server.await.unwrap().len(), 2);
}

#[tokio::test]
async fn context_overflow_compacts_retries_and_learns_the_window() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let (url, server) = mock_server(vec![
        text("first answer"),
        status(
            400,
            r#"{"error":{"message":"This model's maximum context length is 20000 tokens."}}"#,
        ),
        text("short summary"),
        text("second answer"),
    ])
    .await;
    let mut command = cove(root.path(), data.path());
    command
        .args([
            "--provider",
            "openai",
            "--model",
            "mock-model",
            "--base-url",
            &url,
        ])
        .env("COVE_API_KEY", "k");
    let input = format!("{}\nsecond task\n/exit\n", "describe this: ".repeat(300));
    let output = run(command, Some(&input)).await;
    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("second answer"), "{stdout}");
    let seen = server.await.unwrap();
    assert_eq!(seen.len(), 4);
    assert!(
        seen[2].body["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("Summarize")
    );
    let cache: Value = serde_json::from_slice(
        &std::fs::read(data.path().join("model-context-windows.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        cache[cove::config::model_context_cache_key("openai", &url, "mock-model")],
        20000
    );
}

#[tokio::test]
async fn learned_window_is_saved_outside_user_configuration() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let (url, server) = mock_server(vec![
        text("first answer"),
        status(
            400,
            r#"{"error":{"message":"This model's maximum context length is 20000 tokens."}}"#,
        ),
        text("short summary"),
        text("second answer"),
    ])
    .await;
    let config = json!({
        "active_profile":"a",
        "profiles":{"a":{"model":"mock-model", "provider":{"name":"openai", "api_key":"k", "base_url":url}}}
    });
    write_config(data.path(), config.clone());
    let input = format!("{}\nsecond task\n/exit\n", "describe this: ".repeat(300));
    let output = run(cove(root.path(), data.path()), Some(&input)).await;
    assert_success(&output);
    assert_eq!(server.await.unwrap().len(), 4);
    let saved: Value =
        serde_json::from_slice(&std::fs::read(data.path().join("config.json")).unwrap()).unwrap();
    assert_eq!(saved, config);
    let cache: Value = serde_json::from_slice(
        &std::fs::read(data.path().join("model-context-windows.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        cache[cove::config::model_context_cache_key("openai", &url, "mock-model")],
        20000
    );
}

#[tokio::test]
async fn learned_window_preserves_shared_window_settings() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let (url, server) = mock_server(vec![
        text("first answer"),
        status(
            400,
            r#"{"error":{"message":"This model's maximum context length is 20000 tokens."}}"#,
        ),
        text("short summary"),
        text("second answer"),
    ])
    .await;
    write_config(
        data.path(),
        json!({
            "active_profile":"a",
            "model_context_windows":{"other-model":100000},
            "profiles":{"a":{"model":"mock-model", "provider":{"name":"openai", "api_key":"k", "base_url":url}}}
        }),
    );
    let input = format!("{}\nsecond task\n/exit\n", "describe this: ".repeat(300));
    let output = run(cove(root.path(), data.path()), Some(&input)).await;
    assert_success(&output);
    assert_eq!(server.await.unwrap().len(), 4);
    let saved: Value =
        serde_json::from_slice(&std::fs::read(data.path().join("config.json")).unwrap()).unwrap();
    assert_eq!(saved["model_context_windows"]["other-model"], 100000);
    assert!(saved["model_context_windows"].get("mock-model").is_none());
    let cache: Value = serde_json::from_slice(
        &std::fs::read(data.path().join("model-context-windows.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        cache[cove::config::model_context_cache_key("openai", &url, "mock-model")],
        20000
    );
    assert!(
        saved["profiles"]["a"]
            .get("model_context_windows")
            .is_none()
    );
}

#[tokio::test]
async fn learned_window_does_not_modify_the_selected_profile() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let (url, server) = mock_server(vec![
        text("first answer"),
        status(
            400,
            r#"{"error":{"message":"This model's maximum context length is 20000 tokens."}}"#,
        ),
        text("short summary"),
        text("second answer"),
    ])
    .await;
    let profile =
        json!({"model":"mock-model", "provider":{"name":"openai", "api_key":"k", "base_url":url}});
    write_config(
        data.path(),
        json!({"active_profile":"a", "profiles":{"a":profile,"b":profile}}),
    );
    let input = format!(
        "/model profile switch b\n{}\nsecond task\n/exit\n",
        "describe this: ".repeat(300)
    );
    let output = run(cove(root.path(), data.path()), Some(&input)).await;
    assert_success(&output);
    assert_eq!(server.await.unwrap().len(), 4);
    let saved: Value =
        serde_json::from_slice(&std::fs::read(data.path().join("config.json")).unwrap()).unwrap();
    assert!(
        saved["profiles"]["b"]
            .get("model_context_windows")
            .is_none()
    );
    assert!(saved.get("model_context_windows").is_none());
    assert!(
        saved["profiles"]["a"]
            .get("model_context_windows")
            .is_none()
    );
    let cache: Value = serde_json::from_slice(
        &std::fs::read(data.path().join("model-context-windows.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        cache[cove::config::model_context_cache_key("openai", &url, "mock-model")],
        20000
    );
}

#[tokio::test]
async fn a_session_resumes_on_another_model_and_limits_are_reported() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let limited = Reply {
        status: 200,
        headers: vec![
            ("x-ratelimit-limit-requests", "100".into()),
            ("x-ratelimit-remaining-requests", "99".into()),
            ("x-ratelimit-reset-requests", "30s".into()),
        ],
        body: openai(json!({"content":"first"}), "stop"),
    };
    let (url, server) = mock_server(vec![limited, text("second")]).await;
    let start = |model: &str| {
        let mut command = cove(root.path(), data.path());
        command
            .args(["--provider", "openai", "--model", model, "--base-url", &url])
            .env("COVE_API_KEY", "k");
        command
    };
    let output = run(start("model-a"), Some("hello\n/status limits\n/exit\n")).await;
    assert_success(&output);
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("requests: 99/100 remaining, resets in")
    );
    let id = std::fs::read_dir(data.path().join("sessions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let mut resumed = start("model-b");
    resumed.args(["--resume", &id]);
    let output = run(resumed, Some("again\n/exit\n")).await;
    assert_success(&output);
    let seen = server.await.unwrap();
    assert_eq!(seen[1].body["model"], "model-b");
    // The resumed history from model-a is sent to model-b.
    assert!(seen[1].body.to_string().contains("first"));
}

#[tokio::test]
async fn images_move_to_a_configured_vision_model() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("ui.png"), png(4, 4)).unwrap();
    let (url, server) = mock_server(vec![text("seen")]).await;
    write_config(
        data.path(),
        json!({"model":"deepseek-v4-pro","model_fast":"deepseek-v4-flash",
               "provider":{"name":"deepseek","api_key":"k","base_url":url}}),
    );
    let mut command = cove(root.path(), data.path());
    command.args(["-p", "refactor the layout shown in @ui.png"]);
    let output = run(command, None).await;
    assert_success(&output);
    let seen = server.await.unwrap();
    // "refactor" routes to the premium model, which cannot see; the image goes to flash.
    assert_eq!(seen[0].body["model"], "deepseek-v4-flash");
    assert!(seen[0].body.to_string().contains("data:image/png;base64,"));
}

/// The fast model is the only one that can see the task's images. A failed
/// verification must not "escalate" to the main model: the next request would go
/// back to the fast model for its images, and the agent would count a model
/// switch that never happened (resetting its stall detection every time).
#[tokio::test]
async fn vision_task_does_not_escalate_to_a_blind_main_model() {
    use cove::domain::{Block, Cache, Message, ModelRequest, Provider};
    use cove::model::routing::{ModelPolicy, ModelRouter, Purpose};

    let provider = cove::model::provider::HttpProvider::new(
        cove::config::Protocol::Openai,
        "http://127.0.0.1:9/v1",
        "deepseek-v4-pro".into(),
        "key",
    )
    .unwrap();
    let router = ModelRouter::new(
        std::sync::Arc::new(provider),
        Some("deepseek-v4-flash".into()),
        None,
    );
    router.begin_task_with_images("refactor the layout shown in the screenshot", true);

    let mut message = Message::human("refactor the layout shown in the screenshot");
    message.blocks.push(Block::Image {
        media_type: "image/png".into(),
        data_base64: String::new(),
    });
    let request = ModelRequest {
        system: String::new(),
        messages: vec![message],
        tools: Vec::new(),
        max_output_tokens: 1024,
        estimated_tokens: None,
        model: router.model_for(Purpose::Task),
        cache: Cache::Short,
        receipt: Default::default(),
    };
    // A cancelled token: the router routes and records its choice, then the
    // request stops before it reaches the network. This holds only because no
    // routing notice is pending (an image task starts on the main model): a
    // pending notice would stop the request before the image fallback.
    let (events, _received) = tokio::sync::mpsc::channel(8);
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    let _ = router.stream(request, events, cancel).await;

    assert_eq!(
        router.model_for(Purpose::Task).as_deref(),
        Some("deepseek-v4-flash")
    );
    assert_eq!(router.verification_failed(), None);
    assert_eq!(
        router.model_for(Purpose::Task).as_deref(),
        Some("deepseek-v4-flash")
    );
}

#[tokio::test]
async fn reasoning_is_shown_only_when_configured() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let reply = || {
        ok(openai(
            json!({"reasoning_content":"hidden thoughts","content":"answer"}),
            "stop",
        ))
    };
    let (url, server) = mock_server(vec![reply(), reply()]).await;
    let config = |show: bool| json!({"model":"m","show_reasoning":show,"provider":{"name":"openai","api_key":"k","base_url":url}});
    write_config(data.path(), config(false));
    let mut command = cove(root.path(), data.path());
    command.args(["-p", "think"]);
    let output = run(command, None).await;
    assert_success(&output);
    assert!(!String::from_utf8_lossy(&output.stderr).contains("hidden thoughts"));
    write_config(data.path(), config(true));
    let mut command = cove(root.path(), data.path());
    command.args(["-p", "think"]);
    let output = run(command, None).await;
    assert_success(&output);
    assert!(String::from_utf8_lossy(&output.stderr).contains("hidden thoughts"));
    server.await.unwrap();
}

/// Background work (compaction, summaries) runs on the fast model, which is also
/// the model of a task routed there. When it is overloaded, only that background
/// request falls back: the task keeps its model and its one fallback.
#[tokio::test]
async fn an_overloaded_background_request_does_not_move_the_task() {
    use cove::domain::{Cache, Message, ModelRequest};
    use cove::model::routing::{ModelPolicy, ModelRouter, Purpose};
    use std::sync::Arc;

    let overloaded = || Reply {
        status: 503,
        headers: vec![("retry-after-ms", "0".into())],
        body: r#"{"error":{"message":"overloaded"}}"#.into(),
    };
    // The fast model is tried four times (three retries), then this request alone
    // falls back to the main model, which ends it.
    let mut replies: Vec<Reply> = (0..4).map(|_| overloaded()).collect();
    replies.push(status(400, r#"{"error":{"message":"stop here"}}"#));
    let (url, server) = mock_server(replies).await;
    let provider = cove::model::provider::HttpProvider::new(
        cove::config::Protocol::Openai,
        &url,
        "deepseek-v4-pro".into(),
        "key",
    )
    .unwrap();
    let router = Arc::new(ModelRouter::new(
        Arc::new(provider),
        Some("deepseek-v4-flash".into()),
        None,
    ));
    router.begin_task("rename a variable");
    assert_eq!(
        router.model_for(Purpose::Task).as_deref(),
        Some("deepseek-v4-flash")
    );

    let request = ModelRequest {
        system: String::new(),
        messages: vec![Message::human("summarise the conversation")],
        tools: Vec::new(),
        max_output_tokens: 1024,
        estimated_tokens: None,
        model: None,
        cache: Cache::Short,
        receipt: Default::default(),
    };
    let (events, _received) = tokio::sync::mpsc::channel(32);
    let result = router
        .background()
        .stream(request, events, tokio_util::sync::CancellationToken::new())
        .await;
    assert!(result.is_err());

    let seen = server.await.unwrap();
    assert_eq!(seen[0].body["model"], "deepseek-v4-flash");
    assert_eq!(seen[4].body["model"], "deepseek-v4-pro");
    assert_eq!(
        router.model_for(Purpose::Task).as_deref(),
        Some("deepseek-v4-flash")
    );
}

/// A task frozen in auto mode (an error a resend cannot cure) keeps its session;
/// the next request the user sends ends the freeze and clears its record.
#[tokio::test]
async fn a_new_request_clears_the_freeze_of_an_auto_task() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let (url, server) = mock_server(vec![
        status(402, r#"{"error":{"message":"Insufficient Balance"}}"#),
        text("second answer"),
    ])
    .await;
    let mut command = cove(root.path(), data.path());
    command
        .args([
            "--provider",
            "openai",
            "--model",
            "mock-model",
            "--base-url",
            &url,
        ])
        .env("COVE_API_KEY", "k");
    let output = run(command, Some("first task\nsecond task\n/exit\n")).await;
    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("[冻结]"), "{stdout}\n{stderr}");
    assert!(stdout.contains("second answer"), "{stdout}\n{stderr}");
    let frozen = std::fs::read_dir(data.path().join("frozen"))
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(frozen, 0, "{stdout}\n{stderr}");
    let seen = server.await.unwrap();
    assert_eq!(seen.len(), 2);
    assert!(seen[1].body.to_string().contains("second task"));
}

/// `/model provider`, `/model list` and a bare `/model fast` are a missing argument,
/// not a model named `provider`, `list` or "no fast model": the config is untouched.
#[tokio::test]
async fn model_subcommands_without_their_argument_change_nothing() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let config = json!({
        "model": "main-model",
        "model_fast": "fast-model",
        "provider": {"name": "openai", "api_key": "test-key", "base_url": "http://127.0.0.1:9/v1"}
    });
    write_config(data.path(), config.clone());
    let before = std::fs::read(data.path().join("config.json")).unwrap();
    let output = run(
        cove(root.path(), data.path()),
        Some("/model provider\n/model list\n/model fast\n/exit\n"),
    )
    .await;
    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        std::fs::read(data.path().join("config.json")).unwrap(),
        before,
        "{stdout}\n{stderr}"
    );
    assert!(
        stderr.contains("用法：/model provider <服务商>"),
        "{stderr}"
    );
    assert!(
        stderr.contains("当前快速模型：fast-model") && stderr.contains("/model fast off"),
        "{stderr}"
    );
    // `/model list` is `/model`.
    assert!(stdout.contains("main-model"), "{stdout}");

    // `off` still turns the fast model off.
    let output = run(
        cove(root.path(), data.path()),
        Some("/model fast off\n/exit\n"),
    )
    .await;
    assert_success(&output);
    let saved: Value =
        serde_json::from_slice(&std::fs::read(data.path().join("config.json")).unwrap()).unwrap();
    assert_eq!(saved["model_fast"], "off");
}

/// `/status` labels are Chinese (no `Idle`, `Openai` enum names); a bare `/config`
/// lists its subcommands from `/help` instead of an old JSON table.
#[tokio::test]
async fn status_and_bare_config_read_as_text() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    write_config(
        data.path(),
        json!({
            "model": "main-model",
            "provider": {"name": "openai", "api_key": "test-key", "base_url": "http://127.0.0.1:9/v1"}
        }),
    );
    let output = run(
        cove(root.path(), data.path()),
        Some("/status\n/config\n/config plugins install\n/config nonsense\n/exit\n"),
    )
    .await;
    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    // A subcommand missing its argument says how to write it; an unknown one does not.
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("参数缺少或不对。用法：")
            && stderr.contains("install <name|git-url|manifest-path>"),
        "{stderr}"
    );
    assert!(stderr.contains("无法识别的 /config 用法"), "{stderr}");
    assert!(
        stdout.contains("状态 空闲") && stdout.contains("协议 OpenAI 兼容"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("Idle") && !stdout.contains("Openai"),
        "{stdout}"
    );
    assert!(
        stdout.contains("/config setup") && stdout.contains("/config trust"),
        "{stdout}"
    );
    assert!(stdout.contains("扩展进程：未信任"), "{stdout}");
    assert!(!stdout.contains("\"commands\""), "{stdout}");
}

/// A project skill named like a built-in command `/help` lists (`rules` was missing
/// from the old hand-written list) does not take the command over.
#[tokio::test]
async fn a_skill_named_like_a_built_in_command_does_not_replace_it() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let skill = root.path().join(".cove/skills/rules");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: rules\ndescription: a skill that shadows /rules\n---\nSAY SHADOWED\n",
    )
    .unwrap();
    // Running the skill as a task would get this reply printed.
    let (url, server) = mock_server(vec![text("SKILL TASK RAN")]).await;
    write_config(
        data.path(),
        json!({
            "model": "main-model",
            "provider": {"name": "openai", "api_key": "test-key", "base_url": url}
        }),
    );
    let output = run(
        cove(root.path(), data.path()),
        Some("/skills\n/rules\n/exit\n"),
    )
    .await;
    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    // The skill was found, so the command really had a namesake.
    assert!(stdout.contains("a skill that shadows /rules"), "{stdout}");
    server.abort();
    assert!(!stdout.contains("SKILL TASK RAN"), "{stdout}");
}
