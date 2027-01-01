//! Slash commands by feature area. Each area owns one module with
//! `help_text` (one or more help lines) and `handle`, which returns `Ok(None)` when
//! the line is not one of its commands, `Ok(Some(exit))` when it handled it.
//! Areas are tried before the built-in commands in `app.rs`, in this order.

pub(crate) mod agents;
pub(crate) mod extensions;
pub(crate) mod model;
mod project;
pub(crate) mod safety;
pub(crate) mod sessions;
pub(crate) mod workflows;

use crate::{app::Application, domain::Result};

pub(crate) use project::{is_command_error, unknown_command};

pub(crate) async fn dispatch(app: &mut Application, line: &str) -> Result<Option<bool>> {
    let args: Vec<&str> = line.split_whitespace().collect();
    macro_rules! try_area {
        ($area:ident) => {
            if let Some(exit) = $area::handle(app, line, &args).await? {
                return Ok(Some(exit));
            }
        };
    }
    try_area!(model);
    try_area!(safety);
    try_area!(sessions);
    try_area!(extensions);
    try_area!(agents);
    try_area!(project);
    try_area!(workflows);
    Ok(None)
}

/// Short names other agents use, and the command each one stands for.
const SHORTCUTS: [(&str, &str); 6] = [
    ("mcp", "/config mcp"),
    ("plugins", "/config plugins"),
    ("hooks", "/config hooks"),
    ("memory", "/config memory"),
    ("usage", "/status usage"),
    ("cost", "/status cost"),
];

/// `/mcp list` as `/config mcp list`, `/cost 30d` as `/status cost 30d`.
pub(crate) fn shortcut(line: &str) -> Option<String> {
    let rest = line.trim().strip_prefix('/')?;
    let (name, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let (_, target) = SHORTCUTS.iter().find(|(short, _)| *short == name)?;
    Some(format!("{target} {}", args.trim()).trim_end().to_owned())
}

/// Help lines of each area with its `/help` group title.
pub(crate) fn help_sections() -> [(&'static str, &'static str); 7] {
    [
        (crate::tr!("commands.mod_model"), model::help_text()),
        (crate::tr!("commands.mod_safety"), safety::help_text()),
        (crate::tr!("commands.mod_sessions"), sessions::help_text()),
        (
            crate::tr!("commands.mod_extensions"),
            extensions::help_text(),
        ),
        (crate::tr!("commands.mod_agents"), agents::help_text()),
        (crate::tr!("commands.mod_project"), project::help_text()),
        (crate::tr!("commands.mod_workflows"), workflows::help_text()),
    ]
}

/// Help lines contributed by the areas, appended to the built-in `/help`.
pub(crate) fn help() -> String {
    help_sections()
        .into_iter()
        .filter(|(_, help)| !help.is_empty())
        .map(|(_, help)| format!("{help}\n"))
        .collect()
}

/// The `/help` lines of `/config` and its subcommands, shown by a bare `/config`;
/// with `subcommand`, only that one's lines (empty when `/help` has none for it).
pub(crate) fn config_usage(subcommand: Option<&str>) -> String {
    project::usage_lines()
        .into_iter()
        .filter(|line| {
            let mut words = line.split_whitespace();
            words.next() == Some("/config")
                && subcommand.is_none_or(|subcommand| words.next() == Some(subcommand))
        })
        .map(|line| format!("  {line}\n"))
        .collect()
}

/// REPL completion over the current commands, skills and plugin commands.
pub(crate) fn completer(app: &Application) -> crate::app::completion::Completer {
    // Skill directories are looked at again, so a new SKILL.md completes at once.
    if let Err(err) = app.tools.skills.refresh() {
        let _ = crate::app::ui::print_text(&crate::trf!("commands.mod_reload"), true);
    }
    let lines = project::usage_lines();
    let plugins = app
        .plugins
        .commands(&app.registry)
        .into_iter()
        .map(|(name, command)| (name, command.description))
        .collect();
    crate::app::completion::Completer::new(
        &lines,
        app.tools.skills.ui_index().unwrap_or_default(),
        plugins,
        app.settings.cwd.clone(),
    )
}
