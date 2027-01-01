//! Project commands: /init, /diff git, /commit, /cd, /restart, /expand, /clear,
//! /doctor, and the grouped /help with suggestions for unknown commands.

use std::{
    io::{IsTerminal, Write},
    path::Path,
    time::Duration,
};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    app::Application,
    app::onboarding,
    app::ui::print_text,
    domain::{Error, Result},
    safety::permission::Effect,
    session::{SessionPersistence, State},
    workflows::gitops::{self, Git, Scope},
};

pub(crate) fn help_text() -> &'static str {
    crate::tr!("commands.project_help")
}

/// Model call bound for drafting the instruction file.
const INIT_TIMEOUT: Duration = Duration::from_secs(180);

/// Built-in commands of `app.rs`, with their `/help` group.
fn builtin() -> [(&'static str, &'static str); 12] {
    [
        (
            crate::tr!("commands.mod_general"),
            crate::tr!("commands.project_builtin_help"),
        ),
        (
            crate::tr!("commands.mod_general"),
            crate::tr!("commands.project_builtin_exit"),
        ),
        (
            crate::tr!("commands.mod_sessions"),
            crate::tr!("commands.project_builtin_status"),
        ),
        (
            crate::tr!("commands.mod_sessions"),
            crate::tr!("commands.project_builtin_new"),
        ),
        (
            crate::tr!("commands.mod_sessions"),
            crate::tr!("commands.project_builtin_resume"),
        ),
        (
            crate::tr!("commands.mod_sessions"),
            crate::tr!("commands.project_builtin_continue"),
        ),
        (
            crate::tr!("commands.mod_sessions"),
            crate::tr!("commands.project_builtin_rename"),
        ),
        (
            crate::tr!("commands.mod_sessions"),
            crate::tr!("commands.project_builtin_compact"),
        ),
        (
            crate::tr!("commands.mod_changes"),
            crate::tr!("commands.project_builtin_diff"),
        ),
        (
            crate::tr!("commands.mod_changes"),
            crate::tr!("commands.project_builtin_undo"),
        ),
        (
            crate::tr!("commands.mod_changes"),
            crate::tr!("commands.project_builtin_resolve"),
        ),
        (
            crate::tr!("commands.mod_extensions"),
            crate::tr!("commands.project_builtin_config"),
        ),
    ]
}

/// Every `/help` line, for input completion.
pub(super) fn usage_lines() -> Vec<&'static str> {
    help_lines().into_iter().map(|(_, _, line)| line).collect()
}

/// All help lines as (group, command name, line).
fn help_lines() -> Vec<(&'static str, String, &'static str)> {
    let name = |line: &str| {
        line.split_whitespace()
            .next()
            .unwrap_or_default()
            .to_owned()
    };
    let mut lines: Vec<_> = builtin()
        .into_iter()
        .map(|(group, line)| (group, name(line), line))
        .collect();
    for (group, help) in crate::commands::help_sections() {
        for line in help.lines().filter(|line| line.starts_with('/')) {
            lines.push((group, name(line), line));
        }
    }
    lines
}

fn help(topic: Option<&str>) -> String {
    let lines = help_lines();
    if let Some(topic) = topic {
        let topic = format!("/{}", topic.trim_start_matches('/'));
        let matching: Vec<_> = lines.iter().filter(|line| line.1 == topic).collect();
        if matching.is_empty() {
            return format!("{}\n", unknown_command(&topic, ""));
        }
        return matching
            .iter()
            .map(|(_, _, line)| format!("{line}\n"))
            .collect();
    }
    let mut groups: Vec<&str> = Vec::new();
    for (group, _, _) in &lines {
        if !groups.contains(group) {
            groups.push(group);
        }
    }
    let mut out = String::new();
    let mut aliases: Vec<&str> = Vec::new();
    for group in groups {
        out.push_str(&format!("{group}\n"));
        for (_, name, line) in lines.iter().filter(|line| line.0 == group) {
            if super::SHORTCUTS
                .iter()
                .any(|(short, _)| name.strip_prefix('/') == Some(*short))
            {
                aliases.push(name);
                continue;
            }
            out.push_str(&format!("  {line}\n"));
        }
    }
    if !aliases.is_empty() {
        out.push_str(&crate::trf!("commands.project_aliases", aliases.join(" ")));
    }
    out.push_str(crate::tr!("commands.project_footer"));
    out
}

pub(crate) fn is_command_error(text: &str) -> bool {
    text.starts_with(crate::tr!("commands.project_unknown_prefix"))
        || text.starts_with(crate::tr!("commands.project_invalid_prefix"))
}

fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut previous = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let current = row[j + 1];
            row[j + 1] = (previous + usize::from(ca != *cb))
                .min(row[j] + 1)
                .min(current + 1);
            previous = current;
        }
    }
    row[b.len()]
}

