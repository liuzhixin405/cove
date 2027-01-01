//! Configuration: CLI arguments, the user config and profiles, the project `.cove.json`, and project trust.

pub mod trust;

use std::{
    collections::BTreeMap,
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Context;
use clap::Parser;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::safety::permission::Mode;

/// Wire protocol; each named provider maps onto one of these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Openai,
    Responses,
    Anthropic,
}

#[derive(Clone, Parser)]
#[command(version = crate::build_id::label(), about ="Cove Rust preview: a permission-aware coding agent")]
pub struct Cli {
    /// Run as an Agent Client Protocol v1 subprocess.
    #[arg(
        long,
        conflicts_with_all = [
            "print",
            "prompt",
            "resume",
            "continue_task",
            "doctor",
            "list_sessions",
            "dump_system_prompt"
        ]
    )]
    pub acp: bool,
    /// One-shot prompt; piped stdin is appended (`cat log | cove -p "explain"`). Never reads approval answers from stdin.
    #[arg(short = 'p', long, conflicts_with = "prompt", num_args = 0..=1, default_missing_value = "", value_name = "PROMPT")]
    pub print: Option<String>,
    /// Single task with local approval prompts when attached to a terminal.
    pub prompt: Option<String>,
    /// Open a saved session (must match cwd, provider, model and token prices).
    #[arg(short = 'r', long)]
    pub resume: Option<String>,
    /// Attach a text file to the -p prompt (repeatable; at most 256 KiB each).
    #[arg(long = "file", value_name = "PATH", requires = "print")]
    pub files: Vec<PathBuf>,
    /// Attach an image to the -p prompt (repeatable).
    #[arg(long = "image", value_name = "PATH", requires = "print")]
    pub images: Vec<PathBuf>,
    /// Print the system prompt this invocation would use, then exit.
    #[arg(long)]
    pub dump_system_prompt: bool,
    /// Outbound proxy URL (http://, https://, socks5://, socks5h://), `system` or `none`;
    /// config `proxy` [default: system proxy and HTTPS_PROXY/ALL_PROXY].
    #[arg(long, env = "COVE_PROXY")]
    pub proxy: Option<String>,
    /// Echo trace events (model calls, tools, compactions) to stderr; config `debug`.
    #[arg(short = 'd', long)]
    pub debug: bool,
    /// Show complete tool results instead of their first lines; config `verbose`.
    #[arg(long)]
    pub verbose: bool,
    /// Run the diagnostic checks (config, key, network, tools, data dir) and exit.
    #[arg(long)]
    pub doctor: bool,
    /// Continue an interrupted task once, without interactive approval input.
    #[arg(long = "continue", requires = "resume", conflicts_with_all = ["print", "prompt"])]
    pub continue_task: bool,
    /// Private session/checkpoint directory, outside the workspace.
    #[arg(long, env = "COVE_DATA_DIR")]
    pub data_dir: Option<PathBuf>,
    /// Model context window in tokens [default: from the model table, else 32000].
    #[arg(long)]
    pub context_window: Option<usize>,
    /// Legacy context limit in bytes (about 3 per token).
    #[arg(long, hide = true)]
    pub context_bytes: Option<usize>,
    /// JSON config [default: <data-dir>/config.json when present]. Project config is never auto-loaded.
    #[arg(long, env = "COVE_CONFIG")]
    pub config: Option<PathBuf>,
    /// Profile from the config's `profiles`; overrides `active_profile`.
    #[arg(long, env = "COVE_PROFILE")]
    pub profile: Option<String>,
    /// Permit configured MCP servers/hooks to request process authorization.
    #[arg(long)]
    pub trust_extensions: bool,
    /// Provider name (openai, anthropic, deepseek, glm, kimi, qwen, ...); replaces the configured provider.
    #[arg(long, env = "COVE_PROVIDER")]
    pub provider: Option<String>,
    #[arg(long, env = "COVE_MODEL")]
    pub model: Option<String>,
    /// Model of explore sub-agents: fast (default) or main (`explore_model`).
    #[arg(long, value_name = "fast|main")]
    pub explore_model: Option<String>,
    /// API root including /v1 when needed, not the final endpoint.
    #[arg(long, env = "COVE_BASE_URL")]
    pub base_url: Option<String>,
    #[arg(long, default_value = ".", value_name = "DIRECTORY")]
    pub cwd: PathBuf,
    /// bypass (default) allows all but deny rules and catastrophic commands, and still asks the user questions; auto allows the same and never asks (unattended); default asks for writes outside the project, extension processes, network beyond web reads and shell lines that write, delete, push, install, change system settings, end processes or run unreadable code; plan is read-only [default: bypass].
    #[arg(long, value_enum)]
    pub permission: Option<Mode>,
    /// Model requests per task; 0 means no limit [default: no limit; a task stops when it makes no progress].
    #[arg(long)]
    pub max_turns: Option<u32>,
    /// Task time limit in seconds [default: no limit].
    #[arg(long)]
    pub timeout: Option<u64>,
    /// Output token limit per model request [default: the model's own limit].
    #[arg(long)]
    pub max_output_tokens: Option<u32>,
    #[arg(long)]
    pub input_price: Option<f64>,
    #[arg(long)]
    pub output_price: Option<f64>,
    /// List saved sessions of this workspace (`all`: every workspace) and exit.
    #[arg(long, value_name = "all", num_args = 0..=1, default_missing_value = "project")]
    pub list_sessions: Option<String>,
    /// No background memory extraction or automatic dream consolidation.
    #[arg(long)]
    pub no_auto: bool,
}

struct ProviderInfo {
    name: &'static str,
    display: &'static str,
    setup: Option<&'static str>,
    default_model: Option<&'static str>,
    protocol: Protocol,
    base_url: &'static str,
    env: &'static [&'static str],
}

/// Provider names, default API roots and their key environment variables.
const PROVIDERS: &[ProviderInfo] = &[
    p(
        "deepseek",
        "DeepSeek",
        Some("DeepSeek"),
        Some("deepseek-v4-pro"),
        Protocol::Openai,
        "https://api.deepseek.com/v1",
        &["DEEPSEEK_API_KEY"],
    ),
    p(
        "openai",
        "OpenAI API",
        Some("OpenAI"),
        Some("gpt-4o"),
        Protocol::Openai,
        "https://api.openai.com/v1",
        &["OPENAI_API_KEY"],
    ),
    p(
        "anthropic",
        "Anthropic API",
        Some("Anthropic Claude"),
        Some("claude-sonnet-5-6"),
        Protocol::Anthropic,
        "https://api.anthropic.com/v1",
        &["ANTHROPIC_API_KEY"],
    ),
    p(
        "glm",
        "glm",
        Some("智谱 GLM"),
        None,
        Protocol::Openai,
        "https://open.bigmodel.cn/api/paas/v4",
        &["GLM_API_KEY", "ZHIPU_API_KEY", "BIGMODEL_API_KEY"],
    ),
    p(
        "kimi",
        "kimi",
        Some("月之暗面 Kimi"),
        None,
        Protocol::Openai,
        "https://api.moonshot.cn/v1",
        &["KIMI_API_KEY", "MOONSHOT_API_KEY"],
    ),
    p(
        "qwen",
        "qwen",
        Some("阿里云通义千问 Qwen (DashScope)"),
        None,
        Protocol::Openai,
        "https://dashscope.aliyuncs.com/compatible-mode/v1",
        &["QWEN_API_KEY", "DASHSCOPE_API_KEY"],
    ),
    p(
        "doubao",
        "doubao",
        Some("火山引擎豆包 Doubao (Ark)"),
        None,
        Protocol::Openai,
        "https://ark.cn-beijing.volces.com/api/v3",
        &["DOUBAO_API_KEY", "ARK_API_KEY", "VOLCENGINE_API_KEY"],
    ),
    p(
        "openrouter",
        "OpenRouter",
        Some("OpenRouter"),
        None,
        Protocol::Openai,
        "https://openrouter.ai/api/v1",
        &["OPENROUTER_API_KEY"],
    ),
    p(
        "siliconflow",
        "siliconflow",
        Some("硅基流动 SiliconFlow"),
        None,
        Protocol::Openai,
        "https://api.siliconflow.cn/v1",
        &["SILICONFLOW_API_KEY"],
    ),
    p(
        "openai-compatible",
        "OpenAI 兼容端点",
        Some("其他 OpenAI 兼容接口（本地或网关）"),
        Some("gpt-4o"),
        Protocol::Openai,
        "https://api.openai.com/v1",
        &["OPENAI_API_KEY"],
    ),
    p(
        "openai-responses",
        "OpenAI Responses",
        Some("OpenAI Responses（需指定模型）"),
        None,
        Protocol::Responses,
        "https://api.openai.com/v1",
        &["OPENAI_API_KEY"],
    ),
    p(
        "bedrock",
        "Amazon Bedrock",
        None,
        Some("anthropic.claude-sonnet-5"),
        Protocol::Anthropic,
        "",
        &["AWS_BEARER_TOKEN_BEDROCK"],
    ),
    p(
        "groq",
        "groq",
        None,
        None,
        Protocol::Openai,
        "https://api.groq.com/openai/v1",
        &["GROQ_API_KEY"],
    ),
    p(
        "together",
        "together",
        None,
        None,
        Protocol::Openai,
        "https://api.together.xyz/v1",
        &["TOGETHER_API_KEY"],
    ),
    p(
        "fireworks",
        "fireworks",
        None,
        None,
        Protocol::Openai,
        "https://api.fireworks.ai/inference/v1",
        &["FIREWORKS_API_KEY"],
    ),
    p(
        "xai",
        "xai",
        None,
        None,
        Protocol::Openai,
        "https://api.x.ai/v1",
        &["XAI_API_KEY", "GROK_API_KEY"],
    ),
    p(
        "mistral",
        "mistral",
        None,
        None,
        Protocol::Openai,
        "https://api.mistral.ai/v1",
        &["MISTRAL_API_KEY"],
    ),
];

