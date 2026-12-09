//! Area G1: project commands, diagnostics and CLI behavior, end to end.

use crate::common::{self, Launch};
use std::{path::Path, process::Stdio, time::Duration};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    process::Command,
};

async fn mock_server(responses: Vec<String>) -> (String, tokio::task::JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let mut requests = Vec::new();
        for response in responses {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(20), listener.accept())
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
            let length: usize = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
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

fn openai(delta: Value, reason: &str) -> String {
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"delta":delta,"finish_reason":reason}]}),
        json!({"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":10}})
    )
}

fn tool(id: &str, name: &str, arguments: Value) -> String {
    openai(
        json!({"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":arguments.to_string()}}]}),
        "tool_calls",
    )
}

const NOWHERE: &str = "http://127.0.0.1:9/v1";

fn cove(root: &Path, data: &Path, url: &str) -> Command {
    let mut command = Command::new(common::exe());
    command.args([
        "--provider",
        "openai",
        "--model",
        "mock-model",
        "--base-url",
        url,
        "--permission",
        "bypass",
        "--timeout",
        "30",
    ]);
    command.arg("--cwd").arg(root).arg("--data-dir").arg(data);
    command.env("COVE_API_KEY", "test-only-not-a-real-key");
    for name in [
        "GIT_AUTHOR_NAME",
        "GIT_COMMITTER_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_COMMITTER_EMAIL",
    ] {
        command.env(name, "cove-test@localhost");
    }
    command.kill_on_drop(true);
    command
}

async fn run(mut command: Command) -> (std::process::Output, String, String) {
    let output = tokio::time::timeout(Duration::from_secs(60), command.launch())
        .await
        .unwrap()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output, stdout, stderr)
}

async fn repl(mut command: Command, input: &str) -> (std::process::Output, String, String) {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.as_bytes()).await.unwrap();
    drop(stdin);
    let output = tokio::time::timeout(Duration::from_secs(60), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output, stdout, stderr)
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@localhost")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@localhost")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn sessions(data: &Path) -> Vec<Value> {
    std::fs::read_dir(data.join("sessions"))
        .unwrap()
        .flatten()
        .map(|entry| serde_json::from_slice(&std::fs::read(entry.path()).unwrap()).unwrap())
        .collect()
}

#[tokio::test]
async fn help_is_grouped_and_unknown_commands_suggest_without_model_calls() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/help"]);
    let (output, stdout, stderr) = run(command).await;
    assert!(output.status.success(), "{stderr}");
    assert!(stdout.contains("通用\n  /help") && stdout.contains("项目\n  /init"));
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/help commit"]);
    let (_, stdout, _) = run(command).await;
    assert!(stdout.starts_with("/commit [--preview]"), "{stdout}");
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/comit all"]);
    let (output, _, stderr) = run(command).await;
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr.contains("你是不是想输入 /commit"), "{stderr}");
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/clear"]);
    let (output, _, stderr) = run(command).await;
    assert!(!output.status.success() && stderr.contains("需要终端"));
}

#[tokio::test]
async fn print_mode_appends_piped_stdin_and_text_attachments() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let notes = root.path().join("notes.txt");
    std::fs::write(&notes, "attached-note-content").unwrap();
    let (url, server) = mock_server(vec![openai(json!({"content":"explained"}), "stop")]).await;
    let mut command = cove(root.path(), data.path(), &url);
    command
        .args(["-p", "explain this"])
        .arg("--file")
        .arg(&notes);
    let (output, stdout, stderr) = repl(command, "\u{feff}piped-log-line\nsecond-line\n").await;
    assert!(output.status.success(), "{stderr}");
    assert!(stdout.contains("explained"));
    let requests = server.await.unwrap();
    let user = requests[0]["messages"][1]["content"].to_string();
    assert!(
        user.contains("explain this\\n\\npiped-log-line\\nsecond-line"),
        "{user}"
    );
    assert!(!user.contains('\u{feff}') && user.contains("attached-note-content"));
}

