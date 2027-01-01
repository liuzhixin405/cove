use std::{
    collections::{BTreeSet, HashMap, HashSet},
    io::Write as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use futures_util::future::BoxFuture;
use tokio_util::sync::CancellationToken;

use crate::{
    domain::{Error, Progress, Result},
    process,
    safety::gates::{CheckDecision, CheckRecord, Evidence, ReuseSource},
    safety::permission::{Authorizer, Effect},
    session::workspace::Workspace,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    Failed,
    /// Approval denied, no shell available or a check timed out; never counted as passing.
    NotRun,
}

impl Outcome {
    pub fn name(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::NotRun => "not_run",
        }
    }
}

pub struct Verification {
    pub outcome: Outcome,
    /// One line per command: UI text after a reply, English for the commit tool.
    pub summary: String,
    /// Failing command output, for the model.
    pub detail: String,
}

/// Checks a task's changes before the agent may report it finished.
pub trait Verifier: Send + Sync {
    /// `Ok(None)` when no checks apply to the current changes.
    fn verify(&self, cancel: CancellationToken) -> BoxFuture<'_, Result<Option<Verification>>>;

    fn failed_checks(&self) -> String {
        String::new()
    }
}

/// Whether the user trusts a project enough to run its auto-detected checks unprompted.
/// The trust store belongs to project settings; until one is wired in, nothing is trusted.
pub trait ProjectTrust: Send + Sync {
    fn trusted(&self, root: &Path) -> bool;
}

pub struct Untrusted;

impl ProjectTrust for Untrusted {
    fn trusted(&self, _root: &Path) -> bool {
        false
    }
}

fn on_path(program: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    let suffixes: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd", ".bat"]
    } else {
        &[""]
    };
    std::env::split_paths(&paths).any(|dir| {
        suffixes
            .iter()
            .any(|suffix| dir.join(format!("{program}{suffix}")).is_file())
    })
}

fn package_script(root: &Path, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(root.join("package.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value
        .pointer(&format!("/scripts/{name}"))
        .and_then(|s| s.as_str())
        .map(str::to_owned)
}

fn python(root: &Path) -> bool {
    root.join("pyproject.toml").is_file() || root.join("setup.py").is_file()
}

fn python_program() -> Option<&'static str> {
    ["python", "python3"].into_iter().find(|p| on_path(p))
}

/// Build/test commands for the project kind found at `root`.
pub fn detect(root: &Path) -> Vec<String> {
    let has = |name: &str| root.join(name).is_file();
    let mut commands = Vec::new();
    if has("Cargo.toml") {
        commands.push("cargo check --all-targets".into());
    }
    if has("go.mod") {
        commands.push("go build ./...".into());
    }
    if has("tsconfig.json")
        && root.join("node_modules/typescript").is_dir()
        // A `tsc` build script already type-checks.
        && !package_script(root, "build").is_some_and(|script| script.contains("tsc"))
    {
        commands.push("npx tsc --noEmit".into());
    }
    if package_script(root, "build").is_some() && root.join("node_modules").is_dir() {
        commands.push(match node_manager(root) {
            "npm" => "npm run build --if-present".into(),
            manager => format!("{manager} run build"),
        });
    }
    if python(root)
        && let Some(python) = python_program()
    {
        commands.push(format!("{python} -m compileall -q ."));
    }
    if dotnet(root) {
        commands.push("dotnet build".into());
    }
    commands
}

fn dotnet(root: &Path) -> bool {
    std::fs::read_dir(root).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.ends_with(".sln") || name.ends_with(".slnx") || name.ends_with(".csproj")
        })
    })
}

/// `name = "..."` of the `[package]` table of a Cargo manifest.
fn cargo_package(manifest: &Path) -> Option<String> {
    let text = std::fs::read_to_string(manifest).ok()?;
    let mut in_package = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if in_package
            && let Some(value) = line
                .strip_prefix("name")
                .map(str::trim_start)
                .and_then(|rest| rest.strip_prefix('='))
        {
            return Some(value.trim().trim_matches('"').to_owned());
        }
    }
    None
}

fn lib_declares_module(lib_rs: &Path, name: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(lib_rs) else {
        return false;
    };
    let needle = format!("mod {name}");
    let mut prev_has_path_attr = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        let line_has_path = trimmed.contains("#[path");
        if !prev_has_path_attr
            && !line_has_path
            && trimmed.find(&needle).is_some_and(|at| {
                let before_ok = at == 0
                    || trimmed[..at]
                        .chars()
                        .next_back()
                        .is_some_and(|c| c.is_whitespace());
                let after = &trimmed[at + needle.len()..];
                before_ok
                    && (after.starts_with(';')
                        || after.starts_with(char::is_whitespace)
                        || after.starts_with('{'))
            })
        {
            return true;
        }
        prev_has_path_attr = line_has_path;
    }
    false
}

fn manifest_has_custom_tests(root: &Path) -> bool {
    std::fs::read_to_string(root.join("Cargo.toml")).is_ok_and(|text| {
        text.lines().any(|line| {
            let trimmed = line.trim();
            !trimmed.starts_with('#')
                && (trimmed.starts_with("[[test]]") || trimmed.starts_with("autotests"))
        })
    })
}

/// Whether `cargo test --lib <name>::` would miss tests of the top-level module `name`
/// (`src/<name>.rs`, `src/<name>/`): Rust code elsewhere refers to it (doc comments
/// included, they hold doctests), or it has doctests or macros of its own (doctests do not
/// run under `--lib`; a macro is used without naming the module). Unknown counts as used.
fn module_used_elsewhere(root: &Path, name: &str) -> bool {
    const LIMIT: usize = 2000;
    // `name` is checked to be `[A-Za-z0-9_]+` by the caller.
    let Ok(pattern) = regex::Regex::new(&format!(
        r"\b(crate|super|self)::{name}\b|\b{name}::|\buse\s+{name}\b"
    )) else {
        return true;
    };
    let own_file = root.join("src").join(format!("{name}.rs"));
    let own_dir = root.join("src").join(name);
    let mut own: Vec<PathBuf> = Vec::new();
    if own_file.is_file() {
        own.push(own_file.clone());
    }
    let mut walk = ignore::WalkBuilder::new(&own_dir);
    walk.standard_filters(false).follow_links(false);
    if own_dir.is_dir() {
        own.extend(
            walk.build()
                .flatten()
                .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
                .map(|entry| entry.into_path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "rs")),
        );
    }
    if own.len() > LIMIT {
        return true;
    }
    for path in &own {
        let Ok(text) = std::fs::read_to_string(path) else {
            return true;
        };
        let doctest = text.lines().any(|line| {
            let line = line.trim_start();
            (line.starts_with("///") || line.starts_with("//!")) && line.contains("```")
        });
        if doctest || text.contains("macro_rules!") || text.contains("#[macro_export]") {
            return true;
        }
    }
    let mut seen = 0;
    for dir in ["src", "tests", "benches", "examples"] {
        let mut walk = ignore::WalkBuilder::new(root.join(dir));
        walk.standard_filters(false).follow_links(false);
        for entry in walk.build().flatten() {
            let path = entry.path();
            if !entry.file_type().is_some_and(|kind| kind.is_file())
                || path.extension().is_none_or(|ext| ext != "rs")
                || path == own_file
                || path.starts_with(&own_dir)
            {
                continue;
            }
            seen += 1;
            if seen > LIMIT {
                return true;
            }
            let Ok(text) = std::fs::read_to_string(path) else {
                return true;
            };
            let is_lib = path == root.join("src").join("lib.rs");
            if text.lines().any(|line| {
                let line = line.trim();
                // `lib.rs` declaring the module is not a use of it.
                !(is_lib && (line.starts_with("mod ") || line.starts_with("pub mod ")))
                    && pattern.is_match(line)
            }) {
                return true;
            }
        }
    }
    false
}