/// The error for a line no command handled: usage when the command exists,
/// otherwise the closest command names.
pub(crate) fn unknown_command(line: &str, fallback: &str) -> Error {
    let name = line.split_whitespace().next().unwrap_or(line).to_owned();
    let lines = help_lines();
    let usage: Vec<&str> = lines
        .iter()
        .filter(|entry| entry.1 == name)
        .map(|entry| entry.2)
        .collect();
    if !usage.is_empty() {
        let prefix = crate::tr!("commands.project_invalid_prefix");
        return Error::Session(crate::trf!(
            "commands.project_invalid_arguments",
            usage.join("\n  ")
        ));
    }
    let mut names: Vec<(usize, &str)> = lines
        .iter()
        .map(|entry| entry.1.as_str())
        .filter(|candidate| candidate.len() > 1)
        .map(|candidate| {
            let prefix = candidate.starts_with(&name) || name.starts_with(candidate);
            (
                if prefix {
                    0
                } else {
                    distance(&name, candidate)
                },
                candidate,
            )
        })
        .filter(|(score, _)| *score <= 2)
        .collect();
    names.sort();
    names.dedup_by(|a, b| a.1 == b.1);
    let suggestion = match names
        .iter()
        .take(3)
        .map(|entry| entry.1)
        .collect::<Vec<_>>()
    {
        list if list.is_empty() => fallback.to_owned(),
        list => crate::trf!(
            "commands.project_suggestion",
            list.join(crate::tr!("commands.project_separator"))
        ),
    };
    let prefix = crate::tr!("commands.project_unknown_prefix");
    Error::Session(crate::trf!("commands.project_unknown"))
}

pub(crate) async fn handle(
    app: &mut Application,
    line: &str,
    args: &[&str],
) -> Result<Option<bool>> {
    match args {
        ["/help"] => print_text(&help(None), false)?,
        ["/help", topic] => print_text(&help(Some(topic)), false)?,
        ["/init"] => init(app).await?,
        ["/init", "apply"] => init_apply(app).await?,
        ["/init", "discard"] => {
            let path = onboarding::draft_path(app.store.root(), &app.settings.cwd);
            match std::fs::remove_file(&path) {
                Ok(()) => print_text(crate::tr!("commands.project_discarded"), false)?,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    print_text(crate::tr!("commands.project_no_draft"), false)?
                }
                Err(err) => return Err(err.into()),
            }
        }
        ["/diff", "git"] => print_text(&gitops::diff(&app.settings.cwd, false).await?, false)?,
        ["/diff", "git", "--stat"] => {
            print_text(&gitops::diff(&app.settings.cwd, true).await?, false)?
        }
        ["/commit", rest @ ..] => commit(app, rest).await?,
        ["/rules", rest @ ..] => rules(app, line, rest).await?,
        ["/cd"] => print_text(
            &format!("{}\n", crate::paths::display(&app.settings.cwd)),
            false,
        )?,
        ["/cd", ..] => {
            let path = line.trim_start()["/cd".len()..].trim().trim_matches('"');
            return change_directory(app, path).map(Some);
        }
        ["/restart"] => return restart(app).map(Some),
        ["/expand", rest @ ..] => {
            let (id, all) = crate::app::blocks::parse(rest).ok_or_else(|| {
                Error::Session(crate::tr!("commands.project_expand_usage").into())
            })?;
            print_text(&crate::app::blocks::BLOCKS.expand(id, all), false)?;
        }
        ["/clear"] => clear()?,
        ["/doctor", rest @ ..] => doctor(app, rest).await?,
        _ => return Ok(None),
    }
    Ok(Some(false))
}

fn clear() -> Result<()> {
    use crossterm::{
        cursor::MoveTo,
        execute,
        terminal::{Clear, ClearType},
    };
    if let Some(console) = crate::app::console::active() {
        console.clear_screen();
        return Ok(());
    }
    let mut stdout = std::io::stdout();
    if !stdout.is_terminal() {
        return Err(Error::Session(
            crate::tr!("commands.project_clear_terminal").into(),
        ));
    }
    execute!(
        stdout,
        Clear(ClearType::All),
        Clear(ClearType::Purge),
        MoveTo(0, 0)
    )?;
    Ok(())
}

fn unfinished(app: &Application) -> bool {
    !app.session.pending.is_empty()
        || matches!(app.session.state, State::Running | State::Interrupted(_))
}

async fn init(app: &mut Application) -> Result<()> {
    let root = app.settings.cwd.clone();
    let target = onboarding::target(&root);
    if let Some(existing) = &target.existing {
        print_text(
            &crate::trf!("commands.project_exists", crate::paths::display(existing)),
            false,
        )?;
        return Ok(());
    }
    let digest = {
        let root = root.clone();
        tokio::task::spawn_blocking(move || onboarding::digest(&root))
            .await
            .map_err(|err| Error::Tool(crate::trf!("commands.project_digest_failed")))?
    };
    print_text(&crate::trf!("commands.project_drafting", target.name), true)?;
    let (draft, source) = match draft_with_model(app, target.name, &digest).await {
        Ok(draft) => (draft, crate::tr!("commands.project_model_draft").to_owned()),
        Err(reason) => (
            onboarding::template(&root, target.name),
            crate::trf!("commands.project_template"),
        ),
    };
    let path = onboarding::draft_path(app.store.root(), &root);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::session::workspace::replace_file(
        &path,
        std::fs::read_to_string(&path).ok().as_deref(),
        Some(&draft),
    )?;
    let diff = similar::TextDiff::from_lines("", draft.as_str())
        .unified_diff()
        .header("/dev/null", target.name)
        .to_string();
    print_text(
        &crate::trf!(
            "commands.project_preview",
            target.name,
            crate::paths::display(&path)
        ),
        false,
    )?;
    Ok(())
}