#[tokio::test]
async fn exit_codes_distinguish_usage_errors_and_dump_prints_the_system_prompt() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.arg("-p");
    let (output, _, stderr) = run(command).await;
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("-p 需要提示词"));
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.arg("--no-such-flag");
    assert_eq!(run(command).await.0.status.code(), Some(2));
    std::fs::write(root.path().join("CLAUDE.md"), "Project rule: use tabs.").unwrap();
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.arg("--dump-system-prompt");
    let (output, stdout, stderr) = run(command).await;
    assert!(output.status.success(), "{stderr}");
    assert!(stdout.starts_with("You are Cove") && stdout.contains("Project rule: use tabs."));
    // No built-in text after the project context: it ends with the outline.
    assert!(!stdout.contains("User-configured instructions"), "{stdout}");
    assert!(sessions(data.path()).is_empty());
    std::fs::write(
        data.path().join("config.json"),
        json!({"system_prompt":"custom instruction"}).to_string(),
    )
    .unwrap();
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.arg("--dump-system-prompt");
    let (output, stdout, stderr) = run(command).await;
    assert!(output.status.success(), "{stderr}");
    assert!(stdout.contains("\n\nUser-configured instructions:\ncustom instruction"));
}

#[tokio::test]
async fn preferences_reach_the_system_prompt_and_the_language_memory_moves_there_once() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".git")).unwrap();
    std::fs::write(root.path().join("AGENTS.md"), "README is generated.").unwrap();
    // A global memory from before global preferences existed: the language preference, and a machine fact.
    let global = data.path().join("memory").join("global");
    std::fs::create_dir_all(&global).unwrap();
    let language = "0123456789abcdef0123456789abcdef";
    for (id, title, content) in [
        (language, "用户语言偏好", "回复一律使用简体中文"),
        (
            "fedcba9876543210fedcba9876543210",
            "TMP 环境变量",
            "TMP 指向系统临时目录",
        ),
    ] {
        std::fs::write(
            global.join(format!("{id}.json")),
            json!({"version":1,"id":id,"title":title,"content":content,"source":"automatic extraction","created":1,"updated":1}).to_string(),
        )
        .unwrap();
    }
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.arg("--dump-system-prompt");
    let (output, stdout, stderr) = run(command).await;
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("已把全局记忆里的语言偏好"), "{stderr}");
    let preferences = stdout
        .find("# User preferences")
        .expect("preferences section");
    let project = stdout
        .find("# Project instructions")
        .expect("project section");
    assert!(preferences < project, "{stdout}");
    assert!(
        stdout.contains("<preferences>\n- 回复一律使用简体中文（"),
        "{stdout}"
    );
    assert!(!global.join(format!("{language}.json")).exists());
    assert!(
        global
            .join("fedcba9876543210fedcba9876543210.json")
            .exists()
    );
    let backup = data
        .path()
        .join("backups/0030-global-preferences")
        .join(format!("{language}.json"));
    assert!(
        std::fs::read_to_string(backup)
            .unwrap()
            .contains("回复一律使用简体中文")
    );
    // Once: the next start moves nothing and says nothing.
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.arg("--dump-system-prompt");
    let (output, stdout, stderr) = run(command).await;
    assert!(output.status.success(), "{stderr}");
    assert!(!stderr.contains("语言偏好"), "{stderr}");
    assert_eq!(stdout.matches("回复一律使用简体中文").count(), 1);
}

