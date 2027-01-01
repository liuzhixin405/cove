# Using extensions

English · [简体中文](extensions.zh-CN.md)

Suppose your team wants every pricing change to include a boundary test. Which extension do you need?

| What you want cove to do | Start with |
| --- | --- |
| Follow a repeatable checklist for discount rules | **Skill** — instructions the model loads when needed |
| Look up the current promotion in an internal service | **MCP** — a tool the model can call |
| Run a script at a specific point in the task | **Hook** — a command tied to an event |
| Share skills and tools as one package | **Plugin** — a manifest that groups extensions |

Extensions follow the same permission, cancellation and usage limits as built-in tools. A skill can tell the model **how** to run a test. It cannot grant permission to run it.

This guide covers the `extensions` object and its model tools. For `hooks.json`, plugins under `<data_dir>/plugins/`, the skill marketplace and project trust, see the [technical reference](reference.md#extensions-skills-plugins-hooks-mcp-and-project-trust). `<data_dir>` defaults to `~/.cove`.

## 1. Configuration and trust

Put `extensions` in the user configuration file specified by `--config <file>` or `COVE_CONFIG`, otherwise `<data_dir>/config.json`. The project file `.cove.json` cannot declare `extensions`.

```json
{
  "provider": { "name": "openai", "base_url": "https://api.example.com/v1" },
  "model": "your-model",
  "extensions": {
    "skills": ["./skills"],
    "mcp": {
      "docs": {
        "command": "your-stdio-mcp-server",
        "args": ["--stdio"],
        "env": ["DOCS_API_TOKEN"],
        "tools": ["search", "fetch"],
        "timeout_seconds": 30
      },
      "remote-docs": {
        "type": "http",
        "url": "https://mcp.example.com/mcp",
        "tools": ["search"]
      }
    },
    "hooks": [
      {
        "name": "before-code",
        "event": "before_tool",
        "command": "your-validation-command",
        "timeout_seconds": 10
      }
    ],
    "plugins": ["./local-plugin/plugin.json"]
  }
}
```

Relative paths resolve from the configuration file's directory, or the manifest directory for locally registered plugins. Unknown JSON fields inside `extensions` are errors. Limits: 32 plugins, 32 skill roots, 16 MCP servers and 64 hooks.

```powershell
.\target\release\cove.exe --config D:\config\cove.json --cwd D:\project --trust-extensions
```

- `--trust-extensions` (or `/config trust` for the current project followed by a restart) allows the configured extensions to request execution. It does not replace per-call permission checks.
- In `default` mode, starting a process still requires approval in a real terminal. `-p` does not read approvals. For unattended operation, explicitly pass `--permission auto`.
- `plan` (read-only) mode starts neither MCP nor hooks. A server cannot authorize itself by declaring `readOnlyHint`.
- MCP and hooks inherit only basic environment variables by default, including PATH, system, temporary and home directories, and locale settings. They do not receive model API keys. MCP `env` lists environment variable names to forward explicitly. Missing variables cause errors. Never put keys in arguments or command strings.
- Extension processes run with host privileges, **not in a sandbox**. Their side effects are outside file-tool rollback. Tool output, skill instructions, memory and plugin content are untrusted data and cannot grant permissions.

## 2. MCP: discover tools on demand instead of injecting every schema

The model sees a single `mcp` entry point. Servers do not start by default. cove connects on first use:

```json
{"action":"servers"}
{"action":"tools","server":"docs"}
{"action":"call","server":"docs","tool":"search","arguments":{"query":"example"}}
{"action":"resources","server":"docs"}
{"action":"read","server":"docs","uri":"docs://guide"}
```

- `servers` returns only configuration metadata. It starts no processes and incurs no charges. The `mcp` tool description stays fixed. The model uses `action=tools` to fetch the current list. Large lists return names first. Pass `tool` to get a specific definition. If the response contains `next_offset`, use it as the next request's `offset`, concatenate `json_fragment` values in order and then parse them.
- `extensions.mcp` exposes and calls only tools on the `tools` allowlist. An empty allowlist permits no tool calls. Servers in top-level `mcp_servers` expose all tools, still subject to approval for each call. Resource operations also require process or network authorization.
- Transports: `type` can be `stdio` (default, with `command` and `args`), `http` (Streamable HTTP, also `streamable_http`) or `sse` (legacy HTTP+SSE). The latter two use `url`. stdio uses the official `rmcp` SDK. HTTP and SSE use cove's HTTP client, support `Mcp-Session-Id`, JSON and SSE responses, and send DELETE on close. Tool lists are not cached. Explicit connection or enumeration fetches them; tool calls and resource operations do not trigger `tools/list`.
- `extensions.mcp` requests default to 30 seconds (range 1–120). Each incoming message is limited to 1 MiB. Discovery stops at 16 pages or 256 entries. Output retains up to 32 KiB and marks truncation explicitly.
- Operations on one server run serially. Disconnects, cancellation and timeouts close the connection and clean up its process tree. cove reconnects once after a disconnect. Further attempts require `/mcp connect <name>`. **Failed calls are never retried automatically.**
- On Windows, cove's gated stdio host joins a Job Object before it can start third-party processes. Unix uses a separate process group. Disabling a server or plugin or closing the session explicitly cleans up connections.
- For OAuth-enabled HTTP servers such as Atlassian's Jira/Confluence MCP, `/mcp login <name>` opens browser authorization. cove discovers the authorization server from a 401 response, registers a client dynamically and receives the PKCE authorization code on a temporary port at `127.0.0.1` within five minutes. Tokens live in `<data_dir>/mcp-oauth/`, inaccessible to tools, and refresh automatically before expiry. If a server rejects a token, cove tries one refresh before asking you to log in again. `/mcp logout <name>` deletes the token.
- Sampling, elicitation, background tasks and input round trips are unsupported. If the server returns a background task or requests additional input, cove stops explicitly rather than claiming success. Killing a local process does not guarantee rollback of remote effects.
- Failure handling depends on whether the tool might have executed:
  - A server rejection with JSON-RPC error -32601 (method not found) or -32602 (invalid parameters, e.g. unknown tool) means no execution. The model receives an ordinary failure and the task continues.
  - Startup or initialization (`initialize`) failed: no tool has run yet. The model receives an ordinary failure unless the local server process cannot be stopped, in which case the outcome is uncertain.
  - Timeout: the remote tool may have run. The model receives a failure and instructions to verify the effects with read-only checks before deciding whether to retry. The task continues.
  - Stream interruptions and other errors, including server internal errors such as -32603, may have side effects. cove starts recovery for an uncertain call. Inspect the result and use `/resolve` rather than relying on the model to retry.

Management commands: `/mcp` (equivalent to `/config mcp`) accepts `[list]`, `connect <name>`, `disconnect <name|all>`, `login <name>`, `logout <name>` and `read <server> <uri>`. `/mcp` lists each server's transport, address, connection and login status in the interface language. If no servers are configured, it shows a setup example. For servers needing login, it shows the `/mcp login` command to run.

## 3. Skills: load only when needed

Directories listed in `extensions.skills` (“configured roots”) use this common layout:

```text
skills\
  coding\
    SKILL.md
    references\
      testing.txt
```

Example skill:

```markdown
---
name: coding
description: Inspect code, preserve user changes, and run focused checks.
---
Read relevant files before editing. Never claim unrun tests passed.
```

Model tool:

```json
{"action":"list"}
{"action":"load","name":"coding"}
{"action":"read","name":"coding","path":"references/testing.txt"}
```

Discovery provides only names, descriptions and origins rather than injecting every skill body into the prompt. Plugin skill names are namespaced, e.g. `my-plugin/coding`. Bodies and resources load on demand without running scripts. Resource paths must stay inside the skill directory. Disabled skills disappear from the list and cannot be loaded.

Built-in skill display names and descriptions follow the interface language. Command names stay fixed. The built-in skill index and instructions sent to the model always use English. User and plugin skills are not translated.

Configured roots have stricter requirements than other skill directories. YAML frontmatter is mandatory. Names must contain 1–64 ASCII letters, digits, underscores or hyphens. Descriptions must be nonempty and at most 1024 bytes. Duplicate names within a layer, invalid metadata and out-of-bounds resources produce explicit errors. Scans are limited to depth 4 and 4096 directory entries. All sources together support at most 256 skills and each file is limited to 64 KiB.

See the [technical reference](reference.md) for precedence among built-in skills, plugins, `~/.claude/skills`, `<data_dir>/skills` and the project's `.claude/skills` and `.cove/skills`. In interactive mode, cove checks modification times in all these directories, including configured roots, before reading input (at most once per second). Adding, editing or deleting skills requires no restart.

## 4. Long-term memory: notes with sources, not automatic facts

The `memory` tool supports `list/search/read/add/update/delete`. Specify `scope` on every call:

```json
{"action":"search","scope":"project","query":"test"}
{"action":"add","scope":"project","title":"Test entry point","content":"Use cargo test","source":"Explicit user instruction; verify by running it"}
{"action":"read","scope":"project","id":"returned-id"}
{"action":"update","scope":"project","id":"returned-id","title":"Revised","content":"cargo test --locked","source":"Latest verification record"}
{"action":"delete","scope":"project","id":"returned-id"}
```

- `project` isolates notes by canonical workspace path. `global` shares them across projects using the same data root.
- Each note needs a title, body and source. Limits: 25 KiB for the body, 256 bytes for the title, 1024 bytes for the source, 256 bytes per query, and 256 notes totaling at most 300 KiB per scope. Suspected secrets are rejected.
- Writes and deletions use the standard permission checks. `plan` mode cannot change memory. Cross-process locking prevents concurrent projects from overwriting global notes.
- See “Memory” in the [technical reference](reference.md) for retrieval, injection into new tasks, automatic extraction at task end and dream consolidation. Notes are attached to user messages, not the system prompt, and marked as possibly outdated notes rather than instructions. Notes are not evidence of verification. Memory lives in the private data root, unencrypted and outside workspace file checkpoints.

Manage memory manually without calling a model:

```text
/memory [list|add [global] <text>|remove <id>|search <query>|stats|source <id>|dream [status|run]]
/config memory {"action":"list","scope":"project"}
```

`/memory` is an exact alias for `/config memory`.

## 5. Hooks: synchronous, bounded and auditable, without blind retries

Events in `extensions.hooks`:

| Event | When it runs |
| --- | --- |
| `session_start` | First task during this visit to a session; management commands do not trigger it |
| `task_start` | After a new user task is saved; not repeated on continuation |
| `before_tool` | After saving the intent but before calling the tool |
| `after_tool` | After saving the actual tool result |
| `task_end` | Each time a task or continuation returns, with the actual outcome; no new process starts after cancellation |
| `session_end` | When switching away, creating another session or exiting a started session visit; at most once |

`before_tool` and `after_tool` accept an optional `matcher` to run only for matching tools. It is a case-insensitive whole-word regular expression over tool names. Empty or `*` matches all. Claude Code tool names are accepted.

Hooks run in the task workspace using the shell executor. The `COVE_HOOK_INPUT` environment variable supplies JSON:

```json
{
  "version": 1,
  "event": "before_tool",
  "session_id": "...",
  "request": "Current user request",
  "detail": {
    "id": "tool-call-id",
    "name": "edit",
    "input": {}
  }
}
```

`detail` depends on the event. `after_tool` includes the tool ID, name and failure flag. `task_end` includes the actual error or `null`. No authentication headers or model API keys are included. Input is limited to 64 KiB.

Exit code 0 with empty stdout means success. Alternatively, return strict JSON:

```json
{"decision":"allow","message":"Checks complete"}
```

A `decision` of `deny`, nonzero exit, invalid JSON, timeout, output truncation or encoding error stops further execution. Write diagnostics to stderr. Arbitrary stdout is not treated as a new prompt. Each output stream is limited to 32 KiB. Timeouts range from 1 to 120 seconds (default 30). SessionEnd has a total limit of 10 seconds.

Execution intent is saved before hook side effects. cove retains up to 128 recent run records, keeping those tied to the currently pending tool. Completion records bind to tool call IDs, so continuing after approval is denied does not repeat a completed before hook. If an after hook fails, the tool result is already saved and continuation does not rerun the tool.

Failures and crashes may leave side effects. Check them first:

```text
/hooks
/hooks resolve <hook-run-id>
```

`/hooks` is shorthand for `/config hooks`.

Resolution acknowledges only that you checked the uncertain outcome. **It neither declares success nor reruns the hook.** If the tool outcome is also uncertain, separately use `/resolve <tool-call-id> executed|not-run`. Do not start unmanaged remote background jobs from hooks. If the CLI is killed or the system crashes, SessionEnd is not guaranteed to have run. Unknown state persists across restarts.

Hooks in `<data_dir>/hooks.json` (Claude Code-compatible format) behave differently. Failure does not pause the task for `/config hooks resolve`. A `PreToolUse` error blocks that call. See the [technical reference](reference.md).

## 6. Local manifest plugins

Plugins under `<data_dir>/plugins/<name>/` (`manifest.json` or `.claude-plugin/plugin.json`) provide skills and `commands/*.md` slash commands, as described in the [technical reference](reference.md). You can also combine skills, MCP and hooks in a version 1 manifest:

```json
{
  "version": 1,
  "name": "my-plugin",
  "skills": ["./skills"],
  "mcp": {
    "docs": {
      "command": "your-mcp-server",
      "tools": ["search"]
    }
  },
  "hooks": []
}
```

Manifest plugins can only combine skills, MCP and hooks. They cannot recursively install plugins or load native dynamic libraries. Plugin skill directories must stay inside the manifest directory. Names use the plugin prefix, e.g. `my-plugin/docs`.

```text
/plugins
/plugins install D:\plugins\my-plugin\plugin.json
/plugins disable my-plugin
/plugins enable my-plugin
/plugins uninstall my-plugin
```

`/plugins` is shorthand for `/config plugins`.

`install <manifest-path>` **registers a local manifest** (up to 32). It validates and saves the source path without copying, downloading or running code. Loading happens on restart. Keep the source readable. Disabling a plugin persists, immediately blocks new calls and closes MCP connections. Enabling never bypasses trust or approval. Uninstalling only removes local registration and disables loaded capabilities; it does not delete your plugin directory. Remove plugins listed under `extensions.plugins` directly from the configuration file. The unregister command does not edit your user configuration.

Startup validates configured manifests and skill metadata. Missing or damaged sources produce an explicit error rather than an apparently successful empty list. Repair the source or remove the configuration entry or local registration.

## 7. Enabling and disabling

```text
/config
/config skills
/config mcp
/config hooks
/config skills disable coding
/mcp disable docs
/hooks disable before-code
```

Use the corresponding `enable` command to restore access. State is saved in `extensions.json` under the private data root and takes effect immediately for loaded capabilities. New MCP servers, hooks and registered plugins require a restart. New or edited skill files do not.