/// Scopes a single-crate Rust project's `cargo test` when changes stay inside one top-level
/// library module (`src/<mod>/...` or `src/<mod>.rs`) or integration test binary (`tests/<t>.rs`).
fn single_crate_rust_test(root: &Path, changed: &[PathBuf]) -> String {
    let lib_rs = root.join("src").join("lib.rs");
    if changed.is_empty() || !lib_rs.is_file() {
        return "cargo test".into();
    }
    let custom_tests = manifest_has_custom_tests(root);
    let mut modules: Vec<String> = Vec::new();
    let mut integration: Vec<String> = Vec::new();
    for path in changed {
        if documentation(path) {
            continue;
        }
        let parts: Vec<String> = path
            .components()
            .filter_map(|c| match c {
                std::path::Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();
        match parts.as_slice() {
            [first, second] if first == "src" && (second == "lib.rs" || second == "main.rs") => {
                return "cargo test".into();
            }
            [first, second, ..] if first == "src" && second == "bin" => {
                return "cargo test".into();
            }
            [first, second, ..] if first == "src" => {
                let name = second.strip_suffix(".rs").unwrap_or(second);
                if name.is_empty()
                    || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    || !lib_declares_module(&lib_rs, name)
                    || root.join("tests").join(format!("{name}.rs")).is_file()
                {
                    return "cargo test".into();
                }
                if !modules.iter().any(|m| m == name) {
                    modules.push(name.to_owned());
                }
            }
            [first, second] if first == "tests" && second.ends_with(".rs") && !custom_tests => {
                let name = second.trim_end_matches(".rs");
                if !integration.iter().any(|t| t == name) {
                    integration.push(name.to_owned());
                }
            }
            [first, dir, _, ..]
                if first == "tests"
                    && !custom_tests
                    && root.join("tests").join(dir).join("main.rs").is_file() =>
            {
                if !integration.iter().any(|t| t == dir) {
                    integration.push(dir.clone());
                }
            }
            _ => return "cargo test".into(),
        }
    }
    if modules.len() == 1 && integration.is_empty() {
        if module_used_elsewhere(root, &modules[0]) {
            return "cargo test".into();
        }
        format!("cargo test --lib {}::", modules[0])
    } else if modules.is_empty() && !integration.is_empty() {
        format!(
            "cargo test {}",
            integration
                .iter()
                .map(|t| format!("--test {t}"))
                .collect::<Vec<_>>()
                .join(" ")
        )
    } else {
        "cargo test".into()
    }
}

/// Test commands for the project, scoped to the packages the changed files belong to.
pub fn test_commands(root: &Path, changed: &[PathBuf]) -> Vec<String> {
    test_plan(root, changed).commands
}

#[derive(Default)]
struct CheckPlan {
    commands: Vec<String>,
    dotnet_scope: Option<&'static str>,
}

fn test_plan(root: &Path, changed: &[PathBuf]) -> CheckPlan {
    let mut commands = Vec::new();
    let mut dotnet_scope = None;
    if root.join("Cargo.toml").is_file() {
        let workspace = std::fs::read_to_string(root.join("Cargo.toml"))
            .is_ok_and(|t| t.lines().any(|l| l.trim() == "[workspace]"));
        if !workspace {
            commands.push(single_crate_rust_test(root, changed));
        } else {
            let mut packages: Vec<String> = Vec::new();
            let mut whole = changed.is_empty();
            for path in changed {
                let mut dir = root.join(path).parent().map(Path::to_path_buf);
                let mut found = None;
                while let Some(current) = dir {
                    if !current.starts_with(root) {
                        break;
                    }
                    let manifest = current.join("Cargo.toml");
                    if manifest.is_file() {
                        found = Some((current.clone(), cargo_package(&manifest)));
                        break;
                    }
                    dir = current.parent().map(Path::to_path_buf);
                }
                match found {
                    Some((dir, Some(name))) if dir != root => {
                        if !packages.contains(&name) {
                            packages.push(name);
                        }
                    }
                    _ => whole = true,
                }
            }
            commands.push(if whole || packages.is_empty() {
                "cargo test".into()
            } else {
                format!(
                    "cargo test {}",
                    packages
                        .iter()
                        .map(|p| format!("-p {p}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            });
        }
    }
    if root.join("go.mod").is_file() {
        let mut dirs: Vec<String> = changed
            .iter()
            .filter(|p| p.extension().is_some_and(|e| e == "go"))
            .filter_map(|p| p.parent())
            .map(|dir| {
                let dir = dir.to_string_lossy().replace('\\', "/");
                if dir.is_empty() {
                    ".".to_owned()
                } else {
                    format!("./{dir}")
                }
            })
            .collect();
        dirs.sort();
        dirs.dedup();
        commands.push(if dirs.is_empty() || dirs.len() > 20 {
            "go test ./...".into()
        } else {
            format!("go test {}", dirs.join(" "))
        });
    }
    if dotnet(root) {
        let (tests, reason) = dotnet_tests(root, changed);
        commands.extend(tests);
        dotnet_scope = Some(reason);
    }
    if let Some(script) = package_script(root, "test")
        && !script.contains("no test specified")
        && root.join("node_modules").is_dir()
    {
        commands.push(node_tests(root, &script, changed));
    }
    let pytest = ["pytest.ini", "conftest.py", "tox.ini"]
        .iter()
        .any(|f| root.join(f).is_file())
        || std::fs::read_to_string(root.join("pyproject.toml"))
            .is_ok_and(|t| t.contains("[tool.pytest"))
        || (python(root) && root.join("tests").is_dir());
    if pytest && let Some(python) = python_program() {
        commands.push(match pytest_targets(root, changed) {
            Some(targets) => format!("{python} -m pytest -q {}", targets.join(" ")),
            None => format!("{python} -m pytest -q"),
        });
    }
    commands.extend(java_tests(root, changed));
    CheckPlan {
        commands,
        dotnet_scope,
    }
}

/// `python -m compileall -q .` walks every directory, virtualenvs included: byte-compile
/// only the changed Python files, and skip it when none changed.
fn scope_compile(root: &Path, command: String, changed: &[PathBuf]) -> Option<String> {
    let Some(python) = command.strip_suffix(" -m compileall -q .") else {
        return Some(command);
    };
    if changed.is_empty() {
        return Some(command);
    }
    let files: Vec<String> = changed
        .iter()
        .filter(|path| path.extension().is_some_and(|e| e == "py") && root.join(path).is_file())
        .map(|path| shell_path(root, &root.join(path)))
        .collect();
    (!files.is_empty()).then(|| format!("{python} -m py_compile {}", files.join(" ")))
}

/// Prose no build or test reads. `.txt` and data formats are left out: tests read them.
fn documentation(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["md", "markdown", "rst", "adoc"]
                .iter()
                .any(|doc| extension.eq_ignore_ascii_case(doc))
        })
}

/// A path for a command line: relative to `root`, `/`-separated, quoted when it has spaces.
fn shell_path(root: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(root).unwrap_or(path);
    let text = relative.to_string_lossy().replace('\\', "/");
    if text.contains(char::is_whitespace) {
        format!("\"{text}\"")
    } else {
        text
    }
}

/// `a/../b` → `b` without touching the file system.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Project files whose names `keep` accepts, skipping ignored, dependency and build output.
fn project_files(root: &Path, keep: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    ignore::WalkBuilder::new(root)
        .require_git(false)
        .max_depth(Some(10))
        .filter_entry(|entry| {
            !matches!(
                entry.file_name().to_str(),
                Some(
                    "bin" | "obj" | "node_modules" | "target" | "venv" | ".venv" | "build" | "dist"
                )
            )
        })
        .build()
        .flatten()
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
        .filter(|entry| keep(&entry.file_name().to_string_lossy()))
        .take(5000)
        .map(ignore::DirEntry::into_path)
        .collect()
}

/// The nearest directory at or above `path` (inside `root`) for which `owns` holds.
fn owner(root: &Path, path: &Path, owns: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let mut dir = root.join(path).parent().map(Path::to_path_buf);
    while let Some(current) = dir {
        if !current.starts_with(root) {
            return None;
        }
        if owns(&current) {
            return Some(current);
        }
        dir = current.parent().map(Path::to_path_buf);
    }
    None
}

/// The package manager the lockfile names; `npm` without one.
fn node_manager(root: &Path) -> &'static str {
    if root.join("pnpm-lock.yaml").is_file() {
        "pnpm"
    } else if root.join("yarn.lock").is_file() {
        "yarn"
    } else if root.join("bun.lockb").is_file() || root.join("bun.lock").is_file() {
        "bun"
    } else {
        "npm"
    }
}

/// The test script, limited to tests related to the changed sources when it runs plain jest.
fn node_tests(root: &Path, script: &str, changed: &[PathBuf]) -> String {
    let manager = node_manager(root);
    let run = if manager == "bun" {
        "bun run test".to_owned()
    } else {
        format!("{manager} test")
    };
    let sources = !changed.is_empty()
        && changed.iter().all(|path| {
            path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                matches!(
                    e,
                    "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "mts" | "cts"
                )
            })
        });
    let jest = script.trim_start().starts_with("jest")
        && !script.contains("&&")
        && !script.contains(';')
        && !script.contains('|');
    if !(sources && jest) {
        return run;
    }
    let files: Vec<String> = changed
        .iter()
        .map(|path| shell_path(root, &root.join(path)))
        .collect();
    // `--` keeps the flags for the script rather than the package manager.
    format!("{run} -- --findRelatedTests {}", files.join(" "))
}

/// Test files for the changed Python files, or `None` to run the whole suite (a
/// non-Python change, `conftest.py`, or a module without a matching test file).
fn pytest_targets(root: &Path, changed: &[PathBuf]) -> Option<Vec<String>> {
    let python = |path: &&PathBuf| path.extension().is_some_and(|e| e == "py");
    if changed.is_empty() || !changed.iter().all(|path| python(&path)) {
        return None;
    }
    let test_name = |name: &str| {
        name.ends_with(".py") && (name.starts_with("test_") || name.ends_with("_test.py"))
    };
    let tests = project_files(root, test_name);
    let mut targets: Vec<String> = Vec::new();
    for path in changed {
        let name = path.file_name()?.to_string_lossy();
        if name == "conftest.py" {
            return None;
        }
        let found: Vec<&PathBuf> = if test_name(&name) {
            vec![]
        } else {
            let stem = path.file_stem()?.to_string_lossy();
            let wanted = [format!("test_{stem}.py"), format!("{stem}_test.py")];
            let found = tests
                .iter()
                .filter(|test| {
                    test.file_name()
                        .is_some_and(|file| wanted.iter().any(|w| file.to_string_lossy() == *w))
                })
                .collect();
            nearest(root, path, found)
        };
        if test_name(&name) {
            if root.join(path).is_file() {
                targets.push(shell_path(root, &root.join(path)));
            }
        } else if found.is_empty() {
            return None;
        } else {
            targets.extend(found.iter().map(|test| shell_path(root, test)));
        }
    }
    targets.sort();
    targets.dedup();
    (!targets.is_empty()).then_some(targets)
}

/// The test files among `found` (all named after `module`) nearest to it: most leading
/// directories shared, then most trailing ones once `tests`/`test` are dropped (the
/// `src/pkg/a/mod.py` and `tests/a/test_mod.py` layout). Equally near ones all stay, so a
/// module whose namesakes are all far still gets them rather than the whole suite.
fn nearest<'a>(root: &Path, module: &Path, found: Vec<&'a PathBuf>) -> Vec<&'a PathBuf> {
    let dirs = |path: &Path| -> Vec<String> {
        path.parent()
            .into_iter()
            .flat_map(Path::components)
            .filter_map(|part| match part {
                std::path::Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect()
    };
    let module = dirs(module);
    let nearness = |test: &Path| {
        let test = dirs(test.strip_prefix(root).unwrap_or(test));
        let leading = module.iter().zip(&test).take_while(|(a, b)| a == b).count();
        let stripped: Vec<&String> = test
            .iter()
            .filter(|name| !matches!(name.as_str(), "tests" | "test"))
            .collect();
        let trailing = module
            .iter()
            .rev()
            .zip(stripped.iter().rev())
            .take_while(|(a, b)| a == *b)
            .count();
        (leading, trailing)
    };
    let Some(best) = found.iter().map(|test| nearness(test)).max() else {
        return found;
    };
    found
        .into_iter()
        .filter(|test| nearness(test) == best)
        .collect()
}

/// Only an unambiguous, unconditional .slnx can replace explicit project commands.
/// A .sln may exclude projects per configuration; an XML comment is not a member.
fn solution_covers(root: &Path, selected: &[&PathBuf]) -> Option<bool> {
    use xml::reader::XmlEvent;

    let mut solution = None;
    for entry in std::fs::read_dir(root).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name().to_str()?.to_ascii_lowercase();
        if name.ends_with(".slnx") {
            if solution.replace(entry.path()).is_some() {
                return None;
            }
        } else if name.ends_with(".sln") || name.ends_with(".slnf") || name.ends_with("proj") {
            return None;
        }
    }
    let text = std::fs::read_to_string(solution?).ok()?;
    if text.contains("<!DOCTYPE") {
        return None;
    }
    let mut members = HashSet::new();
    let mut stack = Vec::new();
    for event in xml::EventReader::from_str(&text) {
        match event.ok()? {
            XmlEvent::StartElement {
                name, attributes, ..
            } => {
                if name.namespace.is_some() {
                    return None;
                }
                let element = name.local_name.as_str();
                let parent = stack.last().map(String::as_str);
                match (parent, element) {
                    (None, "Solution") if attributes.is_empty() => {}
                    (Some("Solution" | "Folder"), "Folder" | "File") => {}
                    (Some("Solution" | "Folder"), "Project") => {
                        let [path] = attributes.as_slice() else {
                            return None;
                        };
                        if path.name.local_name != "Path" || path.name.namespace.is_some() {
                            return None;
                        }
                        let relative = PathBuf::from(path.value.replace('\\', "/"));
                        if relative
                            .components()
                            .any(|part| !matches!(part, std::path::Component::Normal(_)))
                        {
                            return None;
                        }
                        members.insert(normalize(&root.join(relative)));
                    }
                    _ => return None,
                }
                stack.push(name.local_name);
            }
            XmlEvent::EndElement { .. } => {
                stack.pop()?;
            }
            XmlEvent::Characters(_) | XmlEvent::CData(_) => return None,
            _ => {}
        }
    }
    Some(selected.iter().all(|project| members.contains(*project)))
}

/// `dotnet test` for the test projects that reference (directly or not) a changed
/// project; `dotnet build` of the changed projects when no test covers them.
fn dotnet_tests(root: &Path, changed: &[PathBuf]) -> (Vec<String>, &'static str) {
    static REFERENCE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?i)<ProjectReference\s+Include\s*=\s*"([^"]+)""#).unwrap()
    });
    let whole = |reason| (vec!["dotnet test".to_owned()], reason);
    if changed.is_empty() {
        return whole("unscoped");
    }
    let projects = project_files(root, |name| {
        name.ends_with(".csproj") || name.ends_with(".fsproj") || name.ends_with(".vbproj")
    });
    let mut references = std::collections::HashMap::new();
    let mut tests = Vec::new();
    for project in &projects {
        let text = std::fs::read_to_string(project).unwrap_or_default();
        let dir = project.parent().unwrap_or(root);
        let refs: Vec<PathBuf> = REFERENCE
            .captures_iter(&text)
            .map(|captures| normalize(&dir.join(captures[1].replace('\\', "/"))))
            .collect();
        references.insert(normalize(project), refs);
        if is_test_project(root, project, &text) {
            tests.push(normalize(project));
        }
    }
    // Microsoft.Testing.Platform's `dotnet test` takes no positional path.
    let test = if mtp(root) {
        "dotnet test --project"
    } else {
        "dotnet test"
    };
    let project_in = |dir: &Path| {
        projects
            .iter()
            .find(|project| project.parent() == Some(dir))
            .map(|project| normalize(project))
    };
    let mut owners = HashSet::new();
    for path in changed {
        let Some(dir) = owner(root, path, |dir| project_in(dir).is_some()) else {
            // Solution files, shared props, anything outside a project: test everything.
            return whole("shared_file");
        };
        owners.extend(project_in(&dir));
    }
    let covers = |test: &PathBuf| {
        let mut seen = HashSet::new();
        let mut stack = vec![test.clone()];
        while let Some(project) = stack.pop() {
            if owners.contains(&project) {
                return true;
            }
            if seen.insert(project.clone()) {
                stack.extend(references.get(&project).into_iter().flatten().cloned());
            }
        }
        false
    };
    let selected: Vec<_> = tests.iter().filter(|project| covers(project)).collect();
    let count = selected.len();
    if count == 0 {
        let mut builds: Vec<_> = owners
            .iter()
            .map(|project| format!("dotnet build {}", shell_path(root, project)))
            .collect();
        builds.sort();
        return (builds, "no_covering_test");
    }
    let large = count >= 2 && (count * 2 >= tests.len() || count >= 8);
    if large && solution_covers(root, &selected) == Some(true) {
        return whole("large_selection");
    }
    let mut commands: Vec<_> = selected
        .into_iter()
        .map(|project| format!("{test} {}", shell_path(root, project)))
        .collect();
    commands.sort();
    (
        commands,
        if large {
            "coverage_unconfirmed"
        } else {
            "small_selection"
        },
    )
}

/// Text marking test projects: VSTest's SDK package, the MSBuild property, and the
/// Microsoft.Testing.Platform frameworks, which no longer reference Microsoft.NET.Test.Sdk.
/// xUnit v3's are named whole, in quotes as a `PackageReference` writes them: its helper
/// packages (`xunit.v3.assert`, `xunit.v3.extensibility.core`) start with the same name and
/// are referenced by shared test-helper libraries, which are no test projects.
const TEST_MARKERS: &[&str] = &[
    "Microsoft.NET.Test.Sdk",
    "<IsTestProject>true",
    "Microsoft.Testing.Platform",
    "\"xunit.v3\"",
    "\"xunit.v3.core\"",
    "\"xunit.v3.mtp-v1\"",
    "\"xunit.v3.mtp-v2\"",
    "\"xunit.v3.mtp-off\"",
    "\"xunit.v3.core.mtp-v1\"",
    "\"xunit.v3.core.mtp-v2\"",
    "\"xunit.v3.core.mtp-off\"",
    "\"xunit.v3.aot\"",
    "\"xunit.v3.aot.mtp-v2\"",
    "\"xunit.v3.core.aot\"",
    "\"xunit.v3.core.aot.mtp-v2\"",
    "MSTest.Sdk",
    "\"MSTest\"",
    "\"NUnit\"",
    "\"TUnit\"",
];

/// A test project by its own text, or by the nearest `Directory.Build.props` (which MSBuild
/// imports) naming a test framework for a project whose name ends in Test or Tests. The
/// props usually decide by a condition on the name; this approximates it without running
/// MSBuild, and keeps helpers such as `X.TestSupport` out.
fn is_test_project(root: &Path, project: &Path, text: &str) -> bool {
    let marked = |text: &str| TEST_MARKERS.iter().any(|marker| text.contains(marker));
    if marked(text) {
        return true;
    }
    let named = project.file_stem().is_some_and(|stem| {
        let stem = stem.to_string_lossy().to_lowercase();
        stem.ends_with("test") || stem.ends_with("tests")
    });
    if !named {
        return false;
    }
    let relative = project.strip_prefix(root).unwrap_or(project);
    owner(root, relative, |dir| {
        dir.join("Directory.Build.props").is_file()
    })
    .and_then(|dir| std::fs::read_to_string(dir.join("Directory.Build.props")).ok())
    .is_some_and(|props| marked(&props) || props.contains("<IsTestProject"))
}

/// `global.json` selects Microsoft.Testing.Platform for `dotnet test`.
fn mtp(root: &Path) -> bool {
    std::fs::read_to_string(root.join("global.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|json| {
            json.pointer("/test/runner")
                .and_then(serde_json::Value::as_str)
                .map(|runner| runner.eq_ignore_ascii_case("Microsoft.Testing.Platform"))
        })
        .unwrap_or(false)
}

