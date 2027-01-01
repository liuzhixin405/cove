//! Launching the binary under test.
#![allow(dead_code)]

use std::{
    path::Path,
    process::{Output, Stdio},
};

pub fn exe() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_cove"))
}

pub fn command() -> tokio::process::Command {
    let mut command = tokio::process::Command::new(exe());
    command.env("COVE_LANG", "zh");
    command
}

/// `output()` with stdin closed. tokio's `output()` inherits stdin, so every
/// launch saw whatever the test runner's stdin was (an idle pipe under an IDE
/// or a background shell) and `-p` waited on it; tests must not depend on that.
pub trait Launch {
    async fn launch(&mut self) -> std::io::Result<Output>;
}

impl Launch for tokio::process::Command {
    async fn launch(&mut self) -> std::io::Result<Output> {
        self.stdin(Stdio::null()).output().await
    }
}

pub async fn mock_server(
    responses: Vec<String>,
) -> (String, tokio::task::JoinHandle<Vec<serde_json::Value>>) {
    use std::time::Duration;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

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
