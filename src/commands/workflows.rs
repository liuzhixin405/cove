//! Race, changes, remote supervision and browser verification.
//!
//! Three top-level commands:
//! - `/race <request>` produces two candidate solutions;
//! - `/changes` owns every reviewable patch (race candidates, the current task)
//!   and browser verification;
//! - `/remote` owns the supervision server.

use std::{
    future::Future,
    path::{Path, PathBuf},
    time::Duration,
};

use tokio_util::sync::CancellationToken;

use crate::{
    app::Application,
    app::ui::print_text,
    config::Settings,
    domain::{Error, Message, Result},
    safety::impact,
    safety::permission::Effect,
    session::SessionPersistence,
    workflows::browser_verify,
    workflows::changes::{self, Changeset, Decision, Kind},
    workflows::race,
};

pub(crate) fn help_text() -> &'static str {
    crate::tr!("commands.workflows_help")
}

/// `/changes impact` prints at most this many lines of the list (30 with its title
/// and timing).
const ASKED_LINES: usize = 28;

/// `browser_path` from the effective config.
pub(crate) fn browser_path(settings: &Settings) -> Option<PathBuf> {
    settings
        .file
        .get("browser_path")
        .and_then(serde_json::Value::as_str)
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from)
}

/// Runs `future` in the foreground: Ctrl+C or a remote cancel stops it.
async fn foreground<T>(
    app: &Application,
    cancel: CancellationToken,
    future: impl Future<Output = Result<T>>,
) -> Result<T> {
    app.remote.set_scope(&app.session.id, &app.settings.cwd);
    app.remote.task_started(&cancel);
    tokio::pin!(future);
    let result = tokio::select! {
        result = &mut future => result,
        signal = crate::app::console::interrupted() => {
            signal?;
            cancel.cancel();
            match tokio::time::timeout(Duration::from_secs(30), &mut future).await {
                Ok(result) => result,
                Err(_) => Err(Error::Limit(crate::tr!("commands.workflows_cleanup_timeout").into())),
            }
        }
    };
    app.remote.task_ended();
    result
}

fn turn_changeset(app: &Application) -> Result<Option<Changeset>> {
    if app.workspace.fingerprint()?.is_none() {
        return Ok(None);
    }
    let diff = app.workspace.diff()?;
    Ok(Some(Changeset {
        id: "turn".into(),
        kind: Kind::Turn,
        title: crate::tr!("commands.workflows_task_changes").into(),
        baseline: None,
        patch_sha256: changes::sha256_hex(diff.as_bytes()),
        patch_bytes: diff.len(),
        checks: Vec::new(),
        review: Decision::Pending,
        not_applicable: Some(crate::tr!("commands.workflows_read_only").into()),
        created: app.session.updated,
        patch_path: None,
    }))
}

fn all_changesets(app: &Application) -> Result<Vec<Changeset>> {
    let data = app.store.root();
    let mut sets = Vec::new();
    sets.extend(turn_changeset(app)?);
    sets.extend(race::changesets(data, &app.settings.cwd)?);
    Ok(sets)
}

fn find(app: &Application, id: &str) -> Result<Changeset> {
    all_changesets(app)?
        .into_iter()
        .find(|set| set.id == id)
        .ok_or_else(|| Error::Tool(crate::trf!("commands.workflows_unknown_set")))
}

fn record(app: &Application, set: &Changeset, decision: Decision) -> Result<()> {
    match set.kind {
        Kind::Turn => Err(Error::Tool(
            crate::tr!("commands.workflows_task_read_only").into(),
        )),
        Kind::Race => {
            let mut parts = set.id.split(':').skip(1);
            let (Some(run), Some(candidate)) = (parts.next(), parts.next()) else {
                return Err(Error::Tool(
                    crate::tr!("commands.workflows_invalid_id").into(),
                ));
            };
            race::record(app.store.root(), run, candidate, decision)
        }
    }
}