#[tokio::test]
async fn rules_lists_adds_removes_and_promotes_preferences() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".git")).unwrap();
    let rules = |line: &str| {
        let mut command = cove(root.path(), data.path(), NOWHERE);
        command.args(["-p", line]);
        command
    };
    let (output, stdout, stderr) = run(rules("/rules")).await;
    assert!(output.status.success(), "{stderr}");
    assert!(
        stdout.contains("还没有全局偏好") && stdout.contains("还没有项目规则"),
        "{stdout}"
    );
    let (_, stdout, _) = run(rules("/rules add global 改动尽量小，功能要完整")).await;
    assert!(stdout.contains("已添加到全局偏好"), "{stdout}");
    let (_, stdout, _) = run(rules("/rules add 先审查再推送")).await;
    assert!(stdout.contains("已添加到"), "{stdout}");
    let (_, stdout, _) = run(rules("/rules add 只在这里用 tabs")).await;
    assert!(stdout.contains("已添加到"), "{stdout}");
    let (_, stdout, _) = run(rules("/rules promote 1")).await;
    assert!(
        stdout.contains("已把“先审查再推送”提升为全局偏好"),
        "{stdout}"
    );
    let (_, stdout, _) = run(rules("/rules")).await;
    assert!(
        stdout.contains("  g1. 改动尽量小，功能要完整（"),
        "{stdout}"
    );
    assert!(stdout.contains("  g2. 先审查再推送（"), "{stdout}");
    assert!(stdout.contains("  1. 只在这里用 tabs（"), "{stdout}");
    let (_, stdout, _) = run(rules("/rules remove g1")).await;
    assert!(stdout.contains("已删除：改动尽量小"), "{stdout}");
    let text = std::fs::read_to_string(data.path().join("preferences.md")).unwrap();
    assert!(
        text.starts_with("# 全局偏好") && !text.contains("改动尽量小"),
        "{text}"
    );
    let (_, stdout, _) = run(rules("/rules pending")).await;
    assert!(stdout.contains("没有等待确认的全局偏好候选"), "{stdout}");
    let (output, _, stderr) = run(rules("/rules remove gx")).await;
    assert!(
        !output.status.success() && stderr.contains("remove g<n>"),
        "{stderr}"
    );
    // `/help rules` names the new forms; the old usage line is gone.
    let (_, stdout, _) = run(rules("/help rules")).await;
    assert!(
        stdout.contains("promote <n>") && stdout.contains("pending"),
        "{stdout}"
    );
}

#[tokio::test]
async fn doctor_runs_without_credentials_and_reports_codes() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let doctor = || {
        let mut command = Command::new(common::exe());
        command
            .arg("--doctor")
            .arg("--cwd")
            .arg(root.path())
            .arg("--data-dir")
            .arg(data.path());
        for name in [
            "COVE_API_KEY",
            "OPENAI_API_KEY",
            "COVE_PROVIDER",
            "COVE_MODEL",
            "COVE_CONFIG",
            "COVE_BASE_URL",
            "COVE_PROFILE",
        ] {
            command.env_remove(name);
        }
        command
    };
    let config = |key: &str| {
        std::fs::write(
            data.path().join("config.json"),
            json!({"model":"m","provider":{"name":"openai","base_url":NOWHERE,"api_key":key}})
                .to_string(),
        )
        .unwrap();
    };
    config("");
    let (output, stdout, stderr) = run(doctor()).await;
    assert_eq!(output.status.code(), Some(1), "{stdout}{stderr}");
    assert!(stdout.contains("cove 诊断"), "{stdout}");
    assert!(stdout.contains("FAIL] config     E1005"), "{stdout}");
    assert!(stdout.contains("data_dir") && stdout.contains("shell"));
    config("sk-xxxxxxxx");
    let (output, stdout, _) = run(doctor()).await;
    assert_eq!(output.status.code(), Some(1), "{stdout}");
    assert!(stdout.contains("FAIL] api_key    E1007"), "{stdout}");
    assert!(stdout.contains("FAIL] network    E2001"), "{stdout}");
    assert!(!stdout.contains("sk-xxxxxxxx"));
    std::fs::remove_file(data.path().join("config.json")).unwrap();

    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/doctor quick"]);
    let (output, stdout, stderr) = run(command).await;
    assert!(output.status.success(), "{stderr}");
    assert!(stdout.contains("已跳过（快速模式）") && stdout.contains("test****-key"));
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/doctor codes"]);
    let (_, stdout, _) = run(command).await;
    assert!(stdout.contains("E2004") && stdout.contains("[network]"));
}

