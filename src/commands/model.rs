//! Model, provider, profile and live settings (/model, /config key value),
//! attachments (/attach, `@path`) and `/status limits`.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use serde_json::{Map, Value, json};

use crate::{
    app::Application,
    app::ui::print_text,
    config::{Settings, default_model, provider_defaults, read_json_file, write_json_file},
    domain::{Block, Error, Result},
    engine::agent::{Agent, Limits},
    engine::tool_output::OutputPolicy,
    model::provider::{HttpProvider, ProviderOptions},
    model::routing::ModelRouter,
};

pub(crate) fn help_text() -> &'static str {
    crate::tr!("commands.model_help")
}

/// Live model state owned by the application.
pub(crate) struct ModelState {
    pub(crate) router: Arc<ModelRouter>,
    /// Files staged with /attach for the next message.
    pub(crate) attachments: Vec<PathBuf>,
}

pub(crate) fn main_limits(settings: &Settings) -> Limits {
    Limits {
        max_turns: settings.max_turns,
        max_output_tokens: settings.max_output_tokens,
        prices: settings.prices,
    }
}

pub(crate) fn configure_task(
    agent: &mut Agent,
    settings: &Settings,
    data_dir: &Path,
) -> Result<Arc<OutputPolicy>> {
    let output = Arc::new(OutputPolicy::new(
        settings.context_window,
        Some(data_dir.join("tool-outputs")),
    ));
    agent.configure_task(
        settings.context_tokens,
        settings.instructions.clone(),
        settings.stall_rounds,
        settings.compact_ahead(),
        output.clone(),
    )?;
    Ok(output)
}

pub(crate) fn configure_process(
    diagnostics: &crate::app::diagnostics::Diagnostics,
    settings: &Settings,
) {
    diagnostics.set_debug(settings.debug);
    crate::app::blocks::VERBOSE.store(settings.verbose, std::sync::atomic::Ordering::Relaxed);
    crate::process::secrets::protect_key_source(&settings.key_source);
    crate::app::ui::set_show_reasoning(settings.show_reasoning);
    crate::app::ui::set_live_output(settings.live_output);
}

/// The HTTP provider `settings` describe.
pub(crate) fn build_provider(settings: &Settings) -> Result<Arc<HttpProvider>> {
    Ok(Arc::new(HttpProvider::with_options(
        settings.protocol,
        &settings.base_url,
        settings.model.clone(),
        settings.api_keys.clone(),
        ProviderOptions {
            thinking: settings.thinking,
            effort: settings.effort.clone(),
            bedrock: settings.provider == "bedrock",
        },
    )?))
}

/// The router, with learned windows saved separately from the user config.
pub(crate) fn new_router(settings: &Settings) -> Result<Arc<ModelRouter>> {
    let router = Arc::new(ModelRouter::new(
        build_provider(settings)?,
        settings.model_fast.clone(),
        settings.prices,
    ));
    router.set_served_window(settings.served_window);
    set_window_sink(&router, settings);
    Ok(router)
}

fn set_window_sink(router: &ModelRouter, settings: &Settings) {
    let path = settings
        .data_dir
        .join(crate::config::MODEL_CONTEXT_WINDOWS_CACHE);
    let provider = settings.provider.clone();
    let base_url = settings.base_url.clone();
    router.on_window_learned(Box::new(move |model, window| {
        let _ = edit_file(&path, |cache| {
            object(cache).insert(
                crate::config::model_context_cache_key(&provider, &base_url, model),
                json!(window),
            );
            Ok(())
        });
    }));
}

fn config_target(settings: &Settings) -> PathBuf {
    settings
        .config_path
        .clone()
        .unwrap_or_else(|| settings.data_dir.join("config.json"))
}

fn read_root(path: &Path) -> Result<Value> {
    if !path.exists() {
        return Ok(json!({}));
    }
    let root = read_json_file(path).map_err(|err| Error::Session(format!("{err:#}")))?;
    if !root.is_object() {
        return Err(Error::Session(crate::trf!(
            "commands.model_invalid_config",
            crate::paths::display(path)
        )));
    }
    Ok(root)
}

fn edit_file(path: &Path, edit: impl FnOnce(&mut Value) -> Result<()>) -> Result<()> {
    let _config = crate::persist::lock_for(path)?;
    let mut root = read_root(path)?;
    edit(&mut root)?;
    write_json_file(path, &root)
        .map_err(|err| Error::Session(crate::trf!("commands.model_save_failed")))
}