const fn p(
    name: &'static str,
    display: &'static str,
    setup: Option<&'static str>,
    default_model: Option<&'static str>,
    protocol: Protocol,
    base_url: &'static str,
    env: &'static [&'static str],
) -> ProviderInfo {
    ProviderInfo {
        name,
        display,
        setup,
        default_model,
        protocol,
        base_url,
        env,
    }
}

const ALIASES: &[(&str, &str)] = &[
    ("claude", "anthropic"),
    ("openai_compatible", "openai-compatible"),
    ("compatible", "openai-compatible"),
    ("zhipu", "glm"),
    ("bigmodel", "glm"),
    ("moonshot", "kimi"),
    ("dashscope", "qwen"),
    ("tongyi", "qwen"),
    ("ark", "doubao"),
    ("grok", "xai"),
    ("aws", "bedrock"),
    ("aws-bedrock", "bedrock"),
    ("amazon-bedrock", "bedrock"),
];

/// Model or credentials are missing; an interactive start can offer the setup wizard.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct NeedsSetup(pub String);

/// Default models of the providers that have one; other providers need an explicit model.
pub fn default_model(provider: &str) -> Option<&'static str> {
    provider_info(provider).and_then(|p| p.default_model)
}

pub(crate) fn setup_choices() -> impl Iterator<Item = (&'static str, &'static str)> {
    PROVIDERS
        .iter()
        .filter_map(|p| p.setup.map(|label| (p.name, label)))
}

pub(crate) fn provider_label(name: &str) -> &str {
    provider_info(name).map_or(name, |p| p.display)
}

/// Catalog entry for the setup wizard: canonical name, default API root and key variables.
pub fn provider_defaults(name: &str) -> Option<(&'static str, String, &'static [&'static str])> {
    provider_info(name).map(|info| (info.name, default_base_url(info), info.env))
}

/// Wire protocol of a catalog provider; unknown names speak the OpenAI protocol.
pub fn provider_protocol(name: &str) -> Protocol {
    provider_info(name).map_or(Protocol::Openai, |info| info.protocol)
}

pub fn data_dir(cli: &Cli) -> anyhow::Result<PathBuf> {
    match &cli.data_dir {
        Some(path) => Ok(path.clone()),
        None => {
            let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "请用 --data-dir 指定数据目录，或设置主目录环境变量（USERPROFILE/HOME）"
                    )
                })?;
            Ok(PathBuf::from(home).join(".cove"))
        }
    }
}

fn provider_info(name: &str) -> Option<&'static ProviderInfo> {
    let name = name.trim().to_ascii_lowercase();
    let name = ALIASES
        .iter()
        .find(|(alias, _)| *alias == name)
        .map_or(name.as_str(), |(_, canonical)| canonical);
    PROVIDERS.iter().find(|info| info.name == name)
}

fn default_base_url(info: &ProviderInfo) -> String {
    if info.name != "bedrock" {
        return info.base_url.into();
    }
    let region = ["AWS_REGION", "AWS_DEFAULT_REGION"]
        .iter()
        .filter_map(|key| std::env::var(key).ok())
        .map(|value| value.trim().to_owned())
        .find(|value| !value.is_empty())
        .unwrap_or_else(|| "us-east-1".into());
    // The native runtime API, as Claude Code uses it; the Anthropic-compatible
    // `bedrock-mantle` endpoint rejects callers by region and stays available via base_url.
    format!("https://bedrock-runtime.{region}.amazonaws.com")
}

/// Accepts a pasted full endpoint; Anthropic roots get the `/v1` the SDKs append.
pub fn normalize_base_url(raw: &str, protocol: Protocol) -> String {
    let url = raw.trim().trim_end_matches('/');
    match protocol {
        Protocol::Openai | Protocol::Responses => {
            let mut url = url
                .strip_suffix(if matches!(protocol, Protocol::Responses) {
                    "/responses"
                } else {
                    "/chat/completions"
                })
                .unwrap_or(url)
                .trim_end_matches('/');
            while let Some(shorter) = url.strip_suffix("/v1/v1") {
                url = &url[..shorter.len() + 3];
            }
            url.into()
        }
        Protocol::Anthropic => {
            let url = url
                .strip_suffix("/messages")
                .unwrap_or(url)
                .trim_end_matches('/');
            if url.ends_with("/v1") {
                url.into()
            } else {
                format!("{url}/v1")
            }
        }
    }
}

#[derive(Clone, Default, Deserialize)]
struct ProviderConfig {
    #[serde(default)]
    name: String,
    api_key: Option<String>,
    /// Several keys of one account or team, used round-robin.
    api_keys: Option<Vec<String>>,
    base_url: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(untagged)]
enum ProviderField {
    Name(String),
    Full(ProviderConfig),
}

impl From<ProviderField> for ProviderConfig {
    fn from(field: ProviderField) -> Self {
        match field {
            ProviderField::Name(name) => Self {
                name,
                ..Self::default()
            },
            ProviderField::Full(config) => config,
        }
    }
}

/// Model settings, shared by the config root and each profile.
#[derive(Clone, Default, Deserialize)]
struct Profile {
    model: Option<String>,
    provider: Option<ProviderField>,
    #[serde(alias = "mode")]
    permission_mode: Option<String>,
    max_iterations: Option<u32>,
    stall_rounds: Option<u32>,
    max_turn_minutes: Option<u64>,
    subagent_max_iterations: Option<u32>,
    system_prompt: Option<String>,
    max_output_tokens: Option<u32>,
    context_window: Option<usize>,
    context_bytes: Option<usize>,
    input_price: Option<f64>,
    output_price: Option<f64>,
    model_fast: Option<String>,
    /// fast (default) or main: the model explore sub-agents run on.
    explore_model: Option<String>,
    thinking: Option<String>,
    effort: Option<String>,
    show_reasoning: Option<bool>,
    live_output: Option<bool>,
}

impl Profile {
    /// Fields set in `self` win over `base`; a provider block replaces the whole block.
    fn over(self, base: Self) -> Self {
        Self {
            model: self.model.or(base.model),
            provider: self.provider.or(base.provider),
            permission_mode: self.permission_mode.or(base.permission_mode),
            max_iterations: self.max_iterations.or(base.max_iterations),
            stall_rounds: self.stall_rounds.or(base.stall_rounds),
            max_turn_minutes: self.max_turn_minutes.or(base.max_turn_minutes),
            subagent_max_iterations: self
                .subagent_max_iterations
                .or(base.subagent_max_iterations),
            system_prompt: self.system_prompt.or(base.system_prompt),
            max_output_tokens: self.max_output_tokens.or(base.max_output_tokens),
            context_window: self.context_window.or(base.context_window),
            context_bytes: self.context_bytes.or(base.context_bytes),
            input_price: self.input_price.or(base.input_price),
            output_price: self.output_price.or(base.output_price),
            model_fast: self.model_fast.or(base.model_fast),
            explore_model: self.explore_model.or(base.explore_model),
            thinking: self.thinking.or(base.thinking),
            effort: self.effort.or(base.effort),
            show_reasoning: self.show_reasoning.or(base.show_reasoning),
            live_output: self.live_output.or(base.live_output),
        }
    }
}

