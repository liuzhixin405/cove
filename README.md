# cove

English · [简体中文](README.zh-CN.md)

**One task. Two implementations. The same tests.**

cove is a coding agent for your terminal. Not sure which approach to take? Run `/race` to have two agents build competing solutions in separate worktrees. Compare test results, lines changed and cost before choosing which patch to apply.

**[Download the latest release ↗](https://github.com/liuzhixin405/cove/releases/latest)** — No Rust toolchain or compilation required. Download the executable for your platform:

[Windows x64 (.exe)](https://github.com/liuzhixin405/cove/releases/latest/download/cove-x86_64-pc-windows-msvc.exe) · [macOS Apple silicon](https://github.com/liuzhixin405/cove/releases/latest/download/cove-aarch64-apple-darwin) · [macOS Intel](https://github.com/liuzhixin405/cove/releases/latest/download/cove-x86_64-apple-darwin) · [Linux x64](https://github.com/liuzhixin405/cove/releases/latest/download/cove-x86_64-unknown-linux-gnu)

[Installation](#installation) · [First run](#first-run) · [Permissions](#permissions-and-safety) · [Local models](#configuration) · [Technical reference](docs/reference.md)

> **“The discount starts at $100. Why am I paying full price on a $100 order?”**
>
> The fix is one character: `>` becomes `>=`. The interesting part is proving that $99 still costs $99, $100 now costs $90, and the next discount rule won’t break either case.

![cove fixing the $100 discount boundary and running two tests](docs/assets/demo-en.gif)

<sub>Condensed terminal replay with a local mock model. cove edits a real Python file and runs the tests. [Original uncut demo in Chinese](docs/assets/demo.gif).</sub>

## When the agent says “fixed”

**Check the evidence.** cove picks builds and tests based on what changed. When a check fails, the model gets the actual error output and up to three rounds to fix it. For pytest and `go test`, cove distinguishes new failures from tests that were already failing. If the same command passed on the same content, cove can reuse that result at the end of the task and before a commit.

**Now change the requirements.** Members get their own discount. Should you add a condition to the existing function or split the discounts into separate rules? Start on a Git branch with a clean working tree:

```text
/race Members get 15% off. Don't stack it with the 10% discount on orders of $100 or more. Apply the better deal and add boundary tests.
```

If both pass, compare the patches. Which touches less code? Which would make coupons easier to add next month? If cove can’t find a verification command, it marks the result **unverified**, not passed.

After 12 consecutive rounds without changes or new information, cove stops and lists recurring errors. To see what the attempt cost, use `/usage` for session totals, including cache reads and writes.

## Installation

Use the direct links above or pick your executable under **Assets** on [GitHub Releases](https://github.com/liuzhixin405/cove/releases/latest). Skip the `Source code` archives.

- **Windows:** Rename the file to `cove.exe` and move it to a directory on your `PATH`.
- **macOS / Linux:** Rename the file to `cove`, run `chmod +x cove` in the download directory, then move it to a directory on your `PATH`.

Open a new terminal and run `cove --version` to check your installation. [All releases](https://github.com/liuzhixin405/cove/releases) · [Build from source](docs/reference.md#build)

## First run

> [!IMPORTANT]
> Running `cove` without a permission setting starts in `bypass`, which runs most actions without approval. Start in read-only `plan` mode below, then enable edits when you’re ready. Shell commands run with your system privileges, without a sandbox.

1. Start cove in your project:

   ```powershell
   cd D:\my-project
   cove --permission plan
   ```

2. On first launch, the setup wizard asks you to choose a provider, confirm the endpoint and model, and enter an API key. Settings go in `%USERPROFILE%\.cove\config.json`. Run `/config setup` to start over.
3. Find the code and its tests before allowing edits. In a checkout service, that might look like this:

   ```text
   Where do we calculate discounts? Do the tests cover an order of exactly $100?
   /mode default
   Add tests for $99 and $100. Reproduce the failure, then fix the discount. Leave unrelated files alone.
   /diff
   ```

`/mode default` allows direct edits inside the project and asks before certain higher-risk actions. To keep the testing convention for future tasks, enter `/rules add Write boundary tests before changing pricing logic`. cove saves the rule in `.cove/rules.md` and uses it in pre-commit AI reviews too.

Switch languages with `/config language en` or `/config language zh` without restarting. If the model doesn’t connect, run `cove --doctor` to check configuration, credentials and connectivity.

## Common tasks

Type `/` for all commands, or `/help <command>` for details.

| Goal | How |
| --- | --- |
| Attach files or screenshots | Type `@path` (Tab completes paths), drag images into the terminal or press Alt+V on Windows to paste an image |
| Insert a line break without sending | Ctrl+Enter, Shift+Enter or Alt+Enter; use Ctrl+J if the terminal cannot distinguish Ctrl+Enter |
| Add instructions mid-task | Type normally to send them at the next step, or prefix with `!` to interrupt the current response immediately |
| Stop the current task | Press Esc twice or Ctrl+C |
| Skip final checks | Press Ctrl+S during final verification or review |
| Check progress, background commands and subagents | Alt+M toggles the task panel |
| Pick up where you left off | Type `continue` or `/continue` |
| Inspect changes | `/diff` |
| Undo | `/undo` lists checkpoints, `/undo #n` previews one, `/undo confirm` restores it. Files identified as externally modified in this session remain protected from undo even after rereading and editing them |
| Commit | `/commit message` runs verification and AI review first. Problems block the commit. `--no-review` skips review. Never pushes |
| Manage rules and preferences | `/rules` lists them; `/rules add <rule>` and `/rules add global <preference>` add them |
| Recover a session | `/resume`: type to filter, Enter to resume, Tab to preview, Ctrl+R to rename |
| Change topics | `/handoff` summarizes the work for a new session. In an empty session it suggests `/resume` to recover previous tasks. `/back` returns to the previous session; `/new` starts fresh |
| Review questions and answers | `/turns` shows only each turn's question and conclusion |
| See full tool output | `/expand`, or `/expand 3` for `#3` |
| Check costs | `/usage` for this session, `/cost` for monthly totals and CSV export |
| Switch models | `/model <name>`; `/model fast <name>` sets the fast model |
| Exit | `/exit` or Ctrl+D. Sessions save automatically |

**Non-interactive use**: `-p` runs once and exits without prompting.

```powershell
cove -p "Explain the entry point of this project"
Get-Content error.log | cove -p "What caused this error?"  # Piped input follows the prompt
cove -p "Analyze the problems in this code" --permission plan  # Read-only
```

**What if the final check fails?** cove lists the failing commands and marks the task interrupted. Type `/continue` to pick up the repair without restating the problem. Scripts get a nonzero exit status from `-p`; editors get an ACP error.

<details>
<summary>Editor setup, background services and final verification</summary>

Final verification includes shell changes. Persistent services started with `run_in_background` do not block it. If checks pass but workspace contents change during the run, final and pre-commit verification retry at most once.

**Editors supporting ACP v1**: set the editor's agent command to `cove --acp`. ACP uses JSON-RPC over stdin/stdout. Add `--permission default` for individual approvals in the editor (the default remains `bypass`). Supported features include images, embedded text and image resources, session resumption, tool and plan updates, approvals, cancellation and stdio MCP. cove responds with v1 for client version requests in the range 0–65535. Editor filesystem and terminal protocols, audio and HTTP/SSE MCP are not supported yet. See the [technical reference](docs/reference.md#project-commands-diagnostics-and-cli).

When many .NET test projects are affected and a single simple `.slnx` in the root is confirmed to include them, automatic verification runs `dotnet test` once instead of testing each project separately. `/doctor trace` distinguishes compaction requests from the summaries actually applied.

</details>

## Permissions and safety

**The default mode is `bypass`**: everything runs without asking except actions blocked by deny rules and catastrophic commands. For approvals, start with `--permission default` or run `/mode default save` in a session to set `permission_mode`.

| Mode | Behavior |
| --- | --- |
| `bypass` (initial setting) | Run directly except for deny rules and catastrophic commands |
| `default` | Read code, edit project files, build, test and commit locally without prompting. Ask before running commands that delete or modify files, pushing to remotes, installing software, changing system settings or writing outside the project |
| `auto` | Unattended: allow the same actions as `bypass` and **skip questions**. Model questions and plan confirmations immediately take their default action without waiting |
| `plan` | Read-only analysis and planning |

**Switch at any time** with **Shift+Tab** to cycle through `default → auto → bypass`, even mid-task. You can also enter `/mode auto`. The workspace line above the input always shows the mode, e.g. `cove (main) · auto mode: unattended, allow all (Shift+Tab to switch)` or `bypass mode: wait 10 minutes for answers (Shift+Tab to switch)`.

**Use `auto` for long unattended tasks.** There are no approvals or questions. No-progress prompts, model questions and model-submitted plans immediately take the default action. For questions, the model decides and explains its choice in the summary. At the start of each task the model is told you are away and to choose a solution and finish without asking for confirmation. `bypass` also skips approvals but displays questions with a countdown in seconds and waits 10 minutes before taking the default. In `default`, questions wait indefinitely.

During temporary model outages, `auto` retries until recovery, every five minutes after 15 minutes and every ten minutes after an hour. Issues that retries cannot solve, such as balance, key or account problems, freeze the task until you fix the issue and run `/continue`. In `bypass`, a task interrupted by a prolonged outage resumes automatically rather than waiting for you.

An approval prompt looks like this:

```text
┌ Approval required · Reason: push to a remote (git push)
│ Run shell command (no sandbox): git push origin main
  1. Allow once (y)
  2. Allow for this session (s) - routine git operations (push, pull, merge, etc.; --force, reset and clean still prompt)
  3. Always allow for this project (a) - routine git operations (push, pull, merge, etc.; --force, reset and clean still prompt)
  4. Deny (n) - or type a reason to tell the model what to do
└ Press y/s/a or use the arrow keys and Enter; Enter alone = deny
```

Instead of y/n, type a reason such as “Don't push until I've reviewed this.” The model receives the reason and the task continues.

Before you start:

- Every mode blocks catastrophic commands such as deleting a whole drive or home directory, formatting disks or downloading and immediately executing scripts. These are guardrails, **not a sandbox**. Shell commands run with your system privileges. Commit important work first or use a new branch.
- `/undo` restores only workspace files. It cannot undo pushes or requests already sent.
- Sessions, memory and snapshots in `%USERPROFILE%\.cove` contain unencrypted code snippets. Do not share this directory.
- Costs are estimates based on unit prices. Your provider's bill is authoritative. When a background agent resumes, only incremental usage, per-model figures and API time count toward the parent session.
- After `/model profile switch <name>`, the next task and newly created subagents use the new limits. Settings requiring a restart are called out separately.

For detailed rules, `policies.json` and script restrictions after denial, see [permissions and limits](docs/reference.md#permissions-and-limits).

## Configuration

Choose DeepSeek, OpenAI, Anthropic, AWS Bedrock, Qwen, Kimi, Zhipu, Doubao or OpenRouter, or connect a local model or another OpenAI-compatible endpoint.

For the OpenAI Responses API, set `OPENAI_API_KEY` and run `cove --provider openai-responses --model <model>`. cove requests encrypted reasoning content and sends the configured `effort` only for recognized reasoning models. `openai` and `openai-compatible` still use Chat Completions. See [provider configuration](docs/reference.md#models-providers-and-switching).

- **Interface language**: set the root `language` field in your user configuration to `auto` (default), `zh` or `en`. `auto` selects Chinese on Chinese-language systems and English otherwise, including when detection fails. `/config language [auto|zh|en]` shows the setting without an argument or switches and saves it immediately with one. `COVE_LANG` overrides the setting. Changing the interface leaves model input unchanged: built-in prompts, tool definitions, tool results and their raw previews, and built-in skill instructions use English. The model still replies in your language.
- **User configuration**: `%USERPROFILE%\.cove\config.json` supports multiple `profiles`, selected with `--profile`. See [config.example.json](docs/config.example.json) and the [field reference](docs/reference.md#configuration-file).
- **Live settings**: `/model`, `/config api_key` and `/config effort high` take effect immediately and save to the configuration file.
- **API keys**: environment variables such as `COVE_API_KEY`, `DEEPSEEK_API_KEY` and `ANTHROPIC_API_KEY` also work.
- **Project configuration**: `.cove.json` at the project root. Fields that run commands or incur costs require `/config trust` first. See [project trust](docs/reference.md#project-trust-and-covejson).

### Local model example: llama.cpp + Qwen4-35B-A3B

For inference on your own hardware, start with the `local` profile in [config.example.json](docs/config.example.json). Model requests go to your local server without incurring cloud inference charges.

<details>
<summary>Show llama-server arguments, the full profile and measured performance</summary>

**Hardware**: a Vulkan-capable GPU with enough VRAM for the entire Q4_K_M model (about 34 GB). If VRAM is limited, lower `-ngl`. Layers moved to the CPU consume system RAM and slow inference considerably.

**Inference server**: `llama-server` from [llama.cpp](https://github.com/ggml-org/llama.cpp), using the prebuilt Windows Vulkan package (local directory `llama-b11060-bin-win-vulkan-x64`).

**Model**: Qwen4-35B-A3B (MoE, 35B total parameters, about 3B active per token), Unsloth `UD-Q4_K_M` quantization. The two GGUF shards total about 34 GB. Put `Qwen4-35B-A3B-UD-Q4_K_M-00001-of-00002.gguf` and its `-00002-of-00002.gguf` counterpart in one directory and point the server at the first.

**Startup script** (core command from `run-qwen4-server-vulkan-64k.bat`):

```bat
llama-server.exe ^
    -m "D:\software\models\qwen4-35b-a3b\Qwen4-35B-A3B-UD-Q4_K_M-00001-of-00002.gguf" ^
    --alias qwen4-35b-a3b ^
    -ngl 99 -np 1 -c 65536 ^
    -fa on -ctk f16 -ctv f16 ^
    -ub 2048 -b 2048 ^
    --jinja ^
    --spec-type draft-mtp --spec-draft-n-max 2 ^
    --host 127.0.0.1 --port 8080
```

| Argument | Purpose |
| --- | --- |
| `--alias qwen4-35b-a3b` | Exposed model name; must match `model` in cove |
| `-ngl 99` | Put all layers on the GPU (Vulkan) |
| `-np 1` | Give a single slot the full 64K context. Main tasks, background compaction and subagents all queue for this slot and can time out (see below). Do not also configure `model_fast` |
| `-c 65536` | Total 64K context. With `-np 1` a single request gets all of it; match `context_window` in cove. Multiple slots get `-c / -np` each |
| `-fa on -ctk f16 -ctv f16` | Enable Flash Attention and use f16 for the KV cache |
| `-ub 2048 -b 2048` | Batch sizes for faster processing of long prompts (large files or long sessions) |
| `--jinja` | Use the model's chat template; required for tool calls |
| `--spec-type draft-mtp --spec-draft-n-max 2` | Speculative decoding with the model's MTP prediction head, drafting up to two tokens per step |
| `--host 127.0.0.1` | Listen locally only, not on the LAN |

**Concurrency matters.** For local endpoints (`localhost`, `127.0.0.1`, `[::1]`), cove waits up to 600 seconds for response headers (180 seconds for remote endpoints) and up to 180 seconds between streaming chunks. A timeout or disconnect resends the entire request. Delays start at two seconds, double up to 60 seconds and stop after 15 minutes of continuous failure. `auto` continues, switching to five-minute and later ten-minute intervals. Each retry queues for a slot and processes the prompt from scratch.

One slot serves one request at a time. Queued requests receive no data. At the measured rate of about 21 tokens/s, generating roughly 3,800 tokens takes 180 seconds. Compaction and subagent requests started during that time may queue, time out and retry. For local and LAN endpoints, cove therefore waits until the compaction threshold instead of drafting summaries in the background. Pre-commit AI review has a 15-minute limit; a timeout skips review without blocking the commit.

Run one task at a time and avoid overlapping subagents, long compactions and the main task. If concurrency is essential, add slots, but budget for a KV cache per slot: `-np 2 -c 131072` keeps 64K per slot and doubles cache memory, while `-np 2 -c 65536` gives 32K per slot and requires `context_window` of 32768 in cove.

**cove configuration** (insert under `profiles` in `%USERPROFILE%\.cove\config.json`, then start with `cove --profile local`):

```json
"local": {
  "model": "qwen4-35b-a3b",
  "thinking": "adaptive",
  "effort": "low",
  "context_window": 65536,
  "provider": {
    "name": "anthropic",
    "api_key": "local",
    "base_url": "http://127.0.0.1:8080/v1"
  }
}
```

- Set `provider.name` to `anthropic`: llama-server exposes `/v1/messages`, so cove uses the Anthropic protocol. Any `api_key` works because this server does not validate it. cove also sends `anthropic-version`, `anthropic-beta` and `cache_control` markers.
- `thinking` and `effort` are Anthropic extensions (`{"type":"adaptive"}`, `output_config.effort`). cove sends them, but llama-server does not implement them, so they do not affect local reasoning length. Keeping them makes switching the profile back to cloud Claude easier. Remove both lines if your llama-server rejects unknown fields.
- **Limit local reasoning** in the llama-server arguments. `--reasoning-budget N` sets a token cap (`-1` is the default, unlimited; `0` ends reasoning immediately). `--reasoning-budget-message` can insert a hint when the budget runs out. `--reasoning off` disables reasoning entirely. See the llama.cpp [server documentation](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md) and check `llama-server --help` for older versions. Without a cap, a response can spend its entire output budget (16384 tokens for a 64K window) thinking without doing any work.
- Set `context_window` explicitly to match `-c` to avoid incorrect detection. This disables the loopback `GET /props` probe. Increase both together and allow for a larger KV cache. Without this setting, cove probes at interactive startup and after each `/model` change (model switch, reasoning mode, etc.) and budgets context for the main task and subagents from the reported window.
- The Anthropic protocol also disables the default extra completion check (`done_check` set to `auto` applies only to non-Anthropic protocols; see [completion gates](docs/reference.md#completion-gates)). Set `"done_check": "on"` to request it explicitly.

**Measured performance** (December 2026, 150-token prompt sent to the local server with the arguments above): about 21 tokens/s generation and 60% MTP draft acceptance (81/134). Long prompts are considerably slower. With older settings (`-fa off -c 55296`), a 7000-token prompt processed at about 244 tokens/s and generated at about 11 tokens/s. That workload has not been retested with the new settings. Local models suit small, well-defined edits and questions. For broad investigations, a cloud model is still recommended.

</details>

## Advanced features

| Feature | How it works | Details |
| --- | --- | --- |
| Fast model routing | Set `model_fast` to use a fast model for simple tasks and background calls such as compaction and title generation | [Fast models and routing](docs/reference.md#fast-models-and-routing) |
| Parallel subtasks | Ask to split work into parallel subtasks. For large tasks, approve the split first. Units edit separate overlays and merge together at the end | [Dispatching multiple subtasks](docs/reference.md#dispatching-multiple-subtasks) |
| Broad investigations | Read-only explore subagents inspect many files and return only conclusions and `path:line` evidence to the main context | [Subagent types](docs/reference.md#subagent-types) |
| Background agents | Each works in its own Git worktree. Check `/status agents` and choose which results to merge | [Background agents and lifecycle](docs/reference.md#background-agents-and-lifecycle) |
| Two solutions to one request | `/race request`: two models implement their own solutions. Verify both with the same commands and pick one to apply | [/race](docs/reference.md#two-solutions-to-one-request-race) |
| Project-specific reviews | Set `review_commands` in `.cove.json` to run checks after edits and send issues back to the model for fixes | [Completion gates](docs/reference.md#completion-gates) |
| Change impact | At the end of a task, cove checks callers and test coverage. For deletions or signature changes with untested callers, the model gets a private reminder to check. Use `/changes impact` manually or `/changes impact origin/main...HEAD` for a merge request | [Completion gates](docs/reference.md#completion-gates) |
| Plan before editing | `/mode review` requires a plan for each task and approval before editing | [Plan mode and review workflow](docs/reference.md#plan-mode-and-review-workflow) |
| Long sessions | Old tool output and write arguments move out of context. Above 100,000 tokens at task start, cove compacts previous tasks first. Otherwise it compacts automatically before 400,000 tokens. Use `/compact` manually | [Context and rollback boundaries](docs/reference.md#context-and-rollback-boundaries) |
| Memory and preferences | Project conventions are remembered automatically. Put cross-project practices in global preferences | [Memory](docs/reference.md#memory), [Global preferences](docs/reference.md#global-preferences) |
| Interactive browser | Launch visible Chrome/Edge without extra dependencies. After you scan a QR code or complete verification, the AI uses accessibility tree `[ref]` entries to click, fill forms and upload images. Works with localhost too | [draw_image and browser tools](docs/reference.md#draw_image-and-browser-tools) |
| MCP | Configure `mcp_servers`. Use `/mcp login <name>` when authentication is needed. The model discovers tools on demand instead of embedding dynamic lists in tool descriptions | [MCP](docs/reference.md#mcp) |
| Skills | `/skills` lists skills, `/<skill-name>` invokes one (e.g. `/task-split`), and `/config skills marketplace` browses the marketplace | [Skills](docs/reference.md#skills) |
| Hooks and plugins | Supports Claude Code-style `hooks.json` and plugins. Install with `/config plugins install <git URL>` | [Extensions](docs/extensions.md) |

## Documentation

- [Technical reference](docs/reference.md): commands, settings and detailed behavior
- [Extensions](docs/extensions.md): MCP, skills, hooks and plugins
- [Architecture](docs/design.md) (Chinese): modules, implementation and design trade-offs
- [Performance](docs/performance.md) (Chinese): optimizations and measurement methods
- [Contributor instructions](AGENTS.md): read before editing the code

### English–Chinese glossary

| English | 中文 | Meaning |
| --- | --- | --- |
| Workspace | 工作区 | Project directory where the current task runs |
| Session | 会话 | Conversation and tasks that can be saved and resumed |
| Task | 任务 | Work from a user request until completion or interruption |
| Checkpoint | 回滚点 | Workspace state that `/undo` can restore |
| Permission mode | 权限模式 | Rules determining which actions are allowed or need approval |
| Approval | 审批 | Decision on whether to allow a specific action |
| Profile | 配置档 | Selectable group of model, provider and runtime settings |
| Context compaction | 上下文压缩 | Replacing older conversation content with a summary to make room for further work |
| Subagent | 子代理 | Agent responsible for work delegated by the main agent |
| Overlay | 覆盖层 | Isolated layer holding one subtask's edits until the merge |
| Skill | 技能 | Model instructions loaded on demand without granting extra permissions |
| Final verification | 收尾验证 | Builds and tests run against changes at the end of a task |

MIT License