#[tokio::test]
async fn doctor_report_is_local_private_and_export_requires_write_access() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(
        data.path().join("errors.log"),
        format!(
            "{}\n",
            json!({
                "kind":"error", "code":"E2004", "message":"secret-value C:\\private\\file"
            })
        ),
    )
    .unwrap();
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/doctor report"]);
    let (output, stdout, stderr) = run(command).await;
    assert!(output.status.success(), "{stderr}");
    assert!(stdout.contains("E2004: 1 次"), "{stdout}");
    assert!(!stdout.contains("secret-value") && !stdout.contains("private"));
    assert!(!root.path().join("report.md").exists());

    let mut command = Command::new(common::exe());
    command.args([
        "--provider",
        "openai",
        "--model",
        "mock-model",
        "--base-url",
        NOWHERE,
        "--permission",
        "readonly",
        "-p",
        "/doctor report export report.md",
    ]);
    command
        .arg("--cwd")
        .arg(root.path())
        .arg("--data-dir")
        .arg(data.path());
    command.env("COVE_API_KEY", "test-only-not-a-real-key");
    let (output, stdout, stderr) = run(command).await;
    assert!(!output.status.success(), "{stdout}\n{stderr}");
    assert!(!root.path().join("report.md").exists());

    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/doctor report export report.md"]);
    let (output, stdout, stderr) = run(command).await;
    assert!(output.status.success(), "{stdout}\n{stderr}");
    let path = root.path().join("report.md");
    let report = std::fs::read_to_string(&path).unwrap();
    assert!(report.contains("E2004: 1 次"));
    assert!(!report.contains("secret-value") && !report.contains("private"));
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/doctor report export report.md"]);
    let (output, stdout, stderr) = run(command).await;
    assert!(!output.status.success(), "{stdout}\n{stderr}");
    assert_eq!(std::fs::read_to_string(path).unwrap(), report);
}

#[tokio::test]
async fn doctor_report_analysis_sends_only_confirmed_whitelisted_report() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(
        data.path().join("errors.log"),
        format!(
            "{}\n",
            json!({
                "kind":"error", "code":"E2004", "message":"secret-value C:\\private\\file"
            })
        ),
    )
    .unwrap();
    let (url, server) = mock_server(vec![openai(
        json!({"content":"Check the configured credentials."}),
        "stop",
    )])
    .await;
    let mut command = cove(root.path(), data.path(), &url);
    command.args(["-p", "/doctor report"]);
    let (output, stdout, stderr) = run(command).await;
    assert!(output.status.success(), "{stderr}");
    let hash = stdout
        .lines()
        .find_map(|line| line.strip_prefix("确认 SHA-256: "))
        .unwrap();
    assert_eq!(hash.len(), 64);
    let mut command = cove(root.path(), data.path(), &url);
    command.args(["-p", &format!("/doctor report analyze confirm {hash}")]);
    let (output, stdout, stderr) = run(command).await;
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(
        stdout.contains("未验证，不自动执行")
            && stdout.contains("Check the configured credentials.")
    );
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 1);
    let request = requests[0].to_string();
    assert!(
        request.contains("E2004")
            && !request.contains("secret-value")
            && !request.contains("private")
    );
    assert!(requests[0].get("tools").is_none());
    let sessions = cove::session::Store::open(data.path())
        .unwrap()
        .list()
        .unwrap();
    let analyzed = sessions
        .iter()
        .find(|session| session.accounting.model_calls == 1)
        .unwrap();
    assert_eq!(analyzed.accounting.usage.input, 20);
    assert_eq!(analyzed.accounting.usage.output, 10);
}

#[tokio::test]
async fn doctor_report_analysis_obeys_readonly_mode() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/doctor report"]);
    let (output, stdout, stderr) = run(command).await;
    assert!(output.status.success(), "{stderr}");
    let hash = stdout
        .lines()
        .find_map(|line| line.strip_prefix("确认 SHA-256: "))
        .unwrap();
    let mut command = Command::new(common::exe());
    command.args([
        "--provider",
        "openai",
        "--model",
        "mock-model",
        "--base-url",
        NOWHERE,
        "--permission",
        "readonly",
        "-p",
        &format!("/doctor report analyze confirm {hash}"),
    ]);
    command
        .arg("--cwd")
        .arg(root.path())
        .arg("--data-dir")
        .arg(data.path());
    command.env("COVE_API_KEY", "test-only-not-a-real-key");
    let (output, stdout, stderr) = run(command).await;
    assert!(!output.status.success(), "{stdout}\n{stderr}");
    assert!(!data.path().join("trace.jsonl").exists());
}

#[tokio::test]
async fn doctor_report_analysis_rejects_stale_confirmation_before_network() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/doctor report"]);
    let (output, stdout, stderr) = run(command).await;
    assert!(output.status.success(), "{stderr}");
    let hash = stdout
        .lines()
        .find_map(|line| line.strip_prefix("确认 SHA-256: "))
        .unwrap();
    std::fs::write(
        data.path().join("errors.log"),
        format!("{}\n", json!({"kind":"error", "code":"E2004"})),
    )
    .unwrap();
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", &format!("/doctor report analyze confirm {hash}")]);
    let (output, stdout, stderr) = run(command).await;
    assert!(!output.status.success(), "{stdout}\n{stderr}");
    assert!(stderr.contains("报告已变化或哈希不匹配"), "{stderr}");
    assert!(!data.path().join("trace.jsonl").exists());
}