/// Maven/Gradle tests of the modules the changed files belong to.
fn java_tests(root: &Path, changed: &[PathBuf]) -> Option<String> {
    let has = |dir: &Path, names: &[&str]| names.iter().any(|name| dir.join(name).is_file());
    const GRADLE: &[&str] = &["build.gradle", "build.gradle.kts"];
    let (maven, gradle) = (
        has(root, &["pom.xml"]),
        has(root, GRADLE) || has(root, &["settings.gradle", "settings.gradle.kts"]),
    );
    if !maven && !gradle {
        return None;
    }
    let mut modules: Vec<String> = Vec::new();
    let mut whole = changed.is_empty();
    for path in changed {
        match owner(root, path, |dir| {
            if maven {
                has(dir, &["pom.xml"])
            } else {
                has(dir, GRADLE)
            }
        }) {
            Some(dir) if dir != root => {
                let module = shell_path(root, &dir);
                if !modules.contains(&module) {
                    modules.push(module);
                }
            }
            _ => whole = true,
        }
    }
    let wrapper = |name: &str| {
        if cfg!(windows) && root.join(format!("{name}.cmd")).is_file() {
            Some(format!(".\\{name}.cmd"))
        } else if cfg!(windows) && root.join(format!("{name}.bat")).is_file() {
            Some(format!(".\\{name}.bat"))
        } else if !cfg!(windows) && root.join(name).is_file() {
            Some(format!("./{name}"))
        } else {
            None
        }
    };
    Some(if maven {
        let mvn = wrapper("mvnw").unwrap_or_else(|| "mvn".into());
        if whole {
            format!("{mvn} test -q")
        } else {
            // -am builds the modules they depend on; their tests are not the point here.
            format!("{mvn} test -q -pl {} -am", modules.join(","))
        }
    } else {
        let gradle = wrapper("gradlew").unwrap_or_else(|| "gradle".into());
        if whole {
            format!("{gradle} test")
        } else {
            let tasks: Vec<String> = modules
                .iter()
                .map(|module| format!(":{}:test", module.trim_matches('"').replace('/', ":")))
                .collect();
            format!("{gradle} {}", tasks.join(" "))
        }
    })
}