fn save_language(path: &Path, value: &str) -> Result<()> {
    crate::i18n::validate(value).map_err(|err| Error::Session(err.to_string()))?;
    edit_file(path, |root| {
        root["language"] = json!(value);
        Ok(())
    })
}

fn set_language(app: &mut Application, value: &str) -> Result<()> {
    let path = config_target(&app.settings);
    save_language(&path, value)?;
    crate::i18n::set(value).map_err(|err| Error::Session(err.to_string()))?;
    app.settings.config_path = Some(path);
    app.settings.file["language"] = json!(value);
    if let Some(console) = crate::app::console::active() {
        console.set_completer(super::completer(app));
    }
    app.refresh_meter(false);
    let note = if std::env::var_os("COVE_LANG").is_some() {
        crate::tr!("commands.model_language_override")
    } else {
        ""
    };
    print_text(&crate::trf!("commands.model_language_saved"), false)?;
    Ok(())
}

fn object(value: &mut Value) -> &mut Map<String, Value> {
    if !value.is_object() {
        *value = json!({});
    }
    value.as_object_mut().expect("just made an object")
}

fn pointer(profile: &str) -> String {
    format!(
        "/profiles/{}",
        profile.replace('~', "~0").replace('/', "~1")
    )
}

/// The object a setting is written to: the active profile, else the root.
fn target<'a>(root: &'a mut Value, profile: Option<&str>) -> &'a mut Map<String, Value> {
    let exists = profile.is_some_and(|name| root.pointer(&pointer(name)).is_some());
    match profile {
        Some(name) if exists => object(root.pointer_mut(&pointer(name)).expect("checked")),
        _ => object(root),
    }
}

fn existing_target<'a>(
    root: &'a mut Value,
    profile: Option<&str>,
    key: &str,
) -> &'a mut Map<String, Value> {
    let profile_has_key = profile.is_some_and(|name| {
        root.pointer(&pointer(name))
            .and_then(|profile| profile.get(key))
            .is_some()
    });
    if !profile_has_key && root.get(key).is_some() {
        object(root)
    } else {
        target(root, profile)
    }
}

/// `sk-1****abcd`: enough to recognize a key, never enough to use it.
pub(crate) fn redact(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 10 {
        "****".into()
    } else {
        format!(
            "{}****{}",
            chars[..4].iter().collect::<String>(),
            chars[chars.len() - 4..].iter().collect::<String>()
        )
    }
}

fn redacted(mut value: Value) -> Value {
    if let Some(object) = value.as_object_mut() {
        for (key, item) in object.iter_mut() {
            if key == "api_key" {
                if let Some(text) = item.as_str() {
                    *item = json!(redact(text));
                }
            } else if key == "api_keys" {
                if let Some(keys) = item.as_array_mut() {
                    for key in keys {
                        if let Some(text) = key.as_str() {
                            *key = json!(redact(text));
                        }
                    }
                }
            } else {
                *item = redacted(item.take());
            }
        }
    }
    value
}

/// "auto" picks the provider's default; a `provider/` prefix naming the provider
/// itself is dropped (gateways such as OpenRouter keep it).
fn normalize_model(raw: &str, provider: &str) -> Result<String> {
    let model = raw.trim();
    if model.is_empty()
        || model.eq_ignore_ascii_case("auto")
        || model.eq_ignore_ascii_case("default")
    {
        return default_model(provider)
            .map(str::to_owned)
            .ok_or_else(|| Error::Session(crate::trf!("commands.model_no_default")));
    }
    let gateway = matches!(
        provider,
        "openrouter" | "together" | "fireworks" | "siliconflow" | "groq" | "openai-compatible"
    );
    if !gateway
        && let Some((prefix, rest)) = model.split_once('/')
        && (prefix.eq_ignore_ascii_case(provider)
            || provider_defaults(prefix).is_some_and(|(name, ..)| name == provider))
        && !rest.is_empty()
    {
        return Ok(rest.to_owned());
    }
    Ok(model.to_owned())
}

/// What a change does to the command line before the config is reloaded.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reload {
    /// Write the running model/provider into the file first, so a start-up
    /// `--model`/`--provider` survives a change of another key.
    Seeded,
    /// Profile switch: the profile's own values win.
    Profile,
}