const PROFILE_KEYS: &[&str] = &[
    "model",
    "provider",
    "permission_mode",
    "mode",
    "max_iterations",
    "stall_rounds",
    "max_turn_minutes",
    "subagent_max_iterations",
    "system_prompt",
    "max_output_tokens",
    "context_window",
    "context_bytes",
    "input_price",
    "output_price",
    "model_fast",
    "explore_model",
    "thinking",
    "effort",
    "show_reasoning",
    "live_output",
    "debug",
    "verbose",
];
/// Retired keys, accepted silently so an older config stays quiet.
const LEGACY_KEYS: &[&str] = &["telemetry", "thinking_tokens"];
const ROOT_KEYS: &[&str] = &[
    "active_profile",
    "profiles",
    "model_context_windows",
    "extensions",
    "done_verify_commands",
    "done_verify_auto",
    "done_verify_timeout_seconds",
    "done_verify_idle_seconds",
    "web_search",
    "proxy",
    "mcp_servers",
    "disabled_skills",
    "skills_registry",
    "browser_path",
    "shell",
    "max_sessions",
    "memory_embedding",
    "agent_types",
    "experimental_tools",
    "regression_command",
    "max_background_agents",
    "split_suggest_minutes",
    "overlay_check",
    "mergiraf_path",
];
const PROVIDER_KEYS: &[&str] = &["name", "api_key", "api_keys", "base_url"];
pub const MODEL_CONTEXT_WINDOWS_CACHE: &str = "model-context-windows.json";

/// The window of a model served by a loopback server that reported `served`: the
/// server's report, capped by `learned`, a window an overflow error showed to be the
/// real one (the server can report more than one request may use).
pub fn served_window_capped(served: usize, learned: Option<usize>) -> usize {
    learned.map_or(served, |learned| learned.min(served))
}

/// A model-call limit: unset or `0` is no limit.
fn unlimited_if_zero(limit: Option<u32>) -> u32 {
    limit.filter(|limit| *limit > 0).unwrap_or(u32::MAX)
}

pub fn model_context_cache_key(provider: &str, base_url: &str, model: &str) -> String {
    let mut hash = Sha256::new();
    for part in [provider, base_url, &model.to_ascii_lowercase()] {
        hash.update(part.as_bytes());
        hash.update([0]);
    }
    format!("{:x}", hash.finalize())
}

#[derive(Default, Deserialize)]
struct FileConfig {
    #[serde(flatten)]
    root: Profile,
    active_profile: Option<String>,
    #[serde(default)]
    profiles: BTreeMap<String, Profile>,
    #[serde(default)]
    extensions: crate::extensions::ExtensionConfig,
    /// Replaces automatic detection; an empty list turns the gate off.
    done_verify_commands: Option<Vec<String>>,
    done_verify_auto: Option<bool>,
    done_verify_timeout_seconds: Option<u64>,
    done_verify_idle_seconds: Option<u64>,
    web_search: Option<WebSearchConfig>,
    /// Windows learned from servers' overflow errors (lower-case model -> tokens).
    #[serde(default)]
    model_context_windows: BTreeMap<String, usize>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSearchConfig {
    /// tavily, brave or duckduckgo; unset picks by available key.
    pub provider: Option<String>,
    pub api_key: Option<String>,
}

impl FileConfig {
    fn read(path: &Path, warnings: &mut Vec<String>) -> anyhow::Result<(Self, Value)> {
        Self::parse(read_json_file(path)?, path, warnings)
    }

    fn parse(
        value: Value,
        path: &Path,
        warnings: &mut Vec<String>,
    ) -> anyhow::Result<(Self, Value)> {
        anyhow::ensure!(
            value.get("base_url").is_none(),
            "config：请把顶层的 \"base_url\" 移到 \"provider\" 中：{{\"base_url\": ...}}"
        );
        let unknown = unknown_keys(&value);
        if !unknown.is_empty() {
            warnings.push(format!(
                "config：已忽略 cove 不支持的键：{}",
                unknown.join(", ")
            ));
        }
        if has_api_key(&value) {
            warn_if_shared(path, warnings);
        }
        let parsed = serde_json::from_value(value.clone())
            .with_context(|| format!("解析配置文件 {} 失败", crate::paths::display(path)))?;
        Ok((parsed, value))
    }

    /// Root values overlaid by the selected profile.
    fn resolve(&mut self, requested: Option<String>) -> anyhow::Result<(Option<String>, Profile)> {
        let root = std::mem::take(&mut self.root);
        let Some(name) = requested
            .or_else(|| self.active_profile.clone())
            .filter(|name| !name.trim().is_empty())
        else {
            return Ok((None, root));
        };
        let profile = self.profiles.remove(&name).ok_or_else(|| {
            let known: Vec<_> = self.profiles.keys().map(String::as_str).collect();
            anyhow::anyhow!(
                "配置中没有 profile {name:?}；已配置的有：[{}]",
                known.join(", ")
            )
        })?;
        Ok((Some(name), profile.over(root)))
    }
}

/// The user config as JSON (64 KiB cap, UTF-8 BOM tolerated).
pub fn read_json_file(path: &Path) -> anyhow::Result<Value> {
    let mut data = Vec::new();
    std::fs::File::open(path)
        .with_context(|| format!("打开配置文件 {} 失败", crate::paths::display(path)))?
        .take(64 * 1024 + 1)
        .read_to_end(&mut data)?;
    anyhow::ensure!(data.len() <= 64 * 1024, "配置文件超过 64 KiB");
    // Windows PowerShell 5.1 writes UTF-8 with a BOM.
    let data = data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&data);
    serde_json::from_slice(data)
        .with_context(|| format!("解析配置文件 {} 失败", crate::paths::display(path)))
}

/// Writes the user config atomically (owner-only on Unix: it may hold API keys).
/// Callers that read the file first hold `crate::persist::lock_for(path)`.
pub fn write_json_file(path: &Path, value: &Value) -> anyhow::Result<()> {
    crate::persist::write_atomic(path, serde_json::to_string_pretty(value)?.as_bytes(), true)?;
    Ok(())
}

/// Comma-separated keys from one variable or config string.
fn split_keys(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty())
        .collect()
}

fn unknown_keys(value: &Value) -> Vec<String> {
    fn object_keys(value: &Value, prefix: &str, allowed: &[&str], out: &mut Vec<String>) {
        let Some(object) = value.as_object() else {
            return;
        };
        for key in object
            .keys()
            .filter(|key| !allowed.contains(&key.as_str()) && !LEGACY_KEYS.contains(&key.as_str()))
        {
            out.push(format!("{prefix}{key}"));
        }
        if let Some(provider) = object.get("provider") {
            object_keys(provider, &format!("{prefix}provider."), PROVIDER_KEYS, out);
        }
    }
    let mut out = Vec::new();
    // `gates` reads its own keys from the effective config JSON: one list, so a new
    // gate key cannot be reported as unsupported while it is in use.
    let root: Vec<&str> = PROFILE_KEYS
        .iter()
        .chain(ROOT_KEYS)
        .chain(crate::safety::gates::CONFIG_KEYS)
        .copied()
        .collect();
    object_keys(value, "", &root, &mut out);
    let profile_keys: Vec<&str> = root
        .iter()
        .copied()
        .filter(|key| !matches!(*key, "active_profile" | "profiles"))
        .collect();
    if let Some(profiles) = value.get("profiles").and_then(Value::as_object) {
        for (name, profile) in profiles {
            object_keys(
                profile,
                &format!("profiles.{name}."),
                &profile_keys,
                &mut out,
            );
        }
    }
    out
}

fn has_api_key(value: &Value) -> bool {
    let set = |profile: &Value| {
        profile
            .pointer("/provider/api_key")
            .and_then(Value::as_str)
            .is_some_and(|key| !key.trim().is_empty())
            || profile
                .pointer("/provider/api_keys")
                .and_then(Value::as_array)
                .is_some_and(|keys| !keys.is_empty())
    };
    set(value)
        || value
            .get("profiles")
            .and_then(Value::as_object)
            .is_some_and(|profiles| profiles.values().any(set))
}

#[cfg(unix)]
fn warn_if_shared(path: &Path, warnings: &mut Vec<String>) {
    use std::os::unix::fs::PermissionsExt;
    if std::fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o077 != 0) {
        warnings.push(format!(
            "config：{} 含有 API key，但其他用户可读；请运行 chmod 600",
            crate::paths::display(&path)
        ));
    }
}

