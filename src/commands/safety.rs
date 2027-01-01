//! Permission modes, plan/review workflow and acceptance (`/mode`, `/status acceptance`).

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{
    app::Application,
    app::ui::print_text,
    domain::{Error, Result},
    safety::gates::{acceptance, plan::WorkflowMode},
    safety::permission::{Effect, Mode},
};

pub(crate) fn help_text() -> &'static str {
    crate::tr!("commands.safety_help")
}

pub(crate) async fn handle(
    app: &mut Application,
    _line: &str,
    args: &[&str],
) -> Result<Option<bool>> {
    match args {
        ["/mode"] => print_text(&status(app), false)?,
        ["/mode", value, rest @ ..] => {
            let save = match rest {
                [] => false,
                ["save"] => true,
                _ => {
                    return Err(Error::Session(crate::tr!("commands.safety_usage").into()));
                }
            };
            let (key, stored) = if let Some(mode) = Mode::parse(value) {
                app.permissions.set_mode(mode);
                let warning = if mode == Mode::Bypass {
                    crate::tr!("commands.safety_bypass_warning")
                } else {
                    ""
                };
                print_text(
                    &crate::trf!("commands.safety_permission", mode.name()),
                    false,
                )?;
                ("permission_mode", mode.name())
            } else if let Some(workflow) = WorkflowMode::parse(value) {
                if workflow != WorkflowMode::Direct && !app.permissions.interactive() {
                    return Err(Error::Session(
                        crate::tr!("commands.safety_interactive").into(),
                    ));
                }
                app.workflow.set_mode(workflow);
                print_text(
                    &crate::trf!(
                        "commands.safety_workflow",
                        workflow.name(),
                        match workflow {
                            WorkflowMode::Review => crate::tr!("commands.safety_review"),
                            WorkflowMode::Once => crate::tr!("commands.safety_once"),
                            WorkflowMode::Direct => "",
                        }
                    ),
                    false,
                )?;
                ("workflow", workflow.name())
            } else {
                return Err(Error::Session(crate::tr!("commands.safety_invalid").into()));
            };
            if save {
                let path = save_config(app, key, stored).await?;
                print_text(
                    &crate::trf!("commands.safety_saved", crate::paths::display(&path)),
                    false,
                )?;
            }
        }
        ["/status", "acceptance"] => {
            let text = match acceptance::load(&app.settings.data_dir, &app.session.id) {
                Some(report) => acceptance::summary(&report),
                None => crate::tr!("commands.safety_no_report").into(),
            };
            print_text(&text, false)?;
        }
        _ => return Ok(None),
    }
    Ok(Some(false))
}

fn status(app: &Application) -> String {
    let permissions = &app.permissions;
    let origin = match permissions.plan_origin() {
        Some(origin) if permissions.mode() == Mode::Plan => {
            crate::trf!(
                "commands.safety_origin",
                format!("{origin:?}").to_lowercase()
            )
        }
        _ => String::new(),
    };
    let rules = permissions.rules();
    let mut text = crate::trf!(
        "commands.safety_status",
        permissions.mode().name(),
        app.workflow.mode().name(),
        rules.len(),
        permissions
            .policy_path()
            .map_or("-".into(), crate::paths::display)
    );
    for rule in rules.iter().take(20) {
        let target = [&rule.command_prefix, &rule.command_group]
            .into_iter()
            .find(|s| !s.is_empty())
            .cloned()
            .unwrap_or_default();
        text.push_str(&format!(
            "  {:?} {} {}{}\n",
            rule.action(),
            if rule.tool_pattern.is_empty() {
                "shell"
            } else {
                &rule.tool_pattern
            },
            target,
            if rule.scope.is_empty() {
                String::new()
            } else {
                crate::trf!("commands.safety_scope", rule.scope)
            }
        ));
    }
    if let Some(plan) = app.workflow.last_plan() {
        text.push_str(&crate::trf!(
            "commands.safety_last_plan",
            plan.summary.lines().next().unwrap_or_default(),
            plan.decision
        ));
    }
    text.push_str(crate::tr!("commands.safety_details"));
    text
}

/// Writes `key` into the config file the session loaded (or `<data_dir>/config.json`).
/// Writes `mode` to the configuration as `permission_mode`, without switching to it:
/// for `/mode <mode> save` typed during a task, which switched at once (the user may
/// have switched again since).
pub(crate) async fn save_permission_mode(app: &Application, mode: Mode) -> Result<()> {
    let path = save_config(app, "permission_mode", mode.name()).await?;
    print_text(
        &crate::trf!(
            "commands.safety_saved_permission",
            mode.name(),
            crate::paths::display(&path)
        ),
        false,
    )?;
    Ok(())
}

async fn save_config(app: &Application, key: &str, value: &str) -> Result<std::path::PathBuf> {
    let path = app
        .settings
        .config_path
        .clone()
        .unwrap_or_else(|| app.settings.data_dir.join("config.json"));
    app.authorizer
        .authorize(Effect::Write(path.clone()), CancellationToken::new())
        .await?;
    let _config = crate::persist::lock_for(&path)?;
    let mut config: Value = if path.is_file() {
        let data = std::fs::read(&path)?;
        serde_json::from_slice(data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&data))?
    } else {
        Value::Object(Default::default())
    };
    let object = config
        .as_object_mut()
        .ok_or_else(|| Error::Session(crate::tr!("commands.safety_invalid_config").into()))?;
    // A profile that sets the key would override the root value.
    let target = match &app.settings.profile {
        Some(profile)
            if object
                .get("profiles")
                .and_then(|p| p.get(profile))
                .and_then(|p| p.get(key))
                .is_some() =>
        {
            object
                .get_mut("profiles")
                .and_then(|p| p.get_mut(profile))
                .and_then(Value::as_object_mut)
        }
        _ => Some(object),
    };
    if let Some(target) = target {
        if key == "permission_mode" {
            target.remove("mode");
        }
        target.insert(key.into(), Value::String(value.into()));
    }
    crate::persist::write_atomic(&path, &serde_json::to_vec_pretty(&config)?, true)?;
    Ok(path)
}