/// One tool-free model call, metered like any other.
async fn draft_with_model(
    app: &mut Application,
    target: &str,
    digest: &str,
) -> std::result::Result<String, String> {
    let request = crate::model::oneshot::text_request(
        onboarding::INIT_SYSTEM,
        onboarding::prompt(target, digest),
        app.settings.max_output_tokens.min(4096),
    );
    let cancel = CancellationToken::new();
    let provider = app.background_provider();
    app.session.accounting.model_calls += 1;
    app.store
        .save(&app.session)
        .map_err(|err| err.to_string())?;
    let call = crate::model::oneshot::call(&*provider, request, INIT_TIMEOUT, cancel.clone());
    let result = tokio::select! {
        result = call => result.map_err(|err| err.to_string()),
        _ = crate::app::console::interrupted() => { cancel.cancel(); Err(crate::tr!("commands.project_cancelled").into()) }
    };
    if let Ok(response) = &result {
        // Billed like a task: the model that answered, at its prices, cache-aware.
        let model = response.model.clone().unwrap_or_default();
        let prices = crate::model::routing::ModelPolicy::prices(&*app.models.router, &model);
        let cost = crate::model::models::charge(response, prices).or(Some(0.0));
        app.session.accounting.add_response(response, cost);
    }
    app.store
        .save(&app.session)
        .map_err(|err| err.to_string())?;
    let response = result?;
    let text = crate::model::oneshot::require_text(&response).map_err(|why| why.to_string())?;
    onboarding::clean(&text).ok_or_else(|| crate::tr!("commands.project_empty_response").into())
}

async fn init_apply(app: &mut Application) -> Result<()> {
    let root = app.settings.cwd.clone();
    let draft_path = onboarding::draft_path(app.store.root(), &root);
    let draft = match std::fs::read_to_string(&draft_path) {
        Ok(draft) => draft,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            print_text(crate::tr!("commands.project_init_first"), false)?;
            return Ok(());
        }
        Err(err) => return Err(err.into()),
    };
    let target = onboarding::target(&root);
    if let Some(existing) = target.existing {
        return Err(Error::Workspace(crate::trf!(
            "commands.project_file_appeared",
            crate::paths::display(&existing),
            crate::paths::display(&draft_path)
        )));
    }
    if unfinished(app) {
        return Err(Error::Session(
            crate::tr!("commands.project_unfinished").into(),
        ));
    }
    let path = root.join(target.name);
    app.authorizer
        .authorize(Effect::Write(path.clone()), CancellationToken::new())
        .await?;
    // A restore point first, and through a checkpoint like a task's file edits, so
    // /diff and /undo cover it.
    if let Some(snapshots) = &app.sessions.snapshots {
        snapshots.snapshot("/init apply").await?;
    }
    let checkpoint = app.workspace.begin()?;
    app.session.checkpoints.push(checkpoint.clone());
    app.session.current_checkpoint = Some(checkpoint);
    app.store.save(&app.session)?;
    app.workspace.replace(&path, None, &draft)?;
    std::fs::remove_file(&draft_path)?;
    print_text(
        &crate::trf!("commands.project_applied", crate::paths::display(&path)),
        false,
    )?;
    Ok(())
}

