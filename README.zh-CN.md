# cove

[English](README.md) · 简体中文

**一个需求，两种实现，同一组测试。**

cove 是终端里的 AI 编程助手。拿不准哪种写法更好？用 `/race` 让两个 AI 代理各自在独立工作区里实现一版。把测试结果、改动行数和费用放在一起看，再决定用哪一版。

**[下载最新正式版 ↗](https://github.com/liuzhixin405/cove/releases/latest)**　无需安装 Rust，无需编译。点击对应平台直接下载：

[Windows x64 (.exe)](https://github.com/liuzhixin405/cove/releases/latest/download/cove-x86_64-pc-windows-msvc.exe) · [macOS 苹果芯片](https://github.com/liuzhixin405/cove/releases/latest/download/cove-aarch64-apple-darwin) · [macOS Intel](https://github.com/liuzhixin405/cove/releases/latest/download/cove-x86_64-apple-darwin) · [Linux x64](https://github.com/liuzhixin405/cove/releases/latest/download/cove-x86_64-unknown-linux-gnu)

[安装](#安装) · [第一次使用](#第一次使用) · [权限与安全](#权限与安全) · [接入本地模型](#配置) · [技术参考](docs/reference.zh-CN.md)

> **「满 100 打九折，为什么刚好 100 还收原价？」**
>
> 把 `>` 改成 `>=` 只要一个字符。真正要确认的是：99 还收原价吗？100 正好收 90 吗？加上会员折扣以后呢？

![cove 演示：先找出并修好一个失败的测试，再加一个会员折扣需求并补上测试](docs/assets/demo.gif)

<sub>未剪辑实录 · 修复折扣边界，再加会员折扣 · 新增 4 个测试，6 个全部通过 · 本次估算费用 $0.01</sub>

## 当 AI 说「修好了」

**先看它怎么证明。** cove 根据改动推断该跑的构建和测试。检查失败，模型拿到原始报错，最多再修 3 轮。用 pytest 或 `go test` 时，cove 还会区分哪些用例在改动前就已经失败。相同命令在相同内容上跑通过，收尾和提交前就能复用结果。

**加一个新需求，看看两种方案怎么改。** 会员折扣也要上线了。是在现有函数里加个判断，还是把优惠规则拆开？在工作区干净的 Git 分支上输入：

```text
/race 会员享八五折，不能和满 100 打九折叠加。结算时取更低的价格，补上边界测试。
```

两版都通过时，可以再比一比：哪一版改动更小？下次加优惠券，哪一版更好扩展？如果项目没有可用的验证命令，cove 会把结果标为「未验证」，不会算作通过。

连续 12 轮没有改动、也没有新信息时，cove 会停下并列出反复出现的错误。想知道这段尝试花了多少，用 `/usage` 看本次会话的模型用量和缓存读写。

## 安装

从 [GitHub Releases](https://github.com/liuzhixin405/cove/releases/latest) 的 **Assets** 里选对应平台的可执行文件，或用页首直链。无需下载 `Source code` 压缩包。

- **Windows**：把下载的文件改名为 `cove.exe`，放到 `PATH` 中的目录。
- **macOS / Linux**：把下载的文件改名为 `cove`，在文件所在目录运行 `chmod +x cove`，再将它放到 `PATH` 中的目录。

打开新终端，运行 `cove --version` 确认安装成功。[历史版本](https://github.com/liuzhixin405/cove/releases) · [从源码构建](docs/reference.zh-CN.md#构建)

## 第一次使用

> [!IMPORTANT]
> 直接运行 `cove` 使用 `bypass`，大多数操作不会询问。下面先用 `plan` 只读探索，熟悉项目后再切换到允许编辑的模式。Shell 命令以你的系统权限运行，没有沙箱。

1. 进入项目目录，启动：

   ```powershell
   cd D:\my-project
   cove --permission plan
   ```

2. 第一次运行会进入设置向导：选服务商、确认地址和模型、输入 API key。配置存到 `%USERPROFILE%\.cove\config.json`，之后 `/config setup` 可以重来。
3. 先找代码和测试，再决定要不要动手。以订单项目为例：

   ```text
   订单折扣在哪里算？找出对应测试，看看有没有覆盖刚好满 100 的情况。
   /mode default
   先补 99 和 100 两个边界测试，确认能复现，再修折扣逻辑。不要改其他文件。
   /diff
   ```

`/mode default` 允许直接编辑项目内的文件，部分高风险操作会先询问。要让团队以后也按同一套规则做，输入 `/rules add 修改计价逻辑前先补边界测试`，把约定写入 `.cove/rules.md`。提交前的 AI 审查也会参考它。

想换界面语言，输入 `/config language en` 或 `/config language zh`，不用重启。连不上模型时，运行 `cove --doctor` 检查配置、密钥和网络。

## 常用操作

输入 `/` 列出所有命令，`/help <命令>` 看某一条的用法。

| 想做什么 | 怎么做 |
| --- | --- |
| 附上文件或截图 | 消息里写 `@路径`（Tab 补全）；把图片拖进终端；Windows 上 Alt+V 粘贴剪贴板图片 |
| 换行不发送 | Ctrl+Enter、Shift+Enter 或 Alt+Enter；终端分不出 Ctrl+Enter 时用 Ctrl+J |
| 运行中补充要求 | 直接输入，下一步交给模型；开头加 `!` 立即打断当前回答 |
| 停下当前任务 | 连按两次 Esc，或 Ctrl+C |
| 跳过收尾检查 | 收尾自动验证或审查运行期间按 Ctrl+S |
| 看任务进度、后台命令和子代理 | Alt+M 打开或关闭任务面板 |
| 接着上次做 | 输入 `继续`，或 `/continue` |
| 看改了什么 | `/diff` |
| 撤销 | `/undo` 列出回滚点，`/undo #n` 预览，`/undo confirm` 执行。当前会话已识别出外部改动的文件受保护，重读后继续编辑也不会解除撤销保护 |
| 提交 | `/commit 消息`：先验证、再 AI 审查，有问题就不提交；`--no-review` 跳过审查；从不推送 |
| 管理规则和偏好 | `/rules` 查看；`/rules add <规则>`、`/rules add global <偏好>` |
| 找回旧会话 | `/resume`：打字筛选，Enter 恢复，Tab 预览，Ctrl+R 改名 |
| 换个话题 | `/handoff`：写一份交接摘要，在新会话里接着做；空会话提示用 `/resume` 找回旧任务。`/back` 回原会话，`/new` 从空白开始 |
| 回看问答 | `/turns`：只看每轮的提问和结论 |
| 看完整工具输出 | `/expand`，或 `/expand 3` 看 `#3` |
| 看花费 | `/usage`（本会话），`/cost`（按月，可导出 CSV） |
| 换模型 | `/model <名称>`；`/model fast <名称>` 设快速模型 |
| 退出 | `/exit` 或 Ctrl+D，会话自动保存 |

**不进交互界面**：`-p` 运行一次就退出，不会询问你。

```powershell
cove -p "解释这个项目的入口"
Get-Content error.log | cove -p "这个报错是什么原因"    # 管道内容附在提示词后面
cove -p "分析这段代码的问题" --permission plan          # 只读
```

**检查没过，怎么接着修？** cove 会列出失败的命令，把任务记为中断。输入 `/continue` 接着修，不用再描述一遍问题。脚本可以判断 `-p` 的非零退出码；编辑器通过 ACP 收到错误。

<details>
<summary>编辑器接入、后台服务和收尾验证细节</summary>

Shell 改动也会参与检查。用 `run_in_background` 启动的常驻服务不阻塞验证。检查通过但工作区内容在检查期间改变时，收尾和提交前验证最多重试一次。

**接入支持 ACP v1 的编辑器**：将编辑器的 Agent 命令设为 `cove --acp`。ACP 使用 stdin/stdout 上的 JSON-RPC；要在编辑器里逐项审批，请同时传 `--permission default`（默认仍是 `bypass`）。支持图片、内嵌文本和图片资源、会话恢复、工具与计划更新、审批、取消和 stdio MCP。客户端请求的版本号在 0–65535 范围内时，cove 均回复 v1。当前不支持编辑器文件系统/终端协议、音频或 HTTP/SSE MCP。详见[技术参考](docs/reference.zh-CN.md#项目命令诊断与命令行)。

自动验证 .NET 项目时，如果改动涉及较多测试项目，且根目录唯一的简单 `.slnx` 确认包含这些项目，cove 会用一次 `dotnet test` 代替逐项目运行。`/doctor trace` 可区分压缩请求和摘要实际应用的结果。

</details>

## 权限与安全

**默认是 `bypass` 模式**：除了拒绝规则和灾难命令，什么都直接做，不询问。想先审批再执行，用 `--permission default` 启动，或在会话里 `/mode default save`（写入配置的 `permission_mode`）。

| 模式 | 效果 |
| --- | --- |
| `bypass`（默认） | 全部直接做，只拦拒绝规则和灾难命令 |
| `default` | 读代码、改项目内的文件、构建、测试、本地 git 提交直接做；删改文件的命令、推送远端、装软件、改系统设置、写项目外的文件先问你 |
| `auto` | 无人值守：和 `bypass` 一样全部直接做，另外**不提问**，模型的提问、计划确认等一律立即按默认处理，也不会停下来等你确认 |
| `plan` | 只读，适合先分析、出方案 |

**随时切换**：按 **Shift+Tab** 在 `default → auto → bypass` 之间切换，任务运行中也立即生效（也可输入 `/mode auto`）。输入框上方的工作区那一行一直显示当前模式，例如 `cove (main) · auto 模式：无人值守，全部放行（Shift+Tab 切换）`，bypass 显示 `bypass 模式：提问等待10分钟（Shift+Tab 切换）`。

**无人值守的长任务用 `auto`**：不审批，也不提问。"没有进展怎么办"、模型的提问、模型自己提交的计划等询问立即按默认处理（提问让模型自行决定并在总结里说明），每个任务开头还会告诉模型你不在、不要请求确认，自己选方案做到完成。`bypass` 也不审批，但询问照常显示给你（状态行按秒倒计时），等 10 分钟没人回答再按默认处理。模型服务暂时不可用时 `auto` 一直重试到服务恢复（15 分钟后每 5 分钟一次，1 小时后每 10 分钟一次），余额、key、账号这类重试解决不了的问题则冻结任务，等你处理好后用 `/continue` 恢复；`bypass` 下持续不可用导致任务中断时会自动继续，任务不会停在那里等你。`default` 下这些询问会一直等你回答。

需要审批时，提示是这样的：

```text
┌ 需要批准 · 原因：推送到远端（git push）
│ 运行 shell 命令（无沙箱）：git push origin main
  1. 允许这一次 (y)
  2. 本次会话不再询问 (s) - git 常规操作（push、pull、merge 等；--force、reset、clean 仍会询问）
  3. 本项目以后都不再询问 (a) - git 常规操作（push、pull、merge 等；--force、reset、clean 仍会询问）
  4. 拒绝 (n) - 或直接输入理由，告诉模型该怎么做
└ 按 y/s/a 直接选，或上下键选择后回车；直接回车 = 拒绝
```

不想用 y/n 时可以直接打字，比如"先别推送，等我看完"：这句话作为理由交给模型，任务继续。

使用前请知道：

- 任何模式都拦截灾难命令，比如删除整个磁盘或家目录、格式化、下载后直接执行脚本。但这只是护栏，不是沙箱：Shell 命令拥有你的系统权限。重要项目先提交，或在新分支上做。
- `/undo` 只恢复工作区里的文件，撤销不了已经推送的提交、已经发出的请求。
- 会话、记忆和快照存在 `%USERPROFILE%\.cove`，含代码片段、没有加密，不要共享这个目录。
- 费用是按单价估算的，以服务商账单为准。后台代理恢复运行后，只把新增用量、各模型明细和 API 耗时计入父会话。
- `/model profile switch <名>` 切换后，下一任务和新建子代理使用新限额；需重启才能生效的设置会单独提示。

规则细节、`policies.json` 和被拒后的脚本限制见[权限与限额](docs/reference.zh-CN.md#权限与限额)。

## 配置

可选 DeepSeek、OpenAI、Anthropic、AWS Bedrock、通义、Kimi、智谱、豆包、OpenRouter，也可以连接本地模型或其他 OpenAI 兼容接口。

使用 OpenAI Responses API 时，设置 `OPENAI_API_KEY`，运行 `cove --provider openai-responses --model <模型名>`。仅对识别出的推理模型请求加密推理内容并发送已配置的 `effort`。`openai` 和 `openai-compatible` 仍走 Chat Completions。详见[供应商配置](docs/reference.zh-CN.md#模型供应商与切换)。

- **界面语言**：用户配置根字段 `language` 可设为 `auto`（默认）、`zh` 或 `en`。`auto` 在系统界面语言为中文时用中文，其他情况（包括无法识别）用英文。`/config language [auto|zh|en]` 不带值查看，带值立即切换并保存；环境变量 `COVE_LANG` 优先于配置。切换语言不改变发给模型的内容：内置提示、工具定义、工具结果及其原样预览、内置技能正文都用英文。模型仍按你的语言回复。
- **用户配置**：`%USERPROFILE%\.cove\config.json`，可以写多套 `profiles` 用 `--profile` 切换。完整示例见 [config.example.json](docs/config.example.json)，字段表见[配置文件](docs/reference.zh-CN.md#配置文件)。
- **界面里直接改**：`/model`、`/config api_key`、`/config effort high`，立即生效并写回配置。
- **API key**：也可以用环境变量，如 `COVE_API_KEY`、`DEEPSEEK_API_KEY`、`ANTHROPIC_API_KEY`。
- **项目配置**：项目根目录的 `.cove.json`。会执行命令或花钱的字段，要先 `/config trust` 信任这个项目才生效，见[项目信任](docs/reference.zh-CN.md#项目信任与-covejson)。

### 本地模型示例：llama.cpp + Qwen4-35B-A3B

想在自己的机器上跑推理，可以从 [config.example.json](docs/config.example.json) 的 `local` 配置开始。模型请求发往本机，不产生云端模型费用。

<details>
<summary>展开查看 llama-server 启动参数、完整配置和实测速度</summary>

**电脑配置**：支持 Vulkan 的 GPU，显存要放得下整个 Q4_K_M 模型（约 34 GB）；显存不够时调小 `-ngl`，落到 CPU 的层会占用系统内存，速度也明显下降。

**推理服务**：[llama.cpp](https://github.com/ggml-org/llama.cpp) 的 `llama-server`，用 Windows Vulkan 预编译包（本机目录 `llama-b11060-bin-win-vulkan-x64`）。

**模型**：Qwen4-35B-A3B（MoE，总参数 35B、每个 token 约激活 3B），Unsloth 的 `UD-Q4_K_M` 量化，GGUF 分两卷共约 34 GB（`Qwen4-35B-A3B-UD-Q4_K_M-00001-of-00002.gguf` 和 `-00002-of-00002.gguf`，放在同一目录，启动时指第一卷即可）。

**启动脚本**（`run-qwen4-server-vulkan-64k.bat` 的核心命令）：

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

| 参数 | 作用 |
| --- | --- |
| `--alias qwen4-35b-a3b` | 对外的模型名，要和 cove 配置里的 `model` 一致 |
| `-ngl 99` | 所有层都放到 GPU（Vulkan） |
| `-np 1` | 只开 1 个并发槽位，64K 上下文全给它；cove 的主任务、后台压缩和子代理只能排队用这一个槽位（排队太久会撞上 cove 的无响应上限，见下），所以不要再配 `model_fast` |
| `-c 65536` | 总上下文 64K，`-np 1` 时整份都给一个请求，要和 cove 的 `context_window` 一致；开多个槽位时每槽位分到 `-c / -np` |
| `-fa on -ctk f16 -ctv f16` | 开 Flash Attention，KV 缓存用 f16 |
| `-ub 2048 -b 2048` | 提示处理的批大小，长提示（读大文件、长会话）更快 |
| `--jinja` | 用模型自带的聊天模板，工具调用必须开 |
| `--spec-type draft-mtp --spec-draft-n-max 2` | 用模型自带的 MTP 预测头做推测解码，每步最多预测 2 个 token |
| `--host 127.0.0.1` | 只监听本机，不暴露到局域网 |

**并发要注意**：本机地址（`localhost`、`127.0.0.1`、`[::1]`）上的服务，cove 等响应头最多 600 秒（远程服务 180 秒），等两个流式分片之间最多 180 秒。超时或断开时整条请求重发：从 2 秒起翻倍、最长隔 60 秒，连续失败 15 分钟才结束任务（`auto` 下不结束，之后改为每 5 分钟、再往后每 10 分钟重发一次）；每次重发都要再排一轮槽位，提示也要从头处理一遍。本地服务一个槽位一次只处理一个请求，排队期间后面的请求收不到任何数据。按下面实测的约 21 token/s，单次生成超过约 3,800 token 就会占满 180 秒；这期间发起的压缩或子代理请求只能排队，超时后再重发。因此本机和局域网地址上的服务，cove 不在后台提前写压缩摘要，到阈值才压缩；提交前的 AI 审查最长 15 分钟，到时按跳过处理，不挡提交。所以一次只跑一个任务，别把子代理、长压缩和主任务叠在一起；确实要并发就加槽位，但 KV 缓存按槽位各占一份：`-np 2 -c 131072` 保持每槽位 64K（显存占用翻倍），或 `-np 2 -c 65536` 让每槽位 32K，并把 cove 的 `context_window` 改成 32768。

**cove 配置**（写进 `%USERPROFILE%\.cove\config.json` 的 `profiles`，用 `cove --profile local` 启动）：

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

- `provider.name` 用 `anthropic`：llama-server 提供 `/v1/messages` 接口，cove 走 Anthropic 协议；`api_key` 随便填，服务端不校验。走这条路 cove 还会带上 `anthropic-version`、`anthropic-beta` 头和 `cache_control` 标记。
- `thinking`、`effort` 是 Anthropic 服务的扩展字段（`{"type":"adaptive"}`、`output_config.effort`），cove 按协议照发，但 llama-server 不实现它们，这两个值不会改变本地的思考长短；留着是为了这档配置切回云端 Claude 时直接能用。如果你的 llama-server 因为不认识的字段报错，删掉这两行即可。
- **限制本地模型的思考长度**要在 llama-server 启动参数里设：`--reasoning-budget N` 给思考设 token 上限（`-1` 不限，是默认值；`0` 立即结束思考），`--reasoning-budget-message` 可以在用完时插一句提示，`--reasoning off` 整个关掉思考（见 llama.cpp [server 文档](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md)；旧版本未必有这些参数，以 `llama-server --help` 为准）。不设上限时，一次回复可能把整个输出上限（64k 窗口下是 16384 tokens）都花在思考上，什么也没做成。
- `context_window` 显式写成和 `-c` 相同的值，免得被探测结果带偏（写了这个值，cove 就不再向回环地址发 `GET /props` 探测）；改大 `-c` 时两边一起改，KV 缓存占用随之增加。不写时，cove 在交互启动和每次用 `/model` 改设置（换模型、切换思考模式等）之后都会探测一次，并按服务报告的窗口计算主任务和子代理的上下文预算。
- 走 Anthropic 协议还会让“完成后追问一次是否做完”默认不触发（`done_check` 的 `auto` 只对非 Anthropic 协议生效，见[完成闸门](docs/reference.zh-CN.md#完成闸门)）；需要这个追问就显式写 `"done_check": "on"`。

**实测速度**（在 2026-12 用上面这套参数，对本机服务发 150 token 的短提示）：生成约 21 token/s，MTP 推测解码接受率约 60%（81/134）。长提示会明显变慢：此前用旧参数（`-fa off -c 55296`）实测 7000 token 的提示，处理约 244 token/s、生成约 11 token/s，新参数下未重测。所以本地模型适合小而明确的改动和问答；大范围调查仍建议用云端模型。

</details>

## 进阶功能

| 功能 | 一句话 | 详细说明 |
| --- | --- | --- |
| 快速模型分工 | 配了 `model_fast` 后，简单任务和压缩、标题等后台调用走快速模型 | [快速模型与路由](docs/reference.zh-CN.md#快速模型与路由) |
| 拆成子任务并行 | 说"拆成几个子任务并行做"；大任务先给你拆分计划确认，各自在覆盖层里改，最后统一合并 | [多个子任务怎么分发](docs/reference.zh-CN.md#多个子任务怎么分发) |
| 大范围调查 | 要看很多文件的问题交给只读的 explore 子代理，主上下文只收结论和 `路径:行` 证据 | [子 Agent 类型](docs/reference.zh-CN.md#子-agent-类型) |
| 后台 Agent | 在各自的 git worktree 里干活，`/status agents` 看进度、决定合并哪个 | [后台 Agent 与生命周期](docs/reference.zh-CN.md#后台-agent-与生命周期) |
| 一个需求两个方案 | `/race 需求`：两个模型各做一版，同一组命令验证，选一个应用 | [/race](docs/reference.zh-CN.md#一个需求两个方案race) |
| 项目自己的审查 | `.cove.json` 里写 `review_commands`，改完自动跑，有问题交回模型修 | [完成闸门](docs/reference.zh-CN.md#完成闸门) |
| 改动影响 | 收尾时查改动的函数被谁调用、有没有测试，删除或改了签名、调用方又没测试时交给模型核对（不显示给你）；`/changes impact` 手动查看，`/changes impact origin/main...HEAD` 审 MR | [完成闸门](docs/reference.zh-CN.md#完成闸门) |
| 先出方案再改 | `/mode review` 让每个任务先提交计划，批准后才改 | [计划模式与审阅流程](docs/reference.zh-CN.md#计划模式与审阅流程) |
| 长会话 | 旧工具输出和旧的写入参数外置；新任务开始时上下文超过 10 万 token 就先压缩之前的任务，否则到 40 万 token 前自动压缩；`/compact` 手动压缩 | [上下文与回退边界](docs/reference.zh-CN.md#上下文与回退边界) |
| 记忆与偏好 | 项目约定自动记下；所有项目都遵守的做法放进全局偏好 | [记忆](docs/reference.zh-CN.md#记忆)、[全局偏好](docs/reference.zh-CN.md#全局偏好) |
| 交互式浏览器 | 零依赖直接拉起可见 Chrome/Edge，你扫码或过验证后 AI 按无障碍树 `[ref]` 接力点按、填表、传图，也支持联调 localhost | [draw_image 与 browser 工具](docs/reference.zh-CN.md#draw_image-与-browser-工具) |
| MCP | 在配置里加 `mcp_servers`，需要登录的用 `/mcp login <名字>`；模型按需列举工具，不把动态清单写进工具描述 | [MCP](docs/reference.zh-CN.md#mcp) |
| 技能 | `/skills` 列出，`/<技能名>` 直接用（如 `/task-split`），`/config skills marketplace` 浏览市场 | [Skills](docs/reference.zh-CN.md#skills) |
| Hooks 与插件 | 兼容 Claude Code 格式的 `hooks.json` 和插件，可用 `/config plugins install <git URL>` 安装 | [扩展](docs/extensions.zh-CN.md) |

## 文档

- [技术参考](docs/reference.zh-CN.md)：所有命令、配置项和行为细节
- [扩展](docs/extensions.zh-CN.md)：MCP、技能、Hooks、插件
- [架构设计](docs/design.md)：模块划分、实现原理和各模块的设计取舍
- [性能说明](docs/performance.md)：提速机制与测量口径
- [开发须知](AGENTS.md)：改代码前必读

### 中英术语表

| 中文 | English | 含义 |
| --- | --- | --- |
| 工作区 | Workspace | 当前任务操作的项目目录 |
| 会话 | Session | 可保存、恢复的一组对话与任务 |
| 任务 | Task | 从一条用户需求开始，到完成或中断为止的工作 |
| 回滚点 | Checkpoint | `/undo` 可以恢复的工作区状态 |
| 权限模式 | Permission mode | 决定哪些操作可执行、哪些需要审批的规则组合 |
| 审批 | Approval | 确认是否允许某项操作 |
| 配置档 | Profile | 可单独选择的一组模型、供应商和运行设置 |
| 上下文压缩 | Context compaction | 用摘要替换较早的对话内容，给后续工作留出空间 |
| 子代理 | Subagent | 受主代理委派、负责一部分工作的代理 |
| 覆盖层 | Overlay | 合并前单独存放一个子任务改动的隔离层 |
| 技能 | Skill | 按需加载的模型指令，不额外授予权限 |
| 收尾验证 | Final verification | 任务结束前针对改动运行的构建和测试 |

MIT License