#[cfg(not(unix))]
fn warn_if_shared(_: &Path, _: &mut Vec<String>) {}

/// Permission modes; the older names `ask` and `readonly` stay accepted.
fn parse_mode(raw: &str) -> anyhow::Result<Mode> {
    Mode::parse(raw).ok_or_else(|| {
        anyhow::anyhow!("未知的 permission_mode {raw:?}；可用值：default、plan、auto、bypass")
    })
}

/// A boolean config key of the effective config (root overlaid by the profile).
fn flag(file: &Value, key: &str) -> bool {
    file.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// The config object as modules see it: root keys overlaid by the selected profile's keys.
fn effective_json(raw: &Value, profile: Option<&str>) -> Value {
    let mut merged = raw.as_object().cloned().unwrap_or_default();
    merged.remove("profiles");
    if let Some(Value::Object(keys)) = profile.and_then(|name| {
        raw.pointer(&format!(
            "/profiles/{}",
            name.replace('~', "~0").replace('/', "~1")
        ))
    }) {
        for (key, value) in keys {
            merged.insert(key.clone(), value.clone());
        }
    }
    Value::Object(merged)
}

pub struct Settings {
    pub runtime: RuntimeSettings,
    pub extensions: crate::extensions::ExtensionConfig,
    pub extension_base: PathBuf,
    /// `--trust-extensions`, or the project was trusted with `/config trust`.
    pub trust_extensions: bool,
    /// The cwd's `.cove.json` as loaded (path, hash, applied/ignored keys).
    pub project_config: Option<crate::config::trust::ProjectConfig>,
    pub warnings: Vec<String>,
    pub cwd: PathBuf,
    pub prompt: Option<String>,
    pub resume: Option<String>,
    pub continue_task: bool,
    pub one_shot: bool,
    pub data_dir: PathBuf,
    pub permission: Mode,
    pub interactive: bool,
    /// Commands run when a task that changed files ends; empty disables the gate.
    pub verify_commands: Vec<String>,
    /// Total limit of a check; `None` is an hour (`process::WATCHED_TOTAL`).
    pub verify_timeout: Option<Duration>,
    /// A check without any sign of work for this long is stopped; `None` is 180 s.
    pub verify_idle: Option<Duration>,
    pub web_search: WebSearchConfig,
    /// `--dump-system-prompt`: print the assembled system prompt and exit.
    pub dump_system_prompt: bool,
    /// `--no-auto`: no background memory extraction or automatic dreams.
    pub no_auto: bool,
}

impl std::ops::Deref for Settings {
    type Target = RuntimeSettings;

    fn deref(&self) -> &Self::Target {
        &self.runtime
    }
}

impl std::ops::DerefMut for Settings {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.runtime
    }
}

/// Replaced as a unit between tasks. Workspace, permissions and startup services
/// belong to `Settings`, not to the active model profile.
pub struct RuntimeSettings {
    /// Effective config JSON (root + selected profile) for modules that read their own keys.
    /// Keys read this way must also be listed in `ROOT_KEYS`/`PROFILE_KEYS` (or
    /// `gates::CONFIG_KEYS`).
    pub file: Value,
    /// Config file actually loaded and selected profile, for diagnostics.
    pub config_path: Option<PathBuf>,
    pub profile: Option<String>,
    pub provider: String,
    pub protocol: Protocol,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    /// Every usable key, `api_key` first; more than one forms a round-robin pool.
    pub api_keys: Vec<String>,
    /// Where the key came from (an environment variable or the config), for `/status usage`.
    pub key_source: String,
    /// Cheaper model for simple tasks and background calls (`model_fast`).
    pub model_fast: Option<String>,
    /// `explore_model`: explore sub-agents run on the fast model (default) or the main one.
    pub explore_fast: bool,
    pub thinking: Option<crate::model::provider::Thinking>,
    pub effort: Option<String>,
    /// Print reasoning text live instead of hiding it.
    pub show_reasoning: bool,
    /// Stream command output live in the console (default true); false shows only the
    /// finished summary with a short tail.
    pub live_output: bool,
    /// The command line this run started with, for reloading after live changes.
    pub cli: Cli,
    pub instructions: Option<String>,
    /// Model window and the compaction budget derived from it, in estimated tokens.
    pub context_window: usize,
    pub context_tokens: usize,
    /// This run may ask a loopback server for its real window (`adopt_local_window`):
    /// set by `main` for terminal sessions only, so a scripted endpoint never gets
    /// an extra request. Loading leaves it false; a reload carries it over.
    pub probe_local_window: bool,
    /// The window the loopback server reported (`adopt_local_window`), for every
    /// model served there, sub-agents' included. `None` when not probed.
    pub served_window: Option<usize>,
    /// Model calls a task may make; `u32::MAX` (the default) is no limit.
    pub max_turns: u32,
    /// Rounds without new changes or information that stop a task (0 = off).
    pub stall_rounds: u32,
    /// The task's deadline; `None` (the default) is none.
    pub timeout: Option<Duration>,
    pub max_output_tokens: u32,
    pub prices: Option<(f64, f64)>,
    pub subagent_max_turns: u32,
    /// `debug` / `-d`: trace events echoed to stderr.
    pub debug: bool,
    /// `verbose`: complete tool results in the terminal.
    pub verbose: bool,
}

impl Settings {
    pub(crate) fn apply_runtime(&mut self, mut next: Settings) -> Vec<String> {
        let mut changed: Vec<_> = ROOT_KEYS
            .iter()
            .chain(crate::safety::gates::CONFIG_KEYS)
            .copied()
            .filter(|key| {
                !matches!(
                    *key,
                    "profiles" | "active_profile" | "proxy" | "model_context_windows"
                )
            })
            .filter(|key| self.file.get(*key) != next.file.get(*key))
            .collect();
        if self.permission != next.permission {
            changed.push("permission_mode（当前权限不变，可用 /mode 修改）");
        }
        if !changed.is_empty() {
            next.warnings
                .push(format!("以下配置需重启后生效：{}", changed.join("、")));
        }
        if self.max_turns != next.max_turns
            || self.subagent_max_turns != next.subagent_max_turns
            || self.context_tokens != next.context_tokens
            || self.max_output_tokens != next.max_output_tokens
            || self.prices != next.prices
            || self.protocol != next.protocol
            || self.compact_ahead() != next.compact_ahead()
        {
            next.warnings.push("新限额从下一任务及新建子代理生效；收尾检查和内置审查仍使用启动时的配置，重启后更新".into());
        }
        self.runtime = next.runtime;
        next.warnings
    }

    pub fn load(cli: Cli) -> anyhow::Result<Self> {
        let raw = match Self::config_file(&cli)? {
            Some(path) => Some(read_json_file(&path)?),
            None => None,
        };
        Self::load_with(cli, raw)
    }

    /// The user config file in use: `--config`, else `<data-dir>/config.json` when present.
    pub fn config_file(cli: &Cli) -> anyhow::Result<Option<PathBuf>> {
        Ok(match &cli.config {
            Some(path) => Some(path.clone()),
            None => Some(data_dir(cli)?.join("config.json")).filter(|path| path.is_file()),
        })
    }

    /// True when one of `keys` is set by the user in the config, at the root or in
    /// the active profile.
    fn configured(&self, keys: &[&str]) -> bool {
        let profile = self
            .profile
            .as_deref()
            .and_then(|profile| self.file.get("profiles")?.get(profile));
        keys.iter().any(|key| {
            self.file.get(*key).is_some() || profile.is_some_and(|block| block.get(*key).is_some())
        })
    }

    /// Whether compaction summaries may be written ahead in the background: not on a
    /// local server, whose one GPU and shared KV cache make them queue with, or slow
    /// down, the task's own requests (0100).
    pub fn compact_ahead(&self) -> bool {
        !crate::memory::extract::is_local(&self.base_url)
    }

    /// True when the user pinned the context window via CLI or config (root or profile).
    pub fn window_configured(&self) -> bool {
        self.cli.context_window.is_some()
            || self.cli.context_bytes.is_some()
            || self.configured(&["context_window", "context_bytes"])
            || self
                .file
                .get("model_context_windows")
                .and_then(|windows| windows.get(self.model.to_ascii_lowercase()))
                .is_some()
    }

    /// The window an overflow error taught for this provider, endpoint and model.
    fn learned_window(&self) -> Option<usize> {
        read_json_file(&self.data_dir.join(MODEL_CONTEXT_WINDOWS_CACHE))
            .ok()?
            .get(model_context_cache_key(
                &self.provider,
                &self.base_url,
                &self.model,
            ))?
            .as_u64()
            .and_then(|window| usize::try_from(window).ok())
            .filter(|window| (8192..=10_000_000).contains(window))
    }

