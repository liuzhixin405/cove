//! CLI-level tests for draw_image, browser, /race, /changes (apply, verify-browser)
//! and remote supervision.

use crate::common::{self, Launch};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::Command,
};

type Responder = Arc<dyn Fn(&Value) -> String + Send + Sync>;

/// Mock OpenAI server answering every request from `respond`, concurrently.
async fn mock_server(respond: Responder) -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests: Arc<Mutex<Vec<Value>>> = Arc::default();
    let seen = requests.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let respond = respond.clone();
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let body_start = loop {
                    let mut chunk = [0_u8; 4096];
                    let size = socket.read(&mut chunk).await.unwrap_or(0);
                    if size == 0 {
                        return;
                    }
                    request.extend_from_slice(&chunk[..size]);
                    if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&request[..body_start]).into_owned();
                let length: usize = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().unwrap())
                    })
                    .unwrap_or(0);
                while request.len() < body_start + length {
                    let mut chunk = [0_u8; 4096];
                    let size = socket.read(&mut chunk).await.unwrap_or(0);
                    if size == 0 {
                        return;
                    }
                    request.extend_from_slice(&chunk[..size]);
                }
                let body: Value =
                    serde_json::from_slice(&request[body_start..body_start + length]).unwrap();
                let response = respond(&body);
                seen.lock().unwrap().push(body);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    response.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (format!("http://{address}/v1"), requests)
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

fn has_tool_result(body: &Value) -> bool {
    body["messages"]
        .as_array()
        .is_some_and(|messages| messages.iter().any(|m| m["role"] == "tool"))
}