async fn changes_command(app: &mut Application, args: &[&str]) -> Result<()> {
    let data = app.store.root().to_path_buf();
    match args {
        [] | ["list"] => {
            let sets = all_changesets(app)?;
            if sets.is_empty() {
                print_text(crate::tr!("commands.workflows_empty"), false)?;
            }
            for set in sets {
                print_text(&format!("{}\n", set.summary()), false)?;
            }
        }
        ["show", id] => {
            let set = find(app, id)?;
            print_text(&format!("{}\n", serde_json::to_string_pretty(&set)?), false)?;
        }
        ["diff", id] => {
            let set = find(app, id)?;
            let text = if set.kind == Kind::Turn {
                app.workspace.diff()?
            } else {
                String::from_utf8_lossy(&set.load_patch()?).into_owned()
            };
            print_text(&format!("{}\n", changes::tail(&text, 256 * 1024)), false)?;
        }
        ["export", id, out] => {
            let set = find(app, id)?;
            let bytes = if set.kind == Kind::Turn {
                app.workspace.diff()?.into_bytes()
            } else {
                set.load_patch()?
            };
            let target =
                changes::new_outside_file(Path::new(out.trim_matches('"')), &app.settings.cwd)?;
            changes::write_new(&target, &bytes)?;
            print_text(
                &crate::trf!(
                    "commands.workflows_exported",
                    bytes.len(),
                    crate::paths::display(&target)
                ),
                false,
            )?;
        }
        ["apply", id] | ["apply", id, "confirm"] => {
            let confirm = args.len() == 3;
            let set = find(app, id)?;
            if set.kind == Kind::Turn {
                return Err(Error::Tool(
                    crate::tr!("commands.workflows_in_workspace").into(),
                ));
            }
            if !app.session.pending.is_empty() {
                return Err(Error::Session(
                    crate::tr!("commands.workflows_pending_apply").into(),
                ));
            }
            let cancel = CancellationToken::new();
            if !confirm {
                let patch = set.preflight(&app.settings.cwd, &cancel).await?;
                print_text(
                    &crate::trf!(
                        "commands.workflows_preflight",
                        set.id,
                        patch.len(),
                        crate::paths::plain(&app.settings.cwd).to_string_lossy()
                    ),
                    false,
                )?;
                return Ok(());
            }
            app.authorizer
                .authorize(Effect::Write(app.settings.cwd.clone()), cancel.clone())
                .await?;
            let _lock =
                changes::project_lock(&data, &app.settings.cwd, Duration::from_secs(10)).await?;
            let patch = set.preflight(&app.settings.cwd, &cancel).await?;
            let baseline = set
                .baseline
                .clone()
                .ok_or_else(|| Error::Tool(crate::tr!("commands.workflows_no_baseline").into()))?;
            baseline.apply(&patch, &set.patch_sha256, &cancel).await?;
            record(app, &set, Decision::Applied)?;
            app.session.messages.push(Message::notice(format!(
                "Operator applied changeset {} ({} bytes) to the workspace outside the file tools; earlier file and verification evidence may be stale.",
                set.id,
                patch.len()
            )));
            app.store.save(&app.session)?;
            print_text(&crate::trf!("commands.workflows_applied", set.id), false)?;
        }
        ["review", id, decision] => {
            let set = find(app, id)?;
            record(app, &set, Decision::parse(decision)?)?;
            print_text(&crate::trf!("commands.workflows_decision"), false)?;
        }
        ["impact"] | ["impact", _] => {
            let target = args.get(1).copied().unwrap_or("turn");
            let cancel = CancellationToken::new();
            let root = app.workspace.root().to_path_buf();
            let (changes, shell, what) = if target == "turn" {
                (
                    crate::safety::gates::impact::task_changes(&app.workspace),
                    app.workspace.shell_effects(),
                    crate::tr!("commands.workflows_task_changes").to_owned(),
                )
            } else {
                let changes = foreground(
                    app,
                    cancel.clone(),
                    impact::git_changes(&root, target, &cancel),
                )
                .await?;
                (changes, false, crate::trf!("commands.workflows_callers"))
            };
            if changes.is_empty() {
                print_text(&crate::trf!("commands.workflows_no_files"), false)?;
                return Ok(());
            }
            let started = std::time::Instant::now();
            let mut found = foreground(
                app,
                cancel.clone(),
                impact::run(
                    root,
                    changes,
                    impact::Limits::ASKED,
                    impact::ASKED_BUDGET,
                    &cancel,
                ),
            )
            .await?;
            found.skipped.shell = shell;
            let text = if found.symbols.is_empty() {
                crate::tr!("commands.workflows_no_symbols").to_owned()
            } else {
                found.render(ASKED_LINES)
            };
            print_text(
                &crate::trf!(
                    "commands.workflows_elapsed",
                    started.elapsed().as_secs_f64()
                ),
                false,
            )?;
        }
        ["verify-browser", "results"] => {
            let reports = browser_verify::list(&data, &app.settings.cwd);
            if reports.is_empty() {
                print_text(crate::tr!("commands.workflows_no_browser_reports"), false)?;
            }
            for report in reports {
                print_text(&browser_verify::render(&report), false)?;
            }
        }
        ["verify-browser", rest @ ..] if !rest.is_empty() => {
            let allow_local = rest.contains(&"--allow-local");
            let path: Vec<&str> = rest
                .iter()
                .copied()
                .filter(|arg| *arg != "--allow-local")
                .collect();
            let [path] = path.as_slice() else {
                return Err(Error::Tool(
                    crate::tr!("commands.workflows_verify_usage").into(),
                ));
            };
            let cancel = CancellationToken::new();
            if allow_local {
                app.authorizer
                    .authorize(
                        Effect::Network("browser_local verification with loopback access".into()),
                        cancel.clone(),
                    )
                    .await?;
            }
            let cwd = app.settings.cwd.clone();
            let browser = browser_path(&app.settings);
            let report = foreground(
                app,
                cancel.clone(),
                browser_verify::run(
                    &data,
                    &cwd,
                    Path::new(path.trim_matches('"')),
                    allow_local,
                    browser.as_deref(),
                    &cancel,
                ),
            )
            .await?;
            print_text(&browser_verify::render(&report), false)?;
            print_text(
                &crate::trf!(
                    "commands.workflows_report",
                    crate::paths::display(
                        &browser_verify::directory(&data)
                            .join(&report.id)
                            .join("report.json")
                    )
                ),
                false,
            )?;
        }
        _ => {
            return Err(Error::Tool(crate::trf!(
                "commands.workflows_changes_usage",
                help_text()
                    .lines()
                    .find(|line| line.starts_with("/changes "))
                    .unwrap_or("")
            )));
        }
    }
    Ok(())
}