/// The effective provider block, as an object, for edits of one of its keys.
fn provider_block<'a>(
    target: &'a mut Map<String, Value>,
    settings: &Settings,
) -> &'a mut Map<String, Value> {
    let effective = match settings.file.get("provider") {
        Some(Value::String(name)) => json!({"name": name}),
        Some(Value::Object(block)) => Value::Object(block.clone()),
        _ => json!({}),
    };
    let same = effective["name"]
        .as_str()
        .and_then(provider_defaults)
        .map(|(name, ..)| name)
        .unwrap_or_else(|| effective["name"].as_str().unwrap_or(""))
        == settings.provider;
    let entry = target.entry("provider").or_insert(Value::Null);
    if !entry.is_object() {
        *entry = if same {
            effective
        } else {
            json!({"name": settings.provider})
        };
    }
    let block = object(entry);
    block
        .entry("name")
        .or_insert_with(|| json!(settings.provider));
    block
}

impl Application {
    fn model_router(&self) -> Arc<ModelRouter> {
        self.models.router.clone()
    }

    /// Edits the user config, validates it by loading it, saves it and applies it live.
    /// Nothing is written when the result does not load.
    async fn change(
        &mut self,
        reload: Reload,
        profile: Option<String>,
        edit: impl FnOnce(&mut Value, &Settings) -> Result<()>,
    ) -> Result<()> {
        let path = config_target(&self.settings);
        let config_lock = crate::persist::lock_for(&path)?;
        let mut root = read_root(&path)?;
        if reload == Reload::Seeded {
            let settings = &self.settings;
            let target = target(&mut root, settings.profile.as_deref());
            if settings.file.get("model").and_then(Value::as_str) != Some(settings.model.as_str()) {
                target.insert("model".into(), json!(settings.model));
            }
            let file_provider = match settings.file.get("provider") {
                Some(Value::String(name)) => Some(name.clone()),
                Some(Value::Object(block)) => {
                    block.get("name").and_then(Value::as_str).map(str::to_owned)
                }
                _ => None,
            }
            .and_then(|name| {
                provider_defaults(&name)
                    .map(|(name, ..)| name.to_owned())
                    .or(Some(name))
            });
            if file_provider.as_deref() != Some(settings.provider.as_str()) {
                // A start-up provider replaces the configured block, key included.
                target.insert("provider".into(), json!({"name": settings.provider}));
            }
            if settings.cli.base_url.is_some() {
                provider_block(target, settings)
                    .insert("base_url".into(), json!(settings.base_url));
            }
        }
        edit(&mut root, &self.settings)?;
        let mut cli = self.settings.cli.clone();
        cli.provider = None;
        cli.model = None;
        cli.base_url = None;
        cli.max_output_tokens = None;
        cli.config = Some(path.clone());
        cli.profile = match reload {
            Reload::Profile => profile,
            Reload::Seeded => self.settings.profile.clone(),
        };
        let mut next = Settings::load_with(cli, Some(root.clone()))
            .map_err(|err| Error::Session(crate::trf!("commands.model_apply_failed")))?;
        write_json_file(&path, &root)
            .map_err(|err| Error::Session(crate::trf!("commands.model_save_failed")))?;
        drop(config_lock);
        next.config_path = Some(path);
        // Reloading takes the window from config and the built-in table again; a local
        // server's own report must survive the change, or a thinking or effort switch
        // would shrink a llama.cpp window to the table's guess. Probed after the config
        // lock is released: other windows need not wait for the server.
        if let Some(notice) = next.carry_local_window(&self.settings).await {
            next.warnings.push(notice);
        }
        self.apply(next)
    }

    /// Takes over the model-related parts of `next`; the session keeps running.
    fn apply(&mut self, next: Settings) -> Result<()> {
        let provider = build_provider(&next)?;
        configure_task(&mut self.agent, &next, self.store.root())?;
        configure_process(&self.diagnostics, &next);
        *self.agent.limits_mut() = main_limits(&next);
        self.models
            .router
            .replace(provider, next.model_fast.clone(), next.prices);
        self.models.router.set_served_window(next.served_window);
        set_window_sink(&self.models.router, &next);
        self.agents
            .settings
            .update(crate::commands::agents::run_settings(
                &next,
                crate::commands::agents::catalog(&next, self.model_router()),
            ));
        let current = &mut self.settings;
        let mut notes = Vec::new();
        if next.prices.is_none() && !crate::model::provider::supports_reported_cost(&next.base_url)
        {
            notes.push(crate::tr!("commands.model_prices_unknown").to_owned());
        }
        notes.extend(current.apply_runtime(next));
        self.session.model = current.model.clone();
        self.session.protocol = format!("{:?}", current.protocol);
        print_text(
            &crate::trf!(
                "commands.model_saved",
                current.provider,
                current.model,
                current
                    .model_fast
                    .as_deref()
                    .map_or(String::new(), |fast| format!(" fast={fast}")),
                notes
                    .iter()
                    .map(|note| crate::trf!("commands.model_note"))
                    .collect::<String>()
            ),
            false,
        )?;
        Ok(())
    }