fn tool_results(body: &Value) -> Vec<String> {
    body["messages"]
        .as_array()
        .map(|messages| {
            messages
                .iter()
                .filter(|m| m["role"] == "tool")
                .map(|m| m["content"].as_str().unwrap_or("").to_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn mentions(body: &Value, needle: &str) -> bool {
    body["messages"].to_string().contains(needle)
}

fn cli(root: &Path, data: &Path, url: &str) -> Command {
    let mut command = Command::new(common::exe());
    command.args([
        "--provider",
        "openai",
        "--model",
        "mock-model",
        "--base-url",
        url,
        "--permission",
        "auto",
        "--timeout",
        "60",
    ]);
    command.arg("--cwd").arg(root).arg("--data-dir").arg(data);
    command.env("COVE_API_KEY", "test-only-not-a-real-key");
    command.env_remove("COVE_BROWSER");
    command.kill_on_drop(true);
    command
}

async fn run(mut command: Command) -> (bool, String, String) {
    let output = tokio::time::timeout(Duration::from_secs(120), command.launch())
        .await
        .expect("command timed out")
        .unwrap();
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q", "-b", "main"]);
    git(dir.path(), &["config", "core.autocrlf", "false"]);
    std::fs::write(dir.path().join("README.md"), "base\n").unwrap();
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "-q", "-m", "init"]);
    dir
}

#[tokio::test]
async fn draw_image_writes_a_checkpointed_png_that_undo_removes() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("notes.png"), "not a png").unwrap();
    let (url, requests) = mock_server(Arc::new(|body: &Value| match tool_results(body).len() {
        0 => tool(
            "d1",
            "draw_image",
            json!({"outputPath":"out.png","width":64,"height":32,"shapes":[
                {"type":"fill","color":"#eeeeee"},
                {"type":"rect","x":4,"y":4,"w":20,"h":10,"color":"rgba(255,0,0,0.5)"},
                {"type":"circle","x":40,"y":16,"r":8,"color":"#0000ff"},
                {"type":"line","x":0,"y":0,"x2":63,"y2":31,"strokeWidth":3}
            ]}),
        ),
        1 => tool(
            "d2",
            "draw_image",
            json!({"outputPath":"notes.png","width":8,"height":8,"shapes":[{"type":"fill"}]}),
        ),
        _ => openai(json!({"content":"drawn"}), "stop"),
    }))
    .await;
    let mut command = cli(root.path(), data.path(), &url);
    command.args(["-p", "draw a diagram"]);
    let (_, _, stderr) = run(command).await;
    let png = std::fs::read(root.path().join("out.png")).unwrap();
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"), "{stderr}");
    let results = tool_results(requests.lock().unwrap().last().unwrap());
    assert!(results[0].contains("Saved PNG (64x32"), "{results:?}");
    assert!(results[1].contains("not a PNG"), "{results:?}");
    assert_eq!(
        std::fs::read_to_string(root.path().join("notes.png")).unwrap(),
        "not a png"
    );
    let tools = requests.lock().unwrap()[0]["tools"].to_string();
    assert!(tools.contains("draw_image") && tools.contains("\"browser\""));
    // A restore point was taken before the drawing: /undo removes the created file.
    let session = std::fs::read_dir(data.path().join("sessions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let id = session.file_stem().unwrap().to_str().unwrap().to_owned();
    for step in ["/undo #1", "/undo confirm"] {
        let mut undo = cli(root.path(), data.path(), &url);
        undo.args(["--resume", &id, "-p", step]);
        let (ok, _, stderr) = run(undo).await;
        assert!(ok, "{step}: {stderr}");
    }
    assert!(!root.path().join("out.png").exists());
}

#[tokio::test]
async fn browser_tool_refuses_loopback_targets() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let (url, requests) = mock_server(Arc::new(|body: &Value| {
        if has_tool_result(body) {
            openai(json!({"content":"ok"}), "stop")
        } else {
            tool(
                "b1",
                "browser",
                json!({"action":"navigate","url":"http://127.0.0.1:9/admin"}),
            )
        }
    }))
    .await;
    let mut command = cli(root.path(), data.path(), &url);
    command.args(["-p", "read the admin page"]);
    run(command).await;
    let results = tool_results(requests.lock().unwrap().last().unwrap());
    assert!(results[0].contains("refusing"), "{results:?}");
}

/// Set when the interactive site served `/selfnav`: a sandboxed frame of the loopback page
/// sending itself back to loopback, which the browser must refuse.
static SELF_NAVIGATED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

async fn interactive_site() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buffer = vec![0_u8; 8192];
                let read = socket.read(&mut buffer).await.unwrap_or(0);
                if String::from_utf8_lossy(&buffer[..read]).starts_with("GET /selfnav") {
                    SELF_NAVIGATED.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                let page = r#"<!doctype html><html><head><meta charset="utf-8"><title>Publish Post</title></head><body>
<h1>Editor</h1>
<input id="title" aria-label="Post Title">
<input id="pw" type="password" aria-label="Secret Password" value="topsecret">
<select id="cat" aria-label="Category"><option value="general">General</option><option value="tools">Dev Tools</option></select>
<button id="pick" type="button" onclick="document.getElementById('cover').click()">Upload Cover</button>
<input id="cover" type="file" style="display:none" onchange="document.getElementById('fname').textContent = this.files[0] ? this.files[0].name : ''">
<span id="fname"></span>
<button id="pub" type="button" onclick="document.getElementById('result').textContent = document.getElementById('title').value + '|' + document.getElementById('cat').value + '|' + document.getElementById('fname').textContent + '|pwlen=' + document.getElementById('pw').value.length">Publish</button>
<div id="result">idle</div>
<div id="keys"></div>
<div id="wk">worker-pending</div>
<x-login id="xl"></x-login>
<iframe id="sbx" sandbox srcdoc="<input type='password' aria-label='Frame Password' style='width:100%;height:100%'>" style="width:300px;height:60px"></iframe>
<div id="fr">frame-pending</div>
<iframe id="opaque" sandbox="allow-scripts" srcdoc="<script>fetch('__ORIGIN__/ping?frame=' + Math.random(), {mode: 'no-cors', cache: 'no-store'}).then(function () { parent.postMessage('frame-open', '*'); }, function () { parent.postMessage('frame-blocked', '*'); });</script>" style="width:10px;height:10px"></iframe>
<iframe id="selfnav" sandbox="allow-scripts" srcdoc="<script>location.href = '__ORIGIN__/selfnav';</script>" style="width:10px;height:10px"></iframe>
<div style="position:relative;display:inline-block"><button id="under" type="button">Under Overlay</button><div id="shield" style="position:absolute;left:0;top:0;right:0;bottom:0;background:rgba(0,0,0,0.1)"></div></div>
<a id="nt" href="/popup" target="_blank">Open Popup</a>
<script>
window.addEventListener('message', e => { if (typeof e.data === 'string' && e.data.startsWith('frame-')) document.getElementById('fr').textContent = e.data; });
const worker = new Worker(URL.createObjectURL(new Blob(["fetch(location.origin + '/ping').then(() => fetch('http://10.255.255.1/x').then(() => postMessage('worker-lan-open'), () => postMessage('worker-ok')), () => postMessage('worker-blocked'))"], {type: 'text/javascript'})));
worker.onmessage = e => { document.getElementById('wk').textContent = e.data; };
document.getElementById('title').addEventListener('keydown', e => { document.getElementById('keys').textContent += 'k' + e.keyCode + ';'; });
customElements.define('x-login', class extends HTMLElement { constructor() { super(); const root = this.attachShadow({mode: 'closed'}); root.innerHTML = '<input type="password" aria-label="Shadow Password" style="width:200px;height:30px">'; } });
</script>
</body></html>"#
                    .replace("__ORIGIN__", &format!("http://{address}"));
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
                    page.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    format!("http://{address}/")
}

#[tokio::test]
async fn interactive_browser_session_supports_ax_refs_forms_file_upload_and_guards() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let tiny_png: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, b'I', b'H', b'D', b'R', 0, 0,
        0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0, 0x90, 0x77, 0x53, 0xde, 0, 0, 0, 12, b'I', b'D', b'A',
        b'T', 0x08, 0xd7, 0x63, 0xf8, 0xcf, 0xc0, 0, 0, 3, 1, 1, 0, 0x18, 0xdd, 0x8d, 0xb0, 0, 0,
        0, 0, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
    ];
    std::fs::write(root.path().join("cover.png"), tiny_png).unwrap();
    std::fs::write(data.path().join("secret.txt"), "api_key=sk-123").unwrap();
    let secret_path = data
        .path()
        .join("secret.txt")
        .to_string_lossy()
        .into_owned();

    let site = interactive_site().await;
    let site_for_mock = site.clone();
    let step = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let step_clone = step.clone();

    let (url, requests) = mock_server(Arc::new(move |body: &Value| {
        let current = step_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let find_ref = |snap: &str, needle: &str| -> Option<String> {
            snap.lines().find(|l| l.contains(needle)).and_then(|l| {
                let after = l.split("[ref=").nth(1)?;
                Some(after.split(']').next()?.to_owned())
            })
        };
        let last_result = || tool_results(body).pop().unwrap_or_default();

        match current {
            0 => tool(
                "s0",
                "browser",
                json!({"action": "open", "url": site_for_mock}),
            ),
            1 => tool(
                "s1",
                "browser",
                json!({"action": "open", "url": site_for_mock, "allow_local": true, "headless": true}),
            ),
            2 => {
                let snap = last_result();
                if snap.contains("needs Chrome or Edge") {
                    return openai(json!({"content": "no_browser"}), "stop");
                }
                let pw_ref = find_ref(&snap, "Secret Password").expect("password ref in snapshot");
                tool(
                    "s2",
                    "browser",
                    json!({"action": "type", "ref": pw_ref, "text": "hacked"}),
                )
            }
            3 => tool(
                "s3",
                "browser",
                json!({"action": "upload", "selector": "#cover", "files": [secret_path]}),
            ),
            4 => tool("s4", "browser", json!({"action": "snapshot"})),
            // Regression (1): after allow_local=true on p1, calling `open` WITHOUT allow_local
            // (both reusing p1 and opening a new tab) must STILL refuse loopback!
            5 => tool(
                "s5",
                "browser",
                json!({"action": "open", "url": site_for_mock}),
            ),
            6 => tool(
                "s6",
                "browser",
                json!({"action": "open", "url": site_for_mock, "new_tab": true}),
            ),
            7 => tool("s7", "browser", json!({"action": "snapshot"})),
            // Regression (2a): pressing a single-character key directly on password ref must be refused.
            8 => {
                let snap = last_result();
                let pw_ref = find_ref(&snap, "Secret Password").expect("password ref in snapshot");
                tool(
                    "s8",
                    "browser",
                    json!({"action": "press", "ref": pw_ref, "key": "x"}),
                )
            }
            // Focus `#pw` via click, then test Regression (2b): `press` without `ref` and `type` on non-editable `h1`
            // while `document.activeElement` is the password field must both be refused and leave `#pw` untouched!
            9 => {
                let results = tool_results(body);
                let snap = &results[7];
                let pw_ref = find_ref(snap, "Secret Password").expect("password ref in snapshot");
                tool("s9", "browser", json!({"action": "click", "ref": pw_ref}))
            }
            10 => tool("s10", "browser", json!({"action": "press", "key": "z"})),
            11 => tool(
                "s11",
                "browser",
                json!({"action": "type", "selector": "h1", "text": "sneaky"}),
            ),
            12 => tool("s12", "browser", json!({"action": "snapshot"})),
            13 => {
                let snap = last_result();
                let title_ref = find_ref(&snap, "Post Title").expect("title ref in snapshot");
                tool(
                    "s13",
                    "browser",
                    json!({"action": "type", "ref": title_ref, "text": "Hello Cove姬"}),
                )
            }
            14 => tool(
                "s14",
                "browser",
                json!({"action": "select", "selector": "#cat", "text": "Dev Tools"}),
            ),
            15 => {
                let snap = last_result();
                let pick_ref = find_ref(&snap, "Upload Cover").expect("upload button ref");
                tool("s15", "browser", json!({"action": "click", "ref": pick_ref}))
            }
            16 => tool(
                "s16",
                "browser",
                json!({"action": "upload", "files": ["cover.png"]}),
            ),
            17 => {
                let snap = last_result();
                let pub_ref = find_ref(&snap, "\"Publish\"").expect("publish button ref");
                tool("s17", "browser", json!({"action": "click", "ref": pub_ref}))
            }
            // A `.` must type a dot, not act as VK 46 (Delete).
            18 => {
                let snap = last_result();
                let title_ref = find_ref(&snap, "Post Title").expect("title ref in snapshot");
                tool(
                    "s18",
                    "browser",
                    json!({"action": "press", "ref": title_ref, "key": "."}),
                )
            }
            // Focus inside a closed shadow root, then inside a sandboxed (opaque-origin)
            // frame: keys pressed there are refused, as JavaScript cannot see either.
            19 => tool("s19", "browser", json!({"action": "click", "selector": "x-login"})),
            20 => tool("s20", "browser", json!({"action": "press", "key": "q"})),
            21 => tool("s21", "browser", json!({"action": "click", "selector": "#sbx"})),
            22 => tool("s22", "browser", json!({"action": "press", "key": "q"})),
            // A ref from before a navigation names nothing afterwards.
            23 => tool(
                "s23",
                "browser",
                json!({"action": "open", "url": site_for_mock, "allow_local": true}),
            ),
            24 => {
                let results = tool_results(body);
                let old_ref = find_ref(&results[17], "Post Title").expect("old title ref");
                tool(
                    "s24",
                    "browser",
                    json!({"action": "click", "ref": old_ref}),
                )
            }
            25 => tool("s25", "browser", json!({"action": "snapshot"})),
            // An element under an overlay is not reported as clicked.
            26 => {
                let snap = last_result();
                let under = find_ref(&snap, "Under Overlay").expect("covered button ref");
                tool("s26", "browser", json!({"action": "click", "ref": under}))
            }
            27 => tool(
                "s27",
                "browser",
                json!({"action": "screenshot", "output": "interactive-shot.png"}),
            ),
            // A `target=_blank` link opens a tab the click then follows.
            28 => {
                let snap = &tool_results(body)[25];
                let link = find_ref(snap, "Open Popup").expect("popup link ref");
                tool("s28", "browser", json!({"action": "click", "ref": link}))
            }
            29 => tool("s29", "browser", json!({"action": "tabs"})),
            30 => tool("s30", "browser", json!({"action": "close"})),
            _ => openai(json!({"content": "published"}), "stop"),
        }
    }))
    .await;

    // Uploads ask every time (`auto` included); a rule the user wrote may allow them.
    std::fs::write(
        data.path().join("policies.json"),
        json!([{"id": "allow-upload", "tool_pattern": "browser_upload", "action": "allow", "enabled": true}])
            .to_string(),
    )
    .unwrap();

    let mut command = cli(root.path(), data.path(), &url);
    command.args(["-p", "publish post"]);
    let (ok, stdout, stderr) = run(command).await;
    assert!(ok, "stdout={stdout}\nstderr={stderr}");

    let all_results = tool_results(requests.lock().unwrap().last().unwrap());
    assert!(all_results[0].contains("refusing"), "{:?}", all_results[0]);
    if stdout.contains("no_browser") {
        return;
    }
    assert!(!all_results[1].contains("topsecret"), "{}", all_results[1]);
    assert!(all_results[1].contains("[password]"), "{}", all_results[1]);
    assert!(
        all_results[2].contains("password fields are never filled"),
        "{}",
        all_results[2]
    );
    assert!(
        all_results[3].contains("protected path"),
        "{}",
        all_results[3]
    );
    // Regression (1): sticky allow_local escalation refused on both existing tab and new tab.
    assert!(all_results[5].contains("refusing"), "{}", all_results[5]);
    assert!(all_results[6].contains("refusing"), "{}", all_results[6]);
    // Regression (2): `press` on password ref, `press` on focused password element, and `type` on non-editable `h1` refused.
    assert!(
        all_results[8].contains("password fields are never filled"),
        "{}",
        all_results[8]
    );
    assert!(
        all_results[10].contains("password fields are never filled"),
        "{}",
        all_results[10]
    );
    assert!(
        all_results[11].contains("not an editable text field"),
        "{}",
        all_results[11]
    );
    // Password field remained untouched (`topsecret` length == 9) and form submitted cleanly.
    assert!(
        all_results[17].contains("Hello Cove姬|tools|cover.png|pwlen=9"),
        "expected published summary with intact password length in snapshot, got:\n{}",
        all_results[17]
    );
    // A dedicated worker of a loopback page runs, reaches loopback, and its private-LAN
    // request is stopped by the page's interception (Chrome has no Fetch on workers).
    assert!(
        all_results[17].contains("worker-ok") && all_results[17].contains("blocked_requests="),
        "{}",
        all_results[17]
    );
    assert!(
        all_results[18].contains("k0;") && !all_results[18].contains("k46;"),
        "{}",
        all_results[18]
    );
    assert!(
        all_results[18].contains("Hello Cove姬."),
        "{}",
        all_results[18]
    );
    for index in [20, 22] {
        assert!(
            all_results[index].contains("password fields are never filled"),
            "step {index}: {}",
            all_results[index]
        );
    }
    assert!(
        all_results[24].contains("unknown element ref"),
        "{}",
        all_results[24]
    );
    // An opaque-origin (sandboxed) frame inside the loopback page cannot reach loopback,
    // while the page itself still can (its worker reached `/ping` above).
    assert!(
        all_results[25].contains("frame-blocked"),
        "{}",
        all_results[25]
    );
    // Nor can such a frame navigate itself to loopback.
    assert!(!SELF_NAVIGATED.load(std::sync::atomic::Ordering::SeqCst));
    assert!(
        all_results[26].contains("covers the element") && all_results[26].contains("div#shield"),
        "{}",
        all_results[26]
    );
    assert!(root.path().join("interactive-shot.png").is_file());
    // The tab the link opened is followed (made current); it was not opened with
    // `allow_local`, so its load of the loopback page is refused.
    let popup_page = all_results[28]
        .split_whitespace()
        .find_map(|word| word.strip_prefix("page="))
        .unwrap_or("")
        .to_owned();
    assert!(
        !popup_page.is_empty() && popup_page != "p1" && all_results[28].contains("reach=public "),
        "{}",
        all_results[28]
    );
    assert!(
        all_results[29].contains(&format!("* {popup_page} ")),
        "{}",
        all_results[29]
    );
    assert!(
        all_results[30].contains("closed interactive browser"),
        "{}",
        all_results[30]
    );

    let mut status_cmd = cli(root.path(), data.path(), &url);
    status_cmd.args(["-p", "/browser status"]);
    let (ok, status_out, status_err) = run(status_cmd).await;
    assert!(ok, "{status_err}");
    assert!(status_out.contains("交互浏览器：未启动"), "{status_out}");

    let mut clear_cmd = cli(root.path(), data.path(), &url);
    clear_cmd.args(["-p", "/browser clear-profile"]);
    let (ok, clear_out, clear_err) = run(clear_cmd).await;
    assert!(ok, "{clear_err}");
    assert!(
        clear_out.contains("已清空交互浏览器登录态目录"),
        "{clear_out}"
    );
    assert!(!data.path().join("browser-profile").exists());
}