/// `/race <request>`: two solutions in their own worktrees, verified alike.
async fn race_command(app: &mut Application, line: &str) -> Result<()> {
    let request = line
        .trim()
        .strip_prefix("/race")
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    let data = app.store.root().to_path_buf();
    let cwd = app.settings.cwd.clone();
    if request.is_empty() {
        return match race::latest(&data, &cwd)? {
            Some(report) => print_text(&race::render(&report), false).map_err(Into::into),
            None => print_text(crate::tr!("commands.workflows_no_race"), false).map_err(Into::into),
        };
    }
    if !app.session.pending.is_empty() {
        return Err(Error::Session(
            crate::tr!("commands.workflows_pending").into(),
        ));
    }
    let lanes = race::lanes(
        &request,
        &app.settings.model,
        app.settings.model_fast.as_deref(),
    );
    let verify = race::verification(&cwd, &app.settings.verify_commands);
    print_text(
        &crate::trf!(
            "commands.workflows_racing",
            lanes[0].label,
            lanes[0].model,
            lanes[1].label,
            lanes[1].model,
            if verify.is_empty() {
                crate::tr!("commands.workflows_unverified").to_owned()
            } else {
                crate::trf!(
                    "commands.workflows_verify",
                    verify
                        .iter()
                        .map(|argv| argv.join(" "))
                        .collect::<Vec<_>>()
                        .join(crate::tr!("commands.workflows_separator"))
                )
            }
        ),
        true,
    )?;
    let hub = app.agents.clone();
    let access = race::Access {
        mode: app.permissions.mode(),
        input: app.input.clone(),
    };
    let cancel = CancellationToken::new();
    let result = foreground(
        app,
        cancel.clone(),
        race::run(
            &hub,
            &data,
            &cwd,
            &request,
            &lanes,
            verify,
            race::TIMEOUT,
            &access,
            &cancel,
        ),
    )
    .await;
    // The lanes' spend reaches the session whether or not the race finished.
    crate::commands::agents::absorb(app)?;
    let report = result?;
    app.session.messages.push(Message::notice(format!(
        "Operator ran a race ({}) for: {}. Nothing was applied to the workspace.",
        report.id,
        crate::text::short(&request, 200)
    )));
    app.store.save(&app.session)?;
    print_text(&race::render(&report), false)?;
    Ok(())
}

async fn remote_command(app: &mut Application, args: &[&str]) -> Result<()> {
    match args {
        ["start", rest @ ..] => {
            if app.remote_server.is_some() {
                return Err(Error::Tool(
                    crate::tr!("commands.workflows_already_running").into(),
                ));
            }
            let options = crate::workflows::remote::Options::parse(rest)?;
            app.remote.set_scope(&app.session.id, &app.settings.cwd);
            let server = crate::workflows::remote::Server::start(
                options,
                app.store.root().join("remote").join("token"),
                app.remote.clone(),
            )
            .await?;
            print_text(
                &crate::trf!(
                    "commands.workflows_remote_status",
                    server.url,
                    crate::paths::plain(&server.token_file).to_string_lossy()
                ),
                false,
            )?;
            app.remote_server = Some(server);
        }
        ["status"] => {
            let mut status = app.remote.snapshot();
            status["listening"] =
                serde_json::json!(app.remote_server.as_ref().map(|s| s.url.clone()));
            print_text(
                &format!("{}\n", serde_json::to_string_pretty(&status)?),
                false,
            )?;
        }
        ["stop"] => match app.remote_server.take() {
            Some(server) => {
                server.stop().await;
                print_text(crate::tr!("commands.workflows_stopped"), false)?;
            }
            None => print_text(crate::tr!("commands.workflows_not_running"), false)?,
        },
        _ => {
            return Err(Error::Tool(
                crate::tr!("commands.workflows_remote_usage").into(),
            ));
        }
    }
    Ok(())
}