    fn show_models(&self) -> Result<()> {
        let settings = &self.settings;
        let mut text = format!(
            "provider={} protocol={:?} base_url={}\nmodel={} fast={} current={}\nprofile={} keys={} thinking={:?} effort={} show_reasoning={}\n",
            settings.provider,
            settings.protocol,
            settings.base_url,
            settings.model,
            settings.model_fast.as_deref().unwrap_or("-"),
            self.models.router.current_model(),
            settings.profile.as_deref().unwrap_or("-"),
            settings.api_keys.len(),
            settings.thinking,
            settings.effort.as_deref().unwrap_or("-"),
            settings.show_reasoning
        );
        for (model, spend) in &self.session.accounting.by_model {
            text.push_str(&crate::trf!(
                "commands.model_usage",
                spend.calls,
                spend.usage.input,
                spend.usage.cache_read,
                spend.usage.cache_write,
                spend.usage.output,
                spend
                    .cost
                    .map_or(crate::tr!("commands.cost_unknown").into(), |cost| format!(
                        "${cost:.4}"
                    ))
            ));
        }
        print_text(&text, false)?;
        Ok(())
    }

    async fn set_model(&mut self, raw: &str) -> Result<()> {
        let model = normalize_model(raw, &self.settings.provider)?;
        self.change(Reload::Seeded, None, |root, settings| {
            target(root, settings.profile.as_deref()).insert("model".into(), json!(model));
            Ok(())
        })
        .await
    }

    /// `/model next <main|fast|auto|name>` pins the next task's model, once.
    fn pin_next(&mut self, raw: &str) -> Result<()> {
        let pinned = self
            .models
            .router
            .pin_next_task(raw)
            .map_err(Error::Session)?;
        print_text(&crate::trf!("commands.model_pinned"), false)?;
        Ok(())
    }

    async fn set_fast(&mut self, raw: &str) -> Result<()> {
        let fast = match raw.trim() {
            "off" | "none" => None,
            name => Some(normalize_model(name, &self.settings.provider)?),
        };
        self.change(Reload::Seeded, None, |root, settings| {
            let target = target(root, settings.profile.as_deref());
            match fast {
                Some(fast) => target.insert("model_fast".into(), json!(fast)),
                None => target.insert("model_fast".into(), json!("off")),
            };
            Ok(())
        })
        .await
    }

    async fn set_provider(&mut self, name: &str, model: Option<&str>) -> Result<()> {
        let (canonical, ..) = provider_defaults(name)
            .ok_or_else(|| Error::Session(crate::trf!("commands.model_unknown_provider")))?;
        let old_default = default_model(&self.settings.provider);
        let model = match model {
            Some(model) => Some(normalize_model(model, canonical)?),
            // The old provider's default follows the switch; a chosen model stays.
            None if old_default == Some(self.settings.model.as_str()) => {
                default_model(canonical).map(str::to_owned)
            }
            None => Some(self.settings.model.clone()),
        };
        let mut key: Option<String> = None;
        loop {
            let attempt_key = key.clone();
            let model = model.clone();
            let result = self
                .change(Reload::Seeded, None, |root, settings| {
                    let target = target(root, settings.profile.as_deref());
                    // A new provider never inherits the old provider's key or root.
                    let mut block = json!({"name": canonical});
                    if let Some(key) = attempt_key {
                        block["api_key"] = json!(key);
                    }
                    target.insert("provider".into(), block);
                    match model {
                        Some(model) => target.insert("model".into(), json!(model)),
                        None => target.remove("model"),
                    };
                    Ok(())
                })
                .await;
            match result {
                Err(Error::Session(message))
                    if key.is_none() && message.contains("API_KEY") && self.input.is_some() =>
                {
                    print_text(&format!("{message}\n"), true)?;
                    key = Some(ask_key(&crate::trf!("commands.model_provider_key")).await?);
                }
                other => return other,
            }
        }
    }

