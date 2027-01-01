use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use futures_util::{StreamExt, future::BoxFuture};
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    config::Protocol,
    domain::{
        Block, Cache, Error, Event, Message, ModelRequest, ModelResponse, Provider, Result, Role,
        Usage, emit,
    },
};

mod responses;

const MIB: usize = 1024 * 1024;
/// Error bodies and one-shot JSON answers are read with a hard cap.
const BODY_CAP: usize = 4 * 1024 * 1024;
const RETRIES: u32 = 3;
/// Thinking models can be silent for minutes before the first token.
const IDLE_TIMEOUT: Duration = Duration::from_secs(180);
/// A model served on this machine answers only after it has read the whole prompt,
/// which at a few hundred tokens a second, or queued behind other requests, can take
/// longer than `IDLE_TIMEOUT`.
const LOCAL_HEADER_TIMEOUT: Duration = Duration::from_secs(600);

/// Reads a response body with a hard cap, so a misbehaving endpoint cannot make us
/// buffer an unbounded body on paths outside the bounded streaming reader.
async fn read_body_capped(response: reqwest::Response, limit: usize) -> Option<Vec<u8>> {
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.ok()?;
        if body.len() + chunk.len() > limit {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

/// A loopback server's self-reported per-request context window (llama.cpp `/props`;
/// `n_ctx` there is already divided across parallel slots). `None` for remote or
/// non-llama servers, or when the server does not answer within 2 s.
pub async fn probe_local_window(base_url: &str) -> Option<usize> {
    let url = reqwest::Url::parse(base_url).ok()?;
    if !matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "::1")) {
        return None;
    }
    let props = url.join("/props").ok()?;
    let client = crate::model::net::apply(reqwest::Client::builder())
        .timeout(Duration::from_secs(2))
        .build()
        .ok()?;
    let value: Value = client.get(props).send().await.ok()?.json().await.ok()?;
    let n_ctx = value
        .pointer("/default_generation_settings/n_ctx")
        .and_then(Value::as_u64)?;
    usize::try_from(n_ctx)
        .ok()
        .filter(|n| (8192..=10_000_000).contains(n))
}
/// A rate-limited key rests this long when the server names no time.
const KEY_COOLDOWN: Duration = Duration::from_secs(60);
/// The longest server-named wait slept through inside one request. A longer one is
/// kept by the key, so the next request (from any agent sharing the pool) waits it out.
const INLINE_WAIT_CAP: Duration = Duration::from_secs(60);
/// Anthropic betas sent to the first-party API (not Bedrock).
const ANTHROPIC_BETA: &str = "token-efficient-tools-2025-11-18,prompt-caching-2024-07-31";

/// Exponential from 1 s with jitter in [0.5, 1.5).
fn backoff(attempt: u32) -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| time.subsec_nanos());
    let jitter = 0.5 + f64::from(nanos % 1000) / 1000.0;
    Duration::from_secs_f64(f64::from(1_u32 << attempt.min(6)) * jitter)
}

/// `retry-after-ms`, `Retry-After` seconds, or Anthropic's reset timestamps.
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    if let Some(ms) = value("retry-after-ms").and_then(|ms| ms.trim().parse::<f64>().ok()) {
        return Some(Duration::from_secs_f64(ms.max(0.0) / 1000.0));
    }
    value("retry-after")
        .and_then(|seconds| seconds.trim().parse::<f64>().ok())
        .map(|seconds| Duration::from_secs_f64(seconds.max(0.0)))
}