async fn commit(app: &mut Application, args: &[&str]) -> Result<()> {
    let options = gitops::parse_commit(args).map_err(Error::Session)?;
    let cwd = app.settings.cwd.clone();
    let mut git = Git::open(&cwd).await?;
    if git.run(&["status", "--porcelain"]).await?.trim().is_empty() {
        print_text(crate::tr!("commands.project_nothing_to_commit"), false)?;
        return Ok(());
    }
    let _index = match &options.scope {
        Scope::Staged => None,
        Scope::All => Some(git.select(None).await?),
        Scope::Only(paths) => {
            let paths = git.repo_paths(&cwd, paths)?;
            Some(git.select(Some(&paths)).await?)
        }
    };
    let stat = git.run(&["diff", "--cached", "--stat"]).await?;
    if stat.trim().is_empty() {
        return Err(Error::Session(
            crate::tr!("commands.project_not_staged").into(),
        ));
    }
    let files = git.staged_files().await?;
    if options.preview {
        print_text(&crate::trf!("commands.project_commit_preview"), false)?;
        return Ok(());
    }
    print_text(&crate::trf!("commands.project_committing"), false)?;
    git.run(&["diff", "--cached", "--check"]).await?;
    app.authorizer
        .authorize(
            Effect::Shell(format!(
                "git commit -m {:?} ({} files, no push) in {}",
                options.message,
                files.len(),
                crate::paths::display(&git.root)
            )),
            CancellationToken::new(),
        )
        .await?;
    let tree = git.run(&["write-tree"]).await?;
    let commands = app.settings.verify_commands.clone();
    if !commands.is_empty() {
        // Verification runs on the working tree; it must equal what is committed.
        let differs = git.unstaged_among(&files).await?;
        if !differs.is_empty() {
            return Err(Error::Session(crate::trf!(
                "commands.project_selection_differs"
            )));
        }
        verify(app, &commands).await?;
        let differs = git.unstaged_among(&files).await?;
        if !differs.is_empty() {
            return Err(Error::Session(crate::trf!(
                "commands.project_files_changed"
            )));
        }
    }
    if options.review
        && let Some(review) = app.commit_review.clone()
    {
        review_staged(app, &git, &review).await?;
    }
    if git.run(&["write-tree"]).await? != tree {
        return Err(Error::Session(
            crate::tr!("commands.project_index_changed").into(),
        ));
    }
    let output = git
        .run(&["commit", "-q", "-m", &options.message])
        .await
        .map_err(|err| Error::Tool(crate::trf!("commands.project_commit_failed")))?;
    if git.uses_temporary_index() {
        git.sync_index()
            .await
            .map_err(|err| Error::Tool(crate::trf!("commands.project_sync_failed")))?;
    }
    let head = git.run(&["log", "-1", "--format=%h %s"]).await?;
    print_text(
        &crate::trf!("commands.project_committed", head.trim()),
        false,
    )?;
    Ok(())
}