    async fn profile(&mut self, args: &[&str]) -> Result<()> {
        let path = config_target(&self.settings);
        let root = read_root(&path)?;
        let profiles = root
            .get("profiles")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        match args {
            [] | ["list"] => {
                if profiles.is_empty() {
                    print_text(crate::tr!("commands.model_no_profiles"), false)?;
                }
                for name in profiles.keys() {
                    let mark = if self.settings.profile.as_deref() == Some(name.as_str()) {
                        "*"
                    } else {
                        " "
                    };
                    print_text(&format!("{mark} {name}\n"), false)?;
                }
                Ok(())
            }
            ["show", name] => {
                let profile = profiles
                    .get(*name)
                    .ok_or_else(|| Error::Session(crate::trf!("commands.model_missing_profile")))?;
                print_text(
                    &format!(
                        "{}\n",
                        serde_json::to_string_pretty(&redacted(profile.clone()))?
                    ),
                    false,
                )?;
                Ok(())
            }
            ["switch", name] => {
                if !profiles.contains_key(*name) {
                    return Err(Error::Session(crate::trf!(
                        "commands.model_missing_profile"
                    )));
                }
                let name = (*name).to_owned();
                self.change(Reload::Profile, Some(name.clone()), |root, _| {
                    object(root).insert("active_profile".into(), json!(name));
                    Ok(())
                })
                .await
            }
            ["save", name] => {
                let settings = &self.settings;
                let mut profile = settings
                    .profile
                    .as_deref()
                    .and_then(|name| profiles.get(name))
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                profile.insert("model".into(), json!(settings.model));
                let mut block = Map::new();
                provider_block(&mut block, settings);
                if let Some(Value::Object(provider)) = block.remove("provider") {
                    let mut provider = provider;
                    if settings.cli.base_url.is_some() {
                        provider.insert("base_url".into(), json!(settings.base_url));
                    }
                    profile.insert("provider".into(), Value::Object(provider));
                }
                for key in [
                    "model_fast",
                    "thinking",
                    "effort",
                    "show_reasoning",
                    "max_output_tokens",
                    "system_prompt",
                ] {
                    if let Some(value) = settings.file.get(key) {
                        profile.insert(key.into(), value.clone());
                    }
                }
                let name = (*name).to_owned();
                let mut follows_root = false;
                edit_file(&path, |root| {
                    profile.retain(|key, value| root.get(key) != Some(value));
                    follows_root = profile.is_empty();
                    let profiles = object(root).entry("profiles").or_insert_with(|| json!({}));
                    object(profiles).insert(name.clone(), Value::Object(profile));
                    Ok(())
                })?;
                print_text(&crate::trf!("commands.model_profile_saved"), false)?;
                if follows_root {
                    print_text(crate::tr!("commands.model_profile_inherits"), false)?;
                }
                Ok(())
            }
            ["delete", name] => {
                if !profiles.contains_key(*name) {
                    return Err(Error::Session(crate::trf!(
                        "commands.model_missing_profile"
                    )));
                }
                let name = (*name).to_owned();
                edit_file(&path, |root| {
                    let root = object(root);
                    if let Some(profiles) = root.get_mut("profiles").and_then(Value::as_object_mut)
                    {
                        profiles.remove(&name);
                    }
                    if root.get("active_profile").and_then(Value::as_str) == Some(name.as_str()) {
                        root.remove("active_profile");
                    }
                    Ok(())
                })?;
                if self.settings.profile.as_deref() == Some(name.as_str()) {
                    // Its values stay in effect for this run; the next start uses the root.
                    self.settings.profile = None;
                    self.settings.cli.profile = None;
                }
                print_text(&crate::trf!("commands.model_profile_deleted"), false)?;
                Ok(())
            }
            _ => Err(Error::Session(
                crate::tr!("commands.model_profile_usage").into(),
            )),
        }
    }