/// The tree `git add --all` would stage now, built in a throwaway copy of the index: the
/// project's own staging rules (ignores, `autocrlf`, attributes) and the contents of
/// untracked files, so it equals the staged tree exactly when a commit holds the content
/// the checks ran on. `None` outside a Git work tree or when Git fails.
pub async fn work_tree_hash(root: &Path, cancel: &CancellationToken) -> Option<String> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    // A hash that takes longer only costs a reuse; it must not hold up the checks.
    let git = || process::git::Git::new(root).timeout(Duration::from_secs(20));
    let index = git()
        .args(["rev-parse", "--git-path", "index"])
        .query(cancel)
        .await?;
    let copy = std::env::temp_dir().join(format!(
        "cove-index-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let index = root.join(index);
    // A repository without commits or staging has no index yet: start from an empty one.
    if index.is_file() && std::fs::copy(&index, &copy).is_err() {
        return None;
    }
    let staged = git()
        .env("GIT_INDEX_FILE", copy.as_os_str())
        .args(["add", "--all"])
        .output(cancel)
        .await
        .is_ok_and(|output| output.ok);
    let tree = if staged {
        git()
            .env("GIT_INDEX_FILE", copy.as_os_str())
            .args(["write-tree"])
            .query(cancel)
            .await
    } else {
        None
    };
    // A Git stopped at its timeout leaves the copy's lock behind.
    let mut lock = copy.clone().into_os_string();
    lock.push(".lock");
    let _ = std::fs::remove_file(&copy);
    let _ = std::fs::remove_file(lock);
    tree.filter(|tree| !tree.is_empty())
}

/// Whether a check may run without asking (trusted project or mode policy).
pub type Preapproved = Arc<dyn Fn(&str) -> bool + Send + Sync>;

pub struct CommandVerifier {
    root: PathBuf,
    commands: Vec<String>,
    timeout: Option<Duration>,
    /// Idle limit of the checks; `None` is [`process::IDLE_LIMIT`].
    idle: Option<Duration>,
    workspace: Arc<Workspace>,
    authorizer: Arc<dyn Authorizer>,
    verified: Mutex<Option<(Option<u64>, u64)>>,
    snapshots: Option<Arc<crate::session::snapshot::Snapshots>>,
    progress: Option<Arc<Progress>>,
    /// Commands were detected, not configured: tests may join and pre-approval applies.
    detected: Option<(bool, Preapproved)>,
    evidence: Option<Arc<Evidence>>,
    ledger: Option<PathBuf>,
    /// Tests failing before the task's changes, per command and changed-file set;
    /// `None` when the baseline run gave no answer.
    baselines: Mutex<HashMap<String, Option<BTreeSet<String>>>>,
    /// The project's whole-suite test commands, found once: [`Self::may_reuse`] asks on
    /// every shell call, and finding them may walk the tree.
    full_suite: std::sync::OnceLock<Vec<String>>,
}

impl CommandVerifier {
    pub fn new(
        root: PathBuf,
        commands: Vec<String>,
        timeout: Option<Duration>,
        workspace: Arc<Workspace>,
        authorizer: Arc<dyn Authorizer>,
    ) -> Self {
        Self {
            root,
            commands,
            timeout,
            idle: None,
            workspace,
            authorizer,
            verified: Mutex::new(None),
            snapshots: None,
            progress: None,
            detected: None,
            evidence: None,
            ledger: None,
            baselines: Mutex::default(),
            full_suite: std::sync::OnceLock::new(),
        }
    }

    pub(super) fn with_snapshots(
        mut self,
        snapshots: Option<Arc<crate::session::snapshot::Snapshots>>,
    ) -> Self {
        self.snapshots = snapshots;
        self
    }

    /// Stops a check after this long without any sign of work (default 180 s).
    pub fn with_idle(mut self, idle: Option<Duration>) -> Self {
        self.idle = idle;
        self
    }

    pub fn with_progress(mut self, progress: Arc<Progress>) -> Self {
        self.progress = Some(progress);
        self
    }

    /// Marks the commands as auto-detected: `tests` adds the project's tests for the
    /// changed files; `preapproved` decides whether they run without a prompt.
    pub fn with_detection(mut self, tests: bool, preapproved: Preapproved) -> Self {
        self.detected = Some((tests, preapproved));
        self
    }

    /// Successful runs the model made after its last edit count as passed.
    pub fn with_evidence(mut self, evidence: Arc<Evidence>) -> Self {
        self.evidence = Some(evidence);
        self
    }

    /// Appends one JSON line per check to `path`.
    pub fn with_ledger(mut self, path: PathBuf) -> Self {
        self.ledger = Some(path);
        self
    }

    pub fn commands(&self) -> &[String] {
        &self.commands
    }

    /// Whether a pre-commit gate has anything to run here.
    pub fn enabled(&self) -> bool {
        !self.commands.is_empty()
            || self
                .detected
                .as_ref()
                .is_some_and(|(tests, _)| *tests && !test_commands(&self.root, &[]).is_empty())
    }

    /// Whether a passing shell run of `key` (an [`Evidence::check_key`]) can stand in for
    /// a check here, so tying it to the work tree's content is worth two tree hashes: it
    /// covers a configured check or the project's whole-suite test command.
    pub fn may_reuse(&self, key: &str) -> bool {
        if crate::safety::gates::covers_any(key, &self.commands) {
            return true;
        }
        self.detected.as_ref().is_some_and(|(tests, _)| {
            *tests
                && crate::safety::gates::covers_any(
                    key,
                    self.full_suite
                        .get_or_init(|| test_commands(&self.root, &[])),
                )
        })
    }

    /// The task's changed files that scope the checks: scratch files it created and then
    /// deleted have no tests and would widen the run to the whole suite.
    fn changed(&self) -> Result<Vec<PathBuf>> {
        let scratch = self.workspace.deleted_scratch_paths()?;
        let mut changed = self.workspace.changed_paths()?;
        changed.retain(|path| !scratch.contains(path));
        Ok(changed)
    }

    /// The changed paths detected checks are chosen by: git-ignored files (scratch notes,
    /// build output) and documentation are left out, so they neither start a run nor
    /// widen it to the whole suite. Configured commands see every change.
    async fn affecting(&self, paths: Vec<PathBuf>, cancel: &CancellationToken) -> Vec<PathBuf> {
        if self.detected.is_none() {
            return paths;
        }
        let paths: Vec<PathBuf> = paths
            .into_iter()
            .filter(|path| !documentation(path))
            .collect();
        if paths.is_empty() {
            return paths;
        }
        let slash = |path: &Path| path.to_string_lossy().replace('\\', "/");
        let mut input = Vec::new();
        for path in &paths {
            input.extend_from_slice(slash(path).as_bytes());
            input.push(0);
        }
        // Exit 1 (nothing ignored) and 128 (not a repository) both leave stdout empty.
        let ignored: HashSet<String> = match process::git::Git::new(&self.root)
            .args(["check-ignore", "-z", "--stdin"])
            .stdin(input)
            .output(cancel)
            .await
        {
            Ok(output) => output
                .stdout_text()
                .split('\0')
                .filter(|path| !path.is_empty())
                .map(str::to_owned)
                .collect(),
            Err(_) => HashSet::new(),
        };
        paths
            .into_iter()
            .filter(|path| !ignored.contains(&slash(path)))
            .collect()
    }

    #[cfg(test)]
    fn turn_commands(&self, changed: &[PathBuf]) -> Vec<String> {
        self.commands_for(changed, false).commands
    }

    #[cfg(test)]
    fn commit_commands(&self, changed: &[PathBuf]) -> Vec<String> {
        self.commands_for(changed, true).commands
    }

    fn commands_for(&self, changed: &[PathBuf], commit: bool) -> CheckPlan {
        let mut commands = self.commands.clone();
        let mut dotnet_scope = None;
        if let Some((true, _)) = &self.detected {
            let tests = test_plan(&self.root, changed);
            dotnet_scope = tests.dotnet_scope;
            for mut command in tests.commands {
                if commit
                    && (command.starts_with("cargo test --lib ")
                        || command.starts_with("cargo test --test "))
                {
                    command = "cargo test".into();
                }
                if !commands.contains(&command) {
                    commands.push(command);
                }
            }
            // A whole-project test run compiles what the build check would.
            let has = |command: &str| commands.iter().any(|c| c == command);
            let tested_dotnet = commands.iter().any(|c| c.starts_with("dotnet test"));
            let (cargo, go) = (has("cargo test"), has("go test ./..."));
            commands.retain(|command| {
                !(command == "dotnet build" && tested_dotnet
                    || command == "cargo check --all-targets" && cargo
                    || command == "go build ./..." && go)
            });
        }
        if self.detected.is_some() {
            commands = commands
                .into_iter()
                .filter_map(|command| scope_compile(&self.root, command, changed))
                .collect();
        }
        CheckPlan {
            commands,
            dotnet_scope,
        }
    }

    /// Checks run as long as they keep working: stopped after the idle limit without any
    /// sign of work, or at the total limit (configured, else an hour).
    fn limit(&self) -> process::Limit {
        process::Limit::watched(
            self.timeout.unwrap_or(process::WATCHED_TOTAL),
            self.idle.unwrap_or(process::IDLE_LIMIT),
        )
    }

    fn record(&self, check: CheckRecord, decision: CheckDecision<'_>, scope: Option<&str>) {
        if let Some(path) = &self.ledger {
            let mut line = serde_json::json!({
                "time": crate::session::now(),
                "cwd": crate::paths::display(&self.root),
                "command": check.safe_command(),
                "status": check.status,
                "exit_code": check.exit_code,
                "duration_ms": check.duration_ms,
                "tree": decision.tree,
                "dotnet_scope": scope,
                "reuse_source": decision.reuse,
            });
            if let Some((session, task)) = self.evidence.as_ref().and_then(|e| e.task()) {
                line["session_id"] = session.into();
                line["task_id"] = task.into();
            }
            let _ = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|mut file| writeln!(file, "{line}"));
        }
        if let Some(evidence) = &self.evidence {
            evidence.record_check(check);
        }
    }

    /// Runs the checks for a `git commit`, whatever the file-tool fingerprint says.
    /// `staged`: the staged tree; checks that passed on exactly that content, in this
    /// task or an earlier one, are reused.
    pub async fn verify_commit(
        &self,
        paths: &[PathBuf],
        staged: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<Verification> {
        let paths = self.affecting(paths.to_vec(), &cancel).await;
        // Only documentation or ignored files staged: nothing for the checks to judge.
        if paths.is_empty() && self.detected.is_some() {
            return Ok(Verification {
                outcome: Outcome::Passed,
                summary: String::new(),
                detail: String::new(),
            });
        }
        let commands = self.commands_for(&paths, true);
        // Staged content may hold more than this task: the task's before is no baseline.
        let epoch = self.evidence.as_ref().map(|e| e.epoch());
        let run = || {
            self.run(
                &commands,
                false,
                false,
                staged.map(str::to_owned),
                cancel.clone(),
            )
        };
        let mut verification = run().await?;
        // Only invalidated checks are retryable, not denials, stalls or timeouts.
        if verification.outcome == Outcome::NotRun
            && epoch != self.evidence.as_ref().map(|e| e.epoch())
            && !cancel.is_cancelled()
        {
            verification = run().await?;
        }
        if let Some(evidence) = &self.evidence {
            evidence.set_outcome(verification.outcome.name());
        }
        Ok(verification)
    }

    /// Runs `commands` in order. With `baseline`, a test command whose failing tests all
    /// failed before the task's changes too counts as passed (see [`Self::judge`]).
    /// `after_reply`: the checks run once the reply is written, so the screen says the
    /// task is still busy and needs nothing from the user, not that it waits for an answer.
    /// `judged`: the tree whose content the checks judge (the staged one for a commit);
    /// `None` is the work tree now.
    async fn run(
        &self,
        plan: &CheckPlan,
        baseline: bool,
        after_reply: bool,
        judged: Option<String>,
        cancel: CancellationToken,
    ) -> Result<Verification> {
        let commands = &plan.commands;
        let stage = if after_reply {
            crate::tr!("safety.auto_verify")
        } else {
            crate::tr!("safety.precommit_verify")
        };
        let mut announced = false;
        let mut summary = String::new();
        let mut detail = String::new();
        let mut outcome = Outcome::Passed;
        if let Some(evidence) = &self.evidence {
            evidence.begin_checks();
        }
        // What the checks run on, and what they judge.
        let before = match &self.evidence {
            Some(_) => work_tree_hash(&self.root, &cancel).await,
            None => None,
        };
        if let (Some(evidence), Some(tree)) = (&self.evidence, &before) {
            evidence.snapshot_tree_passes(tree, commands);
        }
        for command in commands {
            let decision = self
                .evidence
                .as_ref()
                .map(|e| e.decide_check(command, before.as_deref(), judged.as_deref()))
                .unwrap_or_default();
            let record = |check| {
                let scope = plan.dotnet_scope.filter(|_| command.starts_with("dotnet "));
                self.record(check, decision, scope);
            };
            if let Some(source) = decision.reuse {
                summary.push_str(&if after_reply {
                    let note = match source {
                        ReuseSource::Task => crate::tr!("safety.reuse_task"),
                        ReuseSource::SameContent => crate::tr!("safety.reuse_content"),
                    };
                    crate::trf!("safety.reuse_summary")
                } else {
                    format!(
                        "passed   {command} ({})\n",
                        match source {
                            ReuseSource::Task => "already run successfully after the last edit",
                            ReuseSource::SameContent => "already passed on this exact content",
                        }
                    )
                });
                record(CheckRecord {
                    command: command.clone(),
                    status: "reused".into(),
                    exit_code: Some(0),
                    duration_ms: 0,
                    evidence: String::new(),
                });
                continue;
            }
            if let Some(progress) = &self.progress {
                if after_reply && !std::mem::replace(&mut announced, true) {
                    progress
                        .line(crate::tr!("safety.verify_notice").into(), false)
                        .await;
                }
                progress.activity(format!("{stage} · {command}")).await;
                progress
                    .line(crate::trf!("safety.verify_command"), false)
                    .await;
            }
            let preapproved = self
                .detected
                .as_ref()
                .is_some_and(|(_, preapproved)| preapproved(command));
            if !preapproved {
                match self
                    .authorizer
                    .authorize(Effect::Shell(command.clone()), cancel.clone())
                    .await
                {
                    Ok(()) => {}
                    // Declined by the user or not askable: the check did not run.
                    Err(
                        Error::Approval(reason) | Error::Denied(reason) | Error::Unattended(reason),
                    ) => {
                        summary.push_str(&if after_reply {
                            crate::trf!("safety.not_run_summary")
                        } else {
                            format!("not run  {command} ({reason})\n")
                        });
                        record(CheckRecord {
                            command: command.clone(),
                            status: "not_run".into(),
                            exit_code: None,
                            duration_ms: 0,
                            evidence: reason,
                        });
                        outcome = Outcome::NotRun;
                        break;
                    }
                    Err(err) => return Err(err),
                }
            }
            let _ = self.workspace.note_shell();
            let limit = self.limit();
            let timeout = limit.total;
            let started = Instant::now();
            // No per-line streaming: the terminal stays quiet during checks; the finish
            // line and, on failure, the detail tail carry the information. The status row
            // says how long it has run and whether it still works.
            let watched = match &self.progress {
                Some(progress) => limit
                    .clone()
                    .with_status(progress.clone(), format!("{stage} · {command}")),
                None => limit.clone(),
            };
            let plain_root = crate::paths::plain(&self.root);
            let output = match process::shell_live(
                &plain_root,
                command,
                watched,
                cancel.clone(),
                None,
            )
            .await
            {
                Err(Error::Cancelled) => {
                    record(CheckRecord {
                        command: command.clone(),
                        status: "cancelled".into(),
                        exit_code: None,
                        duration_ms: started.elapsed().as_millis(),
                        evidence: String::new(),
                    });
                    return Err(Error::Cancelled);
                }
                result => result?,
            };
            let duration_ms = started.elapsed().as_millis();
            if let Some(progress) = &self.progress {
                let state = if output.stalled.is_some() {
                    crate::tr!("safety.stalled")
                } else if output.timed_out {
                    crate::tr!("safety.timed_out")
                } else if output.code == Some(0) {
                    crate::tr!("safety.passed")
                } else {
                    crate::tr!("safety.failed")
                };
                progress
                    .line(
                        crate::trf!("safety.verify_result", duration_ms as f64 / 1000.0),
                        false,
                    )
                    .await;
            }
            if output.code == Some(0) && !output.timed_out && output.stalled.is_none() {
                if let Some(evidence) = &self.evidence {
                    let after = match decision.tree {
                        Some(_) => work_tree_hash(&self.root, &cancel).await,
                        None => None,
                    };
                    if !evidence.record_gate_pass(command, decision.tree, after.as_deref()) {
                        if cancel.is_cancelled() {
                            return Err(Error::Cancelled);
                        }
                        evidence.invalidate_checks();
                        record(CheckRecord {
                            command: command.clone(),
                            status: "invalidated".into(),
                            exit_code: output.code,
                            duration_ms,
                            evidence:
                                "Workspace contents changed or could not be verified during checks"
                                    .into(),
                        });
                        outcome = Outcome::NotRun;
                        summary.push_str(if after_reply {
                            crate::tr!("safety.invalidated_summary")
                        } else {
                            "Workspace contents changed or could not be verified during checks; results are invalid\n"
                        });
                        break;
                    }
                }
                summary.push_str(&if after_reply {
                    crate::trf!("safety.passed_summary")
                } else {
                    format!("passed   {command}\n")
                });
                record(CheckRecord {
                    command: command.clone(),
                    status: "passed".into(),
                    exit_code: Some(0),
                    duration_ms,
                    evidence: String::new(),
                });
                continue;
            }
            let text = format!("{}\n{}", output.stdout, output.stderr);
            let evidence = tail(text.trim(), 2048).to_owned();
            if let Some(reason) = &output.stalled {
                // Stuck says nothing certain about the change either: not verified, and
                // the reason names what was still running and since when nothing moved.
                summary.push_str(&if after_reply {
                    crate::trf!("safety.stalled_summary")
                } else {
                    format!("not run  {command} (stalled, stopped; not verified)\n{reason}\n")
                });
                record(CheckRecord {
                    command: command.clone(),
                    status: "stalled".into(),
                    exit_code: None,
                    duration_ms,
                    evidence: format!("{reason}\n{evidence}"),
                });
                if outcome == Outcome::Passed {
                    outcome = Outcome::NotRun;
                }
                continue;
            }
            if output.timed_out {
                // A slow check says nothing about the change: not verified, not failed.
                let seconds = timeout.as_secs();
                summary.push_str(&if after_reply {
                    crate::trf!("safety.timeout_summary")
                } else {
                    format!("not run  {command} (timed out after {seconds}s; not verified)\n")
                });
                record(CheckRecord {
                    command: command.clone(),
                    status: "timed_out".into(),
                    exit_code: None,
                    duration_ms,
                    evidence,
                });
                if outcome == Outcome::Passed {
                    outcome = Outcome::NotRun;
                }
                continue;
            }
            let judged = if baseline {
                self.judge(command, &output, duration_ms, &limit, &cancel)
                    .await?
            } else {
                None
            };
            if let Some(judged) = &judged
                && judged.new.is_empty()
            {
                let note = crate::trf!("safety.preexisting", judged.old.len());
                if let Some(progress) = &self.progress {
                    progress
                        .line(crate::trf!("safety.verify_preexisting"), false)
                        .await;
                }
                summary.push_str(&crate::trf!("safety.old_failures", list(&judged.old, 5)));
                record(CheckRecord {
                    command: command.clone(),
                    status: "preexisting".into(),
                    exit_code: output.code,
                    duration_ms,
                    evidence,
                });
                continue;
            }
            let status = format!("exit_code={:?}", output.code);
            let judged_text = judged.as_ref().map(Judged::detail).unwrap_or_default();
            match &judged {
                Some(judged) if !judged.old.is_empty() => summary.push_str(&crate::trf!(
                    "safety.new_failures",
                    judged.new.len(),
                    judged.old.len()
                )),
                _ if after_reply => summary.push_str(&crate::trf!("safety.failed_summary")),
                _ => summary.push_str(&format!("failed   {command} ({status})\n")),
            }
            detail.push_str(&format!(
                "$ {command}\n{status}\n{judged_text}{}\n",
                tail(text.trim(), DETAIL_LIMIT)
            ));
            record(CheckRecord {
                command: command.clone(),
                status: "failed".into(),
                exit_code: output.code,
                duration_ms,
                evidence,
            });
            outcome = Outcome::Failed;
            break;
        }
        if let Some(progress) = &self.progress {
            progress
                .activity(crate::tr!("safety.thinking").into())
                .await;
        }
        Ok(Verification {
            outcome,
            summary,
            detail,
        })
    }
}

const DETAIL_LIMIT: usize = 12 * 1024;

/// A failing run slower than this gets no baseline run: it would cost as much again.
const BASELINE_MAX: Duration = Duration::from_secs(120);

impl CommandVerifier {
    /// Splits the failing tests of a failed test command into new ones and ones that fail
    /// on the code before the task's changes as well. `None` when that cannot be told:
    /// not pytest or `go test`, no test-level result, or a baseline that cannot be rebuilt.
    async fn judge(
        &self,
        command: &str,
        output: &process::CommandOutput,
        duration_ms: u128,
        limit: &process::Limit,
        cancel: &CancellationToken,
    ) -> Result<Option<Judged>> {
        let Some(runner) = Runner::of(command) else {
            return Ok(None);
        };
        if duration_ms > BASELINE_MAX.as_millis() {
            return Ok(None);
        }
        let Some(failing) = failing_tests(runner, output, true) else {
            return Ok(None);
        };
        let Some(task) = self.workspace.task_baseline()? else {
            return Ok(None);
        };
        let slash = |path: &PathBuf| path.to_string_lossy().replace('\\', "/");
        let created: Vec<String> = task.created.iter().map(slash).collect();
        if !runner.baseline_possible(&created) {
            return Ok(None);
        }
        let mut paths: Vec<String> = task
            .files
            .iter()
            .map(|(path, _)| slash(path))
            .chain(created.iter().cloned())
            .collect();
        paths.sort();
        let key = format!("{command}\n{}", paths.join("\n"));
        let lock = || {
            self.baselines
                .lock()
                .map_err(|_| Error::Tool(crate::tr!("safety.baseline_lock").into()))
        };
        let cached = lock()?.get(&key).cloned();
        let before = match cached {
            Some(before) => before,
            None => {
                let before = self
                    .run_baseline(
                        runner,
                        command,
                        task.files,
                        task.created,
                        limit.clone(),
                        cancel,
                    )
                    .await?;
                lock()?.insert(key, before.clone());
                before
            }
        };
        Ok(before.map(|before| Judged::split(runner, failing, &before, &created)))
    }

    fn baseline_command(runner: Runner, command: &str, created: &[PathBuf]) -> Option<String> {
        if created.is_empty() {
            return Some(command.to_owned());
        }
        let created_keys: BTreeSet<String> = created.iter().map(|p| crate::paths::key(p)).collect();
        match runner {
            Runner::Pytest => {
                if let Some((prefix, rest)) = command.split_once("pytest -q ") {
                    let kept: Vec<&str> = rest
                        .split_whitespace()
                        .filter(|arg| {
                            arg.starts_with('-')
                                || !created_keys.contains(&crate::paths::key(Path::new(arg)))
                        })
                        .collect();
                    let has_target = kept.iter().any(|arg| !arg.starts_with('-'));
                    if !has_target {
                        return None;
                    }
                    return Some(format!("{prefix}pytest -q {}", kept.join(" ")));
                }
                Some(command.to_owned())
            }
            Runner::Go => {
                if let Some(rest) = command.strip_prefix("go test ")
                    && rest != "./..."
                {
                    let kept: Vec<&str> = rest
                        .split_whitespace()
                        .filter(|pkg| {
                            if pkg.starts_with('-') || *pkg == "." {
                                return true;
                            }
                            let dir = pkg.trim_start_matches("./").trim_end_matches('/');
                            let dir_prefix = format!("{}/", dir.to_ascii_lowercase());
                            !created_keys.iter().any(|c| c.starts_with(&dir_prefix))
                                || self_has_uncreated_go_file(dir, &created_keys)
                        })
                        .collect();
                    let has_pkg = kept.iter().any(|arg| !arg.starts_with('-'));
                    if !has_pkg {
                        return None;
                    }
                    return Some(format!("go test {}", kept.join(" ")));
                }
                Some(command.to_owned())
            }
        }
    }

    /// Runs `command` with `files` back at their content before the task inside an isolated
    /// `CheckSlot` (never modifying the real workspace); returns the failing tests, or `None`
    /// when the run timed out.
    async fn run_baseline(
        &self,
        runner: Runner,
        command: &str,
        files: Vec<(PathBuf, Vec<u8>)>,
        created: Vec<PathBuf>,
        limit: process::Limit,
        cancel: &CancellationToken,
    ) -> Result<Option<BTreeSet<String>>> {
        let baseline_cmd = match Self::baseline_command(runner, command, &created) {
            Some(mut cmd) => {
                if runner == Runner::Go
                    && let Some(rest) = cmd.strip_prefix("go test ")
                    && rest != "./..."
                {
                    let created_keys: BTreeSet<String> =
                        created.iter().map(|p| crate::paths::key(p)).collect();
                    let kept: Vec<&str> = rest
                        .split_whitespace()
                        .filter(|pkg| {
                            if pkg.starts_with('-') || *pkg == "." {
                                return true;
                            }
                            let dir = pkg.trim_start_matches("./").trim_end_matches('/');
                            self.dir_has_existing_go_file(dir, &created_keys)
                        })
                        .collect();
                    if !kept.iter().any(|arg| !arg.starts_with('-')) {
                        return Ok(Some(BTreeSet::new()));
                    }
                    cmd = format!("go test {}", kept.join(" "));
                }
                cmd
            }
            // Every target on the command line was newly created in this task: 0 pre-existing failures.
            None => return Ok(Some(BTreeSet::new())),
        };
        if let Some(progress) = &self.progress {
            progress
                .line(crate::trf!("safety.baseline_command"), false)
                .await;
        }
        let started = Instant::now();
        let env: Vec<(&str, String)> = match runner {
            Runner::Pytest => vec![
                ("PYTHONDONTWRITEBYTECODE", "1".into()),
                (
                    "PYTHONPYCACHEPREFIX",
                    std::env::temp_dir()
                        .join("cove-verify-baseline-nopyc")
                        .to_string_lossy()
                        .into_owned(),
                ),
            ],
            Runner::Go => Vec::new(),
        };
        let slot = crate::session::check_slot::CheckSlot::new(
            self.workspace.store_root(),
            &self.root,
            String::new(),
        );
        let output = match slot
            .run_with_overrides(
                &files,
                &created,
                &baseline_cmd,
                limit,
                &env,
                runner == Runner::Pytest,
                None,
                cancel.clone(),
            )
            .await
        {
            Ok(output) => output,
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(_) => return Ok(None),
        };
        // Failures caused by inputs the slot could not hold would forgive real ones.
        if !slot.environment_complete() {
            if let Some(progress) = &self.progress {
                progress
                    .line(crate::tr!("safety.baseline_size").to_owned(), false)
                    .await;
            }
            return Ok(None);
        }
        if runner == Runner::Pytest && output.code == Some(4) {
            return Ok(None);
        }
        let failing =
            (!output.timed_out).then(|| failing_tests(runner, &output, false).unwrap_or_default());
        if let Some(progress) = &self.progress {
            let seconds = started.elapsed().as_secs_f64();
            let result = match &failing {
                Some(failing) => crate::trf!("safety.baseline_failed", failing.len()),
                None => crate::trf!("safety.baseline_timeout"),
            };
            progress
                .line(crate::trf!("safety.baseline_result"), false)
                .await;
        }
        Ok(failing.map(|failing| failing.into_iter().collect()))
    }

    fn dir_has_existing_go_file(&self, dir: &str, created_keys: &BTreeSet<String>) -> bool {
        let Ok(entries) = std::fs::read_dir(self.root.join(dir)) else {
            return false;
        };
        entries.flatten().any(|entry| {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if !name_str.ends_with(".go") {
                return false;
            }
            let rel = crate::paths::key(&Path::new(dir).join(name));
            !created_keys.contains(&rel)
        })
    }
}

fn self_has_uncreated_go_file(_dir: &str, _created: &BTreeSet<String>) -> bool {
    true
}

/// Test runners whose output names each failing test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Runner {
    Pytest,
    Go,
}