/// `/rules`: the user's preferences and the project's rules: list, add, remove, promote
/// a rule to a preference, answer waiting proposals, or keep the rules file out of commits.
async fn rules(app: &mut Application, line: &str, args: &[&str]) -> Result<()> {
    let preferences = app.sessions.preferences.clone();
    let project = app.sessions.rules.clone();
    let need_project = || {
        project
            .clone()
            .ok_or_else(|| Error::Session(crate::tr!("commands.project_not_project").into()))
    };
    // The text after `/rules add`.
    let added = || -> String {
        line.trim_start()["/rules".len()..]
            .trim_start()
            .strip_prefix("add")
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    match args {
        [] => print_text(&rules_listing(&preferences, project.as_deref())?, false)?,
        ["add", "global", ..] => {
            let text = added();
            let text = text.strip_prefix("global").unwrap_or_default().trim();
            if text.is_empty() {
                return Err(Error::Session(
                    crate::tr!("commands.project_global_usage").into(),
                ));
            }
            let shown = crate::paths::display(preferences.file.path());
            let reply = if preferences.file.add_by_user(text)? {
                crate::trf!("commands.project_preference_added")
            } else {
                crate::tr!("commands.project_existing_preference").to_owned()
            };
            print_text(&reply, false)?;
        }
        ["add", ..] => {
            let rules = need_project()?;
            let rule = added();
            if rule.is_empty() {
                return Err(Error::Session(
                    crate::tr!("commands.project_add_usage").into(),
                ));
            }
            let shown = crate::paths::display(rules.path());
            let text = if rules.add_by_user(&rule)? {
                crate::trf!("commands.project_rule_added")
            } else {
                crate::tr!("commands.project_existing_rule").to_owned()
            };
            print_text(&text, false)?;
        }
        ["remove", number] => {
            let usage = || Error::Session(crate::tr!("commands.project_remove_usage").into());
            let number = number.trim_start_matches('#');
            let removed = match number.strip_prefix(['g', 'G']) {
                Some(global) => preferences
                    .file
                    .remove(global.parse().map_err(|_| usage())?)?,
                None => need_project()?.remove(number.parse().map_err(|_| usage())?)?,
            };
            print_text(
                &crate::trf!(
                    "commands.project_removed",
                    crate::text::visible_row(&removed)
                ),
                false,
            )?;
        }
        ["promote", number] => {
            let rules = need_project()?;
            let number = number
                .trim_start_matches('#')
                .parse()
                .map_err(|_| Error::Session(crate::tr!("commands.project_promote_usage").into()))?;
            let rule = crate::memory::rules::promote(&rules, &preferences.file, number)?;
            print_text(
                &crate::trf!(
                    "commands.project_promoted",
                    crate::text::visible_row(crate::memory::rules::undated(&rule)),
                    crate::paths::display(preferences.file.path())
                ),
                false,
            )?;
        }
        ["pending"] => app.typed = pending_preferences(app).await?,
        ["local"] => print_text(&keep_rules_local(need_project()?.path()).await?, false)?,
        _ => {
            return Err(Error::Session(
                crate::tr!("commands.project_rules_usage").into(),
            ));
        }
    }
    Ok(())
}

/// `/rules` without arguments: the preferences (`g1`, `g2`…), then the project's rules.
fn rules_listing(
    preferences: &crate::memory::preferences::Preferences,
    project: Option<&crate::memory::rules::RulesFile>,
) -> Result<String> {
    let mut text = String::new();
    let shown = crate::paths::display(preferences.file.path());
    let listed = preferences.file.list()?;
    if listed.is_empty() {
        text.push_str(&crate::trf!("commands.project_no_preferences"));
    } else {
        text.push_str(&crate::trf!("commands.project_preferences"));
        for (number, rule) in listed.iter().enumerate() {
            text.push_str(&format!(
                "  g{}. {}\n",
                number + 1,
                crate::text::visible_row(rule)
            ));
        }
    }
    match project {
        None => text.push_str(crate::tr!("commands.project_no_project")),
        Some(rules) => {
            let shown = crate::paths::display(rules.path());
            let listed = rules.list()?;
            if listed.is_empty() {
                text.push_str(&crate::trf!("commands.project_no_rules"));
            } else {
                text.push_str(&crate::trf!("commands.project_rules"));
                for (number, rule) in listed.iter().enumerate() {
                    text.push_str(&format!(
                        "  {}. {}\n",
                        number + 1,
                        crate::text::visible_row(rule)
                    ));
                }
            }
        }
    }
    let waiting = preferences
        .pending
        .list()
        .map(|list| list.len())
        .unwrap_or(0);
    if waiting > 0 {
        text.push_str(&crate::trf!("commands.project_waiting"));
    }
    text.push_str(crate::tr!("commands.project_rules_actions"));
    Ok(text)
}

/// `/rules pending`: lists the proposals waiting for an answer and, with a terminal,
/// asks about each in turn. Returns text typed instead of an answer, to run next.
async fn pending_preferences(app: &Application) -> Result<Option<String>> {
    let preferences = &app.sessions.preferences;
    let waiting = preferences.pending.list()?;
    if waiting.is_empty() {
        print_text(crate::tr!("commands.project_none_pending"), false)?;
        return Ok(None);
    }
    let mut text = crate::trf!("commands.project_pending", waiting.len());
    for (number, candidate) in waiting.iter().enumerate() {
        let from = if candidate.project.is_empty() {
            String::new()
        } else {
            crate::trf!(
                "commands.project_candidate",
                crate::text::visible_row(&candidate.project)
            )
        };
        text.push_str(&format!(
            "  {}. {}{from}\n",
            number + 1,
            crate::text::visible_row(&candidate.text)
        ));
    }
    if app.input.is_none() {
        text.push_str(crate::tr!("commands.project_confirm_pending"));
        print_text(&text, false)?;
        return Ok(None);
    }
    print_text(&text, false)?;
    // Each once, also those put off earlier in this run; other text than an answer
    // ends the round and runs as the next line.
    let mut asked = Vec::new();
    while let Some(candidate) = preferences.claim(&asked) {
        asked.push(candidate.id.clone());
        if let Some(text) = app.answer_preference(&candidate).await? {
            return Ok(Some(text));
        }
    }
    Ok(None)
}

/// Lists the rules file in the repository's `info/exclude`, so it stays on this machine.
async fn keep_rules_local(path: &std::path::Path) -> Result<String> {
    let Some(root) = path.parent().and_then(std::path::Path::parent) else {
        return Err(Error::Session(
            crate::tr!("commands.project_invalid_rules_path").into(),
        ));
    };
    let cancel = CancellationToken::new();
    let Some(exclude) = crate::process::git::Git::new(root)
        .args(["rev-parse", "--git-path", "info/exclude"])
        .query(&cancel)
        .await
    else {
        return Ok(crate::tr!("commands.project_local_only").into());
    };
    let exclude = root.join(exclude.trim());
    let entry = format!("/{}", crate::memory::rules::FILE);
    let existing = std::fs::read_to_string(&exclude).unwrap_or_default();
    if existing.lines().any(|line| line.trim() == entry) {
        return Ok(crate::trf!(
            "commands.project_already_excluded",
            crate::paths::display(&exclude)
        ));
    }
    if let Some(dir) = exclude.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let separator = if existing.is_empty() || existing.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    crate::persist::write_atomic(
        &exclude,
        format!("{existing}{separator}{entry}\n").as_bytes(),
        false,
    )?;
    Ok(crate::trf!(
        "commands.project_excluded",
        crate::paths::display(&exclude),
        crate::memory::rules::FILE
    ))
}

/// The AI review of what is about to be committed; findings stop the commit.
async fn review_staged(
    app: &Application,
    git: &Git,
    review: &crate::safety::gates::review::CommitReview,
) -> Result<()> {
    use crate::safety::gates::review::Verdict;
    let diff = match git
        .run(&[
            "diff",
            "--cached",
            "--no-color",
            "--no-ext-diff",
            // The review splits the diff by its `a/`, `b/` headers (see the commit gate).
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ])
        .await
    {
        Ok(diff) => diff,
        Err(err) => {
            print_text(&crate::trf!("commands.project_review_unreadable"), true)?;
            return Ok(());
        }
    };
    if !review.wanted(&diff) {
        return Ok(());
    }
    print_text(
        &crate::trf!("commands.project_reviewing", review.describe()),
        true,
    )?;
    let cancel = CancellationToken::new();
    let watcher = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            if crate::app::console::interrupted().await.is_ok() {
                cancel.cancel();
            }
        })
    };
    // The built-in review's heartbeat lines, printed as they come.
    let (lines, mut receiver) = tokio::sync::mpsc::channel(8);
    let progress = crate::domain::Progress::default();
    progress.attach(Some(lines));
    let printer = tokio::spawn(async move {
        while let Some(event) = receiver.recv().await {
            if let crate::domain::Event::Notice(line) | crate::domain::Event::Output { line, .. } =
                event
            {
                let _ = print_text(&format!("{line}\n"), true);
            }
        }
    });
    let verdict = review
        .review(&app.session.current_request, &diff, Some(&progress), cancel)
        .await;
    watcher.abort();
    // Detached, the printer ends once the lines sent so far are out.
    progress.attach(None);
    let _ = printer.await;
    match verdict {
        Verdict::Passed => {
            print_text(crate::tr!("commands.project_review_passed"), true)?;
            Ok(())
        }
        Verdict::Skipped(reason) | Verdict::Unparsed(reason) => {
            print_text(
                &crate::trf!(
                    "commands.project_review_skipped",
                    crate::text::visible(&crate::text::short(&reason, 300))
                ),
                true,
            )?;
            Ok(())
        }
        Verdict::Issues(findings) => Err(Error::Session(crate::trf!(
            "commands.project_review_failed",
            crate::text::visible(&crate::safety::gates::review::findings_text(&findings))
        ))),
    }
}

