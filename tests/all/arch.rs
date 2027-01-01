//! Architectural and invariant guards (`0074 P2, P8, P10` & `AGENTS.md` §一):
//! fails `cargo test` immediately if a future change reintroduces forbidden patterns,
//! adds a tool without registering its `ToolMeta`, or revives `swap_in` baseline mutation.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use cove::{
    safety::permission::{LocalAuthorizer, Mode},
    tools::{LocalTools, ToolExecutor},
};

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir).expect("read src dir");
    for entry in entries {
        let entry = entry.expect("read source entry");
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// Skip top-level test items without hiding subsequent production code or shifting lines.
fn production_code(source: &str) -> String {
    static TEST_ITEM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?ms)^#\[cfg\(test\)\]\s*(?:(?:pub(?:\(crate\))? )?static [^\n]+;|[^\n]*\{.*?^})",
        )
        .unwrap()
    });
    TEST_ITEM
        .replace_all(source, |caps: &regex::Captures<'_>| {
            "\n".repeat(caps[0].matches('\n').count())
        })
        .into_owned()
}

#[test]
fn production_after_test_items_remains_visible() {
    let source = "#[cfg(test)]\npub(crate) static COUNT: u8 = 0;\n#[cfg(test)]\nmod tests {\n    fn test() {}\n}\n#[cfg(windows)]\nmod windows {\n    use crate::app::ui;\n}";
    let prod = production_code(source);
    assert!(!prod.contains("COUNT") && !prod.contains("fn test"));
    assert_eq!(prod.lines().nth(8), Some("    use crate::app::ui;"));
}

#[test]
fn production_source_obeys_agents_md_and_0074_invariants() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_rs_files(&root, &mut files);
    files.sort();
    assert!(!files.is_empty());

    let allowed_command_files = [
        "app/diagnostics.rs",
        "app/history.rs",
        "app/launch.rs",
        "extensions/mcp/oauth.rs",
        "process.rs",
        "process/argv.rs",
        "process/git.rs",
        "process/stdio.rs",
        "tools/search.rs",
    ];
    let allowed_fs_write_files = [
        "app/history.rs",
        "app/paste.rs",
        "commands/sessions.rs",
        "engine/tool_output.rs",
        "safety/gates/review_command.rs",
        "session/merge.rs",
        "session/mod.rs",
        "session/snapshot.rs",
        "workflows/browser_verify.rs",
    ];

    let mut violations = Vec::new();
    let app_reference =
        regex::Regex::new(r"\bcrate::app\b|^\s*(?:use\s+)?app::|\bcrate::\{\s*app\b").unwrap();
    let copied_policy = regex::Regex::new(
        r#"(?s)matches!\s*\(\s*name\s*,\s*"(?:read|grep|glob|repo_map)"(?:\s*\|\s*"(?:read|grep|glob|repo_map)"){3}\s*\)"#,
    ).unwrap();
    for file in &files {
        let rel = file
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let full = std::fs::read_to_string(file).expect("read source file");
        let prod = production_code(&full);
        if matches!(rel.as_str(), "tools/mod.rs" | "engine/tool_output.rs")
            && copied_policy.is_match(&prod)
        {
            violations.push(format!(
                "{rel}: use ToolMeta for concurrency and output policy"
            ));
        }

        for (line_no, line) in prod.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            if !rel.starts_with("app/")
                && !rel.starts_with("commands/")
                && rel != "main.rs"
                && app_reference.is_match(line)
            {
                violations.push(format!("{rel}:{}: lower layer depends on app", line_no + 1));
            }
            if line.contains(".display()") {
                violations.push(format!(
                    "{rel}:{}: forbidden `.display()` in production code (use paths::display / paths::plain / paths::key)",
                    line_no + 1
                ));
            }
            if line.contains(".to_lowercase().find(") {
                violations.push(format!(
                    "{rel}:{}: forbidden `.to_lowercase().find(` (UTF-8 byte offset drift; use case-insensitive regex)",
                    line_no + 1
                ));
            }
            if line.contains("Command::new(") && !allowed_command_files.contains(&rel.as_str()) {
                violations.push(format!(
                    "{rel}:{}: direct `Command::new` outside process/allowlist",
                    line_no + 1
                ));
            }
            if line.contains("std::fs::write(") && !allowed_fs_write_files.contains(&rel.as_str()) {
                violations.push(format!(
                    "{rel}:{}: direct `std::fs::write` outside scratch/export allowlist (use persist::write_atomic / atomic_json)",
                    line_no + 1
                ));
            }
            if line.contains("fn swap_in(")
                || line.contains("fn swap_restore(")
                || line.contains("fn pending_swap(")
            {
                violations.push(format!(
                    "{rel}:{}: forbidden in-place workspace swap (use session::check_slot::CheckSlot)",
                    line_no + 1
                ));
            }
            if rel != "tools/meta.rs"
                && (line.contains("const READ_ONLY_TOOLS")
                    || line.contains("const LOOP_EXEMPT")
                    || line.contains("const IDEMPOTENT:"))
            {
                violations.push(format!(
                    "{rel}:{}: scattered tool capability table outside src/tools/meta.rs",
                    line_no + 1
                ));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "architectural invariant violations:\n{}",
        violations.join("\n")
    );
}

#[test]
fn every_local_and_registered_tool_has_complete_tool_meta() {
    let dir = tempfile::tempdir().unwrap();
    let input: Arc<dyn cove::domain::UserInput> = Arc::new(cove::app::ui::ConsoleInput);
    let tools = LocalTools::new(
        dir.path().to_path_buf(),
        Arc::new(LocalAuthorizer {
            mode: Mode::Bypass,
            input: None,
        }),
    )
    .unwrap()
    .with_user_input(Some(input));

    for def in tools.definitions() {
        assert!(
            cove::tools::meta::of(&def.name).is_some(),
            "LocalTools tool `{}` is missing from cove::tools::meta::ALL",
            def.name
        );
    }

    // Check every expected built-in, workflow, extension, collab and plan tool name,
    // plus every literal `ToolDefinition { name: "...".into() }` found in `src/`.
    for required in [
        "read",
        "write",
        "edit",
        "glob",
        "grep",
        "repo_map",
        "shell",
        "shell_task",
        "todo",
        "ask_user",
        "question",
        "skill",
        "memory",
        "mcp",
        "web_fetch",
        "web_search",
        "browser",
        "draw_image",
        "agent",
        "agent_control",
        "execute_plan",
        "worktree",
        "exit_worktree",
        "regression",
        "check",
        "plan_mode",
        "exit_plan_mode",
        "project_rules",
    ] {
        assert!(
            cove::tools::meta::of(required).is_some(),
            "tool `{required}` is missing from cove::tools::meta::ALL"
        );
    }

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_rs_files(&root, &mut files);
    let re = regex::Regex::new(r#"ToolDefinition\s*\{\s*name:\s*"([^"]+)"\.into\(\)"#).unwrap();
    for file in files {
        let source = std::fs::read_to_string(&file).unwrap();
        let prod = production_code(&source);
        for caps in re.captures_iter(&prod) {
            let name = &caps[1];
            assert!(
                cove::tools::meta::of(name).is_some(),
                "ToolDefinition `{name}` in {} is missing from cove::tools::meta::ALL",
                cove::paths::display(&file)
            );
        }
    }
}
