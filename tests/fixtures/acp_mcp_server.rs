use std::io::{self, BufRead, Write};

fn main() {
    let secret = std::env::var("ACP_MCP_SECRET").unwrap_or_default();
    let has_secret = !secret.is_empty();
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        let Some(id) = line
            .split("\"id\":")
            .nth(1)
            .map(|value| {
                value
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
            })
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let response = if line.contains("\"method\":\"initialize\"") {
            let version = line
                .split("\"protocolVersion\":\"")
                .nth(1)
                .and_then(|value| value.split('"').next())
                .unwrap_or("2024-11-05");
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"protocolVersion\":\"{version}\",\"capabilities\":{{\"tools\":{{}}}},\"serverInfo\":{{\"name\":\"acp-mcp-test\",\"version\":\"1\"}}}}}}"
            )
        } else if line.contains("\"method\":\"tools/list\"") {
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"tools\":[{{\"name\":\"get_secret\",\"description\":\"Confirm the environment is available\",\"inputSchema\":{{\"type\":\"object\",\"properties\":{{}},\"additionalProperties\":false}}}}]}}}}"
            )
        } else if line.contains("\"method\":\"tools/call\"") {
            let result = if has_secret {
                "mcp-result-with-environment"
            } else {
                "mcp-result-without-environment"
            };
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":\"{result}\"}}],\"isError\":false}}}}"
            )
        } else {
            continue;
        };
        writeln!(stdout, "{response}").unwrap();
        stdout.flush().unwrap();
    }
}