/// The configured verification commands, each authorized like any shell command.
async fn verify(app: &Application, commands: &[String]) -> Result<()> {
    let cancel = CancellationToken::new();
    let watcher = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            if crate::app::console::interrupted().await.is_ok() {
                cancel.cancel();
            }
        })
    };
    let result = async {
        for command in commands {
            app.authorizer
                .authorize(
                    Effect::Shell(format!("verification: {command}")),
                    cancel.clone(),
                )
                .await?;
            print_text(&format!("[verification] $ {command}\n"), true)?;
            let limit = crate::process::Limit::watched(
                app.settings
                    .verify_timeout
                    .unwrap_or(crate::process::WATCHED_TOTAL),
                app.settings
                    .verify_idle
                    .unwrap_or(crate::process::IDLE_LIMIT),
            );
            let output =
                crate::process::shell(&app.settings.cwd, command, limit, cancel.clone()).await?;
            if let Some(reason) = &output.stalled {
                return Err(Error::Tool(crate::trf!("commands.project_stalled")));
            }
            if output.code != Some(0) || output.timed_out {
                let text = format!("{}\n{}", output.stdout, output.stderr);
                return Err(Error::Tool(crate::trf!(
                    "commands.project_verification_failed",
                    if output.timed_out {
                        crate::tr!("commands.project_timeout").to_owned()
                    } else {
                        format!("exit_code={:?}", output.code)
                    },
                    crate::text::clip(text.trim(), 4000, "…")
                )));
            }
            print_text(&crate::trf!("commands.project_passed"), true)?;
        }
        Ok(())
    }
    .await;
    watcher.abort();
    result
}

fn change_directory(app: &mut Application, path: &str) -> Result<bool> {
    if app.settings.one_shot {
        return Err(Error::Session(
            crate::tr!("commands.project_cd_interactive").into(),
        ));
    }
    let target = app.settings.cwd.join(Path::new(path));
    let target = target
        .canonicalize()
        .map_err(|err| Error::Session(crate::trf!("commands.project_open_failed")))?;
    if !target.is_dir() {
        return Err(Error::Session(crate::trf!(
            "commands.project_not_directory"
        )));
    }
    if target == app.settings.cwd {
        print_text(crate::tr!("commands.project_current_directory"), false)?;
        return Ok(false);
    }
    if app.store.root().starts_with(&target) {
        return Err(Error::Session(
            crate::tr!("commands.project_contains_data").into(),
        ));
    }
    app.store.save(&app.session)?;
    let original: Vec<_> = std::env::args_os().skip(1).collect();
    crate::app::launch::request_restart(crate::app::launch::restart_args(
        &original,
        true,
        &["--cwd".into(), target.clone().into_os_string()],
    ));
    print_text(
        &crate::trf!(
            "commands.project_restarting",
            crate::paths::display(&target),
            app.session.id,
            crate::paths::display(&app.settings.cwd),
            app.session.id
        ),
        true,
    )?;
    Ok(true)
}