impl Runner {
    fn of(command: &str) -> Option<Self> {
        if command.contains(['&', ';', '|', '\n']) {
            return None;
        }
        let words: Vec<&str> = command.split_whitespace().collect();
        match words.as_slice() {
            ["pytest", ..] => Some(Self::Pytest),
            [python, "-m", "pytest", ..] if python.starts_with("python") || *python == "py" => {
                Some(Self::Pytest)
            }
            ["go", "test", ..] => Some(Self::Go),
            _ => None,
        }
    }

    /// A created `conftest.py` or `_test.go` would act in the baseline run too (a swap
    /// cannot remove it), and Go failures cannot be traced to a file.
    fn baseline_possible(self, created: &[String]) -> bool {
        !created.iter().any(|path| match self {
            Self::Pytest => path.rsplit('/').next() == Some("conftest.py"),
            Self::Go => path.ends_with("_test.go"),
        })
    }
}

/// Failing test ids in a run's output. `strict` (the run under judgment) demands a complete
/// list, `None` otherwise; a baseline run gives whatever it names.
fn failing_tests(
    runner: Runner,
    output: &process::CommandOutput,
    strict: bool,
) -> Option<Vec<String>> {
    // A run stopped early, stuck or at the limit, lists only part of its failures.
    if output.timed_out || output.stalled.is_some() {
        return None;
    }
    let text = format!("{}\n{}", output.stdout, output.stderr);
    match runner {
        Runner::Pytest => pytest_failures(&text, output.code, strict),
        Runner::Go => go_failures(&text, output.code, output.truncated, strict),
    }
}

/// Node ids of the short test summary's `FAILED`/`ERROR` lines; strict mode needs exit code 1
/// (tests failed, as opposed to an interrupted collection or a usage error) and as many lines
/// as the final totals count.
fn pytest_failures(text: &str, code: Option<i32>, strict: bool) -> Option<Vec<String>> {
    static TOTALS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\b\d+ (passed|failed|errors?|skipped|xfailed|xpassed)\b").unwrap()
    });
    static FAILED: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\b(\d+) (failed|errors?)\b").unwrap());
    let ids: Vec<String> = text
        .lines()
        .filter_map(|line| {
            line.strip_prefix("FAILED ")
                .or_else(|| line.strip_prefix("ERROR "))
        })
        .map(|rest| rest.split(" - ").next().unwrap_or(rest).trim().to_owned())
        .filter(|id| !id.is_empty())
        .collect();
    if !strict {
        return Some(ids);
    }
    if code != Some(1) {
        return None;
    }
    let totals = text
        .lines()
        .rev()
        .find(|line| line.contains(" in ") && TOTALS.is_match(line))?;
    let expected: usize = FAILED
        .captures_iter(totals)
        .filter_map(|captures| captures[1].parse::<usize>().ok())
        .sum();
    (expected > 0 && expected == ids.len()).then_some(ids)
}

/// `<package>/<test>` for each `--- FAIL: <test>` line, assigned to the `FAIL\t<package>`
/// line after it. Strict mode needs exit code 1, a complete output, no build failure or
/// timeout, and every failed package traced to its tests.
fn go_failures(
    text: &str,
    code: Option<i32>,
    truncated: bool,
    strict: bool,
) -> Option<Vec<String>> {
    let mut pending: Vec<String> = Vec::new();
    let mut ids = Vec::new();
    let mut untraced = false;
    for line in text.lines() {
        if let Some(rest) = line.trim_start().strip_prefix("--- FAIL: ") {
            pending.extend(rest.split_whitespace().next().map(str::to_owned));
        } else if let Some(rest) = line.strip_prefix("FAIL\t") {
            let package = rest.split_whitespace().next().unwrap_or_default();
            untraced |= pending.is_empty();
            ids.extend(pending.drain(..).map(|test| format!("{package}/{test}")));
        } else if line.starts_with("ok  \t") {
            pending.clear();
        }
    }
    if !strict {
        return Some(ids);
    }
    let broken = ["[build failed]", "[setup failed]", "panic: test timed out"]
        .iter()
        .any(|marker| text.contains(marker));
    (code == Some(1) && !truncated && !broken && !untraced && pending.is_empty() && !ids.is_empty())
        .then_some(ids)
}

/// A failed test command's failing tests, split by whether they fail before the change too.
#[derive(Debug, PartialEq, Eq)]
struct Judged {
    new: Vec<String>,
    old: Vec<String>,
}

impl Judged {
    /// Failures in a test file the task created are new whatever the baseline says: the
    /// swap leaves created files in place, so the baseline ran them against the old code.
    fn split(
        runner: Runner,
        failing: Vec<String>,
        before: &BTreeSet<String>,
        created: &[String],
    ) -> Self {
        let created_file = |id: &str| {
            runner == Runner::Pytest
                && created
                    .iter()
                    .any(|path| id.split("::").next() == Some(path.as_str()))
        };
        let failing: BTreeSet<String> = failing.into_iter().collect();
        let (old, new) = failing
            .into_iter()
            .partition(|id| before.contains(id) && !created_file(id));
        Self { new, old }
    }

    /// The lines ahead of the output in the detail handed to the model.
    fn detail(&self) -> String {
        if self.old.is_empty() {
            return "Baseline: none of these failures occur on the code before this task's changes; this task caused them.\n".into();
        }
        format!(
            "New failures (they pass before this task's changes; fix these): {}\nAlready failing before this task's changes (unrelated to it; do not fix them or change other code for them): {}\n",
            list(&self.new, 20),
            list(&self.old, 20)
        )
    }
}

/// Up to `limit` names, then how many more.
fn list(names: &[String], limit: usize) -> String {
    let mut text = names
        .iter()
        .take(limit)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > limit {
        text.push_str(&format!(" (+{})", names.len() - limit));
    }
    text
}

use crate::process::tail_bytes as tail;

impl Verifier for CommandVerifier {
    fn failed_checks(&self) -> String {
        let Some(evidence) = &self.evidence else {
            return String::new();
        };
        let (checks, _, _) = evidence.snapshot();
        let details = checks
            .iter()
            .rev()
            .filter_map(|check| {
                if !check.failed() {
                    return None;
                }
                let status = crate::safety::gates::check_status(&check.status);
                Some(crate::trf!("safety.failed_check", check.safe_command()))
            })
            .collect::<Vec<_>>()
            .join(crate::tr!("safety.comma"));
        crate::text::short(&crate::text::visible_row(&details), 512)
    }

    fn verify(&self, cancel: CancellationToken) -> BoxFuture<'_, Result<Option<Verification>>> {
        Box::pin(async move {
            if !self.enabled() {
                return Ok(None);
            }
            let verified = || {
                self.verified
                    .lock()
                    .map_err(|_| Error::Tool(crate::tr!("safety.verify_lock").into()))
            };
            let stamp = || -> Result<_> {
                Ok((
                    self.workspace.fingerprint()?,
                    self.evidence.as_ref().map_or(0, |e| e.epoch()),
                ))
            };
            let mut retried = false;
            loop {
                let start = stamp()?;
                let external = self.evidence.as_ref().is_some_and(|e| e.external_changes());
                if let Some(evidence) = &self.evidence
                    && evidence.pending_write()
                {
                    evidence.set_outcome("not_run");
                    return Ok(Some(Verification {
                        outcome: Outcome::NotRun,
                        summary: crate::tr!("safety.pending_write").into(),
                        detail: String::new(),
                    }));
                }
                // A watcher can change files without advancing the tool epoch.
                if !self.evidence.as_ref().is_some_and(|e| e.detached_writer())
                    && *verified()? == Some(start)
                {
                    return Ok(Some(Verification {
                        outcome: Outcome::Passed,
                        summary: String::new(),
                        detail: String::new(),
                    }));
                }
                *verified()? = None;
                let mut paths = self.changed()?;
                let mut unknown = external;
                if external
                    && let Some(snapshots) = &self.snapshots
                    && let Some(first) = snapshots.verification_baseline()
                    && let Ok((changes, _)) = snapshots.plan(&first, &[]).await
                {
                    paths.extend(changes.into_iter().map(|change| PathBuf::from(change.path)));
                    paths.sort();
                    paths.dedup();
                    unknown = false;
                }
                let changed = if unknown {
                    // No reliable before-image: an empty scope selects the whole suite.
                    Vec::new()
                } else {
                    self.affecting(paths, &cancel).await
                };
                if cancel.is_cancelled() {
                    return Err(Error::Cancelled);
                }
                if !unknown && changed.is_empty() {
                    return Ok(None);
                }
                let commands = self.commands_for(&changed, false);
                if commands.commands.is_empty() {
                    return Ok(None);
                }
                // A file-only baseline cannot undo a command's changes.
                let mut verification = self
                    .run(&commands, !external, true, None, cancel.clone())
                    .await?;
                if start != stamp()? {
                    if let Some(evidence) = &self.evidence {
                        evidence.invalidate_checks();
                    }
                    if !retried {
                        retried = true;
                        continue;
                    }
                    verification.outcome = Outcome::NotRun;
                    verification.summary = crate::tr!("safety.content_changed").into();
                    verification.detail.clear();
                } else if verification.outcome == Outcome::Passed {
                    *verified()? = Some(start);
                }
                if let Some(evidence) = &self.evidence {
                    evidence.set_outcome(verification.outcome.name());
                }
                return Ok(Some(verification));
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_project_kinds() {
        let dir = tempfile::tempdir().unwrap();
        assert!(detect(dir.path()).is_empty());
        std::fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        std::fs::write(dir.path().join("app.csproj"), "").unwrap();
        assert_eq!(
            detect(dir.path()),
            ["cargo check --all-targets", "dotnet build"]
        );
    }

    #[test]
    fn npm_build_script_needs_installed_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"scripts":{"build":"tsc","test":"echo \"Error: no test specified\" && exit 1"}}"#,
        )
        .unwrap();
        assert!(detect(dir.path()).is_empty());
        std::fs::create_dir(dir.path().join("node_modules")).unwrap();
        assert_eq!(detect(dir.path()), ["npm run build --if-present"]);
        assert!(test_commands(dir.path(), &[]).is_empty());
    }