/// Lanes answering with a write: `beta.txt` for the lane asked for another
/// approach, `alpha.txt` for the other one.
fn racer() -> Responder {
    Arc::new(|body: &Value| {
        if has_tool_result(body) {
            return openai(json!({"content":"done"}), "stop");
        }
        let name = if mentions(body, "different approach") {
            "beta"
        } else {
            "alpha"
        };
        tool(
            "w1",
            "write",
            json!({"path": format!("{name}.txt"), "content": format!("{name}\n")}),
        )
    })
}

/// A user config whose verification command every race lane passes.
fn verifying_config(dir: &Path) -> PathBuf {
    let path = dir.join("config.json");
    std::fs::write(
        &path,
        json!({"done_verify_commands":["git --version"]}).to_string(),
    )
    .unwrap();
    path
}

fn race_id(data: &Path) -> String {
    std::fs::read_dir(data.join("race"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name()
        .into_string()
        .unwrap()
}

#[tokio::test]
async fn race_offers_two_solutions_and_applies_one_only_on_explicit_confirm() {
    let repo = repo();
    let data = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let config = verifying_config(outside.path());
    let (url, _) = mock_server(racer()).await;
    let race = |args: &[&str]| {
        let mut command = cli(repo.path(), data.path(), &url);
        command.arg("--config").arg(&config).arg("-p").args(args);
        command
    };
    let (ok, stdout, stderr) = run(race(&["/race Write the file"])).await;
    assert!(ok, "{stdout}\n{stderr}");
    // Both lanes ran on the main model (no fast model configured), B asked for
    // another approach, and both passed the shared verification.
    assert!(stdout.contains("主模型·换思路"), "{stdout}");
    assert_eq!(stdout.matches("验证 ✓").count(), 2, "{stdout}");
    assert!(stdout.contains("改动 1 个文件 +1 -0"), "{stdout}");
    // Nothing reached the user's tree yet, and the worktrees are gone.
    assert!(!repo.path().join("alpha.txt").exists());
    assert_eq!(git(repo.path(), &["worktree", "list"]).lines().count(), 1);
    // The lanes' model calls are in the ledger.
    let ledger: String = std::fs::read_dir(data.path().join("usage"))
        .unwrap()
        .flatten()
        .map(|entry| std::fs::read_to_string(entry.path()).unwrap())
        .collect();
    assert!(ledger.lines().count() >= 4, "{ledger}");
    let run_id = race_id(data.path());
    let (_, stdout, _) = run(race(&["/race"])).await;
    assert!(stdout.contains("Write the file"), "{stdout}");
    let (_, stdout, _) = run(race(&["/changes"])).await;
    assert!(stdout.contains(&format!("race:{run_id}:b")), "{stdout}");
    let (ok, stdout, stderr) = run(race(&[&format!("/changes apply race:{run_id}:b")])).await;
    assert!(ok && stdout.contains("confirm"), "{stdout}{stderr}");
    assert!(!repo.path().join("beta.txt").exists());
    let (ok, _, stderr) = run(race(&[&format!("/changes apply race:{run_id}:b confirm")])).await;
    assert!(ok, "{stderr}");
    assert_eq!(
        std::fs::read_to_string(repo.path().join("beta.txt")).unwrap(),
        "beta\n"
    );
    assert!(!repo.path().join("alpha.txt").exists());
    // The other solution cannot be applied on top (dirty tree, sibling applied).
    let (ok, _, _) = run(race(&[&format!("/changes apply race:{run_id}:a confirm")])).await;
    assert!(!ok);
}

#[tokio::test]
async fn unverified_race_solutions_are_shown_but_not_applied() {
    let repo = repo();
    let data = tempfile::tempdir().unwrap();
    let (url, _) = mock_server(racer()).await;
    let mut command = cli(repo.path(), data.path(), &url);
    command.args(["-p", "/race Write the file"]);
    let (ok, stdout, stderr) = run(command).await;
    assert!(ok, "{stdout}\n{stderr}");
    assert!(stdout.contains("未验证"), "{stdout}");
    let run_id = race_id(data.path());
    let mut apply = cli(repo.path(), data.path(), &url);
    apply.args(["-p", &format!("/changes apply race:{run_id}:a confirm")]);
    let (ok, _, _) = run(apply).await;
    assert!(!ok);
    assert!(!repo.path().join("alpha.txt").exists());
}

#[tokio::test]
async fn race_refuses_a_dirty_tree_without_starting_lanes() {
    let repo = repo();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(repo.path().join("README.md"), "edited\n").unwrap();
    let (url, requests) = mock_server(racer()).await;
    let mut command = cli(repo.path(), data.path(), &url);
    command.args(["-p", "/race Write the file"]);
    let (ok, _, stderr) = run(command).await;
    assert!(!ok && stderr.contains("干净"), "{stderr}");
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn remote_supervision_serves_status_with_a_private_token_until_stopped() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let (url, _) = mock_server(Arc::new(|_: &Value| {
        openai(json!({"content":"hi"}), "stop")
    }))
    .await;
    let mut command = cli(root.path(), data.path(), &url);
    command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
    stdin.write_all(b"/remote start\n").await.unwrap();
    let address = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let line = stdout.next_line().await.unwrap().unwrap();
            if let Some(rest) = line.strip_prefix("远程监督地址：") {
                break rest.split_whitespace().next().unwrap().to_owned();
            }
        }
    })
    .await
    .unwrap();
    let token_file: PathBuf = data.path().join("remote").join("token");
    let token = std::fs::read_to_string(&token_file).unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let status: Value = client
        .get(format!("{address}/v1/status"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["running"], json!(false));
    let unauthorized = client
        .get(format!("{address}/v1/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), 401);
    stdin.write_all(b"/remote stop\n/exit\n").await.unwrap();
    drop(stdin);
    let status = tokio::time::timeout(Duration::from_secs(30), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success());
    assert!(!token_file.exists());
}

/// A tiny local site for browser verification.
async fn site() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buffer = vec![0_u8; 8192];
                let _ = socket.read(&mut buffer).await;
                let page = r#"<!doctype html><html><body><h1>Form</h1>
<input id="name"><button id="go" onclick="document.getElementById('out').textContent='Hello '+document.getElementById('name').value">Go</button>
<div id="out"></div></body></html>"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
                    page.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    format!("http://{address}/")
}

#[tokio::test]
async fn browser_verification_passes_locally_only_with_explicit_permission() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let site = site().await;
    let workflow = files.path().join("workflow.json");
    std::fs::write(
        &workflow,
        json!({"url": site, "fixtures":{"who":"fixture-42"},"steps":[
            {"action":"fill","selector":"#name","fixture":"who"},
            {"action":"click","selector":"#go"},
            {"action":"assert_text","selector":"#out","text":"Hello fixture-42"},
            {"action":"assert_visible","selector":"#out"}
        ]})
        .to_string(),
    )
    .unwrap();
    let (url, _) = mock_server(Arc::new(|_: &Value| openai(json!({"content":"x"}), "stop"))).await;
    let mut refused = cli(root.path(), data.path(), &url);
    refused.args([
        "-p",
        &format!("/changes verify-browser {}", workflow.to_string_lossy()),
    ]);
    let (ok, stdout, stderr) = run(refused).await;
    assert!(ok, "{stderr}");
    // Without --allow-local a loopback page is never verified (or there is no browser).
    assert!(stdout.contains("Unverified"), "{stdout}");
    let has_browser = !stdout.contains("no Chrome/Edge found");
    let mut allowed = cli(root.path(), data.path(), &url);
    allowed.args([
        "-p",
        &format!(
            "/changes verify-browser {} --allow-local",
            workflow.to_string_lossy()
        ),
    ]);
    let (ok, stdout, stderr) = run(allowed).await;
    assert!(ok, "{stderr}");
    if has_browser {
        assert!(stdout.contains("Pass in"), "{stdout}{stderr}");
        assert!(
            stdout.contains("desktop 1280x800: Pass") && stdout.contains("mobile 390x844: Pass"),
            "{stdout}"
        );
        let report = stdout
            .lines()
            .find_map(|line| line.strip_prefix("报告："))
            .unwrap();
        let text = std::fs::read_to_string(report).unwrap();
        assert!(
            !text.contains("fixture-42") && !text.contains("#name"),
            "{text}"
        );
        assert!(Path::new(report).with_file_name("desktop.png").exists());
    } else {
        assert!(stdout.contains("Unverified"), "{stdout}");
    }
}

