//! Single source of truth for static and input-conditional tool capabilities.
//!
//! Every tool offered to the model must have an explicit [`ToolMeta`] entry here (no
//! `Default` implementation: adding a field forces every tool's policy to be decided at
//! compile time, and the completeness test verifies every registered `ToolDefinition`).

use serde_json::Value;

/// How a tool call can affect state outside its return value.
#[derive(Clone, Copy)]
pub enum EffectClass {
    /// Reads files, search indices, web pages or status; changes nothing.
    ReadOnly,
    /// Updates in-session interactive or planning state (`question`, `todo`, `plan_mode`);
    /// never touches workspace files or invalidates passed verification checks.
    SessionOnly,
    /// Depends on the call's JSON arguments (`shell`, `agent`, `memory`, `mcp`, `browser`).
    Conditional {
        /// Whether a workspace git snapshot should precede this call.
        snapshot: fn(&Value) -> bool,
        /// Whether the call can change workspace files or invalidate verification passes.
        invalidates_checks: fn(&Value) -> bool,
    },
    /// Changes workspace files, worktrees or external state.
    Mutating,
}

/// Complete capability contract of one model-facing tool.
pub struct ToolMeta {
    pub name: &'static str,
    pub effect: EffectClass,
    pub concurrent: bool,
    pub keep_head: bool,
    pub output_tokens: usize,
    /// Exempt from repeated-call loop detection (`read`, `question`, etc.).
    pub loop_exempt: bool,
    /// Tracked for repeated identical read output (`guard.rs`).
    pub idempotent_probe: bool,
    /// Never masked out to disk when context grows (`tool_output.rs`).
    pub keep_in_context: bool,
    /// Safe to re-queue as `Planned` when an interrupted session resumes (`app/mod.rs`).
    pub replay_on_interrupt: bool,
    /// Counts unconditionally as forward progress because the user answered (`progress.rs`).
    pub user_interaction: bool,
    /// Neutral bookkeeping in `explore` sub-agents (`explore.rs`).
    pub explore_neutral: bool,
    /// Claude Code compatible hook matcher aliases (`hooks.rs`).
    pub hook_aliases: &'static [&'static str],
}

fn shell_mutates(input: &Value) -> bool {
    input
        .get("command")
        .and_then(Value::as_str)
        .is_none_or(|command| !crate::session::snapshot::read_only_shell(command))
}

fn agent_mutates(input: &Value) -> bool {
    if let Some(mode) = input.get("mode").and_then(Value::as_str) {
        return !mode.trim().eq_ignore_ascii_case("read");
    }
    let kind = input
        .get("type")
        .or_else(|| input.get("agent_type"))
        .or_else(|| input.get("subagent_type"))
        .and_then(Value::as_str);
    match kind {
        Some(kind) => !matches!(
            kind.trim().to_ascii_lowercase().as_str(),
            "read" | "explore" | "plan" | "review" | "verify"
        ),
        // `WithSubAgent::resolve_type` defaults `(None, None)` to `"general"` (editing).
        None => true,
    }
}

fn memory_mutates(input: &Value) -> bool {
    matches!(
        input.get("action").and_then(Value::as_str),
        Some("add" | "update" | "delete")
    )
}

fn mcp_mutates(input: &Value) -> bool {
    matches!(input.get("action").and_then(Value::as_str), Some("call"))
}

fn browser_mutates(input: &Value) -> bool {
    matches!(
        input.get("action").and_then(Value::as_str),
        Some("screenshot")
    )
}

fn never(_input: &Value) -> bool {
    false
}

fn always(_input: &Value) -> bool {
    true
}