    async fn config_key(&mut self, key: &str, value: Option<&str>) -> Result<()> {
        let show = |text: String| print_text(&format!("{text}\n"), false);
        match (key, value) {
            ("model", None) => show(self.settings.model.clone())?,
            ("model", Some(model)) => self.set_model(model).await?,
            ("provider", None) => show(self.settings.provider.clone())?,
            ("provider", Some(value)) => {
                let mut parts = value.split_whitespace();
                let name = parts.next().unwrap_or_default();
                self.set_provider(name, parts.next()).await?
            }
            ("api_key", value) => {
                let key = match value {
                    Some(key) => key.trim().to_owned(),
                    None if self.input.is_some() => {
                        ask_key(crate::tr!("commands.model_key_prompt")).await?
                    }
                    None => {
                        show(crate::trf!(
                            "commands.model_key_count",
                            redact(&self.settings.api_key),
                            self.settings.api_keys.len()
                        ))?;
                        return Ok(());
                    }
                };
                if key.is_empty() || key.contains("****") {
                    return Err(Error::Session(
                        crate::tr!("commands.model_masked_key").into(),
                    ));
                }
                if std::env::var_os("COVE_API_KEY").is_some() {
                    print_text(crate::tr!("commands.model_key_override"), true)?;
                }
                self.change(Reload::Seeded, None, |root, settings| {
                    let target = target(root, settings.profile.as_deref());
                    let block = provider_block(target, settings);
                    block.insert("api_key".into(), json!(key));
                    block.remove("api_keys");
                    Ok(())
                })
                .await?;
                show(format!("api_key={}", redact(&self.settings.api_key)))?;
            }
            ("base_url", None) => show(self.settings.base_url.clone())?,
            ("base_url", Some(url)) => {
                let url = url.trim().to_owned();
                self.change(Reload::Seeded, None, |root, settings| {
                    let target = target(root, settings.profile.as_deref());
                    provider_block(target, settings).insert("base_url".into(), json!(url));
                    Ok(())
                })
                .await?
            }
            ("system", None) => show(
                self.settings
                    .instructions
                    .clone()
                    .unwrap_or_else(|| crate::tr!("commands.model_none").into()),
            )?,
            ("system", Some(text)) => {
                let text = text.trim().to_owned();
                let clear = matches!(text.as_str(), "off" | "none" | "clear");
                self.change(Reload::Seeded, None, |root, settings| {
                    let target =
                        existing_target(root, settings.profile.as_deref(), "system_prompt");
                    if clear {
                        target.insert("system_prompt".into(), json!(""));
                    } else {
                        target.insert("system_prompt".into(), json!(text));
                    }
                    Ok(())
                })
                .await?
            }
            ("max_output_tokens", None) => show(self.settings.max_output_tokens.to_string())?,
            ("max_output_tokens", Some(value)) => {
                let tokens: u32 = value
                    .trim()
                    .parse()
                    .ok()
                    .filter(|tokens| (1..=1_000_000).contains(tokens))
                    .ok_or_else(|| {
                        Error::Session(crate::tr!("commands.model_tokens_range").into())
                    })?;
                self.change(Reload::Seeded, None, |root, settings| {
                    target(root, settings.profile.as_deref())
                        .insert("max_output_tokens".into(), json!(tokens));
                    Ok(())
                })
                .await?
            }
            ("effort", None) => show(crate::trf!(
                "commands.model_effort",
                self.settings.effort.as_deref().unwrap_or("default")
            ))?,
            ("effort", Some(value)) => {
                let value = value.trim().to_ascii_lowercase();
                let effort = match value.as_str() {
                    "default" | "off" | "none" => None,
                    "low" | "medium" | "high" | "xhigh" | "max" => Some(value),
                    _ => {
                        return Err(Error::Session(
                            crate::tr!("commands.model_effort_usage").into(),
                        ));
                    }
                };
                self.change(Reload::Seeded, None, |root, settings| {
                    let target = existing_target(root, settings.profile.as_deref(), "effort");
                    match &effort {
                        Some(effort) => target.insert("effort".into(), json!(effort)),
                        None => target.remove("effort"),
                    };
                    Ok(())
                })
                .await?;
                show(format!(
                    "effort={}",
                    self.settings.effort.as_deref().unwrap_or("default")
                ))?;
                if matches!(self.settings.protocol, crate::config::Protocol::Openai) {
                    print_text(crate::tr!("commands.model_effort_providers"), true)?;
                }
            }
            _ => unreachable!("dispatch only passes known keys"),
        }
        Ok(())
    }