const PRICING: &str = "def price(item):\n    return item['cost']\n";
const INVOICE: &str =
    "from pricing import price\n\n\ndef format_invoice(x):\n    return f\"{price(x):.2f}\"\n";

/// A repository where `invoice.py` calls `price()` and no test refers to it.
fn pricing_repo() -> tempfile::TempDir {
    let repo = repo();
    std::fs::write(repo.path().join("pricing.py"), PRICING).unwrap();
    std::fs::write(repo.path().join("invoice.py"), INVOICE).unwrap();
    git(repo.path(), &["add", "-A"]);
    git(repo.path(), &["commit", "-q", "-m", "pricing"]);
    repo
}

#[tokio::test]
async fn changes_impact_lists_the_untested_callers_of_a_commit() {
    let repo = pricing_repo();
    let data = tempfile::tempdir().unwrap();
    git(repo.path(), &["checkout", "-q", "-b", "topic"]);
    std::fs::write(
        repo.path().join("pricing.py"),
        "def price(item, currency):\n    return item['cost'], currency\n",
    )
    .unwrap();
    git(repo.path(), &["commit", "-q", "-am", "currency"]);
    let (url, requests) =
        mock_server(Arc::new(|_: &Value| openai(json!({"content":"x"}), "stop"))).await;
    for range in ["main..topic", "main...HEAD", "HEAD"] {
        let mut command = cli(repo.path(), data.path(), &url);
        command.args(["-p", &format!("/changes impact {range}")]);
        let (ok, stdout, stderr) = run(command).await;
        assert!(ok, "{stdout}\n{stderr}");
        assert!(
            stdout.contains("[影响] 改了 1 个符号，其他文件里有 1 处使用"),
            "{range}: {stdout}"
        );
        assert!(stdout.contains("签名变化 pricing.py:1 price()"), "{stdout}");
        assert!(
            stdout.contains("invoice.py:5  format_invoice()  没有测试引用"),
            "{stdout}"
        );
        assert!(!stdout.contains(r"\\?\"), "{stdout}");
    }
    let mut command = cli(repo.path(), data.path(), &url);
    command.args(["-p", "/changes impact no-such-rev..HEAD"]);
    let (ok, _, stderr) = run(command).await;
    assert!(!ok && stderr.contains("找不到提交"), "{stderr}");
    // Read-only: no model call, nothing written.
    assert!(requests.lock().unwrap().is_empty());
    assert!(git(repo.path(), &["status", "--porcelain"]).is_empty());
}

#[tokio::test]
async fn the_end_of_a_task_shows_the_impact_and_hands_untested_callers_back_once() {
    let repo = pricing_repo();
    let data = tempfile::tempdir().unwrap();
    let (url, requests) = mock_server(Arc::new(|body: &Value| {
        if mentions(body, "[change_impact;") {
            openai(json!({"content":"checked invoice.py"}), "stop")
        } else if tool_results(body).is_empty() {
            tool(
                "e1",
                "edit",
                json!({"path":"pricing.py","old":"def price(item):","new":"def price(item, currency='CNY'):"}),
            )
        } else {
            openai(json!({"content":"price() now takes a currency"}), "stop")
        }
    }))
    .await;
    let mut command = cli(repo.path(), data.path(), &url);
    command.args(["-p", "add a currency to price()"]);
    let (ok, stdout, stderr) = run(command).await;
    assert!(ok, "{stdout}\n{stderr}");
    assert!(
        stderr.contains("[影响] 改了 1 个符号，其他文件里有 1 处使用"),
        "{stderr}"
    );
    assert!(
        stderr.contains("format_invoice()  没有测试引用"),
        "{stderr}"
    );
    let requests = requests.lock().unwrap();
    let handed: Vec<&Value> = requests
        .iter()
        .filter(|body| mentions(body, "[change_impact;"))
        .collect();
    assert!(!handed.is_empty(), "{requests:?}");
    assert!(mentions(
        handed[0],
        "invoice.py:5 in format_invoice() uses price"
    ));
    // Once: the last request carries one such notice.
    let last = requests.last().unwrap()["messages"].to_string();
    assert_eq!(last.matches("[change_impact;").count(), 1, "{last}");
    // The acceptance report keeps the counts and the untested caller.
    let report: Value = std::fs::read_dir(data.path().join("acceptance"))
        .unwrap()
        .flatten()
        .map(|entry| serde_json::from_slice(&std::fs::read(entry.path()).unwrap()).unwrap())
        .next()
        .unwrap();
    assert_eq!(report["impact"]["signature"], 1, "{report}");
    assert_eq!(report["impact"]["untested"][0]["file"], "invoice.py");
    assert_eq!(report["impact"]["handed_back"], true);
}