    #[test]
    fn cargo_tests_are_scoped_to_changed_workspace_members() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n",
        )
        .unwrap();
        for name in ["alpha", "beta"] {
            std::fs::create_dir_all(root.join(format!("crates/{name}/src"))).unwrap();
            std::fs::write(
                root.join(format!("crates/{name}/Cargo.toml")),
                format!("[package]\nname = \"{name}\"\n"),
            )
            .unwrap();
        }
        let changed = [
            PathBuf::from("crates/alpha/src/lib.rs"),
            PathBuf::from("crates/beta/src/lib.rs"),
        ];
        assert_eq!(
            test_commands(root, &changed),
            ["cargo test -p alpha -p beta"]
        );
        assert_eq!(
            test_commands(root, &[PathBuf::from("README.md")]),
            ["cargo test"]
        );
        std::fs::write(root.join("go.mod"), "module x").unwrap();
        let changed = [PathBuf::from("pkg/a/a.go"), PathBuf::from("main.go")];
        assert_eq!(test_commands(root, &changed)[1], "go test . ./pkg/a");

        // Single-crate Rust: turn verification scopes to module or integration binary;
        // commit verification runs full `cargo test` (`0075 P6`).
        let single_dir = tempfile::tempdir().unwrap();
        let single = single_dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(single.join("src/ledger")).unwrap();
        std::fs::create_dir_all(single.join("tests/all")).unwrap();
        std::fs::write(single.join("Cargo.toml"), "[package]\nname = \"mini\"\n").unwrap();
        std::fs::write(single.join("src/lib.rs"), "pub mod ledger;\n").unwrap();
        std::fs::write(single.join("src/ledger/mod.rs"), "").unwrap();
        std::fs::write(single.join("tests/all/main.rs"), "").unwrap();
        std::fs::write(single.join("tests/all/cli.rs"), "").unwrap();
        let data = tempfile::tempdir().unwrap();
        let store = crate::session::Store::open(data.path()).unwrap();
        let workspace = Arc::new(Workspace::new(single.clone(), store).unwrap());
        let verifier = CommandVerifier::new(
            single.clone(),
            vec!["cargo check --all-targets".into()],
            None,
            workspace,
            Arc::new(crate::safety::permission::LocalAuthorizer {
                mode: crate::safety::permission::Mode::Bypass,
                input: None,
            }),
        )
        .with_detection(true, Arc::new(|_| true));
        assert_eq!(
            verifier.turn_commands(&[PathBuf::from("src/ledger/mod.rs")]),
            ["cargo check --all-targets", "cargo test --lib ledger::"]
        );
        assert_eq!(
            verifier.turn_commands(&[PathBuf::from("tests/all/cli.rs")]),
            ["cargo check --all-targets", "cargo test --test all"]
        );
        assert_eq!(
            verifier.commit_commands(&[PathBuf::from("src/ledger/mod.rs")]),
            ["cargo test"]
        );
        // Another module or an integration test using `ledger` would go untested.
        std::fs::write(single.join("src/report.rs"), "use crate::ledger::Entry;\n").unwrap();
        assert_eq!(
            verifier.turn_commands(&[PathBuf::from("src/ledger/mod.rs")]),
            ["cargo test"]
        );
        std::fs::remove_file(single.join("src/report.rs")).unwrap();
        std::fs::write(
            single.join("tests/all/cli.rs"),
            "use mini::ledger::Entry;\n",
        )
        .unwrap();
        assert_eq!(
            verifier.turn_commands(&[PathBuf::from("src/ledger/mod.rs")]),
            ["cargo test"]
        );
        std::fs::write(single.join("tests/all/cli.rs"), "").unwrap();
        // Doctests and macros of the module are not run or seen by `--lib ledger::`.
        for own in [
            "/// ```\n/// mini::ledger::f();\n/// ```\npub fn f() {}\n",
            "macro_rules! m { () => {} }\n",
        ] {
            std::fs::write(single.join("src/ledger/mod.rs"), own).unwrap();
            assert_eq!(
                verifier.turn_commands(&[PathBuf::from("src/ledger/mod.rs")]),
                ["cargo test"],
                "{own}"
            );
        }
        std::fs::write(single.join("src/ledger/mod.rs"), "").unwrap();
        // Unmounted modules in pure lib crates and custom `[[test]]` targets fall back to `cargo test`.
        assert_eq!(
            verifier.turn_commands(&[PathBuf::from("src/unmounted/ops.rs")]),
            ["cargo test"]
        );
        std::fs::write(
            single.join("Cargo.toml"),
            "[package]\nname = \"mini\"\n[[test]]\nname = \"custom\"\npath = \"tests/all/main.rs\"\n",
        )
        .unwrap();
        assert_eq!(
            verifier.turn_commands(&[PathBuf::from("tests/all/cli.rs")]),
            ["cargo test"]
        );
    }

    #[tokio::test]
    async fn passed_checks_are_reused_and_dotnet_test_covers_the_build() {
        use crate::safety::permission::{LocalAuthorizer, Mode};
        let data = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("app.csproj"), "").unwrap();
        let store = crate::session::Store::open(data.path()).unwrap();
        let workspace = Arc::new(Workspace::new(root.clone(), store).unwrap());
        let evidence = Arc::new(Evidence::default());
        let verifier = CommandVerifier::new(
            root.clone(),
            vec!["dotnet build".into(), "echo run >> runs.log".into()],
            None,
            workspace,
            Arc::new(LocalAuthorizer {
                mode: Mode::Bypass,
                input: None,
            }),
        )
        .with_detection(true, Arc::new(|_| true))
        .with_evidence(evidence.clone());
        let commands = verifier.turn_commands(&[]);
        assert!(
            !commands.contains(&"dotnet build".to_owned()),
            "{commands:?}"
        );
        assert!(commands.contains(&"dotnet test".to_owned()), "{commands:?}");
        let checks = CheckPlan {
            commands: vec!["echo run >> runs.log".to_owned()],
            ..Default::default()
        };
        for _ in 0..2 {
            let verification = verifier
                .run(&checks, true, false, None, CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(verification.outcome, Outcome::Passed);
        }
        let runs = std::fs::read(root.join("runs.log")).unwrap();
        let runs = String::from_utf8_lossy(&runs).replace('\0', "");
        assert_eq!(runs.matches("run").count(), 1, "{runs}");
    }

    fn git(root: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(["-c", "core.fsmonitor=false"])
            .args(args)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    #[tokio::test]
    async fn the_work_tree_hash_is_what_staging_everything_would_give() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        git(&root, &["init", "--quiet"]);
        write(&root, "a.txt", "one\n");
        write(&root, ".gitignore", "ignored/\n");
        write(&root, "ignored/x.txt", "anything\n");
        let cancel = CancellationToken::new();
        let hash = work_tree_hash(&root, &cancel).await.unwrap();
        // The real index is left alone.
        assert_eq!(git(&root, &["diff", "--cached", "--name-only"]), "");
        write(&root, "ignored/x.txt", "changed\n");
        assert_eq!(work_tree_hash(&root, &cancel).await.unwrap(), hash);
        git(&root, &["add", "--all"]);
        assert_eq!(git(&root, &["write-tree"]), hash);
        // An untracked file's content counts, not only its name.
        write(&root, "b.txt", "two\n");
        let with_b = work_tree_hash(&root, &cancel).await.unwrap();
        assert_ne!(with_b, hash);
        write(&root, "b.txt", "three\n");
        assert_ne!(work_tree_hash(&root, &cancel).await.unwrap(), with_b);
        let outside = tempfile::tempdir().unwrap();
        assert_eq!(work_tree_hash(outside.path(), &cancel).await, None);
    }

    #[tokio::test]
    async fn a_commit_of_content_tested_in_an_earlier_task_reuses_the_pass() {
        let data = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        git(&root, &["init", "--quiet"]);
        write(&root, "a.txt", "one\n");
        // Outside the work tree, so counting runs changes nothing the check tested.
        let log = data.path().join("runs.log");
        let command = if cfg!(windows) {
            format!("Add-Content -Path '{}' -Value run", log.to_string_lossy())
        } else {
            format!("echo run >> '{}'", log.to_string_lossy())
        };
        let store = crate::session::Store::open(data.path()).unwrap();
        let workspace = Arc::new(Workspace::new(root.clone(), store).unwrap());
        let evidence = Arc::new(Evidence::default());
        let verifier = CommandVerifier::new(
            root.clone(),
            vec![command],
            None,
            workspace,
            Arc::new(crate::safety::permission::LocalAuthorizer {
                mode: crate::safety::permission::Mode::Bypass,
                input: None,
            }),
        )
        .with_evidence(evidence.clone())
        .with_ledger(data.path().join("checks.jsonl"));
        let runs = || {
            let text = std::fs::read(&log).unwrap_or_default();
            String::from_utf8_lossy(&text)
                .replace('\0', "")
                .matches("run")
                .count()
        };
        let commit = |staged: String| {
            let verifier = &verifier;
            async move {
                verifier
                    .verify_commit(
                        &[PathBuf::from("a.txt")],
                        Some(&staged),
                        CancellationToken::new(),
                    )
                    .await
                    .unwrap()
            }
        };
        git(&root, &["add", "--all"]);
        let staged = git(&root, &["write-tree"]);
        let last_check = || {
            let lines = std::fs::read_to_string(data.path().join("checks.jsonl")).unwrap();
            serde_json::from_str::<serde_json::Value>(lines.lines().last().unwrap()).unwrap()
        };
        // A partial commit runs on the whole work tree. Neither a fresh pass nor
        // its task reuse should be registered against the staged subset.
        write(&root, "unstaged.txt", "extra\n");
        let work = work_tree_hash(&root, &CancellationToken::new())
            .await
            .unwrap();
        assert_ne!(work, staged);
        assert_eq!(commit(staged.clone()).await.outcome, Outcome::Passed);
        assert_eq!(runs(), 1);
        assert_eq!(last_check()["tree"], work);
        assert!(last_check()["reuse_source"].is_null());
        assert_eq!(commit(staged.clone()).await.outcome, Outcome::Passed);
        assert_eq!(runs(), 1);
        assert_eq!(last_check()["tree"], work);
        assert_eq!(last_check()["reuse_source"], "task");
        assert!(!evidence.passed_at(&staged, &verifier.commands[0]));

        evidence.reset();
        std::fs::remove_file(root.join("unstaged.txt")).unwrap();
        assert_eq!(commit(staged.clone()).await.outcome, Outcome::Passed);
        assert_eq!(runs(), 2);
        // The next task: its own passes start empty, the content's stay.
        evidence.reset();
        write(&root, "unstaged.txt", "different\n");
        let again = commit(staged.clone()).await;
        let reused = last_check();
        assert_eq!(reused["tree"], staged);
        assert_eq!(reused["reuse_source"], "same_content");
        assert_eq!(again.outcome, Outcome::Passed);
        assert!(
            again
                .summary
                .contains("already passed on this exact content"),
            "{}",
            again.summary
        );
        assert_eq!(runs(), 2);
        // Changed content is tested again.
        write(&root, "a.txt", "two\n");
        git(&root, &["add", "--all"]);
        evidence.reset();
        assert_eq!(
            commit(git(&root, &["write-tree"])).await.outcome,
            Outcome::Passed
        );
        assert_eq!(runs(), 3);
    }

    fn write(root: &Path, path: &str, text: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn node_tests_use_the_lockfiles_manager_and_jests_related_tests() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "package.json", r#"{"scripts":{"test":"jest --ci"}}"#);
        write(root, "pnpm-lock.yaml", "");
        std::fs::create_dir(root.join("node_modules")).unwrap();
        assert_eq!(
            test_commands(root, &[PathBuf::from("src/a.ts")]),
            ["pnpm test -- --findRelatedTests src/a.ts"]
        );
        // Not only sources changed: the whole suite.
        assert_eq!(
            test_commands(
                root,
                &[PathBuf::from("src/a.ts"), PathBuf::from("jest.config.js")]
            )
            .len(),
            1
        );
        assert_eq!(
            test_commands(root, &[PathBuf::from("README.md")]),
            ["pnpm test"]
        );
        write(
            root,
            "package.json",
            r#"{"scripts":{"test":"vitest run && eslint ."}}"#,
        );
        assert_eq!(
            test_commands(root, &[PathBuf::from("src/a.ts")]),
            ["pnpm test"]
        );
    }

    #[test]
    fn pytest_runs_the_test_files_of_the_changed_modules() {
        let Some(python) = python_program() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "pytest.ini", "");
        write(root, "pkg/util.py", "");
        write(root, "pkg/other.py", "");
        write(root, "tests/test_util.py", "");
        write(root, ".venv/lib/test_util.py", "");
        assert_eq!(
            test_commands(root, &[PathBuf::from("pkg/util.py")]),
            [format!("{python} -m pytest -q tests/test_util.py")]
        );
        // A module without its own test file, or conftest: everything.
        for changed in ["pkg/other.py", "conftest.py"] {
            assert_eq!(
                test_commands(root, &[PathBuf::from(changed)]),
                [format!("{python} -m pytest -q")]
            );
        }
    }

    #[test]
    fn pytest_prefers_the_nearest_test_file_of_the_same_name() {
        let Some(python) = python_program() else {
            return;
        };
        let pytest = |root: &Path, changed: &str| test_commands(root, &[PathBuf::from(changed)]);
        // sympy: core/numbers.py and polys/numberfields/tests/test_numbers.py share a name.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "pytest.ini", "");
        write(root, "pkg/core/numbers.py", "");
        write(root, "pkg/core/tests/test_numbers.py", "");
        write(root, "pkg/polys/nf/tests/test_numbers.py", "");
        write(root, "pkg/sets/handlers/functions.py", "");
        write(root, "pkg/vector/tests/test_functions.py", "");
        write(root, "pkg/tensor/tests/test_functions.py", "");
        assert_eq!(
            pytest(root, "pkg/core/numbers.py"),
            [format!(
                "{python} -m pytest -q pkg/core/tests/test_numbers.py"
            )]
        );
        // Equally far namesakes all stay rather than widening to the whole suite.
        assert_eq!(
            pytest(root, "pkg/sets/handlers/functions.py"),
            [format!(
                "{python} -m pytest -q pkg/tensor/tests/test_functions.py pkg/vector/tests/test_functions.py"
            )]
        );
        // A tests/ tree mirroring src/: the matching subdirectory wins.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "pytest.ini", "");
        write(root, "src/app/a/util.py", "");
        write(root, "tests/a/test_util.py", "");
        write(root, "tests/b/test_util.py", "");
        assert_eq!(
            pytest(root, "src/app/a/util.py"),
            [format!("{python} -m pytest -q tests/a/test_util.py")]
        );
    }

    /// A verifier over a real workspace whose task created `scratch` with the file tools and
    /// then deleted it outside them (`rm` in the shell), after editing `edited`.
    fn verifier_with_deleted_scratch(
        root: &Path,
        data: &Path,
        edited: &[&str],
        scratch: &[&str],
    ) -> CommandVerifier {
        let store = crate::session::Store::open(data).unwrap();
        let workspace = Arc::new(Workspace::new(root.to_path_buf(), store).unwrap());
        workspace.begin().unwrap();
        for path in edited {
            let path = root.join(path);
            let before = std::fs::read_to_string(&path).unwrap();
            workspace
                .replace(&path, Some(&before), &format!("{before}\n# edited\n"))
                .unwrap();
        }
        for path in scratch {
            workspace
                .replace(&root.join(path), None, "print(1)\n")
                .unwrap();
            std::fs::remove_file(root.join(path)).unwrap();
        }
        CommandVerifier::new(
            root.to_path_buf(),
            Vec::new(),
            None,
            workspace,
            Arc::new(crate::safety::permission::LocalAuthorizer {
                mode: crate::safety::permission::Mode::Bypass,
                input: None,
            }),
        )
        .with_detection(true, Arc::new(|_| true))
    }

    #[tokio::test]
    async fn shell_scope_uses_the_task_snapshot_not_preexisting_changes() {
        let data = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write(&root, "existing.py", "preexisting");
        let snapshots = crate::session::snapshot::Snapshots::open(data.path(), &root)
            .await
            .unwrap();
        snapshots.snapshot("before").await.unwrap();
        let evidence = Arc::new(Evidence::default());
        let mut verifier = verifier_with_deleted_scratch(&root, data.path(), &[], &[])
            .with_evidence(evidence.clone())
            .with_snapshots(Some(snapshots));
        verifier.commands = vec!["git hash-object missing.py".into()];
        write(&root, "notes.md", "documentation");
        evidence.observe(
            "shell",
            &serde_json::json!({"command":"echo doc > notes.md"}),
            &Default::default(),
        );
        assert!(
            verifier
                .verify(CancellationToken::new())
                .await
                .unwrap()
                .is_none()
        );
        write(&root, "new.py", "changed");
        evidence.observe(
            "shell",
            &serde_json::json!({"command":"echo changed > new.py"}),
            &Default::default(),
        );
        let result = verifier
            .verify(CancellationToken::new())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.outcome, Outcome::Failed);
        assert!(verifier.failed_checks().contains("missing.py（失败）"));
    }

    #[tokio::test]
    async fn commit_retries_once_and_logs_the_invalidated_check() {
        let data = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        git(&root, &["init", "--quiet"]);
        write(&root, "a.py", "old");
        let ledger = data.path().join("checks.jsonl");
        let mut verifier = verifier_with_deleted_scratch(&root, data.path(), &["a.py"], &[])
            .with_evidence(Arc::new(Evidence::default()))
            .with_ledger(ledger.clone());
        verifier.detected = None;
        verifier.commands = vec!["echo generated > generated.txt".into()];
        let result = verifier
            .verify_commit(&[PathBuf::from("a.py")], None, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.outcome, Outcome::Passed);
        let rows = std::fs::read_to_string(ledger).unwrap();
        let statuses: Vec<_> = rows
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()["status"].clone())
            .collect();
        assert_eq!(statuses, ["invalidated", "passed"]);
    }

    #[tokio::test]
    async fn detached_writer_allows_checks_but_moved_writer_blocks_them() {
        let data = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let evidence = Arc::new(Evidence::default());
        let mut verifier = verifier_with_deleted_scratch(&root, data.path(), &[], &[])
            .with_evidence(evidence.clone());
        verifier.detected = None;
        verifier.commands = vec!["git hash-object missing.py".into()];
        for (id, detached, expected) in [(1, true, Outcome::Failed), (2, false, Outcome::NotRun)] {
            evidence.observe(
                "shell",
                &serde_json::json!({"command":"npm run dev","run_in_background":detached}),
                &crate::tools::ToolOutput {
                    content: format!("[background #{id}] running"),
                    ..Default::default()
                },
            );
            evidence.begin_task("next");
            let result = verifier
                .verify(CancellationToken::new())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(result.outcome, expected);
            if detached {
                assert!(verifier.failed_checks().contains("missing.py"));
                evidence.observe("edit", &serde_json::json!({}), &Default::default());
                assert!(verifier.failed_checks().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn a_check_that_keeps_changing_the_tree_cannot_pass() {
        let data = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        git(&root, &["init", "--quiet"]);
        write(&root, "a.py", "old");
        let evidence = Arc::new(Evidence::default());
        let mut verifier = verifier_with_deleted_scratch(&root, data.path(), &["a.py"], &[])
            .with_evidence(evidence.clone());
        verifier.commands = vec!["echo run >> runs.log".into()];
        let result = verifier
            .verify(CancellationToken::new())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.outcome, Outcome::NotRun);
        assert!(!evidence.passed(&verifier.commands[0]));
        let runs = std::fs::read(root.join("runs.log")).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&runs)
                .replace('\0', "")
                .matches("run")
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn shell_changes_recheck_even_without_a_new_file_tool_edit() {
        for edit_first in [true, false] {
            let data = tempfile::tempdir().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            write(&root, "a.py", "a = 1");
            let evidence = Arc::new(Evidence::default());
            let mut verifier = verifier_with_deleted_scratch(
                &root,
                data.path(),
                if edit_first { &["a.py"] } else { &[] },
                &[],
            )
            .with_evidence(evidence.clone());
            verifier.detected = None;
            write(&root, "required.py", "ok");
            verifier.commands = vec!["git hash-object required.py".into()];
            let verify = || verifier.verify(CancellationToken::new());
            if edit_first {
                assert_eq!(verify().await.unwrap().unwrap().outcome, Outcome::Passed);
                evidence.observe("read", &serde_json::json!({}), &Default::default());
                assert_eq!(verify().await.unwrap().unwrap().outcome, Outcome::Passed);
            }
            std::fs::remove_file(root.join("required.py")).unwrap();
            evidence.observe(
                "shell",
                &serde_json::json!({"command":"rm required.py"}),
                &Default::default(),
            );
            assert_eq!(verify().await.unwrap().unwrap().outcome, Outcome::Failed);
        }
    }

    #[test]
    fn deleted_scratch_files_do_not_widen_pytest_to_the_whole_suite() {
        let Some(python) = python_program() else {
            return;
        };
        // The files of pub-swe-sympy-24562: one module and its test edited, scratch scripts
        // created with the write tool and removed with `rm`.
        let data = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write(&root, "pytest.ini", "");
        write(&root, "pkg/numbers.py", "x = 1\n");
        write(
            &root,
            "pkg/tests/test_numbers.py",
            "def test_x():\n    pass\n",
        );
        let verifier = verifier_with_deleted_scratch(
            &root,
            data.path(),
            &["pkg/numbers.py", "pkg/tests/test_numbers.py"],
            &["_check_rational.py", "_env_check.py", "_install_pytest.py"],
        );
        assert_eq!(
            verifier.turn_commands(&verifier.changed().unwrap()),
            [format!("{python} -m pytest -q pkg/tests/test_numbers.py")]
        );
        // A project file the task deleted still scopes the run: its tests may now fail.
        std::fs::remove_file(root.join("pkg/numbers.py")).unwrap();
        assert_eq!(
            verifier.changed().unwrap(),
            [
                PathBuf::from("pkg/numbers.py"),
                PathBuf::from("pkg/tests/test_numbers.py")
            ]
        );
    }

    #[tokio::test]
    async fn a_task_that_only_left_deleted_scratch_files_is_not_verified() {
        let data = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write(&root, "pytest.ini", "");
        let verifier = verifier_with_deleted_scratch(&root, data.path(), &[], &["_probe.py"]);
        assert!(verifier.workspace.fingerprint().unwrap().is_some());
        assert!(
            verifier
                .verify(CancellationToken::new())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn deleted_scratch_files_do_not_widen_node_dotnet_or_java_tests() {
        let checks = |root: &Path, edited: &[&str], scratch: &[&str]| {
            let data = tempfile::tempdir().unwrap();
            let verifier = verifier_with_deleted_scratch(root, data.path(), edited, scratch);
            verifier.turn_commands(&verifier.changed().unwrap())
        };
        // Node: a non-source scratch file would run the whole suite, a source one would be
        // handed to jest as a missing path.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write(&root, "package.json", r#"{"scripts":{"test":"jest"}}"#);
        std::fs::create_dir(root.join("node_modules")).unwrap();
        write(&root, "src/a.ts", "export const a = 1;\n");
        assert_eq!(
            checks(&root, &["src/a.ts"], &["_probe.py", "_probe.js"]),
            ["npm test -- --findRelatedTests src/a.ts"]
        );
        // .NET: a scratch file outside every project would test the whole solution.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write(&root, "app.sln", "");
        write(&root, "src/Lib/Lib.csproj", "<Project/>");
        write(&root, "src/Lib/A.cs", "class A {}\n");
        write(
            &root,
            "tests/Lib.Tests/Lib.Tests.csproj",
            r#"<PackageReference Include="Microsoft.NET.Test.Sdk" />
               <ProjectReference Include="..\..\src\Lib\Lib.csproj" />"#,
        );
        assert_eq!(
            checks(&root, &["src/Lib/A.cs"], &["_probe.py"]),
            ["dotnet test tests/Lib.Tests/Lib.Tests.csproj"]
        );
        // Maven: a scratch file in the root module would test every module.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write(&root, "pom.xml", "");
        write(&root, "core/pom.xml", "");
        write(&root, "core/src/A.java", "class A {}\n");
        assert_eq!(
            checks(&root, &["core/src/A.java"], &["Probe.java"]),
            ["mvn test -q -pl core -am"]
        );
    }

    #[tokio::test]
    async fn ignored_and_documentation_files_neither_start_nor_widen_detected_checks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let initialized = std::process::Command::new("git")
            .arg("init")
            .arg("-q")
            .current_dir(&root)
            .status()
            .is_ok_and(|status| status.success());
        if !initialized {
            return;
        }
        write(&root, ".gitignore", ".local/\n");
        write(&root, "app.sln", "");
        write(&root, "src/Lib/Lib.csproj", "<Project/>");
        write(&root, "src/Lib/A.cs", "class A {}\n");
        write(
            &root,
            "tests/Lib.Tests/Lib.Tests.csproj",
            r#"<PackageReference Include="Microsoft.NET.Test.Sdk" />
               <ProjectReference Include="..\..\src\Lib\Lib.csproj" />"#,
        );
        write(&root, ".local/commit-msg.txt", "draft\n");
        write(&root, "docs/notes.md", "# notes\n");
        let cancel = CancellationToken::new();
        // An ignored scratch note or a document alone: nothing to verify, where both used
        // to run the whole solution's tests.
        for edited in [".local/commit-msg.txt", "docs/notes.md"] {
            let data = tempfile::tempdir().unwrap();
            let verifier = verifier_with_deleted_scratch(&root, data.path(), &[edited], &[]);
            assert_eq!(
                verifier.turn_commands(&verifier.changed().unwrap()),
                ["dotnet test"]
            );
            assert!(
                verifier.verify(cancel.clone()).await.unwrap().is_none(),
                "{edited}"
            );
        }
        // Next to a code change they do not widen the run to the whole suite.
        let data = tempfile::tempdir().unwrap();
        let verifier = verifier_with_deleted_scratch(
            &root,
            data.path(),
            &["src/Lib/A.cs", "docs/notes.md", ".local/commit-msg.txt"],
            &[],
        );
        let changed = verifier
            .affecting(verifier.changed().unwrap(), &cancel)
            .await;
        assert_eq!(changed, [PathBuf::from("src/Lib/A.cs")]);
        assert_eq!(
            verifier.turn_commands(&changed),
            ["dotnet test tests/Lib.Tests/Lib.Tests.csproj"]
        );
        // A commit of documentation only runs no checks.
        let verification = verifier
            .verify_commit(&[PathBuf::from("docs/notes.md")], None, cancel.clone())
            .await
            .unwrap();
        assert_eq!(verification.outcome, Outcome::Passed);
        assert!(verification.summary.is_empty());
        // Configured commands are the user's: they see every change.
        let configured = CommandVerifier::new(
            root.clone(),
            vec!["markdownlint docs".into()],
            None,
            verifier.workspace.clone(),
            Arc::new(crate::safety::permission::LocalAuthorizer {
                mode: crate::safety::permission::Mode::Bypass,
                input: None,
            }),
        );
        let paths = vec![
            PathBuf::from("docs/notes.md"),
            PathBuf::from(".local/commit-msg.txt"),
        ];
        assert_eq!(configured.affecting(paths.clone(), &cancel).await, paths);
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[tokio::test]
    async fn a_stuck_check_is_stopped_and_says_why() {
        let data = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = crate::session::Store::open(data.path()).unwrap();
        let workspace = Arc::new(Workspace::new(root.clone(), store).unwrap());
        let ledger = data.path().join("ledger.jsonl");
        let command = if cfg!(windows) {
            "Start-Sleep -Seconds 60"
        } else {
            "sleep 60"
        };
        let verifier = CommandVerifier::new(
            root.clone(),
            vec![command.into()],
            None,
            workspace,
            Arc::new(crate::safety::permission::LocalAuthorizer {
                mode: crate::safety::permission::Mode::Bypass,
                input: None,
            }),
        )
        .with_idle(Some(Duration::from_secs(2)))
        .with_ledger(ledger.clone());
        let started = Instant::now();
        let verification = verifier
            .verify_commit(&[PathBuf::from("a.txt")], None, CancellationToken::new())
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(30));
        assert_eq!(verification.outcome, Outcome::NotRun);
        assert!(
            verification.summary.contains("stalled, stopped")
                && verification.summary.contains("no activity"),
            "{}",
            verification.summary
        );
        let line = std::fs::read_to_string(&ledger).unwrap();
        assert!(line.contains("\"status\":\"stalled\""), "{line}");
    }

    #[test]
    fn dotnet_coalesces_only_large_selections_covered_by_the_default_solution() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let changed = [PathBuf::from("Core/A.cs")];
        write(root, "Core/Core.csproj", "<Project/>");
        for (n, k, merge) in [
            (11, 0, false),
            (11, 1, false),
            (11, 2, false),
            (11, 5, false),
            (11, 6, true),
            (11, 10, true),
            (20, 7, false),
            (20, 8, true),
        ] {
            let mut solution = String::from("<Solution><Folder Name=\"/Tests/\">");
            for i in 0..n {
                let path = format!("T{i}/T{i}.csproj");
                let reference = if i < k {
                    r#"<ProjectReference Include="../Core/Core.csproj" />"#
                } else {
                    ""
                };
                write(
                    root,
                    &path,
                    &format!("<Project><IsTestProject>true</IsTestProject>{reference}</Project>"),
                );
                solution.push_str(&format!(r#"<Project Path="{path}" />"#));
            }
            solution.push_str("</Folder></Solution>");
            write(root, "App.slnx", &solution);
            let commands = test_commands(root, &changed);
            if merge {
                assert_eq!(commands, ["dotnet test"], "{k}/{n}");
            } else if k == 0 {
                assert_eq!(commands, ["dotnet build Core/Core.csproj"]);
            } else {
                assert_eq!(commands.len(), k);
                assert_eq!(commands[0], "dotnet test T0/T0.csproj");
            }
        }
        write(
            root,
            "global.json",
            r#"{"test":{"runner":"Microsoft.Testing.Platform"}}"#,
        );
        assert_eq!(test_commands(root, &changed), ["dotnet test"]);
        let solution = std::fs::read_to_string(root.join("App.slnx")).unwrap();
        let project = r#"<Project Path="T0/T0.csproj" />"#;
        for replacement in [
            "",
            "<!-- <Project Path=\"T0/T0.csproj\" /> -->",
            r#"<Project Path="T0/T0.csproj"><Build Project="false" /></Project>"#,
            "<broken>",
        ] {
            write(root, "App.slnx", &solution.replace(project, replacement));
            let commands = test_commands(root, &changed);
            assert_eq!(commands.len(), 8);
            assert_eq!(commands[0], "dotnet test --project T0/T0.csproj");
        }
        std::fs::remove_file(root.join("App.slnx")).unwrap();
        write(root, "Root.csproj", "<Project/>");
        assert_eq!(test_commands(root, &changed).len(), 8);
        write(root, "App.slnx", &solution);
        assert_eq!(test_commands(root, &changed).len(), 8);
        std::fs::remove_file(root.join("Root.csproj")).unwrap();
        write(root, "Other.sln", "");
        assert_eq!(test_commands(root, &changed).len(), 8);
    }

    #[test]
    fn dotnet_tests_only_the_test_projects_that_reach_the_change() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "app.sln", "");
        write(root, "src/Lib/Lib.csproj", "<Project/>");
        write(root, "src/Other/Other.csproj", "<Project/>");
        write(
            root,
            "src/App/App.csproj",
            r#"<ProjectReference Include="..\Lib\Lib.csproj" />"#,
        );
        write(
            root,
            "tests/App.Tests/App.Tests.csproj",
            r#"<PackageReference Include="Microsoft.NET.Test.Sdk" />
               <ProjectReference Include="..\..\src\App\App.csproj" />"#,
        );
        // Lib is reached through App.
        assert_eq!(
            test_commands(root, &[PathBuf::from("src/Lib/A.cs")]),
            ["dotnet test tests/App.Tests/App.Tests.csproj"]
        );
        assert_eq!(
            test_commands(root, &[PathBuf::from("src/Other/B.cs")]),
            ["dotnet build src/Other/Other.csproj"]
        );
        assert_eq!(
            test_commands(root, &[PathBuf::from("Directory.Build.props")]),
            ["dotnet test"]
        );
    }

    #[test]
    fn each_xunit_v3_framework_package_marks_a_test_project_and_its_helpers_do_not() {
        let frameworks = [
            "xunit.v3",
            "xunit.v3.core",
            "xunit.v3.mtp-v1",
            "xunit.v3.mtp-v2",
            "xunit.v3.mtp-off",
            "xunit.v3.core.mtp-v1",
            "xunit.v3.core.mtp-v2",
            "xunit.v3.core.mtp-off",
            "xunit.v3.aot",
            "xunit.v3.aot.mtp-v2",
            "xunit.v3.core.aot",
            "xunit.v3.core.aot.mtp-v2",
        ];
        let helpers = [
            "xunit.v3.assert",
            "xunit.v3.extensibility.core",
            "xunit.v3.common",
            "xunit.v3.assert.aot",
            "xunit.v3.extensibility.core.aot",
        ];

        let cases = frameworks
            .iter()
            .map(|package| (*package, true))
            .chain(helpers.iter().map(|package| (*package, false)));

        for (package, is_test) in cases {
            let project = format!(r#"<PackageReference Include="{package}" />"#);
            assert_eq!(
                is_test_project(Path::new("."), Path::new("Checks.csproj"), &project),
                is_test,
                "{package}"
            );
        }
    }

    #[test]
    fn slnx_and_microsoft_testing_platform_projects_are_verified() {
        // The layout of a .NET 10 repository: a .slnx, MTP selected in global.json, and
        // the test framework added by tests/Directory.Build.props, not by each csproj.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "App.slnx", "<Solution/>");
        assert_eq!(detect(root), ["dotnet build"]);
        write(
            root,
            "global.json",
            r#"{"sdk":{"version":"10.0.100"},"test":{"runner":"Microsoft.Testing.Platform"}}"#,
        );
        write(root, "src/Lib/Lib.csproj", "<Project/>");
        write(root, "src/Other/Other.csproj", "<Project/>");
        write(
            root,
            "tests/Directory.Build.props",
            r#"<IsTestProject Condition="$(MSBuildProjectName.EndsWith('UnitTest'))">true</IsTestProject>
               <PackageReference Include="xunit.v3.mtp-v2" />"#,
        );
        write(
            root,
            "tests/Lib.UnitTest/Lib.UnitTest.csproj",
            r#"<ProjectReference Include="..\..\src\Lib\Lib.csproj" />
               <ProjectReference Include="..\Lib.TestSupport\Lib.TestSupport.csproj" />"#,
        );
        // A helper library under tests/ is no test project, though it references xUnit's
        // assertions and extensibility, whose package names start like the framework's.
        write(
            root,
            "tests/Lib.TestSupport/Lib.TestSupport.csproj",
            r#"<PackageReference Include="xunit.v3.assert" />
               <PackageReference Include="xunit.v3.extensibility.core" />
               <ProjectReference Include="..\..\src\Lib\Lib.csproj" />"#,
        );
        assert_eq!(
            test_commands(root, &[PathBuf::from("src/Lib/A.cs")]),
            ["dotnet test --project tests/Lib.UnitTest/Lib.UnitTest.csproj"]
        );
        assert_eq!(
            test_commands(root, &[PathBuf::from("src/Other/B.cs")]),
            ["dotnet build src/Other/Other.csproj"]
        );
        assert_eq!(
            test_commands(root, &[PathBuf::from("global.json")]),
            ["dotnet test"]
        );
    }

    /// Prints the checks chosen for a real repository: `COVE_VERIFY_ROOT=<dir>
    /// COVE_VERIFY_CHANGED=a.cs,b.cs cargo test --release --lib print_checks -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn print_checks_for_a_real_repository() {
        let root = PathBuf::from(std::env::var("COVE_VERIFY_ROOT").unwrap());
        let changed: Vec<PathBuf> = std::env::var("COVE_VERIFY_CHANGED")
            .unwrap_or_default()
            .split(',')
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .collect();
        println!("detect: {:?}", detect(&root));
        println!("tests:  {:?}", test_commands(&root, &changed));
    }

    #[test]
    fn java_tests_are_scoped_to_the_changed_modules() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "settings.gradle", "");
        write(root, "app/build.gradle", "");
        write(root, "libs/core/build.gradle", "");
        let changed = [
            PathBuf::from("app/src/main/java/A.java"),
            PathBuf::from("libs/core/src/B.java"),
        ];
        assert_eq!(
            test_commands(root, &changed),
            ["gradle :app:test :libs:core:test"]
        );
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "pom.xml", "");
        write(root, "core/pom.xml", "");
        assert_eq!(
            test_commands(root, &[PathBuf::from("core/src/A.java")]),
            ["mvn test -q -pl core -am"]
        );
        assert_eq!(
            test_commands(root, &[PathBuf::from("pom.xml")]),
            ["mvn test -q"]
        );
    }

    #[test]
    fn whole_test_runs_drop_the_build_check_and_python_compiles_only_changes() {
        let data = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write(&root, "Cargo.toml", "[package]\nname = \"a\"\n");
        write(&root, "a.py", "");
        let store = crate::session::Store::open(data.path()).unwrap();
        let verifier = CommandVerifier::new(
            root.clone(),
            vec![
                "cargo check --all-targets".into(),
                "python -m compileall -q .".into(),
            ],
            None,
            Arc::new(Workspace::new(root.clone(), store).unwrap()),
            Arc::new(crate::safety::permission::LocalAuthorizer {
                mode: crate::safety::permission::Mode::Bypass,
                input: None,
            }),
        )
        .with_detection(true, Arc::new(|_| true));
        assert_eq!(
            verifier.turn_commands(&[PathBuf::from("a.py"), PathBuf::from("src/lib.rs")]),
            ["python -m py_compile a.py", "cargo test"]
        );
        assert_eq!(
            verifier.turn_commands(&[PathBuf::from("src/lib.rs")]),
            ["cargo test"]
        );
    }

    fn output(code: i32, stdout: &str) -> process::CommandOutput {
        process::CommandOutput {
            code: Some(code),
            stdout: stdout.into(),
            stderr: String::new(),
            truncated: false,
            timed_out: false,
            stalled: None,
            encoding_warning: false,
        }
    }

    #[test]
    fn test_level_failures_are_read_only_from_complete_runs() {
        assert_eq!(
            Runner::of("python -m pytest -q a/test_x.py"),
            Some(Runner::Pytest)
        );
        assert_eq!(Runner::of("go test ./pkg/a"), Some(Runner::Go));
        for other in [
            "cargo test",
            "npm test",
            "python -m pytest -q && echo",
            "dotnet test",
        ] {
            assert_eq!(Runner::of(other), None, "{other}");
        }
        // The summary of pub-swe-sympy-24562's first check.
        let pytest = ".....F....\n=========================== short test summary info ===========================\n\
            FAILED sympy/core/tests/test_numbers.py::test_numpy_to_float - ValueError: co...\n\
            1 failed, 109 passed, 1 xfailed in 6.77s\n";
        let run = output(1, pytest);
        assert_eq!(
            failing_tests(Runner::Pytest, &run, true).unwrap(),
            ["sympy/core/tests/test_numbers.py::test_numpy_to_float"]
        );
        // Totals that do not match the lines (a summary cut off, `-rN`), an interrupted
        // collection or a timeout: no test-level answer.
        let short = "FAILED a.py::t - x\n2 failed, 3 passed in 1.0s\n";
        assert_eq!(failing_tests(Runner::Pytest, &output(1, short), true), None);
        let collection = "ERROR a/test_x.py - ImportError\n1 error in 0.2s\n";
        assert_eq!(
            failing_tests(Runner::Pytest, &output(2, collection), true),
            None
        );
        assert_eq!(
            failing_tests(Runner::Pytest, &output(2, collection), false).unwrap(),
            ["a/test_x.py"]
        );
        let mut slow = output(1, pytest);
        slow.timed_out = true;
        assert_eq!(failing_tests(Runner::Pytest, &slow, true), None);

        let go = "--- FAIL: TestA (0.00s)\n    a_test.go:9: boom\n    --- FAIL: TestA/sub (0.00s)\nFAIL\nFAIL\texample.com/m/a\t0.01s\nok  \texample.com/m/b\t0.01s\nFAIL\n";
        assert_eq!(
            failing_tests(Runner::Go, &output(1, go), true).unwrap(),
            ["example.com/m/a/TestA", "example.com/m/a/TestA/sub"]
        );
        let build = "FAIL\texample.com/m/a [build failed]\n";
        assert_eq!(failing_tests(Runner::Go, &output(1, build), true), None);
        let untraced = "panic: boom\nFAIL\texample.com/m/a\t0.01s\n";
        assert_eq!(failing_tests(Runner::Go, &output(1, untraced), true), None);
    }

    #[test]
    fn failures_in_test_files_the_task_created_are_always_new() {
        let before: BTreeSet<String> = ["t/test_a.py::test_old", "t/test_new.py::test_x"]
            .map(String::from)
            .into();
        let failing = [
            "t/test_a.py::test_old",
            "t/test_a.py::test_broke",
            "t/test_new.py::test_x",
        ]
        .map(String::from)
        .to_vec();
        let judged = Judged::split(
            Runner::Pytest,
            failing,
            &before,
            &["t/test_new.py".to_owned()],
        );
        assert_eq!(judged.old, ["t/test_a.py::test_old"]);
        assert_eq!(
            judged.new,
            ["t/test_a.py::test_broke", "t/test_new.py::test_x"]
        );
        assert!(judged.detail().contains("do not fix"));
        assert!(Runner::Pytest.baseline_possible(&["t/test_new.py".to_owned()]));
        assert!(!Runner::Pytest.baseline_possible(&["t/conftest.py".to_owned()]));
        assert!(!Runner::Go.baseline_possible(&["a/x_test.go".to_owned()]));
    }

    #[test]
    fn the_task_baseline_holds_before_texts_and_created_files() {
        let data = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write(&root, "a.py", "old\n");
        write(&root, "gone.py", "x\n");
        let gbk_before = b"\xc4\xe3\xba\xc3\n";
        std::fs::write(root.join("gbk.py"), gbk_before).unwrap();
        let store = crate::session::Store::open(data.path()).unwrap();
        let workspace = Workspace::new(root.clone(), store).unwrap();
        workspace.begin().unwrap();
        workspace
            .replace(&root.join("a.py"), Some("old\n"), "new\n")
            .unwrap();
        workspace
            .replace_bytes(&root.join("gbk.py"), Some(gbk_before), b"ascii\n")
            .unwrap();
        workspace.replace(&root.join("b.py"), None, "b\n").unwrap();
        workspace
            .replace(&root.join("_tmp.py"), None, "t\n")
            .unwrap();
        std::fs::remove_file(root.join("_tmp.py")).unwrap();
        let baseline = workspace.task_baseline().unwrap().unwrap();
        assert_eq!(
            baseline.files,
            [
                (PathBuf::from("a.py"), b"old\n".to_vec()),
                (PathBuf::from("gbk.py"), gbk_before.to_vec()),
            ]
        );
        assert_eq!(baseline.created, [PathBuf::from("b.py")]);
        // A project file the task changed and that is gone cannot be swapped back.
        workspace
            .replace(&root.join("gone.py"), Some("x\n"), "y\n")
            .unwrap();
        std::fs::remove_file(root.join("gone.py")).unwrap();
        assert!(workspace.task_baseline().unwrap().is_none());
    }

    #[tokio::test]
    async fn failures_that_predate_the_task_do_not_fail_verification() {
        let Some(python) = python_program() else {
            return;
        };
        let probe = std::process::Command::new(python)
            .args(["-m", "pytest", "--version"])
            .output();
        if !probe.is_ok_and(|probe| probe.status.success()) {
            return;
        }
        let data = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write(&root, "pytest.ini", "");
        write(&root, "conftest.py", "");
        let original = "def add(a, b):\n    return a + b\n\n\ndef legacy():\n    return 1\n";
        write(&root, "calc.py", original);
        write(
            &root,
            "tests/test_calc.py",
            "from calc import add, legacy\n\n\ndef test_add():\n    assert add(1, 2) == 3\n\n\ndef test_legacy():\n    assert legacy() == 2\n",
        );
        let store = crate::session::Store::open(data.path()).unwrap();
        let workspace = Arc::new(Workspace::new(root.clone(), store).unwrap());
        workspace.begin().unwrap();
        let verifier = CommandVerifier::new(
            root.clone(),
            Vec::new(),
            None,
            workspace.clone(),
            Arc::new(crate::safety::permission::LocalAuthorizer {
                mode: crate::safety::permission::Mode::Bypass,
                input: None,
            }),
        )
        .with_detection(true, Arc::new(|_| true));
        let checks = CheckPlan {
            commands: vec![format!("{python} -m pytest -q tests/test_calc.py")],
            ..Default::default()
        };
        // The change keeps add working; test_legacy failed before it.
        let kept = format!("{original}\n\ndef unused():\n    return 0\n");
        workspace
            .replace(&root.join("calc.py"), Some(original), &kept)
            .unwrap();
        let verification = verifier
            .run(&checks, true, false, None, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            verification.outcome,
            Outcome::Passed,
            "{}",
            verification.summary
        );
        assert!(
            verification.summary.contains("改动前就失败")
                && verification.summary.contains("test_legacy"),
            "{}",
            verification.summary
        );
        assert_eq!(std::fs::read_to_string(root.join("calc.py")).unwrap(), kept);
        // The commit gate does not compare.
        let commit = verifier
            .run(&checks, false, false, None, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(commit.outcome, Outcome::Failed);
        // Breaking add is a new failure; test_legacy is listed as unrelated.
        let broken = kept.replace("return a + b", "return a - b - 0");
        workspace
            .replace(&root.join("calc.py"), Some(&kept), &broken)
            .unwrap();
        let verification = verifier
            .run(&checks, true, false, None, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(verification.outcome, Outcome::Failed);
        let detail = &verification.detail;
        assert!(
            detail.contains("New failures (they pass before this task's changes; fix these): tests/test_calc.py::test_add\n")
                && detail.contains("do not fix them or change other code for them): tests/test_calc.py::test_legacy\n"),
            "{detail}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("calc.py")).unwrap(),
            broken
        );
    }
}