async fn browser_command(app: &mut Application, args: &[&str]) -> Result<()> {
    use crate::tools::browser::interactive::OpenOptions;
    match args {
        [] | ["status"] => {
            let status = app.browser.status().await;
            let state = if status.running {
                crate::tr!("commands.workflows_running")
            } else {
                crate::tr!("commands.workflows_not_started")
            };
            let window = if status.headed {
                crate::tr!("commands.workflows_visible")
            } else {
                crate::tr!("commands.workflows_headless")
            };
            let reach = if status.allow_local {
                crate::tr!("commands.workflows_loopback")
            } else {
                crate::tr!("commands.workflows_public")
            };
            let mut out = crate::trf!(
                "commands.workflows_browser_status",
                crate::paths::display(&status.profile_dir),
                status.profile_mode
            );
            if status.tabs.is_empty() {
                out.push_str(crate::tr!("commands.workflows_no_tabs"));
            } else {
                out.push_str(&crate::trf!("commands.workflows_tabs", status.tabs.len()));
                for tab in &status.tabs {
                    let mark = if tab.active { "*" } else { " " };
                    let title = crate::text::visible_row(&tab.title);
                    let url = crate::text::visible_row(&tab.url);
                    out.push_str(&format!("  {mark} {}  {title}  ({url})\n", tab.id));
                }
            }
            print_text(&out, false)?;
        }
        ["open", rest @ ..] if !rest.is_empty() => {
            let mut allow_local = false;
            let mut url: Option<&str> = None;
            for &part in rest {
                if part == "--allow-local" {
                    allow_local = true;
                } else if url.is_none() && !part.starts_with('-') {
                    url = Some(part);
                } else {
                    return Err(Error::Tool(
                        crate::tr!("commands.workflows_open_usage").into(),
                    ));
                }
            }
            let Some(url) = url else {
                return Err(Error::Tool(
                    crate::tr!("commands.workflows_open_usage").into(),
                ));
            };
            let url = crate::tools::browser::interactive::check_open_url(url, allow_local).await?;
            let url = url.as_str();
            let cancel = CancellationToken::new();
            let effect_label = if allow_local {
                format!("browser_local {url}")
            } else {
                format!("browser {url}")
            };
            app.authorizer
                .authorize(Effect::Network(effect_label), cancel.clone())
                .await?;
            let new_tab = app.browser.has_live_session().await;
            let _ = foreground(
                app,
                cancel.clone(),
                app.browser.open(
                    OpenOptions {
                        url: url.to_owned(),
                        allow_local,
                        new_tab,
                        headless: Some(false),
                        ..Default::default()
                    },
                    &cancel,
                ),
            )
            .await?;
            let status = app.browser.status().await;
            print_text(
                &crate::trf!(
                    "commands.workflows_opened",
                    crate::text::visible_row(url),
                    status.tabs.len()
                ),
                false,
            )?;
        }
        ["close"] => {
            let note = app.browser.shutdown().await;
            print_text(crate::tr!("commands.workflows_closed"), false)?;
            if let Some(err) = note {
                print_text(
                    &crate::trf!(
                        "commands.workflows_close_failed",
                        crate::text::visible_row(&err)
                    ),
                    true,
                )?;
            }
        }
        ["clear-profile"] => {
            let msg = app.browser.clear_profile().await?;
            print_text(&format!("{msg}\n"), false)?;
        }
        _ => {
            return Err(Error::Tool(
                crate::tr!("commands.workflows_browser_usage").into(),
            ));
        }
    }
    Ok(())
}

pub(crate) async fn handle(
    app: &mut Application,
    line: &str,
    args: &[&str],
) -> Result<Option<bool>> {
    match args.first().copied() {
        Some("/changes") => changes_command(app, &args[1..]).await?,
        Some("/race") => race_command(app, line).await?,
        Some("/remote") => remote_command(app, &args[1..]).await?,
        Some("/browser") => browser_command(app, &args[1..]).await?,
        _ => return Ok(None),
    }
    Ok(Some(false))
}