pub const REGISTRY: &[ToolMeta] = &[
    ToolMeta {
        name: "read",
        concurrent: true,
        keep_head: true,
        output_tokens: 6000,
        effect: EffectClass::ReadOnly,
        loop_exempt: true,
        idempotent_probe: true,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &["Read"],
    },
    ToolMeta {
        name: "glob",
        concurrent: true,
        keep_head: true,
        output_tokens: 4000,
        effect: EffectClass::ReadOnly,
        loop_exempt: true,
        idempotent_probe: true,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &["Glob"],
    },
    ToolMeta {
        name: "grep",
        concurrent: true,
        keep_head: true,
        output_tokens: 6000,
        effect: EffectClass::ReadOnly,
        loop_exempt: true,
        idempotent_probe: true,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &["Grep"],
    },
    ToolMeta {
        name: "repo_map",
        concurrent: true,
        keep_head: true,
        output_tokens: 4000,
        effect: EffectClass::ReadOnly,
        loop_exempt: true,
        idempotent_probe: true,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "write",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::Mutating,
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &["Write"],
    },
    ToolMeta {
        name: "edit",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::Mutating,
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &["Edit", "MultiEdit"],
    },
    ToolMeta {
        name: "shell",
        concurrent: false,
        keep_head: false,
        output_tokens: 3000,
        effect: EffectClass::Conditional {
            snapshot: shell_mutates,
            invalidates_checks: shell_mutates,
        },
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &["Bash", "bash", "PowerShell"],
    },
    ToolMeta {
        name: "shell_task",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::ReadOnly,
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "todo",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::SessionOnly,
        loop_exempt: true,
        idempotent_probe: false,
        keep_in_context: true,
        replay_on_interrupt: true,
        user_interaction: false,
        explore_neutral: true,
        hook_aliases: &["TodoWrite"],
    },
    ToolMeta {
        name: "question",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::SessionOnly,
        loop_exempt: true,
        idempotent_probe: false,
        keep_in_context: true,
        replay_on_interrupt: true,
        user_interaction: true,
        explore_neutral: true,
        hook_aliases: &["AskUserQuestion"],
    },
    ToolMeta {
        name: "ask_user",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::SessionOnly,
        loop_exempt: true,
        idempotent_probe: false,
        keep_in_context: true,
        replay_on_interrupt: true,
        user_interaction: true,
        explore_neutral: true,
        hook_aliases: &["AskUserQuestion"],
    },
    ToolMeta {
        name: "skill",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::ReadOnly,
        loop_exempt: true,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: true,
        hook_aliases: &["Skill"],
    },
    ToolMeta {
        name: "memory",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::Conditional {
            snapshot: never,
            invalidates_checks: memory_mutates,
        },
        loop_exempt: true,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: true,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "mcp",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::Conditional {
            snapshot: mcp_mutates,
            invalidates_checks: mcp_mutates,
        },
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "web_fetch",
        concurrent: false,
        keep_head: false,
        output_tokens: 3000,
        effect: EffectClass::ReadOnly,
        loop_exempt: true,
        idempotent_probe: true,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &["WebFetch"],
    },
    ToolMeta {
        name: "web_search",
        concurrent: false,
        keep_head: false,
        output_tokens: 3000,
        effect: EffectClass::ReadOnly,
        loop_exempt: true,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &["WebSearch"],
    },
    ToolMeta {
        name: "draw_image",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::Mutating,
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "browser",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::Conditional {
            snapshot: browser_mutates,
            invalidates_checks: browser_mutates,
        },
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "agent",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::Conditional {
            snapshot: agent_mutates,
            invalidates_checks: always,
        },
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &["Task", "Agent"],
    },
    ToolMeta {
        name: "agent_control",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::SessionOnly,
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "execute_plan",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::Mutating,
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "worktree",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::Mutating,
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "exit_worktree",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::Mutating,
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "regression",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::ReadOnly,
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "check",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::ReadOnly,
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "plan_mode",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::SessionOnly,
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: true,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "exit_plan_mode",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::SessionOnly,
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: true,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "project_rules",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::SessionOnly,
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "task",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::SessionOnly,
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "task_list",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::ReadOnly,
        loop_exempt: true,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "task_get",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::ReadOnly,
        loop_exempt: true,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "task_output",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::ReadOnly,
        loop_exempt: true,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "task_update",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::SessionOnly,
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "task_stop",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::SessionOnly,
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "team_create",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::Mutating,
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "team_delete",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::SessionOnly,
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "send_message",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::SessionOnly,
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "brief",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::ReadOnly,
        loop_exempt: true,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
    ToolMeta {
        name: "sleep",
        concurrent: false,
        keep_head: false,
        output_tokens: 4000,
        effect: EffectClass::SessionOnly,
        loop_exempt: false,
        idempotent_probe: false,
        keep_in_context: false,
        replay_on_interrupt: false,
        user_interaction: false,
        explore_neutral: false,
        hook_aliases: &[],
    },
];

pub fn of(name: &str) -> Option<&'static ToolMeta> {
    REGISTRY.iter().find(|meta| meta.name == name)
}

/// True when `name` is unconditionally read-only or session-only (never changes workspace
/// files, never counts as `did_work`, never invalidates passed verification checks).
pub fn non_mutating_tool(name: &str) -> bool {
    of(name).is_some_and(|meta| {
        matches!(
            meta.effect,
            EffectClass::ReadOnly | EffectClass::SessionOnly
        )
    })
}

/// Whether `name(input)` can change workspace files and must be preceded by a snapshot.
pub fn needs_snapshot(name: &str, input: &Value) -> bool {
    match of(name).map(|meta| meta.effect) {
        Some(EffectClass::ReadOnly | EffectClass::SessionOnly) => false,
        Some(EffectClass::Mutating) => true,
        Some(EffectClass::Conditional { snapshot, .. }) => snapshot(input),
        // Like `invalidates_checks`: an unknown tool may change files.
        None => true,
    }
}

/// Whether `name(input)` invalidates previously passed verification checks when not a shell line.
pub fn invalidates_checks(name: &str, input: &Value) -> bool {
    match of(name).map(|meta| meta.effect) {
        Some(EffectClass::ReadOnly | EffectClass::SessionOnly) => false,
        Some(EffectClass::Mutating) => true,
        Some(EffectClass::Conditional {
            invalidates_checks, ..
        }) => invalidates_checks(input),
        // Unknown test/custom executors are conservatively treated as invalidating.
        None => true,
    }
}

pub fn loop_exempt(name: &str) -> bool {
    of(name).is_some_and(|meta| meta.loop_exempt)
}

pub fn idempotent_probe(name: &str) -> bool {
    of(name).is_some_and(|meta| meta.idempotent_probe)
}

pub fn keep_in_context(name: &str) -> bool {
    of(name).is_some_and(|meta| meta.keep_in_context)
}

pub fn replay_on_interrupt(name: &str) -> bool {
    of(name).is_some_and(|meta| meta.replay_on_interrupt)
}

pub fn user_interaction(name: &str) -> bool {
    of(name).is_some_and(|meta| meta.user_interaction)
}

pub fn explore_neutral(name: &str) -> bool {
    of(name).is_some_and(|meta| meta.explore_neutral)
}

pub fn hook_aliases(name: &str) -> &'static [&'static str] {
    of(name).map_or(&[], |meta| meta.hook_aliases)
}