    /// True when the user pinned the reply limit via CLI or config (root or profile).
    fn output_configured(&self) -> bool {
        self.cli.max_output_tokens.is_some() || self.configured(&["max_output_tokens"])
    }

    /// A loopback server (llama.cpp etc.) knows its real per-request context, which
    /// beats the built-in table's guess for local models. When this run may probe
    /// (`probe_local_window`) and no window is pinned, takes the server's window as
    /// if it were configured: records it in `served_window`, and derives the reply
    /// limit (unless pinned) and the context budget from it. `reported_before` is
    /// what the same server said earlier, used when it does not answer now (busy,
    /// restarting). Returns the line to show when the window changed.
    pub async fn adopt_local_window(&mut self, reported_before: Option<usize>) -> Option<String> {
        if !self.probe_local_window || self.window_configured() {
            return None;
        }
        let probed = crate::model::provider::probe_local_window(&self.base_url).await;
        let served = probed.or(reported_before)?;
        // Kept as reported, for every model the server serves; each caps it itself.
        self.served_window = Some(served);
        let window = served_window_capped(served, self.learned_window());
        let changed = window != self.context_window;
        self.context_window = window;
        if !self.output_configured() {
            self.max_output_tokens = crate::model::models::max_output_tokens(&self.model, window);
        }
        self.context_tokens =
            crate::model::models::context_budget(window, self.max_output_tokens).min(10_000_000);
        changed.then(|| self.local_window_notice())
    }

    /// After a live change reloaded these settings (window from config and the
    /// table again), keeps the local server's window as at start-up: probes again,
    /// falling back to what the same server reported before. Returns the line to
    /// show when the session's window changes because of the server's report.
    pub async fn carry_local_window(&mut self, current: &Settings) -> Option<String> {
        self.probe_local_window = current.probe_local_window;
        let reported_before = current
            .served_window
            .filter(|_| current.base_url == self.base_url);
        self.adopt_local_window(reported_before).await;
        let changed = self.served_window.is_some() && self.context_window != current.context_window;
        changed.then(|| self.local_window_notice())
    }

    fn local_window_notice(&self) -> String {
        format!(
            "本地服务报告的上下文窗口为 {} tokens，已按此调整（配置 context_window 可固定）",
            self.context_window
        )
    }