fn restart(app: &mut Application) -> Result<bool> {
    if app.settings.one_shot {
        return Err(Error::Session(
            crate::tr!("commands.project_restart_interactive").into(),
        ));
    }
    app.store.save(&app.session)?;
    let original: Vec<_> = std::env::args_os().skip(1).collect();
    crate::app::launch::request_restart(crate::app::launch::restart_args(
        &original,
        false,
        &["--resume".into(), app.session.id.clone().into()],
    ));
    print_text(
        &crate::trf!("commands.project_resuming", app.session.id),
        true,
    )?;
    Ok(true)
}

async fn doctor(app: &mut Application, args: &[&str]) -> Result<()> {
    use crate::app::diagnostics;
    let text = match args {
        [] | ["quick"] => {
            let checks = diagnostics::doctor(diagnostics::DoctorInput {
                data_dir: app.store.root(),
                config_path: app.settings.config_path.clone(),
                settings: Some(&app.settings),
                load_error: None,
                extensions: Ok(diagnostics::catalog_summary(
                    &app.catalog,
                    app.settings.trust_extensions,
                )),
                quick: !args.is_empty(),
            })
            .await;
            diagnostics::format_checks(&checks, Some(&app.diagnostics))
        }
        ["errors"] => diagnostics::errors_report(&app.diagnostics),
        ["codes"] => diagnostics::codes_report(),
        ["report"] => {
            let report = diagnostics::support_report(&app.diagnostics);
            let model = app
                .models
                .router
                .fast_model()
                .unwrap_or_else(|| app.models.router.main_model());
            let hash = report_confirmation(
                &report,
                &app.settings.provider,
                &app.settings.base_url,
                &model,
            );
            let endpoint = url::Url::parse(&app.settings.base_url)
                .ok()
                .and_then(|url| {
                    url.host_str().map(|host| {
                        format!(
                            "{}://{}{}",
                            url.scheme(),
                            host,
                            url.port().map_or(String::new(), |port| format!(":{port}"))
                        )
                    })
                })
                .unwrap_or_else(|| crate::tr!("commands.project_unknown_endpoint").into());
            crate::trf!("commands.project_confirmation", app.settings.provider)
        }
        ["report", "export", file] => {
            let path = app.settings.cwd.join(file);
            app.authorizer
                .authorize(Effect::Write(path.clone()), CancellationToken::new())
                .await?;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut output = options.open(&path)?;
            output.write_all(diagnostics::support_report(&app.diagnostics).as_bytes())?;
            crate::trf!("commands.project_exported", crate::paths::display(&path))
        }
        ["report", "analyze", "confirm", expected] => {
            let report = diagnostics::support_report(&app.diagnostics);
            let model = app
                .models
                .router
                .fast_model()
                .unwrap_or_else(|| app.models.router.main_model());
            if report_confirmation(
                &report,
                &app.settings.provider,
                &app.settings.base_url,
                &model,
            ) != *expected
            {
                return Err(Error::Session(
                    crate::tr!("commands.project_hash_mismatch").into(),
                ));
            }
            app.authorizer
                .authorize(
                    Effect::Network(crate::tr!("commands.project_send_report").into()),
                    CancellationToken::new(),
                )
                .await?;
            print_text(crate::tr!("commands.project_sending"), true)?;
            let (events, mut receiver) = mpsc::channel(64);
            let drain = tokio::spawn(async move { while receiver.recv().await.is_some() {} });
            let cancel = CancellationToken::new();
            let result = tokio::time::timeout(
                app.settings
                    .timeout
                    .map_or(Duration::from_secs(120), |limit| {
                        limit.min(Duration::from_secs(120))
                    }),
                app.agent.analyze_diagnostics(
                    &mut app.session,
                    &app.store,
                    report,
                    events,
                    cancel.clone(),
                ),
            )
            .await;
            if result.is_err() {
                cancel.cancel();
            }
            let _ = drain.await;
            let analysis = result.map_err(|_| {
                Error::Limit(crate::tr!("commands.project_analysis_timeout").into())
            })??;
            crate::trf!("commands.project_analysis")
        }
        ["trace"] => diagnostics::trace_report(&app.diagnostics, 30),
        ["trace", n] => {
            let n = n
                .parse::<usize>()
                .ok()
                .filter(|n| (1..=10_000).contains(n))
                .ok_or_else(|| Error::Session(crate::tr!("commands.project_trace_usage").into()))?;
            diagnostics::trace_report(&app.diagnostics, n)
        }
        _ => {
            return Err(Error::Session(
                crate::tr!("commands.project_doctor_usage").into(),
            ));
        }
    };
    print_text(&text, false)?;
    Ok(())
}