/// The provider's own error message, which usually names the actual problem.
fn error_detail(body: &str) -> String {
    let message = serde_json::from_str::<Value>(body).ok().and_then(|value| {
        value
            .pointer("/error/message")
            .or_else(|| value.get("message"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    let text = message.unwrap_or_else(|| body.trim().to_owned());
    if text.is_empty() {
        String::new()
    } else {
        format!(": {}", text.chars().take(300).collect::<String>())
    }
}

/// HTTP status of a provider error produced by this module (`"HTTP 503 ..."`).
pub fn http_status(err: &Error) -> Option<u16> {
    match err {
        Error::Provider(message) => message.strip_prefix("HTTP ")?.get(..3)?.parse().ok(),
        _ => None,
    }
}

/// The reply stream broke off before it finished; nothing from it was used.
fn interrupted_stream(err: &Error) -> bool {
    let Error::Provider(message) = err else {
        return false;
    };
    [
        "stream ended without its terminal event",
        "stream disconnected",
        "stream idle timeout",
        "stream frame was not valid JSON",
        "stream interrupted by a server error",
    ]
    .iter()
    .any(|sign| message.starts_with(sign))
}

/// Bedrock stream exceptions that say the service could not answer this time, as
/// opposed to `validationException` and other faults of the request itself.
const BEDROCK_TRANSIENT_EXCEPTIONS: [&str; 5] = [
    "internalServerException",
    "modelStreamErrorException",
    "modelTimeoutException",
    "serviceUnavailableException",
    "throttlingException",
];

const REFUSAL: &str = "模型拒绝了本次请求（stop_reason=refusal）";

/// Whether the service's safety check refused the request (`stop_reason=refusal`).
/// The same context is refused again on every resend, so it is never transient.
pub fn refused(err: &Error) -> bool {
    matches!(err, Error::Provider(message) if message.starts_with(REFUSAL))
}

/// Whether the request sent signed thinking that no longer matches what came before
/// it: cove rewrote an earlier message, or the system prompt or tools changed. The
/// official advice is to match this sentence alone, the rest of the message changes
/// (preserved-thinking/fix-bound-to-a-different-conversation; 0104).
pub fn thinking_bound_elsewhere(err: &Error) -> bool {
    matches!(err, Error::Provider(message) if message.contains("The block is bound to a different conversation"))
}

/// What an account the provider will not serve says: no balance, no quota left, a
/// suspended or banned account. Lower case; matched in the provider's own message.
const ACCOUNT_SIGNS: &[&str] = &[
    "insufficient_quota",
    "insufficient quota",
    "insufficient balance",
    "insufficient_balance",
    "insufficient credit",
    "credit balance is too low",
    "exceeded your current quota",
    "payment required",
    "arrearage",
    "account is suspended",
    "account has been suspended",
    "account suspended",
    "account_deactivated",
    "account has been deactivated",
    "account is disabled",
    "account has been disabled",
    "has been banned",
    "accessdeniedexception",
    "余额不足",
    "欠费",
    "额度已用完",
    "额度不足",
    "账号已被",
    "账户已被",
    "封禁",
];

/// Whether the provider will not serve the account until someone acts: a rejected
/// key (401/403), payment required (402), no balance or quota, a suspended account.
/// Resending cannot help and repeated failed requests may get the account limited,
/// so these are never retried, whatever the status (some providers answer 429).
pub fn account_blocked(err: &Error) -> bool {
    let Error::Provider(message) = err else {
        return false;
    };
    if message.starts_with("every API key was rejected") {
        return true;
    }
    if matches!(http_status(err), Some(401..=403)) {
        return true;
    }
    if !(message.starts_with("HTTP ") || message.starts_with("Bedrock ")) {
        return false;
    }
    let lower = message.to_lowercase();
    ACCOUNT_SIGNS.iter().any(|sign| lower.contains(sign))
}

/// Whether the request failed for a reason that may be gone when it is sent again:
/// the connection, the server's load, or a reply that broke off. A model request
/// changes nothing outside, and its tool calls run only from a complete reply, so
/// sending it again costs at most one more request.
pub fn transient(err: &Error) -> bool {
    if account_blocked(err) {
        return false;
    }
    if interrupted_stream(err) {
        return true;
    }
    if matches!(http_status(err), Some(429 | 500..=599)) {
        return true;
    }
    let Error::Provider(message) = err else {
        return false;
    };
    let failed_in_transit = [
        "HTTP request failed",
        "no response headers within the idle timeout",
        "invalid tool index",
        "invalid block index",
        "missing or unsupported stop reason",
    ]
    .iter()
    .any(|sign| message.starts_with(sign));
    let bedrock_unavailable = message.strip_prefix("Bedrock ").is_some_and(|rest| {
        BEDROCK_TRANSIENT_EXCEPTIONS
            .iter()
            .any(|kind| rest.starts_with(&format!("{kind}:")))
    });
    failed_in_transit || bedrock_unavailable
}

/// Whether `model` accepts the one-hour prompt cache (`ttl: "1h"`): Claude Opus 4.5,
/// Sonnet 4.6, Haiku 4.5 and every later model (Bedrock's table). Older models reject
/// the field, so they keep the default five minutes.
pub fn long_cache_model(model: &str) -> bool {
    static VERSION: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let version = VERSION.get_or_init(|| {
        regex::Regex::new(r"(opus|sonnet|haiku|fable|mythos)-(\d{1,2})(?:[-.](\d{1,2}))?(?:\D|$)")
            .expect("valid model pattern")
    });
    let model = model.to_ascii_lowercase();
    let Some(found) = version.captures(&model) else {
        return false;
    };
    let major: u32 = found[2].parse().unwrap_or(0);
    let minor: u32 = found.get(3).map_or(0, |m| m.as_str().parse().unwrap_or(0));
    match (&found[1], major) {
        ("fable" | "mythos", _) => true,
        (_, 5..) => true,
        ("opus" | "haiku", 4) => minor >= 5,
        ("sonnet", 4) => minor >= 6,
        _ => false,
    }
}

/// The server refused the prompt as larger than its context window.
pub fn context_overflow(err: &Error) -> bool {
    let Error::Provider(message) = err else {
        return false;
    };
    match http_status(err) {
        Some(413) => return true,
        Some(400) | None => {}
        Some(_) => return false,
    }
    let message = message.to_ascii_lowercase();
    [
        "context_length_exceeded",
        "maximum context length",
        "context length",
        "context window",
        "prompt is too long",
        "request_too_large",
        "input is too long",
        "too many input tokens",
        "exceed_context_size",
        "context size",
        "n_ctx",
    ]
    .iter()
    .any(|pattern| message.contains(pattern))
}

/// The window an overflow error names, most specific wording first.
pub fn reported_window(err: &Error) -> Option<usize> {
    static PATTERNS: std::sync::OnceLock<Vec<regex::Regex>> = std::sync::OnceLock::new();
    let Error::Provider(message) = err else {
        return None;
    };
    PATTERNS
        .get_or_init(|| {
            [
                r#"n_ctx"?\s*:\s*(\d+)"#,
                r"context size \((\d+) tokens\)",
                r"maximum context length is (\d+)",
                r"context length of only (\d+)",
                r"\d+\s*\+\s*\d+\s*>\s*(\d+)",
                r"(\d+) maximum",
            ]
            .iter()
            .filter_map(|pattern| regex::Regex::new(pattern).ok())
            .collect()
        })
        .iter()
        .find_map(|pattern| pattern.captures(message)?.get(1)?.as_str().parse().ok())
        .filter(|window| *window > 0)
}

/// Anthropic extended thinking, as the `thinking` config key selects it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Thinking {
    Adaptive,
    Disabled,
}

/// Request options beyond the wire protocol.
#[derive(Clone, Debug, Default)]
pub struct ProviderOptions {
    pub thinking: Option<Thinking>,
    /// Anthropic `output_config.effort` or Responses `reasoning.effort`.
    pub effort: Option<String>,
    /// Claude in Amazon Bedrock: same Messages API without first-party betas.
    pub bedrock: bool,
}

struct PoolKey {
    key: String,
    cool_until: Option<Instant>,
    dead: bool,
}

/// API keys used round-robin; a rate-limited key rests, a rejected key is dropped.
pub struct KeyPool {
    keys: Mutex<(Vec<PoolKey>, usize)>,
}

impl KeyPool {
    pub fn new(keys: Vec<String>) -> Self {
        let keys = keys
            .into_iter()
            .map(|key| key.trim().to_owned())
            .filter(|key| !key.is_empty())
            .map(|key| PoolKey {
                key,
                cool_until: None,
                dead: false,
            })
            .collect();
        Self {
            keys: Mutex::new((keys, 0)),
        }
    }

    pub fn len(&self) -> usize {
        self.keys.lock().map_or(0, |state| state.0.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Next healthy key; when every live key rests, the one that recovers first.
    fn get(&self) -> Option<(usize, String)> {
        let mut state = self.keys.lock().ok()?;
        let (keys, next) = &mut *state;
        let now = Instant::now();
        for offset in 0..keys.len() {
            let index = (*next + offset) % keys.len();
            let key = &keys[index];
            if !key.dead && key.cool_until.is_none_or(|until| until <= now) {
                *next = (index + 1) % keys.len();
                return Some((index, key.key.clone()));
            }
        }
        keys.iter()
            .enumerate()
            .filter(|(_, key)| !key.dead)
            .min_by_key(|(_, key)| key.cool_until)
            .map(|(index, key)| (index, key.key.clone()))
    }

    /// A live key without advancing the rotation (for side requests such as listings).
    fn peek(&self) -> Option<String> {
        let state = self.keys.lock().ok()?;
        state
            .0
            .iter()
            .find(|key| !key.dead)
            .map(|key| key.key.clone())
    }

    /// How long key `index` still rests after a rate limit, if at all.
    fn resting(&self, index: usize) -> Option<Duration> {
        let now = Instant::now();
        let state = self.keys.lock().ok()?;
        let until = state.0.get(index)?.cool_until?;
        (until > now).then(|| until - now)
    }

    /// Whether a live key other than `index` can be used right now.
    fn other_ready(&self, index: usize) -> bool {
        let now = Instant::now();
        self.keys.lock().is_ok_and(|state| {
            state.0.iter().enumerate().any(|(other, key)| {
                other != index && !key.dead && key.cool_until.is_none_or(|until| until <= now)
            })
        })
    }

    fn rate_limited(&self, index: usize, wait: Duration) {
        if let Ok(mut state) = self.keys.lock()
            && let Some(key) = state.0.get_mut(index)
        {
            key.cool_until = Some(Instant::now() + wait);
        }
    }

    /// Marks a rejected key dead; true when another live key remains.
    fn reject(&self, index: usize) -> bool {
        let Ok(mut state) = self.keys.lock() else {
            return false;
        };
        if let Some(key) = state.0.get_mut(index) {
            key.dead = true;
        }
        state.0.iter().any(|key| !key.dead)
    }
}

/// The latest rate-limit headers a provider returned.
#[derive(Clone, Debug, Default)]
pub struct RateInfo {
    pub requests_limit: Option<u64>,
    pub requests_remaining: Option<u64>,
    pub requests_reset: Option<Instant>,
    pub tokens_limit: Option<u64>,
    pub tokens_remaining: Option<u64>,
    pub tokens_reset: Option<Instant>,
    pub updated: Option<Instant>,
}

#[derive(Default)]
pub struct RateLimits {
    info: Mutex<RateInfo>,
}

/// `1m30s`, `6ms`, `20s`, plain seconds or an RFC 3339 instant.
fn reset_duration(value: &str) -> Option<Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<f64>() {
        return Some(Duration::from_secs_f64(seconds.max(0.0)));
    }
    let mut total = 0.0;
    let mut number = String::new();
    let mut chars = value.chars().peekable();
    let mut parsed = false;
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' {
            number.push(c);
            continue;
        }
        let amount: f64 = number.parse().ok()?;
        number.clear();
        let unit = match c {
            'h' => 3600.0,
            'm' if chars.peek() == Some(&'s') => {
                chars.next();
                0.001
            }
            'm' => 60.0,
            's' => 1.0,
            _ => return parse_instant(value),
        };
        total += amount * unit;
        parsed = true;
    }
    (parsed && number.is_empty()).then(|| Duration::from_secs_f64(total))
}

/// Seconds until an RFC 3339 UTC instant such as `2026-10-27T12:00:30Z`.
fn parse_instant(value: &str) -> Option<Duration> {
    let (date, time) = value.trim_end_matches('Z').split_once('T')?;
    let mut date = date.split('-').map(|part| part.parse::<i64>().ok());
    let (year, month, day) = (date.next()??, date.next()??, date.next()??);
    let time = time.split(['+', '-']).next()?;
    let mut time = time.split(':');
    let hour: i64 = time.next()?.parse().ok()?;
    let minute: i64 = time.next()?.parse().ok()?;
    let second: f64 = time.next()?.parse().ok()?;
    // Days from the civil date (Howard Hinnant's algorithm).
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let at = (days * 86_400 + hour * 3600 + minute * 60) as f64 + second;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    Some(Duration::from_secs_f64((at - now).max(0.0)))
}

impl RateLimits {
    pub fn update(&self, headers: &HeaderMap) {
        let text = |names: &[&str]| {
            names
                .iter()
                .find_map(|name| headers.get(*name)?.to_str().ok().map(str::to_owned))
        };
        let number = |names: &[&str]| text(names).and_then(|value| value.trim().parse().ok());
        let reset = |names: &[&str]| {
            text(names)
                .and_then(|value| reset_duration(&value))
                .map(|wait| Instant::now() + wait)
        };
        let info = RateInfo {
            requests_limit: number(&[
                "x-ratelimit-limit-requests",
                "anthropic-ratelimit-requests-limit",
            ]),
            requests_remaining: number(&[
                "x-ratelimit-remaining-requests",
                "anthropic-ratelimit-requests-remaining",
            ]),
            requests_reset: reset(&[
                "x-ratelimit-reset-requests",
                "anthropic-ratelimit-requests-reset",
            ]),
            tokens_limit: number(&[
                "x-ratelimit-limit-tokens",
                "anthropic-ratelimit-tokens-limit",
            ]),
            tokens_remaining: number(&[
                "x-ratelimit-remaining-tokens",
                "anthropic-ratelimit-tokens-remaining",
            ]),
            tokens_reset: reset(&[
                "x-ratelimit-reset-tokens",
                "anthropic-ratelimit-tokens-reset",
            ]),
            updated: Some(Instant::now()),
        };
        if (info.requests_limit.is_some() || info.tokens_limit.is_some())
            && let Ok(mut current) = self.info.lock()
        {
            *current = info;
        }
    }

    pub fn snapshot(&self) -> RateInfo {
        self.info
            .lock()
            .map(|info| info.clone())
            .unwrap_or_default()
    }

    /// Human-readable summary for `/status limits`.
    pub fn report(&self) -> String {
        let info = self.snapshot();
        let Some(updated) = info.updated else {
            return "rate limits: the provider has not reported any rate-limit headers yet\n"
                .into();
        };
        let now = Instant::now();
        let line =
            |label: &str, limit: Option<u64>, remaining: Option<u64>, reset: Option<Instant>| {
                let reset = match reset {
                    Some(at) if at > now => format!(", resets in {}s", (at - now).as_secs()),
                    Some(_) => ", reset passed".into(),
                    None => String::new(),
                };
                format!(
                    "{label}: {}/{} remaining{reset}\n",
                    remaining.map_or("?".into(), |n| n.to_string()),
                    limit.map_or("?".into(), |n| n.to_string())
                )
            };
        format!(
            "rate limits (reported {}s ago)\n{}{}",
            now.duration_since(updated).as_secs(),
            line(
                "requests",
                info.requests_limit,
                info.requests_remaining,
                info.requests_reset
            ),
            line(
                "tokens",
                info.tokens_limit,
                info.tokens_remaining,
                info.tokens_reset
            )
        )
    }
}

pub struct HttpProvider {
    client: reqwest::Client,
    endpoint: String,
    /// Bedrock Runtime (`InvokeModelWithResponseStream`): the API root and its region.
    runtime: Option<(String, String)>,
    /// Bedrock inference profile IDs, listed once to resolve short model names.
    profiles: tokio::sync::OnceCell<Vec<String>>,
    model: String,
    protocol: Protocol,
    keys: KeyPool,
    options: ProviderOptions,
    limits: Arc<RateLimits>,
    /// How long `send` waits for the response headers.
    header_timeout: Duration,
}

pub fn supports_reported_cost(base_url: &str) -> bool {
    url::Url::parse(base_url).ok().is_some_and(|url| {
        url.scheme() == "https"
            && matches!(
                url.host_str(),
                Some("openrouter.ai" | "eu.openrouter.ai" | "us.openrouter.ai")
            )
            && url.port().is_none_or(|port| port == 443)
            && matches!(
                url.path().trim_end_matches('/'),
                "/api/v1" | "/api/v1/chat/completions"
            )
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    })
}

impl HttpProvider {
    pub fn new(protocol: Protocol, base_url: &str, model: String, api_key: &str) -> Result<Self> {
        Self::with_options(
            protocol,
            base_url,
            model,
            vec![api_key.to_owned()],
            ProviderOptions::default(),
        )
    }

    /// `keys` rotate round-robin; at least one is required.
    pub fn with_options(
        protocol: Protocol,
        base_url: &str,
        model: String,
        keys: Vec<String>,
        options: ProviderOptions,
    ) -> Result<Self> {
        let base = url::Url::parse(base_url)
            .map_err(|_| Error::Provider("invalid API root URL".into()))?;
        if !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(Error::Provider(
                "API root cannot contain credentials, query or fragment".into(),
            ));
        }
        let loopback = matches!(base.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        if base.scheme() != "https" && !(base.scheme() == "http" && loopback) {
            return Err(Error::Provider(
                "HTTPS required (HTTP only for explicit loopback API roots)".into(),
            ));
        }
        let keys = KeyPool::new(keys);
        if keys.is_empty() {
            return Err(Error::Provider("an API key is required".into()));
        }
        // Claude in Amazon Bedrock through the native runtime API (what Claude Code uses):
        // account-based access, no first-party region check on the caller's address.
        let runtime = base
            .host_str()
            .filter(|host| options.bedrock && host.starts_with("bedrock-runtime."))
            .map(|host| {
                let region = host
                    .trim_start_matches("bedrock-runtime.")
                    .split('.')
                    .next()
                    .unwrap_or("us-east-1")
                    .to_owned();
                (format!("{}://{host}", base.scheme()), region)
            });
        // Every key must form a valid header before anything is sent.
        if let Ok(state) = keys.keys.lock() {
            for key in &state.0 {
                Self::key_header(protocol, runtime.is_some(), &key.key)?;
            }
        }
        let mut headers = HeaderMap::new();
        if matches!(protocol, Protocol::Anthropic) && runtime.is_none() {
            headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
            if !options.bedrock {
                headers.insert("anthropic-beta", HeaderValue::from_static(ANTHROPIC_BETA));
            }
        }
        let client = crate::model::net::apply(reqwest::Client::builder())
            .default_headers(headers)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| Error::Provider("cannot initialize HTTP client".into()))?;
        let suffix = match protocol {
            Protocol::Openai => "chat/completions",
            Protocol::Responses => "responses",
            Protocol::Anthropic => "messages",
        };
        Ok(Self {
            client,
            endpoint: format!("{}/{suffix}", base_url.trim_end_matches('/')),
            runtime,
            profiles: tokio::sync::OnceCell::new(),
            model,
            protocol,
            keys,
            options,
            limits: Arc::new(RateLimits::default()),
            header_timeout: if loopback {
                LOCAL_HEADER_TIMEOUT
            } else {
                IDLE_TIMEOUT
            },
        })
    }

    fn key_header(
        protocol: Protocol,
        runtime: bool,
        key: &str,
    ) -> Result<(&'static str, HeaderValue)> {
        let (name, value) = match protocol {
            // Bedrock API keys are bearer tokens on the runtime API.
            Protocol::Anthropic if runtime => ("authorization", format!("Bearer {key}")),
            Protocol::Openai | Protocol::Responses => ("authorization", format!("Bearer {key}")),
            Protocol::Anthropic => ("x-api-key", key.to_owned()),
        };
        let mut value = HeaderValue::from_str(&value)
            .map_err(|_| Error::Provider("invalid API key header".into()))?;
        value.set_sensitive(true);
        Ok((name, value))
    }

    /// Default model, used when a request names none.
    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn reports_cost(&self) -> bool {
        supports_reported_cost(&self.endpoint)
    }

    pub fn rate_limits(&self) -> Arc<RateLimits> {
        self.limits.clone()
    }

    fn body(&self, request: ModelRequest) -> Value {
        let model = request.model.clone().unwrap_or_else(|| self.model.clone());
        let mut body = build_body(self.protocol, &self.options, &model, request);
        if self.runtime.is_some() {
            // InvokeModel takes the model in the path and the version in the body.
            if let Some(object) = body.as_object_mut() {
                object.remove("model");
                object.remove("stream");
                object.insert("anthropic_version".into(), json!("bedrock-2023-05-31"));
                if model.ends_with("[1m]") {
                    object.insert("anthropic_beta".into(), json!(["context-1m-2025-08-07"]));
                }
            }
        }
        body
    }

    /// Endpoint for one request: fixed, or per model on Bedrock Runtime.
    fn endpoint_for(&self, model: &str) -> String {
        match &self.runtime {
            Some((root, region)) => {
                let id = bedrock_model_id(model, region);
                Self::runtime_endpoint(root, &id)
            }
            None => self.endpoint.clone(),
        }
    }

    fn runtime_endpoint(root: &str, id: &str) -> String {
        let encoded: String = url::form_urlencoded::byte_serialize(id.as_bytes()).collect();
        format!("{root}/model/{encoded}/invoke-with-response-stream")
    }

    /// The endpoint with the model resolved against the account's inference profiles,
    /// so `anthropic.claude-haiku-4-5` reaches `us.anthropic.claude-haiku-4-5-20251001-v1:0`.
    async fn resolved_endpoint(&self, model: &str, key: &str) -> String {
        let Some((root, region)) = &self.runtime else {
            return self.endpoint.clone();
        };
        let profiles = self
            .profiles
            .get_or_init(|| self.list_profiles(region, key))
            .await;
        let id = resolve_bedrock_model(model, region, profiles)
            .unwrap_or_else(|| bedrock_model_id(model, region));
        Self::runtime_endpoint(root, &id)
    }

    /// System-defined inference profiles; empty when the listing is not allowed.
    async fn list_profiles(&self, region: &str, key: &str) -> Vec<String> {
        let url = format!(
            "https://bedrock.{region}.amazonaws.com/inference-profiles?maxResults=1000&typeEquals=SYSTEM_DEFINED"
        );
        let Ok(response) = self
            .client
            .get(url)
            .bearer_auth(key)
            .timeout(Duration::from_secs(15))
            .send()
            .await
        else {
            return Vec::new();
        };
        let value = read_body_capped(response, BODY_CAP)
            .await
            .and_then(|body| serde_json::from_slice::<Value>(&body).ok());
        let Some(value) = value else {
            return Vec::new();
        };
        value["inferenceProfileSummaries"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|profile| profile["inferenceProfileId"].as_str().map(str::to_owned))
            .collect()
    }
}

/// Bedrock model ID for the runtime API: a bare `anthropic.*` ID gets the cross-region
/// inference profile of the region (`us.`, `eu.`, `apac.`), which newer Claude models
/// require; Claude Code's `[1m]` suffix (1M-context beta) is not part of the ID.
pub fn bedrock_model_id(model: &str, region: &str) -> String {
    let model = model.trim().trim_end_matches("[1m]");
    if !model.starts_with("anthropic.") {
        return model.to_owned();
    }
    let geo = match region.split('-').next().unwrap_or("us") {
        "eu" => "eu",
        "ap" => "apac",
        _ => "us",
    };
    format!("{geo}.{model}")
}

/// The inference profile `model` names: an exact ID, or the profile whose ID continues
/// the short name with a date or version (`-20251001-v1:0`, `-v1`), preferring the
/// region's geography over `global.`.
pub fn resolve_bedrock_model(model: &str, region: &str, profiles: &[String]) -> Option<String> {
    let model = model.trim().trim_end_matches("[1m]");
    if profiles.iter().any(|id| id == model) {
        return Some(model.to_owned());
    }
    let strip = |id: &str| -> (String, String) {
        match id.split_once('.') {
            Some((geo, rest))
                if ["us", "eu", "apac", "global", "jp", "au", "ca"].contains(&geo) =>
            {
                (geo.to_owned(), rest.to_owned())
            }
            _ => (String::new(), id.to_owned()),
        }
    };
    let (wanted_geo, base) = strip(model);
    let region_geo = bedrock_model_id("anthropic.x", region)
        .split('.')
        .next()
        .unwrap_or("us")
        .to_owned();
    let mut best: Option<(u8, &String)> = None;
    for id in profiles {
        let (geo, rest) = strip(id);
        let Some(tail) = rest.strip_prefix(base.as_str()) else {
            continue;
        };
        if !(tail.is_empty()
            || tail.starts_with("-2")
            || tail.starts_with("-v")
            || tail.starts_with(':'))
        {
            continue;
        }
        let rank = if !wanted_geo.is_empty() {
            if geo == wanted_geo { 0 } else { continue }
        } else if geo == region_geo {
            0
        } else if geo == "global" {
            1
        } else {
            2
        };
        if best.is_none_or(|(current, _)| rank < current) {
            best = Some((rank, id));
        }
    }
    best.map(|(_, id)| id.clone())
}

/// Image parts as OpenAI `image_url` data URLs.
fn openai_image(media_type: &str, data: &str) -> Value {
    json!({"type":"image_url","image_url":{"url":format!("data:{media_type};base64,{data}")}})
}

fn build_body(
    protocol: Protocol,
    options: &ProviderOptions,
    model: &str,
    request: ModelRequest,
) -> Value {
    match protocol {
        Protocol::Responses => responses::body(options, model, request),
        Protocol::Openai => {
            let mut messages = vec![json!({"role":"system","content":request.system})];
            for message in request.messages {
                let mut text = String::new();
                let mut reasoning = String::new();
                let mut calls = Vec::new();
                let mut results = Vec::new();
                let mut images = Vec::new();
                for block in message.blocks {
                    match block {
                        Block::Text(part) => text.push_str(&part),
                        Block::Reasoning(part) => reasoning.push_str(&part),
                        Block::ToolUse {
                            id,
                            name,
                            input,
                            extra,
                        } => {
                            let mut call = json!({"id":id,"type":"function","function":{"name":name,"arguments":input.to_string()}});
                            if let Some(extra) = extra {
                                call["extra_content"] = extra;
                            }
                            calls.push(call);
                        }
                        Block::ToolResult { id, content, .. } => {
                            results.push(json!({"role":"tool","tool_call_id":id,"content":content}))
                        }
                        Block::Image {
                            media_type,
                            data_base64,
                        } => images.push(openai_image(&media_type, &data_base64)),
                        Block::Thinking(_) => {}
                    }
                }
                if message.role == Role::Assistant {
                    let mut wire = json!({"role":"assistant","content":text});
                    if !calls.is_empty() {
                        wire["tool_calls"] = json!(calls);
                        // DeepSeek requires the reasoning of a tool-calling turn back;
                        // elsewhere it only costs input tokens.
                        if !reasoning.is_empty() {
                            wire["reasoning_content"] = json!(reasoning);
                        }
                    }
                    messages.push(wire);
                    continue;
                }
                // Tool messages must directly follow the assistant's calls.
                let had_results = !results.is_empty();
                messages.extend(results);
                if images.is_empty() {
                    if !text.is_empty() || !had_results {
                        messages.push(json!({"role":"user","content":text}));
                    }
                } else {
                    let mut parts = Vec::new();
                    if !text.is_empty() {
                        parts.push(json!({"type":"text","text":text}));
                    } else if had_results {
                        parts.push(json!({"type":"text","text":"Images returned by the tool results above:"}));
                    }
                    parts.extend(images);
                    messages.push(json!({"role":"user","content":parts}));
                }
            }
            let tools: Vec<_> = request.tools.into_iter().map(|tool| json!({
                "type":"function","function":{"name":tool.name,"description":tool.description,"parameters":tool.schema}
            })).collect();
            let mut body = json!({"model":model,"messages":messages,"stream":true,
                "stream_options":{"include_usage":true}});
            if !tools.is_empty() && !crate::model::models::tool_free_reasoner(model) {
                body["tools"] = json!(tools);
            }
            let limit = if crate::model::models::openai_reasoning(model) {
                "max_completion_tokens"
            } else {
                "max_tokens"
            };
            body[limit] = json!(request.max_output_tokens);
            body
        }
        Protocol::Anthropic => {
            let with_thinking = options.thinking != Some(Thinking::Disabled);
            let mut messages: Vec<Value> = request
                .messages
                .into_iter()
                .map(|message| {
                    let blocks: Vec<_> = message
                        .blocks
                        .into_iter()
                        .filter_map(|block| match block {
                            Block::Text(text) => Some(json!({"type":"text","text":text})),
                            Block::ToolUse { id, name, input, .. } => Some(
                                json!({"type":"tool_use","id":id,"name":name,"input":input}),
                            ),
                            Block::ToolResult {
                                id,
                                content,
                                is_error,
                            } => Some(
                                json!({"type":"tool_result","tool_use_id":id,"content":content,"is_error":is_error}),
                            ),
                            Block::Image {
                                media_type,
                                data_base64,
                            } => Some(
                                json!({"type":"image","source":{"type":"base64","media_type":media_type,"data":data_base64}}),
                            ),
                            Block::Thinking(wire) => (with_thinking && wire["type"] != "reasoning").then_some(wire),
                            Block::Reasoning(_) => None,
                        })
                        .collect();
                    json!({"role": if message.role == Role::User { "user" } else { "assistant" }, "content":blocks})
                })
                .collect();
            // Prompt cache: the system prompt and the last three messages; thinking
            // blocks cannot carry cache_control, so the last other block does. A
            // conversation turn keeps its cache an hour where the model supports it;
            // a one-off prompt carries no marks at all.
            let cache_control = match request.cache {
                Cache::Off => Value::Null,
                Cache::Hour if long_cache_model(model) => json!({"type":"ephemeral","ttl":"1h"}),
                Cache::Hour | Cache::Short => json!({"type":"ephemeral"}),
            };
            let mut marked = if cache_control.is_null() { 3 } else { 0 };
            for message in messages.iter_mut().rev() {
                if marked == 3 {
                    break;
                }
                if let Some(block) = message["content"].as_array_mut().and_then(|blocks| {
                    blocks.iter_mut().rev().find(|block| {
                        !matches!(
                            block["type"].as_str(),
                            Some("thinking" | "redacted_thinking")
                        )
                    })
                }) {
                    block["cache_control"] = cache_control.clone();
                    marked += 1;
                }
            }
            let tools: Vec<_> = request
                .tools
                .into_iter()
                .map(|tool| {
                    json!({
                        "name":tool.name,"description":tool.description,"input_schema":tool.schema
                    })
                })
                .collect();
            let mut system = json!({"type":"text","text":request.system});
            if !cache_control.is_null() {
                system["cache_control"] = cache_control;
            }
            let mut body = json!({"model":model, "system":[system],
                "messages":messages,"stream":true,"max_tokens":request.max_output_tokens});
            if !tools.is_empty() {
                body["tools"] = json!(tools);
            }
            match options.thinking {
                // Summarized: the reasoning is shown like other providers' reasoning.
                Some(Thinking::Adaptive) => {
                    body["thinking"] = json!({"type":"adaptive","display":"summarized"})
                }
                Some(Thinking::Disabled) => body["thinking"] = json!({"type":"disabled"}),
                None => {}
            }
            if let Some(effort) = &options.effort {
                body["output_config"] = json!({"effort":effort});
            }
            body
        }
    }
}

impl Provider for HttpProvider {
    fn stream(
        &self,
        request: ModelRequest,
        events: mpsc::Sender<Event>,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<ModelResponse>> {
        Box::pin(async move {
            let receipt = request.receipt.clone();
            let result = self.stream_once(request, events, cancel).await;
            // Usage reported before an error stays on the receipt for the bookkeepers;
            // a response carries its own.
            match &result {
                Ok(_) => receipt.answered(),
                Err(_) => receipt.failed(),
            }
            result
        })
    }
}

impl HttpProvider {
    /// One request: sends it (retrying what failed before generation) and streams
    /// the reply, recording reported usage on the request's receipt as it arrives.
    async fn stream_once(
        &self,
        request: ModelRequest,
        events: mpsc::Sender<Event>,
        cancel: CancellationToken,
    ) -> Result<ModelResponse> {
        let receipt = request.receipt.clone();
        let model = request.model.clone().unwrap_or_else(|| self.model.clone());
        let body = self.body(request);
        let endpoint = match self.runtime.as_ref().and_then(|_| self.keys.peek()) {
            Some(key) => self.resolved_endpoint(&model, &key).await,
            None => self.endpoint_for(&model),
        };
        let mut attempt = 0;
        let response = loop {
            let (key_index, key) = self
                .keys
                .get()
                .ok_or_else(|| Error::Provider("every API key was rejected (401/403)".into()))?;
            // Every key rests after a rate limit: sending now would only add to the
            // requests the provider counts against the account, so wait it out.
            if let Some(rest) = self.keys.resting(key_index) {
                if rest >= Duration::from_secs(5) {
                    emit(
                        &events,
                        &cancel,
                        Event::Notice(format!(
                            "API 限流冷却中（服务端要求等待），{} 秒后再发送请求",
                            rest.as_secs()
                        )),
                    )
                    .await?;
                }
                tokio::select! {
                    _ = cancel.cancelled() => return Err(Error::Cancelled),
                    _ = tokio::time::sleep(rest) => {}
                }
            }
            let (header, value) = Self::key_header(self.protocol, self.runtime.is_some(), &key)?;
            // `send` resolves once response headers arrive; without this cap a server
            // that accepts the connection but never answers hangs until the user cancels.
            let sent = match tokio::select! {
                _ = cancel.cancelled() => return Err(Error::Cancelled),
                response = tokio::time::timeout(
                    self.header_timeout,
                    self.client.post(&endpoint).header(header, value).json(&body).send(),
                ) => response,
            } {
                Ok(sent) => sent,
                Err(_) => {
                    return Err(Error::Provider(
                        "no response headers within the idle timeout".into(),
                    ));
                }
            };
            let (wait, reason) = match sent {
                Ok(response) if response.status().is_success() => {
                    self.limits.update(response.headers());
                    break response;
                }
                Ok(response) => {
                    let status = response.status();
                    self.limits.update(response.headers());
                    // A rejected key is dropped and the next one tried at once.
                    if matches!(status.as_u16(), 401 | 403)
                        && self.keys.len() > 1
                        && self.keys.reject(key_index)
                    {
                        emit(
                            &events,
                            &cancel,
                            Event::Notice(format!(
                                "API key #{} 被拒绝（HTTP {}）；正在尝试下一个 key",
                                key_index + 1,
                                status.as_u16()
                            )),
                        )
                        .await?;
                        continue;
                    }
                    let server_wait = retry_after(response.headers());
                    let retryable = status.as_u16() == 429 || status.is_server_error();
                    let detail = read_body_capped(response, BODY_CAP)
                        .await
                        .map(|body| String::from_utf8_lossy(&body).into_owned())
                        .unwrap_or_default();
                    let message = |attempt: u32| {
                        format!(
                            "HTTP {status}{}{}",
                            if attempt > 0 {
                                format!(" after {attempt} retries")
                            } else {
                                String::new()
                            },
                            error_detail(&detail)
                        )
                    };
                    // No balance, no quota, a suspended account: resending cannot help
                    // and failed requests may count against the account. Another key
                    // may still be served.
                    if account_blocked(&Error::Provider(message(0))) {
                        if self.keys.len() > 1 && self.keys.reject(key_index) {
                            emit(
                                    &events,
                                    &cancel,
                                    Event::Notice(format!(
                                        "API key #{} 无法使用（HTTP {}，余额、配额或账号问题）；正在尝试下一个 key",
                                        key_index + 1,
                                        status.as_u16()
                                    )),
                                )
                                .await?;
                            continue;
                        }
                        return Err(Error::Provider(message(attempt)));
                    }
                    // A wait longer than we sleep here stays with the key.
                    let long_wait = server_wait.filter(|wait| *wait > INLINE_WAIT_CAP);
                    if status.as_u16() == 429 {
                        self.keys
                            .rate_limited(key_index, server_wait.unwrap_or(KEY_COOLDOWN));
                        if attempt < RETRIES && self.keys.other_ready(key_index) {
                            attempt += 1;
                            continue;
                        }
                    } else if let Some(wait) = long_wait.filter(|_| retryable) {
                        self.keys.rate_limited(key_index, wait);
                    }
                    // 429 and 5xx are refused before generation; other statuses will not change.
                    if attempt >= RETRIES || !retryable || long_wait.is_some() {
                        return Err(Error::Provider(message(attempt)));
                    }
                    (server_wait, format!("HTTP {status}"))
                }
                // Here only a failed connection is retried, at once. Other failures
                // in transit go back to the caller: the task loop sends the request
                // again after a pause (`transient`), as a model request changes
                // nothing outside.
                Err(err) if err.is_connect() && attempt < RETRIES => (None, "连接失败".to_owned()),
                Err(_) => {
                    return Err(Error::Provider("HTTP request failed (check endpoint, proxy, certificates and connectivity)".into()));
                }
            };
            let wait = wait
                .unwrap_or_else(|| backoff(attempt))
                .min(INLINE_WAIT_CAP);
            attempt += 1;
            if wait >= Duration::from_secs(5) {
                emit(
                    &events,
                    &cancel,
                    Event::Notice(format!(
                        "{reason}；{}s 后第 {attempt}/{RETRIES} 次重试",
                        wait.as_secs()
                    )),
                )
                .await?;
            }
            tokio::select! {
                _ = cancel.cancelled() => return Err(Error::Cancelled),
                _ = tokio::time::sleep(wait) => {}
            }
        };
        let expected = if self.runtime.is_some() {
            "application/vnd.amazon.eventstream"
        } else {
            "text/event-stream"
        };
        if !response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with(expected))
        {
            return Err(Error::Provider(format!("expected {expected} response")));
        }
        let mut stream = response.bytes_stream();
        let limits = StreamLimits::new(self.protocol);
        let mut decoder = SseDecoder::default();
        let mut frames = crate::model::eventstream::Decoder::default();
        let mut collector = Collector::new(self.protocol);
        let mut bytes = 0;
        loop {
            let chunk = tokio::select! {
                _ = cancel.cancelled() => return Err(Error::Cancelled),
                result = tokio::time::timeout(IDLE_TIMEOUT, stream.next()) =>
                    result.map_err(|_| Error::Provider("stream idle timeout; result may be incomplete".into()))?,
            };
            let Some(chunk) = chunk else {
                break;
            };
            let chunk = chunk.map_err(|_| {
                Error::Provider(
                    "stream disconnected; partial output is not a completed response".into(),
                )
            })?;
            bytes += chunk.len();
            limits.check_total(bytes)?;
            // Bedrock wraps each Anthropic stream event in an event-stream frame.
            let data = if self.runtime.is_some() {
                let mut data = Vec::new();
                for frame in frames.push(&chunk)? {
                    data.extend(crate::model::eventstream::chunk_json(&frame)?);
                }
                data
            } else {
                decoder.push(&chunk, limits.frame)?
            };
            for data in data {
                let accepted = collector.accept(&data);
                // Recorded before anything can fail: from here on the attempt is billed.
                if collector.usage_reported {
                    receipt.reported(&model, collector.usage);
                }
                for event in accepted? {
                    emit(&events, &cancel, event).await?;
                }
            }
            if collector.done {
                let mut response = collector.finish()?;
                if !supports_reported_cost(&self.endpoint) {
                    response.reported_cost = None;
                }
                response.model = Some(model);
                return Ok(response);
            }
        }
        Err(Error::Provider(
            "stream ended without its terminal event; no tools were dispatched".into(),
        ))
    }
}

struct StreamLimits {
    frame: usize,
    total: usize,
}

impl StreamLimits {
    fn new(protocol: Protocol) -> Self {
        // Responses repeats escaped tool arguments in item and terminal snapshots.
        let (frame, total) = match protocol {
            Protocol::Responses => (8 * MIB, 32 * MIB),
            _ => (MIB, 8 * MIB),
        };
        Self { frame, total }
    }

    fn check_total(&self, bytes: usize) -> Result<()> {
        if bytes > self.total {
            return Err(Error::Provider(format!(
                "响应超过 {} MiB",
                self.total / MIB
            )));
        }
        Ok(())
    }
}

#[derive(Default)]
struct SseDecoder {
    pending: Vec<u8>,
    data: Vec<u8>,
}

impl SseDecoder {
    fn payload(line: &[u8]) -> Option<&[u8]> {
        let data = line.strip_prefix(b"data:")?;
        Some(data.strip_prefix(b" ").unwrap_or(data))
    }

    fn push(&mut self, bytes: &[u8], limit: usize) -> Result<Vec<String>> {
        let start = self.pending.len();
        self.pending.extend_from_slice(bytes);
        let mut frames = Vec::new();
        let mut consumed = 0;
        for (offset, byte) in bytes.iter().enumerate() {
            if *byte != b'\n' {
                continue;
            }
            let end = start + offset;
            let line = self.pending[consumed..end]
                .strip_suffix(b"\r")
                .unwrap_or(&self.pending[consumed..end]);
            if line.is_empty() {
                if !self.data.is_empty() {
                    self.data.pop();
                    frames.push(
                        String::from_utf8(std::mem::take(&mut self.data))
                            .map_err(|_| Error::Provider("invalid UTF-8 in SSE frame".into()))?,
                    );
                }
            } else if let Some(data) = Self::payload(line) {
                if self.data.len() + data.len() > limit {
                    return Err(Error::Provider(format!("SSE 帧超过 {} MiB", limit / MIB)));
                }
                self.data.extend_from_slice(data);
                self.data.push(b'\n');
            }
            consumed = end + 1;
        }
        self.pending.drain(..consumed);
        let pending = self.pending.strip_suffix(b"\r").unwrap_or(&self.pending);
        if Self::payload(pending).unwrap_or(pending).len() > limit {
            return Err(Error::Provider(format!("SSE 行超过 {} MiB", limit / MIB)));
        }
        Ok(frames)
    }
}

fn tool_input(arguments: &str) -> Value {
    match arguments.trim() {
        "" => json!({}),
        args => serde_json::from_str::<Value>(args)
            .ok()
            .filter(Value::is_object)
            .unwrap_or(Value::Null),
    }
}

#[derive(Default)]
struct OpenTool {
    id: String,
    name: String,
    arguments: String,
    extra: Option<Value>,
}

enum AnthropicBlock {
    Text(String),
    Thinking(Value),
    Tool {
        id: String,
        name: String,
        input: Value,
        partial: String,
    },
}

struct Collector {
    protocol: Protocol,
    text: String,
    reasoning: String,
    tools: BTreeMap<u64, OpenTool>,
    next_tool_slot: u64,
    blocks: BTreeMap<u64, AnthropicBlock>,
    output: Vec<Block>,
    usage: Usage,
    usage_reported: bool,
    reported_cost: Option<f64>,
    stop: Option<String>,
    done: bool,
}

impl Collector {
    fn new(protocol: Protocol) -> Self {
        Self {
            protocol,
            text: String::new(),
            reasoning: String::new(),
            tools: BTreeMap::new(),
            next_tool_slot: 0,
            blocks: BTreeMap::new(),
            output: Vec::new(),
            usage: Usage::default(),
            usage_reported: false,
            reported_cost: None,
            stop: None,
            done: false,
        }
    }

    fn accept(&mut self, data: &str) -> Result<Vec<Event>> {
        if data == "[DONE]" && matches!(self.protocol, Protocol::Openai) {
            self.done = true;
            return Ok(Vec::new());
        }
        let value: Value = serde_json::from_str(data)
            .map_err(|err| Error::Provider(format!("stream frame was not valid JSON ({err})")))?;
        let failed =
            matches!(self.protocol, Protocol::Responses) && value["type"] == "response.failed";
        if failed || value.get("error").is_some() || value["type"] == "error" {
            let error = if failed {
                self.responses_usage(&value["response"])?;
                &value["response"]["error"]
            } else {
                value.get("error").unwrap_or(&value)
            };
            let detail = error["message"]
                .as_str()
                .or_else(|| error["type"].as_str())
                .or_else(|| error.as_str())
                .unwrap_or_default();
            let kind = format!(
                "{} {}",
                error["type"].as_str().unwrap_or_default(),
                error["code"]
            );
            // Overload, rate limits and server faults pass; the reply is asked for again.
            let transient = [
                "overload",
                "rate_limit",
                "server",
                "internal",
                "timeout",
                "unavailable",
                "api_error",
                "upstream_error",
                "529",
                "503",
                "502",
                "500",
            ]
            .iter()
            .any(|sign| {
                kind.to_ascii_lowercase().contains(sign)
                    || detail.to_ascii_lowercase().contains(sign)
            });
            let prefix = if transient {
                "stream interrupted by a server error"
            } else {
                "server reported a streaming error"
            };
            let detail: String = detail.chars().take(300).collect();
            return Err(Error::Provider(format!("{prefix}: {detail}")));
        }
        let mut events = Vec::new();
        match self.protocol {
            Protocol::Responses => return self.responses_event(value),
            Protocol::Openai => {
                if let Some(usage) = value.get("usage").filter(|v| v.is_object()) {
                    self.usage.input = usage["prompt_tokens"]
                        .as_u64()
                        .ok_or_else(|| Error::Provider("missing input usage".into()))?;
                    self.usage.output = usage["completion_tokens"]
                        .as_u64()
                        .ok_or_else(|| Error::Provider("missing output usage".into()))?;
                    // OpenAI reports cached prompt tokens in the details, DeepSeek as hits.
                    self.usage.cache_read = usage
                        .pointer("/prompt_tokens_details/cached_tokens")
                        .and_then(Value::as_u64)
                        .or_else(|| usage["prompt_cache_hit_tokens"].as_u64())
                        .unwrap_or(0)
                        .min(self.usage.input);
                    self.reported_cost = usage["cost"]
                        .as_f64()
                        .filter(|cost| cost.is_finite() && *cost >= 0.0);
                    self.usage_reported = true;
                }
                if let Some(choice) = value["choices"]
                    .as_array()
                    .and_then(|choices| choices.first())
                {
                    let delta = &choice["delta"];
                    if let Some(text) = delta["content"].as_str() {
                        self.text.push_str(text);
                        events.push(Event::Text(text.into()));
                    }
                    if let Some(text) = delta["reasoning_content"].as_str() {
                        self.reasoning.push_str(text);
                        events.push(Event::Reasoning(text.into()));
                    }
                    if let Some(calls) = delta["tool_calls"].as_array() {
                        for call in calls {
                            let mut matched_existing_id = false;
                            let index = match call["index"].as_u64() {
                                Some(i) if i < 64 => {
                                    self.next_tool_slot = self.next_tool_slot.max(i + 1);
                                    i
                                }
                                Some(_) => {
                                    return Err(Error::Provider("invalid tool index".into()));
                                }
                                None => {
                                    let id = call["id"].as_str().unwrap_or("");
                                    let has_name = call["function"]["name"]
                                        .as_str()
                                        .is_some_and(|name| !name.is_empty());
                                    if !id.is_empty()
                                        && let Some((&existing, _)) =
                                            self.tools.iter().find(|(_, b)| b.id == id)
                                    {
                                        matched_existing_id = true;
                                        existing
                                    } else if !id.is_empty() || has_name || self.tools.is_empty() {
                                        let slot = self.next_tool_slot;
                                        if slot >= 64 {
                                            return Err(Error::Provider(
                                                "invalid tool index".into(),
                                            ));
                                        }
                                        self.next_tool_slot += 1;
                                        slot
                                    } else {
                                        *self.tools.keys().next_back().unwrap_or(&0)
                                    }
                                }
                            };
                            let builder = self.tools.entry(index).or_default();
                            if let Some(id) = call["id"].as_str()
                                && !matched_existing_id
                            {
                                builder.id.push_str(id);
                            }
                            if let Some(name) = call["function"]["name"].as_str()
                                && !(matched_existing_id && builder.name == name)
                            {
                                builder.name.push_str(name);
                            }
                            if let Some(args) = call["function"]["arguments"].as_str() {
                                builder.arguments.push_str(args);
                            }
                            if let Some(extra) = call.get("extra_content") {
                                builder.extra = Some(extra.clone());
                            }
                        }
                    }
                    if let Some(stop) = choice["finish_reason"].as_str() {
                        self.stop = Some(stop.into());
                    }
                }
            }
            Protocol::Anthropic => match value["type"].as_str().unwrap_or("") {
                "message_start" => {
                    let usage = &value["message"]["usage"];
                    // Anthropic counts cache reads and writes apart from input_tokens.
                    self.usage.cache_read = usage["cache_read_input_tokens"].as_u64().unwrap_or(0);
                    self.usage.cache_write =
                        usage["cache_creation_input_tokens"].as_u64().unwrap_or(0);
                    self.usage.cache_write_1h =
                        usage["cache_creation"]["ephemeral_1h_input_tokens"]
                            .as_u64()
                            .unwrap_or(0);
                    self.usage.input = usage["input_tokens"]
                        .as_u64()
                        .ok_or_else(|| Error::Provider("missing input usage".into()))?
                        + self.usage.cache_read
                        + self.usage.cache_write;
                    self.usage_reported = true;
                }
                "content_block_start" => {
                    let index = block_index(&value)?;
                    let block = &value["content_block"];
                    let pending = match block["type"].as_str() {
                        Some("text") => {
                            let text = block["text"].as_str().unwrap_or("").to_owned();
                            if !text.is_empty() {
                                events.push(Event::Text(text.clone()));
                            }
                            AnthropicBlock::Text(text)
                        }
                        Some("thinking" | "redacted_thinking") => {
                            AnthropicBlock::Thinking(block.clone())
                        }
                        Some("tool_use") => AnthropicBlock::Tool {
                            id: required_string(block, "id")?,
                            name: required_string(block, "name")?,
                            input: block["input"].clone(),
                            partial: String::new(),
                        },
                        _ => {
                            return Err(Error::Provider(
                                "unsupported Anthropic content block".into(),
                            ));
                        }
                    };
                    if self.blocks.insert(index, pending).is_some() {
                        return Err(Error::Provider("duplicate block index".into()));
                    }
                }
                "content_block_delta" => {
                    let index = block_index(&value)?;
                    let pending = self
                        .blocks
                        .get_mut(&index)
                        .ok_or_else(|| Error::Provider("delta without block start".into()))?;
                    let delta = &value["delta"];
                    match (pending, delta["type"].as_str()) {
                        (AnthropicBlock::Text(text), Some("text_delta")) => {
                            let part = required_string(delta, "text")?;
                            text.push_str(&part);
                            events.push(Event::Text(part));
                        }
                        (AnthropicBlock::Tool { partial, .. }, Some("input_json_delta")) => {
                            partial.push_str(&required_string(delta, "partial_json")?)
                        }
                        (AnthropicBlock::Thinking(wire), Some("thinking_delta")) => {
                            let part = required_string(delta, "thinking")?;
                            let mut text = wire["thinking"].as_str().unwrap_or("").to_owned();
                            text.push_str(&part);
                            wire["thinking"] = json!(text);
                            events.push(Event::Reasoning(part));
                        }
                        (AnthropicBlock::Thinking(wire), Some("signature_delta")) => {
                            let mut signature = wire["signature"].as_str().unwrap_or("").to_owned();
                            signature.push_str(&required_string(delta, "signature")?);
                            wire["signature"] = json!(signature);
                        }
                        _ => return Err(Error::Provider("unsupported content delta".into())),
                    }
                }
                "message_delta" => {
                    self.stop = value["delta"]["stop_reason"].as_str().map(str::to_owned);
                    self.usage.output = value["usage"]["output_tokens"]
                        .as_u64()
                        .ok_or_else(|| Error::Provider("missing output usage".into()))?;
                }
                "message_stop" => self.done = true,
                "content_block_stop" | "ping" => {}
                _ => return Err(Error::Provider("unknown Anthropic stream event".into())),
            },
        }
        Ok(events)
    }

    fn finish(self) -> Result<ModelResponse> {
        let mut malformed_stop = false;
        let complete = match (self.protocol, self.stop.as_deref()) {
            (Protocol::Responses, Some("completed")) => true,
            (Protocol::Openai, Some("stop" | "tool_calls" | "function_call")) => true,
            (Protocol::Openai, Some("malformed_function_call" | "tool_error")) => {
                malformed_stop = true;
                true
            }
            (
                Protocol::Openai,
                Some(
                    reason @ ("content_filter" | "safety" | "recitation" | "prohibited_content"
                    | "blocklist" | "spii"),
                ),
            ) => {
                return Err(Error::Provider(format!(
                    "模型服务因安全或内容策略中止生成（finish_reason={reason}）"
                )));
            }
            (Protocol::Openai, None)
                if self.done
                    && ((!self.text.is_empty() && self.tools.is_empty())
                        || (!self.tools.is_empty()
                            && self.tools.values().all(|b| {
                                !b.name.is_empty()
                                    && !b.arguments.trim().is_empty()
                                    && serde_json::from_str::<Value>(b.arguments.trim())
                                        .is_ok_and(|v| v.is_object())
                            }))) =>
            {
                true
            }
            (Protocol::Anthropic, Some("end_turn" | "tool_use" | "stop_sequence")) => true,
            (Protocol::Anthropic, Some("model_context_window_exceeded")) => {
                return Err(Error::Provider(
                    "context_length_exceeded: stop_reason=model_context_window_exceeded".into(),
                ));
            }
            (Protocol::Anthropic, Some("refusal")) => {
                return Err(Error::Provider(REFUSAL.into()));
            }
            (_, Some("length" | "max_tokens" | "pause_turn")) => false,
            (_, Some(other)) => {
                return Err(Error::Provider(format!("unsupported stop reason: {other}")));
            }
            (_, None) => return Err(Error::Provider("missing or unsupported stop reason".into())),
        };
        let mut blocks = self.output;
        if matches!(self.protocol, Protocol::Openai) {
            if !self.reasoning.is_empty() {
                blocks.push(Block::Reasoning(self.reasoning));
            }
            if !self.text.is_empty() {
                blocks.push(Block::Text(self.text));
            }
            for builder in self.tools.into_values() {
                if builder.name.is_empty() {
                    blocks.push(Block::ToolUse {
                        id: String::new(),
                        name: String::new(),
                        input: Value::Null,
                        extra: None,
                    });
                    continue;
                }
                let id = if builder.id.is_empty() {
                    format!("call_{}", crate::text::head(&crate::session::new_id(), 12))
                } else {
                    builder.id
                };
                let input = tool_input(&builder.arguments);
                blocks.push(Block::ToolUse {
                    id,
                    name: builder.name,
                    input,
                    extra: builder.extra,
                });
            }
            if malformed_stop
                && !blocks.iter().any(|b| {
                    matches!(b, Block::ToolUse { id, input, .. } if id.is_empty() || !input.is_object())
                })
            {
                blocks.push(Block::ToolUse {
                    id: String::new(),
                    name: String::new(),
                    input: Value::Null,
                    extra: None,
                });
            }
        } else if matches!(self.protocol, Protocol::Anthropic) {
            for block in self.blocks.into_values() {
                blocks.push(match block {
                    AnthropicBlock::Text(text) => Block::Text(text),
                    AnthropicBlock::Thinking(wire) => Block::Thinking(wire),
                    AnthropicBlock::Tool {
                        id,
                        name,
                        input,
                        partial,
                    } => {
                        let input = if partial.trim().is_empty() {
                            if input.is_object() {
                                input
                            } else if input.is_null() {
                                json!({})
                            } else {
                                Value::Null
                            }
                        } else {
                            match serde_json::from_str::<Value>(&partial) {
                                Ok(value) if value.is_object() => value,
                                _ => Value::Null,
                            }
                        };
                        Block::ToolUse {
                            id,
                            name,
                            input,
                            extra: None,
                        }
                    }
                });
            }
        }
        if blocks.is_empty() && (complete || !matches!(self.protocol, Protocol::Responses)) {
            return Err(Error::Provider("empty model response".into()));
        }
        Ok(ModelResponse {
            message: Message {
                role: Role::Assistant,
                blocks,
                origin: crate::domain::Origin::Unknown,
            },
            usage: self.usage,
            complete,
            usage_reported: self.usage_reported,
            reported_cost: self.reported_cost,
            model: None,
        })
    }
}

fn required_string(value: &Value, name: &str) -> Result<String> {
    value[name]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::Provider(format!("missing {name}")))
}