    /// Like `load`, with `raw` as the config file content; lets a live change be
    /// validated before it is written.
    pub fn load_with(cli: Cli, raw: Option<Value>) -> anyhow::Result<Self> {
        let original = cli.clone();
        let data_dir = data_dir(&cli)?;
        let config_path = match (Self::config_file(&cli)?, &raw) {
            (Some(path), _) => Some(path),
            (None, Some(_)) => Some(data_dir.join("config.json")),
            (None, None) => None,
        };
        let mut warnings = Vec::new();
        let (mut file, mut raw) = match (&config_path, raw) {
            (Some(path), Some(value)) => FileConfig::parse(value, path, &mut warnings)?,
            (Some(path), None) => FileConfig::read(path, &mut warnings)?,
            _ => (FileConfig::default(), Value::Object(Default::default())),
        };
        crate::config::trust::set_data_dir(&data_dir);
        // The cwd's .cove.json: safe keys always, extension keys under --trust-extensions,
        // and all sensitive keys when trusted via /config trust.
        let project_config = cli.cwd.canonicalize().ok().and_then(|cwd| {
            crate::config::trust::apply_project_config_with_flags(
                &mut raw,
                &cwd,
                &data_dir,
                cli.trust_extensions,
                &mut warnings,
            )
        });
        if project_config
            .as_ref()
            .is_some_and(|c| !c.applied.is_empty())
        {
            file =
                serde_json::from_value(raw.clone()).context("parse project config .cove.json")?;
        }
        anyhow::ensure!(
            cli.profile.is_none() || config_path.is_some(),
            "--profile requires a config file"
        );
        let (profile, config) = file.resolve(cli.profile)?;
        let file_json = effective_json(&raw, profile.as_deref());
        let mut file: FileConfig =
            serde_json::from_value(file_json.clone()).context("parse effective configuration")?;
        let debug = cli.debug || flag(&file_json, "debug");
        let proxy = cli
            .proxy
            .clone()
            .or_else(|| {
                file_json
                    .get("proxy")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        crate::model::net::configure(
            crate::model::net::parse(&proxy).map_err(|err| anyhow::anyhow!("proxy: {err}"))?,
        );
        let verbose = cli.verbose || flag(&file_json, "verbose");

        // A command-line provider replaces the configured block, so a key or
        // root meant for another provider is never sent to it.
        // The configured fast model belongs to the configured provider, not a command-line one.
        let provider_overridden = cli.provider.is_some();
        let provider = match cli.provider {
            Some(name) => ProviderConfig {
                name,
                ..ProviderConfig::default()
            },
            None => config.provider.map(Into::into).unwrap_or_default(),
        };
        let provider_name = match provider.name.trim() {
            "" => "openai-compatible".to_owned(),
            name => name.to_ascii_lowercase(),
        };
        let info = provider_info(&provider_name);
        let protocol = info.map_or(Protocol::Openai, |info| info.protocol);
        let base_url = match cli
            .base_url
            .or(provider.base_url)
            .filter(|url| !url.trim().is_empty())
        {
            Some(url) => normalize_base_url(&url, protocol),
            None => match info {
                Some(info) => default_base_url(info),
                None => anyhow::bail!(
                    "未知的 provider {provider_name:?} 需要设置 \"base_url\"；已知的有：{}",
                    PROVIDERS
                        .iter()
                        .map(|info| info.name)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            },
        };
        let model = cli
            .model
            .or(config.model)
            .map(|model| model.trim().to_owned())
            .filter(|model| !model.is_empty() && !model.eq_ignore_ascii_case("auto"))
            .or_else(|| default_model(info?.name).map(String::from))
            .ok_or_else(|| NeedsSetup("请设置 --model、COVE_MODEL 或配置中的 \"model\"".into()))?;
        anyhow::ensure!(!model.is_empty(), "model 不能为空");

        // COVE_API_KEY > provider.api_key > provider variables. Keys masked
        // by an earlier save ("sk-1****abcd") are never sent.
        let env_names: Vec<&str> = info
            .map_or(&["OPENAI_API_KEY"][..], |info| info.env)
            .to_vec();
        // Each source may hold several comma-separated keys (a key pool).
        let unmasked = |keys: Vec<String>| -> Vec<String> {
            let mut unique = Vec::new();
            for key in keys {
                if !key.contains("****") && !unique.contains(&key) {
                    unique.push(key);
                }
            }
            unique
        };
        let configured = {
            let mut keys = provider
                .api_key
                .as_deref()
                .map(split_keys)
                .unwrap_or_default();
            keys.extend(provider.api_keys.clone().unwrap_or_default());
            unmasked(keys.into_iter().map(|key| key.trim().to_owned()).collect())
        };
        let api_keys = std::env::var("COVE_API_KEY")
            .ok()
            .map(|keys| split_keys(&keys))
            .filter(|keys| !keys.is_empty())
            .map(|keys| (keys, "COVE_API_KEY".to_owned()))
            .or_else(|| (!configured.is_empty()).then(|| (configured, "config".to_owned())))
            .or_else(|| {
                env_names.iter().find_map(|name| {
                    let keys = unmasked(split_keys(&std::env::var(name).ok()?));
                    (!keys.is_empty()).then(|| (keys, (*name).to_owned()))
                })
            })
            .ok_or_else(|| {
                NeedsSetup(format!(
                    "请设置 COVE_API_KEY、{} 或配置中的 \"provider.api_key\"",
                    env_names.join(", ")
                ))
            })?;
        let (api_keys, key_source) = api_keys;
        let api_key = api_keys[0].clone();
        let thinking = match config.thinking.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(value) => Some(match value.to_ascii_lowercase().as_str() {
                "adaptive" | "enabled" | "on" | "auto" => {
                    crate::model::provider::Thinking::Adaptive
                }
                "disabled" | "off" => crate::model::provider::Thinking::Disabled,
                other => anyhow::bail!("thinking 只能是 adaptive 或 disabled，而不是 {other:?}"),
            }),
        };
        let effort = match config.effort.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(value) => {
                let value = value.to_ascii_lowercase();
                anyhow::ensure!(
                    !matches!(protocol, Protocol::Responses) || value != "max",
                    "OpenAI Responses 不支持 effort=max，请改用模型支持的强度"
                );
                anyhow::ensure!(
                    matches!(value.as_str(), "low" | "medium" | "high" | "xhigh" | "max"),
                    "effort 只能是 low、medium、high、xhigh 或 max"
                );
                Some(value)
            }
        };
        let model_fast = config
            .model_fast
            .as_deref()
            .filter(|_| !provider_overridden)
            .map(str::trim)
            .filter(|fast| !fast.is_empty() && !fast.eq_ignore_ascii_case("off"))
            .map(str::to_owned);
        let explore_fast = match cli
            .explore_model
            .as_deref()
            .or(config.explore_model.as_deref())
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref()
        {
            None | Some("fast") => true,
            Some("main") => false,
            Some(other) => anyhow::bail!("explore_model 只能是 fast 或 main，而不是 {other:?}"),
        };

        let interactive = !cli.acp && cli.print.is_none() && !cli.continue_task;
        let one_shot = cli.print.is_some() || cli.prompt.is_some() || cli.continue_task;
        let prompt = cli.print.or(cli.prompt);
        anyhow::ensure!(
            prompt.as_ref().is_none_or(|p| !p.trim().is_empty()),
            "prompt cannot be empty"
        );
        let context_window = cli
            .context_window
            .or(config.context_window)
            .or_else(|| {
                read_json_file(&data_dir.join(MODEL_CONTEXT_WINDOWS_CACHE))
                    .ok()?
                    .get(model_context_cache_key(
                        info.map_or(provider_name.as_str(), |provider| provider.name),
                        &base_url,
                        &model,
                    ))?
                    .as_u64()
                    .and_then(|window| usize::try_from(window).ok())
                    .filter(|window| (8192..=10_000_000).contains(window))
            })
            .or_else(|| {
                file.model_context_windows
                    .get(&model.to_ascii_lowercase())
                    .copied()
                    .filter(|window| (8192..=10_000_000).contains(window))
            })
            .unwrap_or_else(|| crate::model::models::context_window(&model));
        anyhow::ensure!(
            (8192..=10_000_000).contains(&context_window),
            "context_window must be 8192..10000000 tokens"
        );
        // No call limit and no deadline unless the user sets one: a task stops when it
        // makes no progress (`stall_rounds`), not after a fixed count or time (0092).
        let max_turns = unlimited_if_zero(cli.max_turns.or(config.max_iterations));
        let timeout = match (cli.timeout, config.max_turn_minutes) {
            (Some(seconds), _) => Some(seconds),
            (None, Some(minutes)) => {
                anyhow::ensure!(minutes > 0, "max_turn_minutes 必须为正数");
                Some(minutes.saturating_mul(60))
            }
            (None, None) => None,
        };
        let max_output_tokens = cli
            .max_output_tokens
            .or(config.max_output_tokens)
            .unwrap_or_else(|| crate::model::models::max_output_tokens(&model, context_window));
        let context_tokens = match cli.context_bytes.or(config.context_bytes) {
            Some(bytes) => {
                anyhow::ensure!(
                    (16384..=524288).contains(&bytes),
                    "context bytes must be 16384..524288"
                );
                bytes / 3
            }
            None => crate::model::models::context_budget(context_window, max_output_tokens)
                .min(10_000_000),
        };
        anyhow::ensure!(
            timeout != Some(0) && max_output_tokens > 0,
            "limits must be positive"
        );
        // Prices are a pair: any command-line price replaces both configured prices.
        let price_pair = if cli.input_price.is_some() || cli.output_price.is_some() {
            (cli.input_price, cli.output_price)
        } else {
            (config.input_price, config.output_price)
        };
        let prices = match price_pair {
            (Some(input), Some(output))
                if input.is_finite() && output.is_finite() && input >= 0.0 && output >= 0.0 =>
            {
                Some((input, output))
            }
            // Built-in list prices; unknown models stay "cost unknown".
            (None, None) if crate::model::provider::supports_reported_cost(&base_url) => None,
            (None, None) => crate::model::models::prices(&model),
            _ => anyhow::bail!("请同时提供两个有限的非负 token 价格（input_price、output_price）"),
        };
        let permission = match (cli.permission, config.permission_mode) {
            (Some(mode), _) => mode,
            (None, Some(mode)) => parse_mode(&mode)?,
            (None, None) => Mode::Bypass,
        };
        let instructions = config
            .system_prompt
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty());
        let cwd = cli.cwd.canonicalize()?;
        anyhow::ensure!(cwd.is_dir(), "cwd 必须是目录");
        let verify_commands = match file.done_verify_commands.take() {
            Some(commands) => {
                anyhow::ensure!(
                    commands.iter().all(|command| !command.trim().is_empty()),
                    "done_verify_commands cannot contain empty commands"
                );
                commands
            }
            None if file.done_verify_auto != Some(false) => crate::safety::verify::detect(&cwd),
            None => Vec::new(),
        };
        let verify_timeout = match file.done_verify_timeout_seconds {
            Some(seconds) => {
                anyhow::ensure!(
                    (1..=86400).contains(&seconds),
                    "done_verify_timeout_seconds must be 1..86400"
                );
                Some(Duration::from_secs(seconds))
            }
            None => None,
        };
        let verify_idle = match file.done_verify_idle_seconds {
            Some(seconds) => {
                anyhow::ensure!(
                    (10..=3600).contains(&seconds),
                    "done_verify_idle_seconds must be 10..3600"
                );
                Some(Duration::from_secs(seconds))
            }
            None => None,
        };
        let subagent_max_turns = unlimited_if_zero(config.subagent_max_iterations);
        let extension_base = match &config_path {
            Some(path) if path.is_file() => path
                .canonicalize()?
                .parent()
                .ok_or_else(|| anyhow::anyhow!("config has no parent"))?
                .to_path_buf(),
            // A config about to be created for the first time.
            Some(path) => path.parent().map_or_else(|| cwd.clone(), Path::to_path_buf),
            None => cwd.clone(),
        };
        Ok(Self {
            extensions: file.extensions,
            extension_base,
            trust_extensions: cli.trust_extensions
                || crate::config::trust::is_trusted_in(&data_dir, &cwd),
            project_config,
            warnings,
            cwd,
            prompt,
            resume: cli.resume,
            continue_task: cli.continue_task,
            one_shot,
            data_dir,
            permission,
            interactive,
            runtime: RuntimeSettings {
                file: file_json,
                config_path,
                profile,
                provider: info.map_or(provider_name, |info| info.name.to_owned()),
                protocol,
                model,
                base_url,
                api_key,
                api_keys,
                key_source,
                model_fast,
                explore_fast,
                thinking,
                effort,
                show_reasoning: config.show_reasoning.unwrap_or(false),
                live_output: config.live_output.unwrap_or(true),
                cli: original,
                instructions,
                context_window,
                context_tokens,
                probe_local_window: false,
                served_window: None,
                max_turns,
                stall_rounds: config
                    .stall_rounds
                    .unwrap_or(crate::engine::progress::STALL_ROUNDS),
                timeout: timeout.map(Duration::from_secs),
                max_output_tokens,
                prices,
                subagent_max_turns,
                debug,
                verbose,
            },
            verify_commands,
            verify_timeout,
            verify_idle,
            web_search: file.web_search.take().unwrap_or_default(),
            dump_system_prompt: cli.dump_system_prompt,
            no_auto: cli.no_auto,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_urls_accept_pasted_endpoints() {
        assert_eq!(
            normalize_base_url(
                "https://api.deepseek.com/v1/chat/completions",
                Protocol::Openai
            ),
            "https://api.deepseek.com/v1"
        );
        assert_eq!(
            normalize_base_url("https://x.example/v1/v1/", Protocol::Openai),
            "https://x.example/v1"
        );
        assert_eq!(
            normalize_base_url("https://open.bigmodel.cn/api/paas/v4", Protocol::Openai),
            "https://open.bigmodel.cn/api/paas/v4"
        );
        assert_eq!(
            normalize_base_url("https://api.deepseek.com/anthropic", Protocol::Anthropic),
            "https://api.deepseek.com/anthropic/v1"
        );
        assert_eq!(
            normalize_base_url("https://api.anthropic.com/v1/messages", Protocol::Anthropic),
            "https://api.anthropic.com/v1"
        );
    }

    #[test]
    fn aliases_resolve_to_catalog_entries() {
        assert_eq!(default_model("claude"), default_model("anthropic"));
        assert_eq!(provider_label("aws"), "Amazon Bedrock");
        assert_eq!(provider_label("my-gateway"), "my-gateway");
        assert_eq!(provider_info("Moonshot").unwrap().name, "kimi");
        assert!(matches!(
            provider_info("claude").unwrap().protocol,
            Protocol::Anthropic
        ));
        assert!(provider_info("my-gateway").is_none());
    }

    #[test]
    fn tasks_have_no_deadline_or_call_limit_unless_set() {
        let directory = tempfile::tempdir().unwrap();
        let mut cli = Cli::parse_from(["cove"]);
        cli.cwd = directory.path().to_path_buf();
        cli.data_dir = Some(directory.path().to_path_buf());
        cli.config = None;
        cli.profile = None;
        cli.max_turns = None;
        cli.timeout = None;
        let load = |cli: Cli, extra: serde_json::Value| {
            let mut value = serde_json::json!({
                "model": "m",
                "provider": {"name": "openai", "base_url": "http://127.0.0.1:9/v1", "api_key": "k"}
            });
            value
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            Settings::load_with(cli, Some(value))
        };
        let settings = load(cli.clone(), serde_json::json!({})).unwrap();
        assert_eq!(settings.timeout, None);
        assert_eq!(settings.max_turns, u32::MAX);
        assert_eq!(settings.subagent_max_turns, u32::MAX);
        let set = load(
            cli.clone(),
            serde_json::json!({"max_turn_minutes": 30, "max_iterations": 50, "subagent_max_iterations": 20}),
        )
        .unwrap();
        assert_eq!(set.timeout, Some(Duration::from_secs(1800)));
        assert_eq!((set.max_turns, set.subagent_max_turns), (50, 20));
        // 0 is no limit, as for `stall_rounds`; a zero deadline is still an error.
        let zero = load(
            cli.clone(),
            serde_json::json!({"max_iterations": 0, "subagent_max_iterations": 0}),
        )
        .unwrap();
        assert_eq!(
            (zero.max_turns, zero.subagent_max_turns),
            (u32::MAX, u32::MAX)
        );
        assert!(load(cli.clone(), serde_json::json!({"max_turn_minutes": 0})).is_err());
        let mut flags = cli;
        flags.timeout = Some(90);
        flags.max_turns = Some(5);
        let flagged = load(flags, serde_json::json!({})).unwrap();
        assert_eq!(flagged.timeout, Some(Duration::from_secs(90)));
        assert_eq!(flagged.max_turns, 5);
    }

    #[test]
    fn unsupported_config_keys_are_reported_not_rejected() {
        let value = serde_json::json!({
            "active_profile": "a",
            "colour": "auto",
            "debug": true,
            "verbose": false,
            "telemetry": true,
            "mcp_servers": {},
            "provider": {"name": "deepseek", "image_files_api": true},
            "profiles": {"a": {"model": "m", "model_fast": "f", "theme": "dark", "thinking_tokens": 8000, "debug": false}}
        });
        // debug/verbose are supported; telemetry/thinking_tokens are retired keys.
        assert_eq!(
            unknown_keys(&value),
            ["colour", "provider.image_files_api", "profiles.a.theme"]
        );
        assert!(flag(&value, "debug") && !flag(&value, "verbose"));
        let mut file: FileConfig = serde_json::from_value(value).unwrap();
        let (name, profile) = file.resolve(None).unwrap();
        assert_eq!(name.as_deref(), Some("a"));
        assert_eq!(profile.model.as_deref(), Some("m"));
        let provider: ProviderConfig = profile.provider.unwrap().into();
        assert_eq!(provider.name, "deepseek");
    }

    #[test]
    fn profile_runtime_changes_deadline_and_stall_without_replacing_startup_state() {
        let directory = tempfile::tempdir().unwrap();
        let mut cli = Cli::parse_from(["cove"]);
        cli.cwd = directory.path().to_owned();
        cli.data_dir = Some(directory.path().to_owned());
        cli.config = None;
        cli.profile = None;
        cli.permission = None;
        cli.timeout = None;
        let raw = serde_json::json!({
            "model":"base", "provider":{"name":"openai","api_key":"test-key"},
            "permission_mode":"ask", "stall_rounds":7, "done_verify_commands":[],
            "profiles":{"short":{"permission_mode":"bypass","max_turn_minutes":2,
                "stall_rounds":0, "done_verify_commands":["cargo test"]}}
        });
        let mut settings = Settings::load_with(cli.clone(), Some(raw.clone())).unwrap();
        let permission = settings.permission;
        settings.prompt = Some("pending".into());
        cli.profile = Some("short".into());
        let next = Settings::load_with(cli, Some(raw)).unwrap();
        let warnings = settings.apply_runtime(next);
        assert_eq!(settings.stall_rounds, 0);
        assert_eq!(settings.timeout, Some(Duration::from_secs(120)));
        assert_eq!(settings.permission, permission);
        assert_eq!(settings.prompt.as_deref(), Some("pending"));
        assert!(settings.verify_commands.is_empty());
        assert!(
            warnings
                .iter()
                .any(|s| s.contains("permission_mode") && s.contains("done_verify_commands"))
        );
    }

    #[test]
    fn profile_can_hold_global_settings() {
        let value = serde_json::json!({
            "active_profile": "a",
            "profiles": {"a": {
                "model": "m",
                "provider": {"name": "openai", "api_key": "test-key"},
                "model_context_windows": {"m": 123456},
                "done_verify_commands": ["cargo test"],
                "web_search": {"provider": "tavily"},
                "mcp_servers": {},
                "extensions": {}
            }}
        });
        assert!(unknown_keys(&value).is_empty());
        let effective = effective_json(&value, Some("a"));
        let file: FileConfig = serde_json::from_value(effective).unwrap();
        assert_eq!(file.model_context_windows.get("m"), Some(&123456));
        assert_eq!(file.done_verify_commands.unwrap(), ["cargo test"]);
        assert_eq!(file.web_search.unwrap().provider.as_deref(), Some("tavily"));
        let directory = tempfile::tempdir().unwrap();
        let mut cli = Cli::parse_from(["cove"]);
        cli.cwd = directory.path().to_path_buf();
        cli.data_dir = Some(directory.path().to_path_buf());
        cli.config = None;
        cli.profile = None;
        cli.provider = None;
        cli.model = None;
        cli.base_url = None;
        cli.context_window = None;
        let settings = Settings::load_with(cli.clone(), Some(value.clone())).unwrap();
        assert!(settings.warnings.is_empty(), "{:?}", settings.warnings);
        assert_eq!(settings.context_window, 123456);
        assert_eq!(settings.verify_commands, ["cargo test"]);
        assert_eq!(settings.web_search.provider.as_deref(), Some("tavily"));
        assert!(settings.file.get("mcp_servers").is_some());
        write_json_file(
            &directory.path().join(MODEL_CONTEXT_WINDOWS_CACHE),
            &serde_json::json!({model_context_cache_key(&settings.provider, &settings.base_url, "m"): 234567}),
        )
        .unwrap();
        let cached = Settings::load_with(cli.clone(), Some(value.clone())).unwrap();
        assert_eq!(cached.context_window, 234567);
        let mut other_endpoint = cli.clone();
        other_endpoint.base_url = Some("https://other.example/v1".into());
        let other = Settings::load_with(other_endpoint, Some(value.clone())).unwrap();
        assert_eq!(other.context_window, 123456);
        cli.context_window = Some(65432);
        let pinned = Settings::load_with(cli, Some(value)).unwrap();
        assert_eq!(pinned.context_window, 65432);
    }

    #[tokio::test]
    async fn a_local_servers_window_is_adopted_unless_pinned_or_not_allowed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // A llama.cpp-like server: every connection is one `/props` request.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let probes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = probes.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut request = [0; 2048];
                let _ = socket.read(&mut request).await;
                let body = r#"{"default_generation_settings":{"n_ctx":65536}}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        let directory = tempfile::tempdir().unwrap();
        let mut cli = Cli::parse_from(["cove"]);
        cli.cwd = directory.path().to_path_buf();
        cli.data_dir = Some(directory.path().to_path_buf());
        cli.config = None;
        cli.profile = None;
        cli.provider = None;
        cli.model = None;
        cli.base_url = None;
        cli.context_window = None;
        cli.max_output_tokens = None;
        // A port nobody listens on: a server that does not answer.
        let silent = {
            let unused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}/v1", unused.local_addr().unwrap())
        };
        let live = format!("http://{address}/v1");
        let load = |base_url: &str, extra: serde_json::Value| {
            let mut value = serde_json::json!({
                "model": "qwen3.6-27b",
                "provider": {"name": "openai", "base_url": base_url, "api_key": "test-key"}
            });
            value
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            Settings::load_with(cli.clone(), Some(value)).unwrap()
        };
        let probes_so_far = || probes.load(std::sync::atomic::Ordering::SeqCst);

        // Loading starts from the built-in table's guess for the model ...
        let mut settings = load(&live, serde_json::json!({}));
        assert_eq!(settings.context_window, 32_000);
        // ... and without permission (a scripted run) the server is not asked.
        assert_eq!(settings.adopt_local_window(None).await, None);
        assert_eq!(probes_so_far(), 0);

        // A terminal session takes the server's window as if it were configured: the
        // reply limit and the budget follow it.
        settings.probe_local_window = true;
        let notice = settings.adopt_local_window(None).await.unwrap();
        assert!(notice.contains("65536"), "{notice}");
        assert_eq!(settings.context_window, 65_536);
        assert_eq!(settings.served_window, Some(65_536));
        assert_eq!(
            settings.max_output_tokens,
            crate::model::models::max_output_tokens("qwen3.6-27b", 65_536)
        );
        assert_eq!(
            settings.context_tokens,
            crate::model::models::context_budget(65_536, settings.max_output_tokens)
        );
        assert_eq!(probes_so_far(), 1);

        // A live change reloads the table's guess; the server's window is kept, and
        // the unchanged window is not announced again.
        let mut reloaded = load(&live, serde_json::json!({"thinking": "disabled"}));
        assert_eq!(reloaded.context_window, 32_000);
        assert_eq!(reloaded.carry_local_window(&settings).await, None);
        assert_eq!(reloaded.context_window, 65_536);
        assert_eq!(reloaded.context_tokens, settings.context_tokens);
        assert_eq!(probes_so_far(), 2);

        // When the same server does not answer (busy, restarting), what it reported
        // before still holds.
        let mut current = load(&silent, serde_json::json!({}));
        current.probe_local_window = true;
        current.served_window = Some(65_536);
        current.context_window = 65_536;
        let mut reloaded = load(&silent, serde_json::json!({}));
        assert_eq!(reloaded.carry_local_window(&current).await, None);
        assert_eq!(reloaded.context_window, 65_536);
        assert_eq!(reloaded.served_window, Some(65_536));

        // Another server's earlier report does not carry over.
        let mut elsewhere = load(&silent, serde_json::json!({}));
        assert_eq!(elsewhere.carry_local_window(&settings).await, None);
        assert_eq!(elsewhere.context_window, 32_000);
        assert_eq!(elsewhere.served_window, None);

        // A window pinned in the config wins, and the server is not asked.
        let mut pinned = load(&live, serde_json::json!({"context_window": 40_000}));
        pinned.probe_local_window = true;
        assert_eq!(pinned.adopt_local_window(None).await, None);
        assert_eq!(pinned.context_window, 40_000);
        assert_eq!(pinned.served_window, None);
        // So does a pinned reply limit, while the window still follows the server.
        let mut output_pinned = load(&live, serde_json::json!({"max_output_tokens": 4096}));
        output_pinned.probe_local_window = true;
        assert!(output_pinned.adopt_local_window(None).await.is_some());
        assert_eq!(output_pinned.max_output_tokens, 4096);
        assert_eq!(output_pinned.context_window, 65_536);
        assert_eq!(probes_so_far(), 3);

        // A `model_context_windows` entry for the model, or `--context-bytes`, pins it
        // too: the server is not asked and the budget stays.
        let mut per_model = load(
            &live,
            serde_json::json!({"model_context_windows": {"qwen3.6-27b": 40_000}}),
        );
        per_model.probe_local_window = true;
        assert_eq!(per_model.adopt_local_window(None).await, None);
        assert_eq!(per_model.context_window, 40_000);
        let mut bytes_cli = cli.clone();
        bytes_cli.context_bytes = Some(65_536);
        let mut bytes = Settings::load_with(
            bytes_cli,
            Some(serde_json::json!({
                "model": "qwen3.6-27b",
                "provider": {"name": "openai", "base_url": &live, "api_key": "test-key"}
            })),
        )
        .unwrap();
        let budget = bytes.context_tokens;
        bytes.probe_local_window = true;
        assert_eq!(bytes.adopt_local_window(None).await, None);
        assert_eq!(bytes.context_tokens, budget);
        assert_eq!(probes_so_far(), 3);

        // A window an overflow error taught caps the server's larger report; the
        // report itself is kept for the other models it serves.
        let key = model_context_cache_key("openai", &live, "qwen3.6-27b");
        std::fs::write(
            directory.path().join(MODEL_CONTEXT_WINDOWS_CACHE),
            serde_json::json!({ key: 40_000 }).to_string(),
        )
        .unwrap();
        let mut capped = load(&live, serde_json::json!({}));
        assert_eq!(capped.context_window, 40_000);
        capped.probe_local_window = true;
        // Not raised to the report, so nothing to announce.
        assert_eq!(capped.adopt_local_window(None).await, None);
        assert_eq!(capped.context_window, 40_000);
        assert_eq!(capped.served_window, Some(65_536));
        assert_eq!(probes_so_far(), 4);
    }

    #[test]
    fn documented_example_config_loads_without_warnings() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/config.example.json");
        let mut warnings = Vec::new();
        let (mut file, raw) = FileConfig::read(&path, &mut warnings).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let effective: FileConfig =
            serde_json::from_value(effective_json(&raw, Some("deepseek"))).unwrap();
        assert!(effective.done_verify_commands.is_none());
        assert!(raw.get("system_prompt").is_none());
        assert_eq!(raw["mcp_servers"], serde_json::json!({}));
        assert!(raw["profiles"]["deepseek"].get("context_bytes").is_none());
        assert!(raw["profiles"]["deepseek"].get("input_price").is_none());
        assert!(raw["profiles"]["deepseek"].get("output_price").is_none());
        for profile in raw["profiles"].as_object().unwrap().values() {
            assert!(profile.get("system_prompt").is_none());
            assert!(profile.get("done_verify_commands").is_none());
        }
        for name in ["deepseek", "claude", "bedrock", "local"] {
            let (_, profile) = FileConfig {
                profiles: file.profiles.clone(),
                ..FileConfig::default()
            }
            .resolve(Some(name.into()))
            .unwrap();
            assert!(profile.model.is_some(), "{name}");
        }
        let (_, bedrock) = FileConfig {
            profiles: file.profiles.clone(),
            ..FileConfig::default()
        }
        .resolve(Some("bedrock".into()))
        .unwrap();
        assert!(bedrock.max_output_tokens.is_none());
        assert_eq!(bedrock.thinking.as_deref(), Some("adaptive"));
        assert_eq!(file.resolve(None).unwrap().0.as_deref(), Some("deepseek"));
    }