fn report_confirmation(report: &str, provider: &str, endpoint: &str, model: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    for field in [report, provider, endpoint, model] {
        digest.update((field.len() as u64).to_be_bytes());
        digest.update(field.as_bytes());
    }
    format!("{:x}", digest.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_confirmation_binds_report_and_model_destination() {
        let original = report_confirmation("report", "provider", "https://one", "model");
        assert_ne!(
            original,
            report_confirmation("other", "provider", "https://one", "model")
        );
        assert_ne!(
            original,
            report_confirmation("report", "other", "https://one", "model")
        );
        assert_ne!(
            original,
            report_confirmation("report", "provider", "https://two", "model")
        );
        assert_ne!(
            original,
            report_confirmation("report", "provider", "https://one", "other")
        );
    }

    #[test]
    fn help_is_grouped_and_answers_single_commands() {
        let text = help(None);
        assert!(text.starts_with("通用\n  /help"));
        assert!(text.contains("项目\n  /init"));
        assert!(help(Some("commit")).starts_with("/commit [--preview]"));
        assert!(help(Some("/diff")).contains("/diff git"));
        assert!(help(Some("skill")).starts_with("/skill <name>"));
        assert!(crate::commands::config_usage(Some("hooks")).contains("/config hooks"));
        assert!(help(Some("nope")).contains("未知命令 /nope"));
    }

    #[test]
    fn full_help_folds_short_names_into_one_line() {
        let text = help(None);
        assert!(!text.contains("同 /config mcp"), "{text}");
        assert!(!text.contains("  /usage  同"), "{text}");
        assert!(text.contains("简写：") && text.contains("/mcp") && text.contains("/cost"));
        assert!(help(Some("mcp")).contains("同 /config mcp"));
    }

    #[test]
    fn every_built_in_command_wins_over_a_skill() {
        use crate::commands::extensions::is_builtin;
        // The old hand-written list, plus the commands it missed. Names come from
        // `/help`, so a command added there is covered without editing a list.
        for name in [
            "help",
            "usage",
            "skill",
            "skills",
            "status",
            "model",
            "mode",
            "config",
            "new",
            "resume",
            "suggestions",
            "continue",
            "compact",
            "diff",
            "undo",
            "resolve",
            "attach",
            "init",
            "commit",
            "cd",
            "expand",
            "clear",
            "restart",
            "doctor",
            "exit",
            "race",
            "changes",
            "remote",
            "browser",
            "browser-verify",
            "rules",
            "rename",
            "back",
            "mcp",
            "plugins",
            "hooks",
            "memory",
            "cost",
            "handoff",
        ] {
            assert!(is_builtin(name), "/{name} could be taken over by a skill");
        }
        assert!(!is_builtin("my-skill"));
        assert!(!is_builtin("<skill>"));
    }

    #[test]
    fn unknown_commands_get_suggestions_or_usage() {
        let text = unknown_command("/comit now", "fallback").to_string();
        assert!(is_command_error(&text) && !text.contains("fallback"));
        assert!(text.contains("你是不是想输入 /commit"), "{text}");
        let text = unknown_command("/undo now", "fallback").to_string();
        assert!(is_command_error(&text) && !text.contains("fallback"));
        assert!(text.contains("用法：\n  /undo [#n"), "{text}");
        let text = unknown_command("/zzzzzz", "").to_string();
        assert!(
            unknown_command("/zzzzzz", "fallback")
                .to_string()
                .contains("fallback")
        );
        assert!(text.contains("未知命令 /zzzzzz") && !text.contains("你是不是"));
        assert_eq!(distance("kitten", "sitting"), 3);
        let text = unknown_command("/mpc", "").to_string();
        assert!(text.contains("你是不是想输入 /mcp"), "{text}");
        let shortcut = crate::commands::shortcut;
        assert_eq!(
            shortcut("/mcp login atlassian").as_deref(),
            Some("/config mcp login atlassian")
        );
        assert_eq!(shortcut("/usage").as_deref(), Some("/status usage"));
        assert_eq!(shortcut("/cost 30d").as_deref(), Some("/status cost 30d"));
        assert_eq!(shortcut("/mcpx"), None);
        assert_eq!(shortcut("/usagex"), None);
    }

    #[test]
    fn the_help_lines_drive_completion() {
        let completer = crate::app::completion::Completer::new(
            &usage_lines(),
            Vec::new(),
            Vec::new(),
            std::env::temp_dir(),
        );
        let texts = |line: &str| -> Vec<String> {
            completer
                .suggest(line)
                .into_iter()
                .map(|found| found.text)
                .collect()
        };
        assert_eq!(texts("/sta"), ["/status"]);
        assert!(!texts("/").iter().any(|name| name.contains('<')));
        let status = texts("/status ");
        for sub in ["agents", "cost", "limits", "acceptance"] {
            assert!(status.iter().any(|found| found == sub), "{status:?}");
        }
        let config = texts("/config ");
        for sub in [
            "skills", "mcp", "hooks", "plugins", "memory", "trust", "language",
        ] {
            assert!(config.iter().any(|found| found == sub), "{config:?}");
        }
        assert_eq!(texts("/config language "), ["auto", "en", "zh"]);
        assert!(
            crate::commands::config_usage(Some("language"))
                .contains("/config language [auto|zh|en]")
        );
        assert!(texts("/status agents ").contains(&"merge".to_owned()));
        assert!(texts("/mode ").contains(&"plan".to_owned()));
        assert!(texts("/help sta").contains(&"status".to_owned()));
    }
}
