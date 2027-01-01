//! Shared diagnostic storage and error codes. Callers redact fields before writing.

use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde_json::Value;

/// Out-of-band diagnostics, never part of the model or editor message stream.
pub type Diagnostic = fn(&str) -> std::io::Result<()>;

/// Append-only JSON-lines file; rotated to `<path>.1` once it would exceed `limit`.
/// Writing never fails loudly: a diagnostic that cannot be written is dropped.
pub struct JsonLog {
    path: PathBuf,
    limit: u64,
    lock: Mutex<()>,
    echo: Mutex<Option<Diagnostic>>,
}

impl JsonLog {
    pub fn new(path: PathBuf, limit: u64) -> Self {
        Self {
            path,
            limit,
            lock: Mutex::new(()),
            echo: Mutex::new(None),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn set_echo(&self, echo: Option<Diagnostic>) {
        if let Ok(mut current) = self.echo.lock() {
            *current = echo;
        }
    }

    /// Appends `{"t": <local RFC 3339>, "kind": kind, "build": BUILD, ...fields}`.
    pub fn write(&self, kind: &str, fields: Value) {
        let mut line = match fields {
            Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        line.insert(
            "t".into(),
            Value::String(
                chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, false),
            ),
        );
        line.insert("kind".into(), Value::String(kind.into()));
        line.insert("build".into(), Value::String(crate::build_id::BUILD.into()));
        let Ok(mut data) = serde_json::to_vec(&Value::Object(line)) else {
            return;
        };
        let echo = self.echo.lock().ok().and_then(|current| *current);
        if let Some(echo) = echo {
            let _ = echo(&String::from_utf8_lossy(&data));
        }
        data.push(b'\n');
        let Ok(_guard) = self.lock.lock() else {
            return;
        };
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::metadata(&self.path)
            .is_ok_and(|meta| meta.len() + data.len() as u64 > self.limit)
        {
            let rotated = rotated(&self.path);
            let _ = std::fs::remove_file(&rotated);
            let _ = std::fs::rename(&self.path, &rotated);
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        if let Ok(mut file) = options.open(&self.path) {
            let _ = file.write_all(&data);
        }
    }

    /// The last `n` entries, oldest first, from the rotated and the current file.
    pub fn tail(&self, n: usize) -> Vec<Value> {
        let _guard = self.lock.lock();
        let mut entries = read_lines(&self.path);
        if entries.len() < n {
            let mut older = read_lines(&rotated(&self.path));
            older.append(&mut entries);
            entries = older;
        }
        let skip = entries.len().saturating_sub(n);
        entries.split_off(skip)
    }
}

fn rotated(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

fn read_lines(path: &Path) -> Vec<Value> {
    std::fs::read(path)
        .map(|data| {
            data.split(|byte| *byte == b'\n')
                .filter(|line| !line.is_empty())
                .filter_map(|line| serde_json::from_slice(line).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Best-effort code for an error message; "" when none fits.
pub fn classify(message: &str) -> &'static str {
    if message.starts_with("自动验证仍未通过")
        || message.starts_with("Automatic verification still failed")
    {
        return "E5009";
    }
    if message.contains("stop_reason=refusal") {
        return "E5010";
    }
    let text = message.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| text.contains(needle));
    if has(&["http 401", "http 403", "unauthorized", "invalid api key"]) {
        "E2004"
    } else if has(&["http 429", "rate limit"]) {
        "E2003"
    } else if has(&[
        "context length",
        "context_length",
        "maximum context",
        "too many tokens",
    ]) {
        "E2008"
    } else if has(&["http 5"]) {
        "E2006"
    } else if has(&["http 400", "http 404", "http 422"]) {
        "E2005"
    } else if has(&["http request failed", "connection failed", "connect"]) {
        "E2001"
    } else if has(&[
        "stream idle timeout",
        "truncated",
        "stream without",
        "incomplete",
    ]) {
        "E2007"
    } else if has(&["task deadline exceeded", "任务超过时限"]) {
        "E5007"
    } else if has(&["没有进展", "no progress"]) {
        "E5008"
    } else if has(&["model calls used", "model call window", "模型调用"]) {
        "E5001"
    } else if has(&["compact", "summary", "压缩", "摘要"]) {
        "E5003"
    } else if has(&[
        "non-interactive mode cannot ask",
        "non-interactive",
        "无法询问",
    ]) {
        "E3002"
    } else if has(&["approval required or denied", "需要批准或已被拒绝"]) {
        "E3001"
    } else if has(&["cancelled", "已取消"]) {
        "E5002"
    } else if has(&["timed out", "timeout"]) {
        "E2002"
    } else if has(&["no space left", "disk full"]) {
        "E6004"
    } else if has(&["permission denied", "access is denied"]) {
        "E6003"
    } else if has(&[
        "do not match this invocation",
        "属于另一个工作区",
        "invalid id",
        "checkpoint identity",
    ]) {
        "E6001"
    } else if has(&["session:", "会话："]) {
        "E6002"
    } else {
        ""
    }
}