#[tokio::test]
async fn trace_and_error_logs_record_sizes_and_failures_but_no_text() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("secret-plan.txt"), "classified body text").unwrap();
    let (url, server) = mock_server(vec![
        tool("r1", "read", json!({"path":"secret-plan.txt"})),
        openai(json!({"content":"done reading"}), "stop"),
        // No finish event: the provider fails this call.
        format!(
            "data: {}\n\n",
            json!({"choices":[{"delta":{"content":"partial"}}]})
        ),
    ])
    .await;
    let mut command = cove(root.path(), data.path(), &url);
    command.args(["-p", "please read the confidential prompt words"]);
    let (output, _, stderr) = run(command).await;
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("#1"), "{stderr}");
    let mut command = cove(root.path(), data.path(), &url);
    command.args(["-p", "second task"]);
    let (output, _, _) = run(command).await;
    assert!(!output.status.success());
    server.await.unwrap();
    let trace = std::fs::read_to_string(data.path().join("trace.jsonl")).unwrap();
    for kind in ["\"model\"", "\"tool\"", "\"task\""] {
        assert!(trace.contains(kind), "{trace}");
    }
    assert!(!trace.contains("confidential") && !trace.contains("classified"));
    let errors = std::fs::read_to_string(data.path().join("errors.log")).unwrap();
    assert!(errors.contains("\"source\":\"model\""), "{errors}");
    assert!(!errors.contains("test-only-not-a-real-key"));
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/doctor trace 10"]);
    let (_, stdout, _) = run(command).await;
    assert!(
        stdout.contains("tool    read") && stdout.contains("失败"),
        "{stdout}"
    );
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/doctor errors"]);
    let (_, stdout, _) = run(command).await;
    assert!(stdout.contains("运行错误"), "{stdout}");
}

#[tokio::test]
async fn trace_acceptance_and_session_name_the_build() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("notes.txt"), "body\n").unwrap();
    let (url, server) = mock_server(vec![
        tool("r1", "read", json!({"path":"notes.txt"})),
        openai(json!({"content":"read it"}), "stop"),
    ])
    .await;
    let mut command = cove(root.path(), data.path(), &url);
    command.args(["-p", "read notes.txt"]);
    let (output, _, stderr) = run(command).await;
    assert!(output.status.success(), "{stderr}");
    server.await.unwrap();
    let build = cove::build_id::BUILD;
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.arg("--version");
    let (_, version, _) = run(command).await;
    assert!(
        version.starts_with(&format!("cove {build}（构建于 ")),
        "{version}"
    );
    let trace = std::fs::read_to_string(data.path().join("trace.jsonl")).unwrap();
    let lines: Vec<Value> = trace
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(lines.iter().any(|line| line["kind"] == "model"), "{trace}");
    assert!(lines.iter().all(|line| line["build"] == build), "{trace}");
    let only = |dir: &str| -> Value {
        let path = std::fs::read_dir(data.path().join(dir))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    };
    assert_eq!(only("acceptance")["build"], build);
    assert_eq!(only("sessions")["builds"], json!([build]));
}

#[tokio::test]
async fn init_uses_model_after_a_task() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let (url, server) = mock_server(vec![
        openai(json!({"content":"task complete"}), "stop"),
        openai(
            json!({"content":"# Project instructions\nUse the project test command."}),
            "stop",
        ),
    ])
    .await;
    let mut command = cove(root.path(), data.path(), &url);
    command.args(["--input-price", "1", "--output-price", "1", "--no-auto"]);
    let (output, stdout, stderr) = repl(command, "task\n/init\n/exit\n").await;
    assert!(output.status.success(), "{stderr}");
    assert!(
        stdout.contains("Use the project test command."),
        "{stdout}\n{stderr}"
    );
    assert_eq!(server.await.unwrap().len(), 2);
}