fn block_index(value: &Value) -> Result<u64> {
    value["index"]
        .as_u64()
        .filter(|index| *index < 128)
        .ok_or_else(|| Error::Provider("invalid block index".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_errors_are_the_ones_a_resend_may_cure() {
        let provider = |message: &str| Error::Provider(message.into());
        for message in [
            "HTTP request failed (check endpoint, proxy, certificates and connectivity)",
            "no response headers within the idle timeout",
            "invalid tool index",
            "invalid block index",
            "missing or unsupported stop reason",
            "HTTP 429 Too Many Requests after 3 retries: slow down",
            "HTTP 503 Service Unavailable after 3 retries",
            "HTTP 529 X: overloaded",
            "Bedrock internalServerException: The system encountered an unexpected error",
            "Bedrock throttlingException: slow down",
            "stream disconnected; partial output is not a completed response",
            "stream idle timeout; result may be incomplete",
        ] {
            assert!(transient(&provider(message)), "{message}");
        }
        for message in [
            "HTTP 400 Bad Request: The provided model identifier is invalid.",
            "HTTP 400 Bad Request: This model's maximum context length is 20000 tokens.",
            "HTTP 401 Unauthorized",
            "HTTP 404 Not Found",
            "Bedrock validationException: bad input",
            "Bedrock internalServerExceptionally: not a known kind",
            "invalid API root URL",
        ] {
            assert!(!transient(&provider(message)), "{message}");
        }
        assert!(!transient(&Error::Cancelled));
        assert!(!transient(&Error::Tool("HTTP request failed".into())));
    }

    #[test]
    fn an_account_the_provider_will_not_serve_is_never_retried() {
        let provider = |message: &str| Error::Provider(message.into());
        for message in [
            "HTTP 401 Unauthorized: invalid key",
            "HTTP 402 Payment Required: Insufficient Balance",
            "HTTP 403 Forbidden",
            "HTTP 429 Too Many Requests: You exceeded your current quota, please check your plan and billing details.",
            "HTTP 429 Too Many Requests after 3 retries: insufficient_quota",
            "HTTP 400 Bad Request: Your credit balance is too low to access the Anthropic API.",
            "HTTP 400 Bad Request: Arrearage: Access denied, please make sure your account is in good standing.",
            "HTTP 503 Service Unavailable: 账户余额不足",
            "HTTP 429 Too Many Requests: 您的账号已被封禁",
            "every API key was rejected (401/403)",
        ] {
            assert!(account_blocked(&provider(message)), "{message}");
            assert!(!transient(&provider(message)), "{message}");
        }
        for message in [
            "HTTP 429 Too Many Requests after 3 retries: Rate limit reached for requests",
            "HTTP 503 Service Unavailable: overloaded",
            "stream disconnected; partial output is not a completed response",
            // Words of the task itself, outside a provider error.
            "invalid API root URL: 余额不足",
        ] {
            assert!(!account_blocked(&provider(message)), "{message}");
        }
        assert!(transient(&provider(
            "HTTP 429 Too Many Requests after 3 retries: Rate limit reached"
        )));
    }

    #[test]
    fn a_resting_key_reports_how_long_it_still_rests() {
        let pool = KeyPool::new(vec!["a".into(), "b".into()]);
        assert_eq!(pool.resting(0), None);
        pool.rate_limited(0, Duration::from_secs(30));
        let rest = pool.resting(0).unwrap();
        assert!(rest > Duration::from_secs(25) && rest <= Duration::from_secs(30));
        assert_eq!(pool.resting(1), None);
        pool.rate_limited(1, Duration::ZERO);
        assert_eq!(pool.resting(1), None);
    }

    #[test]
    fn a_model_on_this_machine_gets_longer_for_its_response_headers() {
        let timeout = |base_url: &str| {
            HttpProvider::new(Protocol::Openai, base_url, "m".into(), "k")
                .unwrap()
                .header_timeout
        };
        for local in [
            "http://127.0.0.1:8080/v1",
            "http://localhost:8080/v1",
            "http://[::1]:8080/v1",
        ] {
            assert_eq!(timeout(local), LOCAL_HEADER_TIMEOUT, "{local}");
        }
        for remote in [
            "https://api.anthropic.com/v1",
            "https://192.168.1.5:8080/v1",
        ] {
            assert_eq!(timeout(remote), IDLE_TIMEOUT, "{remote}");
        }
    }
    #[test]
    fn one_hour_cache_only_for_models_that_take_it() {
        for model in [
            "anthropic.claude-opus-5-5",
            "us.anthropic.claude-sonnet-5-5",
            "claude-opus-4-5-20251101",
            "anthropic.claude-sonnet-4-6",
            "claude-haiku-4-5",
            "claude-fable-5-2",
        ] {
            assert!(long_cache_model(model), "{model}");
        }
        for model in [
            "claude-3-5-sonnet-20241022",
            "claude-sonnet-4-5-20250929",
            "claude-opus-4-1",
            "claude-3-haiku",
            "deepseek-v4-pro",
            "gpt-5",
        ] {
            assert!(!long_cache_model(model), "{model}");
        }
    }
    use crate::domain::ToolDefinition;

    #[tokio::test]
    async fn local_window_probe_uses_server_report() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 2048];
            let size = socket.read(&mut request).await.unwrap();
            assert!(String::from_utf8_lossy(&request[..size]).starts_with("GET /props "));
            let body = r#"{"default_generation_settings":{"n_ctx":65536}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        assert_eq!(
            probe_local_window(&format!("http://{address}/v1")).await,
            Some(65536)
        );
        server.await.unwrap();
        assert_eq!(probe_local_window("https://example.com/v1").await, None);
    }

    #[test]
    fn short_bedrock_names_resolve_to_inference_profiles() {
        let profiles: Vec<String> = [
            "global.anthropic.claude-haiku-4-5-20251001-v1:0",
            "us.anthropic.claude-haiku-4-5-20251001-v1:0",
            "us.anthropic.claude-opus-5",
            "us.anthropic.claude-opus-5-5",
            "global.anthropic.claude-sonnet-4-6",
            "us.anthropic.claude-opus-4-6-v1",
        ]
        .map(String::from)
        .to_vec();
        let resolve = |model: &str| resolve_bedrock_model(model, "us-east-1", &profiles);
        assert_eq!(
            resolve("anthropic.claude-haiku-4-5").as_deref(),
            Some("us.anthropic.claude-haiku-4-5-20251001-v1:0")
        );
        assert_eq!(
            resolve("anthropic.claude-opus-5").as_deref(),
            Some("us.anthropic.claude-opus-5")
        );
        assert_eq!(
            resolve("us.anthropic.claude-opus-5-5[1m]").as_deref(),
            Some("us.anthropic.claude-opus-5-5")
        );
        assert_eq!(
            resolve("anthropic.claude-sonnet-4-6").as_deref(),
            Some("global.anthropic.claude-sonnet-4-6")
        );
        assert_eq!(
            resolve("anthropic.claude-opus-4-6").as_deref(),
            Some("us.anthropic.claude-opus-4-6-v1")
        );
        assert_eq!(resolve("anthropic.claude-unknown"), None);
    }

    #[test]
    fn bedrock_runtime_ids_endpoint_and_body() {
        assert_eq!(
            bedrock_model_id("anthropic.claude-opus-5-5", "us-east-1"),
            "us.anthropic.claude-opus-5-5"
        );
        assert_eq!(
            bedrock_model_id("us.anthropic.claude-opus-5-5[1m]", "us-east-1"),
            "us.anthropic.claude-opus-5-5"
        );
        assert_eq!(
            bedrock_model_id("anthropic.claude-haiku-4-5", "eu-west-1"),
            "eu.anthropic.claude-haiku-4-5"
        );
        let provider = HttpProvider::with_options(
            Protocol::Anthropic,
            "https://bedrock-runtime.us-east-1.amazonaws.com",
            "us.anthropic.claude-opus-5-5[1m]".into(),
            vec!["token".into()],
            ProviderOptions {
                bedrock: true,
                ..ProviderOptions::default()
            },
        )
        .unwrap();
        assert_eq!(
            provider.endpoint_for("us.anthropic.claude-opus-5-5[1m]"),
            "https://bedrock-runtime.us-east-1.amazonaws.com/model/us.anthropic.claude-opus-5-5/invoke-with-response-stream"
        );
        let body = provider.body(request(vec![Message::user("hi")]));
        assert!(body.get("model").is_none() && body.get("stream").is_none());
        assert_eq!(body["anthropic_version"], "bedrock-2023-05-31");
        assert_eq!(body["anthropic_beta"][0], "context-1m-2025-08-07");
        let (name, _) = HttpProvider::key_header(Protocol::Anthropic, true, "token").unwrap();
        assert_eq!(name, "authorization");
    }

    fn request(messages: Vec<Message>) -> ModelRequest {
        ModelRequest {
            system: "sys".into(),
            messages,
            tools: vec![ToolDefinition {
                name: "read".into(),
                description: "d".into(),
                schema: json!({"type":"object"}),
            }],
            max_output_tokens: 100,
            estimated_tokens: None,
            model: None,
            cache: Cache::Short,
            receipt: Default::default(),
        }
    }

    fn history() -> Vec<Message> {
        vec![
            Message::user("look"),
            Message {
                role: Role::Assistant,
                blocks: vec![
                    Block::Thinking(json!({"type":"thinking","thinking":"t","signature":"sig"})),
                    Block::Reasoning("why".into()),
                    Block::ToolUse {
                        id: "c1".into(),
                        name: "read".into(),
                        input: json!({"path":"a.png"}),
                        extra: None,
                    },
                ],
                origin: crate::domain::Origin::Unknown,
            },
            Message {
                role: Role::User,
                blocks: vec![
                    Block::ToolResult {
                        id: "c1".into(),
                        content: "image attached".into(),
                        is_error: false,
                    },
                    Block::Image {
                        media_type: "image/png".into(),
                        data_base64: "AAAA".into(),
                    },
                ],
                origin: crate::domain::Origin::Unknown,
            },
            Message {
                role: Role::Assistant,
                blocks: vec![Block::Reasoning("plain".into()), Block::Text("done".into())],
                origin: crate::domain::Origin::Unknown,
            },
        ]
    }

    #[test]
    fn openai_bodies_follow_model_families() {
        let options = ProviderOptions::default();
        let body = build_body(
            Protocol::Openai,
            &options,
            "openai/gpt-6.3-astra",
            request(history()),
        );
        assert_eq!(body["max_completion_tokens"], 100);
        assert!(body.get("max_tokens").is_none());
        let body = build_body(Protocol::Openai, &options, "o3-mini", request(history()));
        assert_eq!(body["max_completion_tokens"], 100);
        assert!(body.get("max_tokens").is_none());
        let messages = body["messages"].as_array().unwrap();
        // system, user, assistant(calls), tool, user(images), assistant
        assert_eq!(messages[2]["reasoning_content"], "why");
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[4]["role"], "user");
        assert_eq!(
            messages[4]["content"][1]["image_url"]["url"],
            "data:image/png;base64,AAAA"
        );
        // Reasoning without tool calls is not echoed.
        assert!(messages[5].get("reasoning_content").is_none());
        assert!(body["tools"].is_array());

        let body = build_body(Protocol::Openai, &options, "gpt-4o", request(history()));
        assert_eq!(body["max_tokens"], 100);
        let body = build_body(
            Protocol::Openai,
            &options,
            "deepseek-reasoner",
            request(history()),
        );
        assert!(body.get("tools").is_none());
    }

    #[test]
    fn responses_reasoning_follows_the_selected_model() {
        let options = ProviderOptions {
            effort: Some("high".into()),
            ..Default::default()
        };
        let body = |model| build_body(Protocol::Responses, &options, model, request(history()));
        let main = body("gpt-5");
        assert_eq!(main["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(main["reasoning"]["effort"], "high");
        let fast = body("gpt-4.1-mini");
        assert!(fast.get("include").is_none());
        assert!(fast.get("reasoning").is_none());
    }

    #[test]
    fn responses_empty_arguments_are_objects_but_invalid_json_is_not() {
        for (arguments, expected) in [("", json!({})), (" \t", json!({})), ("{", Value::Null)] {
            let mut c = Collector::new(Protocol::Responses);
            let frame = json!({"type":"response.completed","response":{
                "status":"completed","output":[{"type":"function_call",
                    "call_id":"c1","name":"check","arguments":arguments}]
            }});
            c.accept(&frame.to_string()).unwrap();
            let response = c.finish().unwrap();
            assert!(matches!(&response.message.blocks[..],
                [Block::ToolUse { input, .. }] if input == &expected));
        }
    }

    #[test]
    fn responses_images_and_thinking_stay_with_the_right_protocol() {
        let options = ProviderOptions::default();
        let mut messages = history();
        messages[1].blocks.push(Block::Thinking(json!({
            "type":"reasoning","encrypted_content":"secret","summary":[]
        })));
        let body = build_body(
            Protocol::Anthropic,
            &options,
            "claude",
            request(messages.clone()),
        );
        assert!(!body.to_string().contains("secret"));
        let body = build_body(Protocol::Responses, &options, "gpt-5", request(messages));
        assert!(!body.to_string().contains("signature"));
        let result = &body["input"][3];
        assert_eq!(result["call_id"], "c1");
        assert_eq!(
            result["output"][1]["image_url"],
            "data:image/png;base64,AAAA"
        );
    }

    #[test]
    fn responses_terminal_usage_and_summary_are_not_double_counted() {
        let mut c = Collector::new(Protocol::Responses);
        let events = c
            .accept(r#"{"type":"response.reasoning_summary_text.delta","delta":"summary"}"#)
            .unwrap();
        assert!(matches!(&events[..], [Event::Reasoning(s)] if s == "summary"));
        c.accept(r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}],"usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":64},"output_tokens":7,"output_tokens_details":{"reasoning_tokens":4}}}}"#).unwrap();
        let response = c.finish().unwrap();
        assert!(response.complete && response.usage_reported);
        let usage = response.usage;
        assert_eq!((usage.input, usage.cache_read, usage.output), (100, 64, 7));
        assert!(matches!(&response.message.blocks[..], [Block::Text(s)] if s == "ok"));
    }

    #[test]
    fn responses_only_commit_calls_after_success_and_keep_failed_usage() {
        let mut c = Collector::new(Protocol::Responses);
        c.accept(r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"read","arguments":"{}"}}"#).unwrap();
        assert!(!c.done);
        assert!(c.finish().is_err());

        let mut c = Collector::new(Protocol::Responses);
        c.accept(r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"function_call","arguments":"{"}]}}"#).unwrap();
        let response = c.finish().unwrap();
        assert!(!response.complete && response.message.blocks.is_empty());

        let mut c = Collector::new(Protocol::Responses);
        let err = c.accept(r#"{"type":"response.failed","response":{"error":{"code":"rate_limit_exceeded","message":"busy"},"usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":64},"output_tokens":7}}}"#).unwrap_err();
        assert!(transient(&err));
        assert!(c.usage_reported);
        assert_eq!(
            (c.usage.input, c.usage.cache_read, c.usage.output),
            (100, 64, 7)
        );
    }

    #[test]
    fn anthropic_bodies_cache_think_and_send_images() {
        let options = ProviderOptions {
            thinking: Some(Thinking::Adaptive),
            effort: Some("high".into()),
            bedrock: false,
        };
        let body = build_body(
            Protocol::Anthropic,
            &options,
            "claude-x",
            request(history()),
        );
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "high");
        let messages = body["messages"].as_array().unwrap();
        let marked = messages
            .iter()
            .filter(|message| {
                message["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|block| block.get("cache_control").is_some())
            })
            .count();
        assert_eq!(marked, 3);
        assert!(messages[0]["content"][0].get("cache_control").is_none());
        // Thinking stays verbatim and never carries cache_control.
        assert_eq!(messages[1]["content"][0]["signature"], "sig");
        assert!(messages[1]["content"][0].get("cache_control").is_none());
        assert_eq!(messages[2]["content"][1]["source"]["data"], "AAAA");

        let disabled = ProviderOptions {
            thinking: Some(Thinking::Disabled),
            ..ProviderOptions::default()
        };
        let body = build_body(
            Protocol::Anthropic,
            &disabled,
            "claude-x",
            request(history()),
        );
        assert_eq!(body["thinking"]["type"], "disabled");
        assert_eq!(body["messages"][1]["content"][0]["type"], "tool_use");
    }

    #[test]
    fn mid_stream_overload_and_bad_frames_are_retried_and_keep_their_message() {
        let fail = |protocol, data: &str| Collector::new(protocol).accept(data).unwrap_err();
        let overloaded = fail(
            Protocol::Anthropic,
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
        );
        assert!(interrupted_stream(&overloaded), "{overloaded}");
        assert!(overloaded.to_string().contains("Overloaded"));
        assert!(interrupted_stream(&fail(
            Protocol::Openai,
            "{\"choices\":["
        )));
        let invalid = fail(
            Protocol::Openai,
            r#"{"error":{"type":"invalid_request_error","message":"bad tool schema"}}"#,
        );
        assert!(!interrupted_stream(&invalid));
        assert!(invalid.to_string().contains("bad tool schema"));
    }

    #[test]
    fn conversation_turns_ask_for_the_one_hour_cache_where_supported() {
        let options = ProviderOptions {
            thinking: None,
            effort: None,
            bedrock: true,
        };
        let turn = |model: &str, long_cache: bool| {
            let mut request = request(history());
            request.cache = Cache::turn(long_cache);
            build_body(Protocol::Anthropic, &options, model, request)
        };
        let marks = |body: &Value| -> Vec<Value> {
            let mut marks = vec![body["system"][0]["cache_control"].clone()];
            for message in body["messages"].as_array().unwrap() {
                for block in message["content"].as_array().unwrap() {
                    if let Some(mark) = block.get("cache_control") {
                        marks.push(mark.clone());
                    }
                }
            }
            marks
        };
        let hour = marks(&turn("anthropic.claude-opus-5-5", true));
        assert!(hour.len() > 1);
        // One TTL everywhere: no ordering of mixed lifetimes to get wrong.
        assert!(hour.iter().all(|mark| mark["ttl"] == "1h"), "{hour:?}");
        for body in [
            turn("anthropic.claude-opus-5-5", false),
            turn("claude-3-5-sonnet-20241022", true),
        ] {
            assert!(marks(&body).iter().all(|mark| mark.get("ttl").is_none()));
        }
        // A one-off prompt (a standalone compaction) writes nothing to the cache.
        let mut request = request(history());
        request.cache = Cache::Off;
        let body = build_body(
            Protocol::Anthropic,
            &options,
            "anthropic.claude-opus-5-5",
            request,
        );
        assert!(marks(&body).iter().all(Value::is_null), "{body}");
        assert!(body["system"][0].get("cache_control").is_none());
    }

    #[test]
    fn one_hour_cache_writes_are_parsed() {
        let mut c = Collector::new(Protocol::Anthropic);
        c.accept(r#"{"type":"message_start","message":{"usage":{"input_tokens":10,"cache_read_input_tokens":80,"cache_creation_input_tokens":30,"cache_creation":{"ephemeral_5m_input_tokens":10,"ephemeral_1h_input_tokens":20}}}}"#).unwrap();
        assert_eq!(
            (c.usage.input, c.usage.cache_write, c.usage.cache_write_1h),
            (120, 30, 20)
        );
    }

    #[test]
    fn cached_tokens_are_parsed_for_both_protocols() {
        let mut c = Collector::new(Protocol::Anthropic);
        c.accept(r#"{"type":"message_start","message":{"usage":{"input_tokens":10,"cache_read_input_tokens":80,"cache_creation_input_tokens":5}}}"#).unwrap();
        assert_eq!(
            (c.usage.input, c.usage.cache_read, c.usage.cache_write),
            (95, 80, 5)
        );
        let mut c = Collector::new(Protocol::Openai);
        c.accept(r#"{"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":64}}}"#).unwrap();
        assert_eq!(c.usage.cache_read, 64);
        let mut c = Collector::new(Protocol::Openai);
        c.accept(r#"{"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":3,"prompt_cache_hit_tokens":30}}"#).unwrap();
        assert_eq!(c.usage.cache_read, 30);
    }

    #[test]
    fn openai_usage_cost_is_parsed_when_valid() {
        let mut collector = Collector::new(Protocol::Openai);
        collector.accept(r#"{"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":3,"cost":0.012}}"#).unwrap();
        assert_eq!(collector.reported_cost, Some(0.012));
        collector
            .accept(
                r#"{"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":3,"cost":-1}}"#,
            )
            .unwrap();
        assert_eq!(collector.reported_cost, None);
        assert!(supports_reported_cost("https://openrouter.ai/api/v1"));
        assert!(!supports_reported_cost(
            "https://openrouter.ai.example.com/api/v1"
        ));
        assert!(!supports_reported_cost("https://openrouter.ai:444/api/v1"));
        assert!(!supports_reported_cost("https://openrouter.ai/other"));
    }

    #[test]
    fn reported_cost_survives_stream_completion() {
        let mut collector = Collector::new(Protocol::Openai);
        collector
            .accept(r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#)
            .unwrap();
        collector.accept(r#"{"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":3,"cost":0.012}}"#).unwrap();
        collector.accept("[DONE]").unwrap();
        assert_eq!(collector.finish().unwrap().reported_cost, Some(0.012));
    }

    #[test]
    fn key_pool_rotates_rests_and_drops_keys() {
        let pool = KeyPool::new(vec!["a".into(), " b ".into(), String::new()]);
        assert_eq!(pool.len(), 2);
        assert_eq!(pool.get().unwrap().1, "a");
        assert_eq!(pool.get().unwrap().1, "b");
        pool.rate_limited(0, Duration::from_secs(60));
        assert_eq!(pool.get().unwrap().1, "b");
        assert_eq!(pool.get().unwrap().1, "b");
        assert!(!pool.other_ready(1));
        assert!(pool.reject(1));
        // Only a resting key is left: it is used anyway rather than nothing.
        assert_eq!(pool.get().unwrap().1, "a");
        assert!(!pool.reject(0));
        assert!(pool.get().is_none());
    }

    #[test]
    fn rate_limit_headers_and_errors_are_understood() {
        assert_eq!(reset_duration("1m30s"), Some(Duration::from_secs(90)));
        assert_eq!(reset_duration("6ms"), Some(Duration::from_millis(6)));
        assert_eq!(reset_duration("20"), Some(Duration::from_secs(20)));
        assert_eq!(reset_duration("2000-01-01T00:00:00Z"), Some(Duration::ZERO));
        let limits = RateLimits::default();
        assert!(limits.report().contains("not reported"));
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-ratelimit-limit-requests",
            HeaderValue::from_static("500"),
        );
        headers.insert(
            "x-ratelimit-remaining-requests",
            HeaderValue::from_static("499"),
        );
        headers.insert("x-ratelimit-reset-requests", HeaderValue::from_static("1m"));
        limits.update(&headers);
        let report = limits.report();
        assert!(
            report.contains("requests: 499/500 remaining, resets in"),
            "{report}"
        );

        let overflow = Error::Provider(
            "HTTP 400 Bad Request: This model's maximum context length is 65536 tokens".into(),
        );
        assert_eq!(http_status(&overflow), Some(400));
        assert!(context_overflow(&overflow));
        assert_eq!(reported_window(&overflow), Some(65536));
        let llama = Error::Provider("HTTP 400 Bad Request: {\"n_ctx\": 8192}".into());
        assert_eq!(reported_window(&llama), Some(8192));
        assert!(!context_overflow(&Error::Provider(
            "HTTP 503 Service Unavailable: context length".into()
        )));
        assert!(context_overflow(&Error::Provider(
            "HTTP 413 Payload Too Large".into()
        )));
    }

    #[test]
    fn responses_accept_large_snapshots_but_still_bound_frames_and_streams() {
        let responses = StreamLimits::new(Protocol::Responses);
        let chat = StreamLimits::new(Protocol::Openai);
        let line = format!("data: {}\r", "x".repeat(8 * MIB));
        let mut decoder = SseDecoder::default();
        for chunk in line.as_bytes().chunks(16384) {
            assert!(decoder.push(chunk, responses.frame).unwrap().is_empty());
        }
        let frames = decoder.push(b"\n\r\n", responses.frame).unwrap();
        assert_eq!(frames[0].len(), 8 * MIB);
        assert!(decoder.push(line.as_bytes(), responses.frame).is_ok());
        assert!(decoder.push(b"\ndata: x\n\n", responses.frame).is_err());
        let mut decoder = SseDecoder::default();
        let over_chat_limit = &line.as_bytes()[..b"data: ".len() + MIB + 1];
        assert!(decoder.push(over_chat_limit, chat.frame).is_err());
        assert!(chat.check_total(8 * MIB + 1).is_err());
        assert!(responses.check_total(32 * MIB).is_ok());
        assert!(responses.check_total(32 * MIB + 1).is_err());
    }

    #[test]
    fn sse_handles_every_byte_split_crlf_and_unicode() {
        let input = "event: message\r\ndata: {\"text\":\"中文\"}\r\n\r\ndata: [DONE]\n\n";
        let mut decoder = SseDecoder::default();
        let mut frames = Vec::new();
        for byte in input.as_bytes() {
            frames.extend(decoder.push(&[*byte], MIB).unwrap());
        }
        assert_eq!(frames, vec!["{\"text\":\"中文\"}", "[DONE]"]);
    }

    #[test]
    fn incomplete_or_invalid_tools_are_marked_for_malformed_retry_and_no_index_tools_parse() {
        let mut collector = Collector::new(Protocol::Openai);
        collector
            .accept(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"shell","arguments":"{"}}]},"finish_reason":"tool_calls"}]}"#)
            .unwrap();
        let resp = collector.finish().unwrap();
        assert!(
            matches!(&resp.message.blocks[0], Block::ToolUse { input, .. } if !input.is_object()),
            "malformed JSON arguments must produce non-object input so valid_tool_calls triggers MALFORMED_RETRY"
        );

        let mut gemini = Collector::new(Protocol::Openai);
        gemini
            .accept(r#"{"choices":[{"delta":{"tool_calls":[{"id":"c1","function":{"name":"glob","arguments":"{\"pattern\":"}}]},"finish_reason":null}]}"#)
            .unwrap();
        gemini
            .accept(r#"{"choices":[{"delta":{"tool_calls":[{"id":"c1","function":{"name":"glob","arguments":"\"*.rs\"}"}},{"id":"c2","function":{"name":"read","arguments":"{\"path\":\"a.rs\"}"}}]},"finish_reason":"function_call"}]}"#)
            .unwrap();
        let resp = gemini.finish().unwrap();
        assert!(resp.complete);
        assert_eq!(resp.message.blocks.len(), 2);
        assert!(
            matches!(&resp.message.blocks[0], Block::ToolUse { id, name, input, .. } if id == "c1" && name == "glob" && input["pattern"] == "*.rs")
        );

        let mut malformed = Collector::new(Protocol::Openai);
        malformed
            .accept(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"check","arguments":""}}]},"finish_reason":"malformed_function_call"}]}"#)
            .unwrap();
        let resp = malformed.finish().unwrap();
        assert!(
            resp.message
                .blocks
                .iter()
                .any(|b| matches!(b, Block::ToolUse { id, input, .. } if id.is_empty() || !input.is_object())),
            "malformed_function_call with empty or partial tool batch must inject invalid sentinel"
        );
    }

    #[test]
    fn thinking_signature_survives_streaming() {
        let mut c = Collector::new(Protocol::Anthropic);
        for frame in [
            r#"{"type":"message_start","message":{"usage":{"input_tokens":10}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"reason"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"opaque"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}"#,
            r#"{"type":"message_stop"}"#,
        ] {
            c.accept(frame).unwrap();
        }
        let result = c.finish().unwrap();
        assert!(
            matches!(&result.message.blocks[0], Block::Thinking(wire) if wire["signature"] == "opaque")
        );
    }
}