    #[test]
    fn profile_provider_replaces_root_provider() {
        let mut file: FileConfig = serde_json::from_value(serde_json::json!({
            "provider": {"name": "deepseek", "api_key": "root-key"},
            "max_iterations": 7,
            "profiles": {"k": {"provider": {"name": "kimi"}}}
        }))
        .unwrap();
        let (_, profile) = file.resolve(Some("k".into())).unwrap();
        let provider: ProviderConfig = profile.provider.unwrap().into();
        assert_eq!(provider.name, "kimi");
        assert!(provider.api_key.is_none());
        assert_eq!(profile.max_iterations, Some(7));
        assert!(file.resolve(Some("missing".into())).is_err());
    }

    #[test]
    fn every_gate_key_is_a_supported_key() {
        // commit_gate and commit_review were read by the gates but reported as
        // unsupported; the gates' own list is part of the allowed keys now.
        let value = serde_json::json!({
            "commit_gate": "off",
            "commit_review": "auto",
            "review_commands": ["python tools/review.py"],
            "review_when": "both",
            "review_block": "medium",
            "review_max_rounds": 2,
            "review_timeout_seconds": 600,
            "review_instructions": "eng/SKILL.md",
            "profiles": {"p": {"commit_review": "off", "review_block": "low"}}
        });
        assert!(
            unknown_keys(&value).is_empty(),
            "{:?}",
            unknown_keys(&value)
        );
        let all: serde_json::Map<String, Value> = crate::safety::gates::CONFIG_KEYS
            .iter()
            .map(|key| ((*key).to_owned(), Value::Bool(true)))
            .collect();
        assert!(unknown_keys(&Value::Object(all)).is_empty());
        let mut warnings = Vec::new();
        FileConfig::parse(value, Path::new("config.json"), &mut warnings).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
    }
}