    async fn setup(&mut self) -> Result<()> {
        if self.input.is_none() {
            return Err(Error::Session(
                crate::tr!("commands.model_interactive").into(),
            ));
        }
        let path = config_target(&self.settings);
        let current = crate::app::setup::Current {
            profile: self.settings.profile.clone(),
            saved_key: crate::app::setup::Current::saved_key_in(
                &path,
                self.settings.profile.as_deref(),
            ),
        };
        crate::app::setup::run(&path, crate::tr!("commands.model_setup"), &current)
            .await
            .map_err(|err| Error::Session(format!("{err:#}")))?;
        // The wizard wrote the session's profile (or root); load it as written.
        self.change(
            Reload::Profile,
            self.settings.profile.clone(),
            |_, _| Ok(()),
        )
        .await
    }

    fn resolve_attachment(&self, raw: &str) -> PathBuf {
        let path = PathBuf::from(raw);
        if path.is_absolute() {
            path
        } else {
            self.settings.cwd.join(path)
        }
    }

    /// `@path` tokens naming existing files plus staged /attach files, as blocks.
    /// The tokens leave the text; other `@words` stay. Staged files are consumed.
    pub(crate) fn take_attachments(&mut self, prompt: &str) -> Result<(String, Vec<Block>)> {
        let cwd = self.settings.cwd.clone();
        let (text, inline) = extract_inline(prompt, |raw| {
            let path = PathBuf::from(raw);
            let path = if path.is_absolute() {
                path
            } else {
                cwd.join(path)
            };
            path.is_file()
        });
        let mut paths: Vec<PathBuf> = std::mem::take(&mut self.models.attachments);
        paths.extend(inline.iter().map(|raw| self.resolve_attachment(raw)));
        let mut blocks = Vec::new();
        for path in &paths {
            blocks.push(crate::model::images::attachment(path)?);
        }
        if !paths.is_empty() {
            print_text(&crate::trf!("commands.model_attached", paths.len()), true)?;
        }
        Ok((text, blocks))
    }
}

async fn ask_key(prompt: &str) -> Result<String> {
    let prompt = prompt.to_owned();
    let key = tokio::task::spawn_blocking(move || crate::app::ui::prompt_line(&prompt, true))
        .await
        .map_err(|err| Error::Session(crate::trf!("commands.model_input_failed")))??;
    let key = key.trim().to_owned();
    if key.is_empty() {
        return Err(Error::Session(
            crate::tr!("commands.model_empty_key").into(),
        ));
    }
    Ok(key)
}