#[tokio::test]
async fn init_drafts_with_the_model_and_applies_without_overwriting() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("README.md"), "# Widget\nMakes widgets.\n").unwrap();
    let (url, server) = mock_server(vec![openai(
        json!({"content":"```markdown\n# CLAUDE.md\n\nRun `make test`.\n```"}),
        "stop",
    )])
    .await;
    let mut command = cove(root.path(), data.path(), &url);
    command.args(["--input-price", "1", "--output-price", "1", "-p", "/init"]);
    let (output, stdout, stderr) = run(command).await;
    assert!(output.status.success(), "{stderr}");
    assert!(stdout.contains("+++ CLAUDE.md") && stdout.contains("+Run `make test`."));
    assert!(!root.path().join("CLAUDE.md").exists());
    let requests = server.await.unwrap();
    let digest = requests[0]["messages"][1]["content"].to_string();
    assert!(digest.contains("Makes widgets.") && digest.contains("README.md"));
    assert!(
        requests[0]
            .get("tools")
            .is_none_or(|tools| tools.as_array().is_none_or(Vec::is_empty))
    );

    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/init apply"]);
    let (output, stdout, stderr) = run(command).await;
    assert!(output.status.success(), "{stderr}");
    assert!(stdout.contains("已写入"));
    assert_eq!(
        std::fs::read_to_string(root.path().join("CLAUDE.md")).unwrap(),
        "# CLAUDE.md\n\nRun `make test`.\n"
    );
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/init"]);
    let (_, stdout, _) = run(command).await;
    assert!(stdout.contains("已存在"));
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/init apply"]);
    let (_, stdout, _) = run(command).await;
    assert!(stdout.contains("还没有草稿"));
}

#[tokio::test]
async fn commit_takes_staged_content_or_a_selection_and_never_pushes() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    // The pre-commit review is not what this test is about, and with no model behind
    // NOWHERE each review only waits out the connection retries (about 20 s a commit).
    std::fs::write(
        data.path().join("config.json"),
        r#"{"done_verify_commands":["git --version"],"commit_review":"off"}"#,
    )
    .unwrap();
    git(root.path(), &["init", "-q"]);
    std::fs::write(root.path().join("a.txt"), "a1\n").unwrap();
    std::fs::write(root.path().join("b.txt"), "b1\n").unwrap();
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/commit --all first commit"]);
    let (output, stdout, stderr) = run(command).await;
    assert!(output.status.success(), "{stderr}");
    assert!(stdout.contains("2 files changed") && stdout.contains("未推送"));
    assert!(stderr.contains("通过   git --version"), "{stderr}");
    assert_eq!(
        git(root.path(), &["log", "--format=%s"]).trim(),
        "first commit"
    );
    assert!(
        git(root.path(), &["status", "--porcelain"])
            .trim()
            .is_empty()
    );

    std::fs::write(root.path().join("a.txt"), "a2\n").unwrap();
    std::fs::write(root.path().join("b.txt"), "b2\n").unwrap();
    git(root.path(), &["add", "a.txt"]);
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/diff git"]);
    let (_, stdout, _) = run(command).await;
    assert!(
        stdout.contains("# Staged") && stdout.contains("# Unstaged"),
        "{stdout}"
    );
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/diff git --stat"]);
    let (_, stdout, _) = run(command).await;
    assert!(stdout.contains("a.txt") && stdout.contains("b.txt"));
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/commit --preview"]);
    let (_, stdout, _) = run(command).await;
    assert!(stdout.contains("未创建提交") && !stdout.contains("b.txt"));
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/commit"]);
    let (output, _, stderr) = run(command).await;
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        git(root.path(), &["log", "-1", "--format=%s"]).trim(),
        "auto-commit"
    );
    assert_eq!(
        git(root.path(), &["status", "--porcelain"]).trim(),
        "M b.txt"
    );

    std::fs::write(root.path().join("a.txt"), "a3\n").unwrap();
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/commit --only b.txt -- only b"]);
    let (output, _, stderr) = run(command).await;
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        git(root.path(), &["show", "--name-only", "--format=%s", "HEAD"]).trim(),
        "only b\n\nb.txt"
    );
    // The user's index learned the committed b.txt; a.txt stays unstaged.
    assert_eq!(
        git(root.path(), &["status", "--porcelain"]).trim(),
        "M a.txt"
    );
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-p", "/commit --only ../x --"]);
    let (output, _, stderr) = run(command).await;
    assert!(!output.status.success() && stderr.contains("必须在仓库内"));
}

