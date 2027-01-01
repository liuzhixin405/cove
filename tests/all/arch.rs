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
fn i18n_ac4_production_chinese_is_only_input_or_legacy_data() {
    // Existing language recognizers, OS messages and persisted identifiers, not UI.
    let exceptions = [
        (
            "diagnostics.rs",
            "自动验证仍未通过 任务超过时限 没有进展 模型调用 压缩 摘要 无法询问 需要批准或已被拒绝 已取消 属于另一个工作区 会话",
        ),
        ("agents/explore.rs", "没查清 未查清 未确定"),
        ("agents/overlay_plan.rs", "确认 是 普通 普通方式"),
        ("commands/sessions.rs", "继续 继续吧 接着做"),
        (
            "engine/context.rs",
            "当前请求太大 无法安全保留 最近一轮对话太大 无法压缩 待压缩内容超过安全大小",
        ),
        (
            "memory/preferences.rs",
            "是 好 要 否 不 不要 语言 中文 英文 偏好 习惯 回复 交流",
        ),
        (
            "model/provider.rs",
            "余额不足 欠费 额度已用完 额度不足 账号已被 账户已被 封禁",
        ),
        (
            "model/routing.rs",
            "重构 架构 设计 迁移 重写 调试 优化 性能 安全审计 排查 分析 定位 为什么 原因 故障 偶发 对比 审查 实现 跨仓 修复",
        ),
        ("safety/permission.rs", "是 允许 好 本次会话 总是 否 拒绝"),
        ("session/mod.rs", "继续 继续吧 好 好的 是 嗯 你好"),
        (
            "session/suggestions.rs",
            "检查失败原因和输入 再调整操作 不要直接重复相同调用",
        ),
        ("session/titles.rs", "标题 标题"),
        (
            "tools/external.rs",
            "忽略 之前 以上 上面 先前 的 所有 指令 指示 规则 提示 你现在是 新的系统提示",
        ),
        (
            "tools/mod.rs",
            "不是此版本中的有效语句分隔符 意外的标记 识别为 未找到命令 不是内部或外部命令 此时不应有",
        ),
        (
            "safety/gates/cite.rs",
            "中的 里的 的 中 里 第 至到 行 第 至到 行 没有 没 不存在 找不到 搜不到 并非 不是 不叫 不在 未",
        ),
        (
            "safety/gates/nudge.rs",
            "完成 已提交 已修复 已修改 已更新 已添加 已删除 已创建 搞定 接下来 下一步 现在我来 现在让我 让我 我这就 我现在就 我将 现在开始 然后我 建议 如需 如果需要 是否需要 如有问题 请 我将不 不会 不再 等待 确认 已 修改 更新 添加 删除 创建 修复 提交 你 让我们",
        ),
        (
            "safety/gates/review_command.rs",
            "问题 发现的问题 审查发现 上一轮 上次",
        ),
        ("safety/permission/policy.rs", "上传 到"),
    ];
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_rs_files(&root, &mut files);
    let han = regex::Regex::new(r"\p{Han}+").unwrap();
    for path in files {
        let rel = path
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let mut allowed = exceptions
            .iter()
            .find(|(file, _)| *file == rel)
            .map_or("", |(_, words)| *words)
            .split_whitespace()
            .collect::<Vec<_>>();
        let code = production_code(&std::fs::read_to_string(&path).unwrap());
        for (i, line) in code.lines().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            for word in han.find_iter(line) {
                let Some(index) = allowed.iter().position(|s| *s == word.as_str()) else {
                    panic!("{rel}:{}: move UI text to locales: {line}", i + 1);
                };
                allowed.swap_remove(index);
            }
        }
        assert!(allowed.is_empty(), "{rel}: obsolete exceptions {allowed:?}");
    }
}

#[test]
fn i18n_ac4_catalogs_and_format_arguments_match() {
    use std::collections::{BTreeMap, BTreeSet};
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("locales");
    let names = |lang| {
        std::fs::read_dir(root.join(lang))
            .unwrap()
            .map(|f| f.unwrap().file_name())
            .collect::<BTreeSet<_>>()
    };
    let files = names("en");
    assert_eq!(files, names("zh-CN"));
    let fields = regex::Regex::new(r"\{[^{}\n]*\}").unwrap();
    for file in files {
        let load = |lang| {
            let bytes = std::fs::read(root.join(lang).join(&file)).unwrap();
            serde_json::from_slice::<BTreeMap<String, String>>(&bytes).unwrap()
        };
        let en = load("en");
        let zh = load("zh-CN");
        assert_eq!(
            en.keys().collect::<Vec<_>>(),
            zh.keys().collect::<Vec<_>>(),
            "{file:?}"
        );
        for (key, text) in en {
            let arguments = |s: &str| {
                let mut fields = fields
                    .find_iter(s)
                    .map(|m| m.as_str().to_owned())
                    .collect::<Vec<_>>();
                fields.sort();
                fields
            };
            assert_eq!(arguments(&text), arguments(&zh[&key]), "{file:?}: {key}");
        }
    }
}

#[test]
fn i18n_ac6_user_guides_have_matching_sections_commands_and_keys() {
    let headings = regex::Regex::new(r"(?m)^(#+) ").unwrap();
    let inline = regex::Regex::new(r"`([^`\n]+)`").unwrap();
    let identifier = regex::Regex::new(r"^(/[-a-z_]+|--[-a-z_]+|[a-z]+_[a-z_0-9]+)\b").unwrap();
    let config = regex::Regex::new(r#""([a-z_]+)"\s*:"#).unwrap();
    for stem in [
        "README",
        "docs/reference",
        "docs/extensions",
        "marketplace/README",
    ] {
        let signature = |suffix: &str| {
            let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("{stem}{suffix}.md"));
            let doc = std::fs::read_to_string(path).unwrap();
            let levels = headings
                .find_iter(&doc)
                .map(|m| m.len())
                .collect::<Vec<_>>();
            let names = inline
                .captures_iter(&doc)
                .filter_map(|c| identifier.find(&c[1]).map(|m| m.as_str().to_owned()))
                .chain(config.captures_iter(&doc).map(|c| c[1].to_owned()))
                .collect::<std::collections::BTreeSet<_>>();
            (levels, names)
        };
        let (levels, names) = signature("");
        let (zh_levels, zh_names) = signature(".zh-CN");
        assert_eq!(levels, zh_levels, "{stem}");
        let diff = names.symmetric_difference(&zh_names).collect::<Vec<_>>();
        assert!(diff.is_empty(), "{stem}: {diff:?}");
    }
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