/// Removes the `@path` tokens `wanted` accepts (an @ starting a word, optionally
/// quoted) with one adjacent space; line breaks and other text stay as typed.
pub(crate) fn extract_inline(input: &str, wanted: impl Fn(&str) -> bool) -> (String, Vec<String>) {
    static TOKEN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let token = TOKEN.get_or_init(|| {
        regex::Regex::new(r#"(^|\s)@("[^"]+"|'[^']+'|\S+)"#).expect("valid token pattern")
    });
    let mut out = String::new();
    let mut paths = Vec::new();
    let mut last = 0;
    for captures in token.captures_iter(input) {
        let (Some(before), Some(raw)) = (captures.get(1), captures.get(2)) else {
            continue;
        };
        let path = raw.as_str().trim_matches(['"', '\'']);
        if path.is_empty() || !wanted(path) {
            continue;
        }
        let mut start = before.end();
        let mut end = raw.end();
        if matches!(before.as_str(), " " | "\t") && before.start() >= last {
            start = before.start();
        } else if input[end..].starts_with([' ', '\t']) {
            end += 1;
        }
        start = start.max(last);
        out.push_str(&input[last..start]);
        paths.push(path.to_owned());
        last = end;
    }
    if paths.is_empty() {
        return (input.to_owned(), paths);
    }
    out.push_str(&input[last..]);
    (out, paths)
}

const CONFIG_KEYS: &[&str] = &[
    "model",
    "provider",
    "api_key",
    "base_url",
    "system",
    "max_output_tokens",
    "effort",
];

pub(crate) async fn handle(
    app: &mut Application,
    line: &str,
    args: &[&str],
) -> Result<Option<bool>> {
    // Everything after `/config <key> ` verbatim (system prompts keep their spacing).
    let rest_after = |count: usize| -> Option<String> {
        let mut rest = line.trim_start();
        for _ in 0..count {
            rest = rest.trim_start();
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            rest = &rest[end..];
        }
        let rest = rest.trim();
        (!rest.is_empty()).then(|| rest.to_owned())
    };
    match args {
        ["/model"] | ["/model", "list"] => app.show_models()?,
        // A bare `/model fast` shows how to set it: turning the fast model off takes `off`.
        ["/model", "fast"] => {
            return Err(Error::Session(crate::trf!(
                "commands.model_fast_usage",
                app.settings
                    .model_fast
                    .as_deref()
                    .unwrap_or(crate::tr!("commands.model_unset"))
            )));
        }
        ["/model", "fast", value @ ..] => app.set_fast(&value.join(" ")).await?,
        ["/model", "next", value @ ..] => app.pin_next(&value.join(" "))?,
        ["/model", "provider"] => {
            return Err(Error::Session(
                crate::tr!("commands.model_provider_usage").into(),
            ));
        }
        ["/model", "provider", name] => app.set_provider(name, None).await?,
        ["/model", "provider", name, model] => app.set_provider(name, Some(model)).await?,
        ["/model", "profile", rest @ ..] => app.profile(rest).await?,
        ["/model", name] => app.set_model(name).await?,
        ["/config", "setup"] => app.setup().await?,
        ["/config", "language"] => {
            let configured = app
                .settings
                .file
                .get("language")
                .and_then(Value::as_str)
                .unwrap_or("auto");
            let active = if crate::i18n::is_zh() { "zh" } else { "en" };
            print_text(&crate::trf!("commands.model_language_current"), false)?;
        }
        ["/config", "language", value] => set_language(app, value)?,
        ["/config", "language", ..] => {
            return Err(Error::Session(
                crate::tr!("commands.model_language_usage").into(),
            ));
        }
        ["/config", key, ..] if CONFIG_KEYS.contains(key) => {
            let value = rest_after(2);
            app.config_key(key, value.as_deref()).await?
        }
        ["/status", "limits"] => {
            print_text(&app.model_router().rate_limits().report(), false)?;
        }
        _ => return Ok(None),
    }
    Ok(Some(false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_is_saved_at_the_root_without_rewriting_the_active_profile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let original = json!({"active_profile":"work","profiles":{"work":{"model":"custom"}}});
        write_json_file(&path, &original).unwrap();
        assert!(save_language(&path, "invalid").is_err());
        assert_eq!(read_root(&path).unwrap(), original);
        for language in ["en", "zh", "auto"] {
            save_language(&path, language).unwrap();
            let mut saved = read_root(&path).unwrap();
            assert_eq!(
                saved.as_object_mut().unwrap().remove("language"),
                Some(json!(language))
            );
            assert_eq!(saved, original);
        }
    }

    #[test]
    fn inline_tokens_leave_the_text_and_keep_layout() {
        let exists = |raw: &str| raw.ends_with(".png") || raw == "my file.txt";
        let (text, paths) = extract_inline("look at @a.png please", exists);
        assert_eq!(
            (text.as_str(), paths),
            ("look at please", vec!["a.png".to_owned()])
        );
        let (text, paths) = extract_inline("@a.png @b.png\n  keep\tindent", exists);
        assert_eq!(text, "\n  keep\tindent");
        assert_eq!(paths.len(), 2);
        let (text, paths) = extract_inline("mail me@x.com and @Override @\"my file.txt\"", exists);
        assert_eq!(text, "mail me@x.com and @Override");
        assert_eq!(paths, vec!["my file.txt".to_owned()]);
    }

    #[test]
    fn quoting_redaction_and_model_names() {
        assert_eq!(redact("sk-1234567890abcd"), "sk-1****abcd");
        assert_eq!(redact("short"), "****");
        assert_eq!(
            normalize_model("deepseek/deepseek-chat", "deepseek").unwrap(),
            "deepseek-chat"
        );
        assert_eq!(
            normalize_model("anthropic/claude-sonnet-4", "openrouter").unwrap(),
            "anthropic/claude-sonnet-4"
        );
        assert_eq!(normalize_model("auto", "openai").unwrap(), "gpt-4o");
        assert!(normalize_model("auto", "kimi").is_err());
        let value = redacted(
            json!({"provider":{"api_key":"sk-1234567890abcd","api_keys":["abcdefghijklmn"]}}),
        );
        assert_eq!(value["provider"]["api_key"], "sk-1****abcd");
        assert_eq!(value["provider"]["api_keys"][0], "abcd****klmn");
    }
}