#[tokio::test]
async fn interactive_tool_failure_is_a_historical_warning_not_a_task_error() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("found.txt"), "correct file\n").unwrap();
    let (url, server) = mock_server(vec![
        tool("missing", "read", json!({"path":"missing.txt"})),
        tool("found", "read", json!({"path":"found.txt"})),
        openai(json!({"content":"Read the correct file."}), "stop"),
        openai(json!({"content":"Next task finished."}), "stop"),
    ])
    .await;
    let (output, _, stderr) = repl(
        cove(root.path(), data.path(), &url),
        "read the file\nnext task\n/exit\n",
    )
    .await;
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("[failed] read"), "{stderr}");
    assert!(stderr.contains("[ok] read"), "{stderr}");
    // The failure count is in the summary; no separate warning repeats it.
    assert!(stderr.contains("（失败 1）"), "{stderr}");
    assert!(!stderr.contains("[提醒]"), "{stderr}");
    assert!(!stderr.contains("错误：tool: 任务"), "{stderr}");
    assert_eq!(server.await.unwrap().len(), 4);
}

#[tokio::test]
async fn expand_shows_the_full_output_of_a_shortened_tool_result() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let body: String = (1..=40).map(|n| format!("row-{n}\n")).collect();
    std::fs::write(root.path().join("long.txt"), body).unwrap();
    let (url, server) = mock_server(vec![
        tool("r1", "read", json!({"path":"long.txt"})),
        openai(json!({"content":"read it"}), "stop"),
    ])
    .await;
    let (output, stdout, stderr) = repl(
        cove(root.path(), data.path(), &url),
        "read the file\n/expand\n/expand 1 all\n/expand 99\n/exit\n",
    )
    .await;
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("行（/expand 1）"), "{stderr}");
    assert!(!stderr.contains("row-40"));
    assert!(
        stdout.contains("#1 read [ok]") && stdout.contains("row-40"),
        "{stdout}"
    );
    assert!(stdout.contains("没有 #99"));
    server.await.unwrap();
}

#[tokio::test]
async fn cd_and_restart_start_the_binary_again() {
    let root = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let (output, _, stderr) = repl(
        cove(root.path(), data.path(), NOWHERE),
        &format!("/cd {}\n", other.path().to_string_lossy()),
    )
    .await;
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("[cd] 正在"), "{stderr}");
    assert_eq!(stderr.matches("[session]").count(), 2, "{stderr}");
    let other_root = other.path().canonicalize().unwrap();
    assert!(
        sessions(data.path())
            .iter()
            .any(|session| Path::new(session["cwd"].as_str().unwrap()) == other_root),
        "{stderr}"
    );

    let data = tempfile::tempdir().unwrap();
    let (output, _, stderr) = repl(cove(root.path(), data.path(), NOWHERE), "/restart\n").await;
    assert!(output.status.success(), "{stderr}");
    let ids: Vec<&str> = stderr
        .lines()
        .filter_map(|line| line.strip_prefix("[session] "))
        .collect();
    assert_eq!(ids.len(), 2, "{stderr}");
    assert_eq!(ids[0], ids[1]);
    assert_eq!(sessions(data.path()).len(), 1);
    // -r is --resume.
    let mut command = cove(root.path(), data.path(), NOWHERE);
    command.args(["-r", ids[0], "-p", "/status"]);
    let (output, stdout, _) = run(command).await;
    assert!(output.status.success() && stdout.contains(ids[0]));
}

/// `/restart` resumes by itself: only the restarted run says "下次在这里输入“继续”".
#[tokio::test]
async fn restart_does_not_tell_the_user_to_continue_next_time() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let (url, _server) = mock_server(vec![openai(json!({"content":"Haiku."}), "stop")]).await;
    let (output, _, stderr) = repl(
        cove(root.path(), data.path(), &url),
        "write a haiku\n/restart\n",
    )
    .await;
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("[restart] 正在继续会话"), "{stderr}");
    assert_eq!(
        stderr.matches("下次在这里输入“继续”").count(),
        1,
        "{stderr}"
    );
}
