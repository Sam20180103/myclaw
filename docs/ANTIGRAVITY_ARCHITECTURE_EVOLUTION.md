# 对标 Google Antigravity 的架构演进设计 (v0.60+ Blueprint)

> **当前落地版本**: RustClaw v0.60.0 (Phase 25–29 / A1–A7 已全部实装并通过 300 项全量测试验证 ✅)
> **演进起点**: RustClaw v0.56.0
> **参考架构**: Google Antigravity (AGY Runtime / Customization Engine / MCP Host / Workflow SDK)
> **前序对照**: [FRAMEWORK_GAP_ANALYSIS.md](FRAMEWORK_GAP_ANALYSIS.md) (v0.48 对标 Hermes Agent / OpenClaw，G1–G12 已在 v0.52 闭环)
> **配套主文档**: [architecture.md](architecture.md) · [roadmap.md](roadmap.md)

---

## 一、设计背景与定位边界

RustClaw 在 v0.49–v0.56 已完成与 **Hermes Agent / OpenClaw** 的核心能力对齐（工具治理、Anthropic 缓存、多 Provider 熔断降级、配对安全压缩、入站幂等、`dyn_skill_*` 闭环），并在 v0.56 初步引入了第一批受 Antigravity 启发的基础原语（正交工作区工具 `file_read`/`file_edit`/`dir_list`/`grep_search`/`shell_inspect`、扁平 `SKILL.md` SOP 懒加载 `skill_load`、`plan_manage` 步骤清单、`spawn_subagent` 只读 `research` 模式与 `tasks` 扇出、`session_search` FTS5 检索）。

对标 **Google Antigravity** 的完整运行时与扩展体系后，RustClaw 当前的核心瓶颈已不在“单轮 LLM 循环能否跑通”，而集中在以下 **7 个深层架构维度**：
1. **外部工具扩展重耦合且高 Token 开销**（硬编码 MCP 客户端 + 全量 Eager Schema 注入）
2. **定制体系扁平**（缺工作区层级发现、条件规则 `Rules`、带脚本/参考资料目录的复合 `Skill` 与 `Plugin` 打包）
3. **生命周期不可编程**（缺 `PreToolUse` / `PostToolUse` / `Stop` 确定性钩子）
4. **长耗时任务阻塞会话锁**（缺 `WaitMsBeforeAsync` 前后台晋升与 Reactive Wakeup 异步唤醒总线）
5. **多智能体编排单薄**（一次性无状态子代理、无模型分级路由、并行写共享目录竞态、缺代码化确定性编排）
6. **人机协同粒度粗糙**（缺多通道结构化追问 `ask_question` 与基于边界的会话授权缓存）
7. **长输出截断有损且产物混杂**（`max_tool_result_chars` 截断不可逆、缺双轨 Transcript 与独立 `artifacts/` 目录）

### YAGNI 裁剪原则（明确不照搬的部分）

RustClaw 的核心定位是 **Rust 单二进制、低资源占用、多通道（飞书/微信/WS/HTTP/CLI）常驻个人智能体网关**，而非桌面重型 IDE。遵循最小复杂度原则，**明确不引入**：
- **桌面 IDE / Electron Sidecar 耦合层**：不内置 GUI 渲染层或编辑器 Code Lens 协议，所有交互原语通过协议中立事件映射至飞书卡片、微信文本菜单、WebSocket 帧与 CLI。
- **重型常驻多成员 Swarm 共享看板**：个人网关 95% 场景由“主 Agent + 有状态 Subagent + 脚本化 `run_workflow`”覆盖，暂不引入高复杂度的多 Worker 自由抢单看板。
- **跨语言胖 SDK 发行包**：工作流脚本采用轻量级本地 JSON-RPC / Unix Socket IPC 驱动网关内核，无需维护独立编译的 Python 二进制轮子。

---

## 二、全景对照矩阵 (RustClaw v0.56.0 vs Antigravity)

| 架构维度 | Antigravity 机制 | RustClaw v0.56.0 现状 | 差距评估 | 演进编号 |
|---------|-----------------|----------------------|:-------:|:-------:|
| 正交工作区工具与只读 Shell | `read_file` 行区间 / `edit_file` 多处精确替换 / 只读终端 | ✅ `file_read` / `file_edit` / `dir_list` / `grep_search` / `shell_inspect` | 已对齐 | — |
| 会话内步骤规划清单 | `update_steps` 实时 Checklist | ✅ `plan_manage` (`pending`/`in_progress`/`done`/`failed`/`skipped`) | 已对齐 | — |
| 跨会话历史检索 | Transcript 检索与会话管理 API | ✅ `session_search` (SQLite FTS5 + CJK 分词 + BM25) | 已对齐 | — |
| **MCP 宿主与 Schema 加载** | 声明式 `mcp_config` (`stdio` + `Streamable HTTP`) + **Eager/Lazy 分级加载** + Resources | ⚠️ `crates/tool/src/reach.rs` 硬编码 6 个 HTTP `McpClient`，全量 Schema 每轮注入 | 🔴 高 | **A1** |
| **分层定制与渐进式披露** | 5 层优先级递归发现：`Rules` (`always_on`/`model_decision`) + 目录级 `SKILL.md` (`references/`/`scripts/`) + `Plugin` 包 | ⚠️ `crates/skill/src/sop.rs` 仅全局扁平读取 `<skills>/sop/*.md`，无 Rules / Plugins / 层级覆盖 | 🔴 高 | **A2** |
| **生命周期钩子 (Hooks)** | `SessionStart` / `PreInvocation` / `PostInvocation` / `PreToolUse` (`overwrite`+4态决策) / `PostToolUse` / `Stop` (防早停) | ❌ 仅静态 `ToolPolicy` + 二元 `ApprovalHook`，无生命周期拦截与参数/结果改写 | 🟠 中高 | **A3** |
| **响应式异步任务与动态调度** | `WaitMsBeforeAsync` 平滑转后台 + `manage_task` (stdin/status/kill) + 动态 `schedule` + **Reactive Inbox 免轮询唤醒** | ❌ 所有工具在 `join_all` 内同步等待至 `tool_timeout_ms` 并占住会话锁；仅静态 `[[schedules]]` | 🔴 高 | **A4** |
| **有状态多代理、分级模型与写隔离** | `define_subagent` + `send_message` 多轮复用 + `flash_lite/flash/pro` 分级路由 + `inherit/share/branch` 隔离 + `run_workflow` 脚本编排 | ⚠️ `spawn_subagent` 一次性最多 10 步、共享父 CWD、固定主模型、无代码化编排 | 🟠 中高 | **A5** |
| **人机协同与边界权限缓存** | `ask_question` 结构化单选/多选 + 工作区边界/域名/命令前缀三维策略 + `"Always Allow"` 授权缓存 | ⚠️ 仅自由文本提问 + 按工具名逐次 `/approve <id>`，缺结构化选项卡片与会话级授权缓存 | 🟠 中 | **A6** |
| **双轨无损轨迹与产物隔离** | `transcript.jsonl` (精简) + `transcript_full.jsonl` (全量溢出可回查) + 会话 `artifacts/` 与 `scratch/` 目录隔离 | ⚠️ `max_tool_result_chars` (16k) 截断后中间内容永久丢失；无会话专属 `artifacts/` 与 `scratch/` | 🟡 中 | **A7** |

---

## 三、目标演进架构全景图

```mermaid
flowchart TD
    subgraph Ingress["多通道入站与出站适配 (Ingress / Egress)"]
        Ch["HTTP / WS / Webhook / 飞书卡片 / 微信连接器"]
    end

    subgraph Bus["响应式事件与唤醒总线 (Reactive Session Bus - A4)"]
        CmdGate["锁前控制指令 (/stop /approve /answer)"]
        Inbox["Reactive Inbox (用户消息 | 后台任务完成 | 子代理回信 | 动态定时器触发)"]
    end

    subgraph Custom["分层定制与生命周期层 (Customization & Hooks - A2/A3)"]
        Loader["5 层发现器 (Workspace .rustclaw/ > Profile > Builtin)\nRules (AGENTS.md) · Skills (SKILL.md+references) · Plugins"]
        Hooks["Lifecycle Hooks\nSessionStart · PreInvocation · PreToolUse · PostToolUse · Stop"]
    end

    subgraph Runtime["Agent 核心执行平面 (crates/agent)"]
        Loop["Agent Loop (三重预算 + 计划注入 + 模型分级路由 A5)"]
        Ask["结构化人机协同 (ask_question + Scoped Permission Cache A6)"]
        Transcript["双轨记录器 (SQLite + transcript.jsonl / transcript_full.jsonl + artifacts/ A7)"]
    end

    subgraph Cap["工具、MCP 与编排能力平面 (Capability Plane)"]
        Native["原生工作区与 Reach 工具"]
        McpHost["通用 MCP Host (stdio / Streamable HTTP)\nEager 直注 + Lazy 目录按需 call_mcp_tool (A1)"]
        TaskMgr["后台任务与动态调度器 (WaitMsBeforeAsync / TaskManager / Cron A4)"]
        MultiAgent["有状态 Subagent (send_message + git worktree 写隔离) & Python Workflow IPC (A5)"]
    end

    Ch <--> CmdGate
    CmdGate --> Inbox
    Inbox --> Loop
    Loader --> Loop
    Loop <--> Hooks
    Loop <--> Ask
    Ask <--> Ch
    Loop --> Transcript
    Loop --> Native
    Loop --> McpHost
    Loop --> TaskMgr
    Loop --> MultiAgent
    TaskMgr -- "异步完成/超时通知" --> Inbox
    MultiAgent -- "子代理消息返回" --> Inbox
```

---

## 四、七大核心架构完善方案详解

### A1. 通用 MCP 宿主与 Eager / Lazy 分级 Schema 加载

#### 现状痛点
- `crates/tool/src/reach.rs` 中 `XhsReachTool`、`BossZhipinReachTool`、`DouyinReachTool` 等 6 个工具各自持有硬编码端点的 `McpClient`，每接入一个外部 MCP 服务都必须改写 Rust 代码并重新编译。
- 无法托管主流本地 `stdio` 型 MCP Server（如 `npx`/`uvx`/本地二进制），也不支持 `resources/list` 与 `resources/read`。
- 若直接把多个外部 MCP 服务器的数十个工具 Schema 全量塞进每次 LLM 请求，会显著推高首字延迟、挤占上下文预算并拉低模型选工具准确率。

#### 演进设计
1. **声明式配置与双传输层 (`crates/mcp` 或 `crates/tool/src/mcp_host.rs`)**：
   - 支持从 `<profile>/mcp_config.json`（兼容 Antigravity / Claude 标准格式）及工作区 `.rustclaw/mcp_config.json` 加载：
     - `StdioTransport`: `tokio::process::Command` 托管子进程 stdin/stdout JSON-RPC 2.0，带崩溃退避重启、环境变量 `env:VARNAME` 解析与退出清理。
     - `StreamableHttpTransport`: 对接远程 `/mcp` 端点（保留现有 `vendor/mcp-xhs`、`vendor/mcp-bosszp` 向后兼容，逐步将硬编码 Reach MCP 迁移为配置化插件）。
2. **Eager vs Lazy 二级披露机制（核心 Token 优化）**：
   - 每个 `mcpServers.<name>` 支持配置 `loading = "lazy" | "eager"`（默认 `"lazy"`，高频核心工具可指定 `eager_tools = [...]`）：
     - **Eager 工具**：启动/重连握手 `tools/list` 后直接包装为 `Arc<dyn Tool>` 注册进 `ToolRegistry`，命名空间为 `mcp__<server>__<tool>`。
     - **Lazy 工具**：**不进入**每轮 LLM 请求的 `tools` JSON Schema 数组；启动时将各工具完整 JSON Schema 落盘缓存至 `<data_dir>/mcp/<server>/<tool>.json`，仅在系统提示词追加极简目录块：
       ```text
       <mcp_servers>
       # xhs (lazy)
       get_hot, publish_note, search_notes
       # ffmpeg (lazy)
       media_probe, trim_media, compress_video
       </mcp_servers>
       ```
   - 新增 3 个通用元工具：
     - `mcp_tool_inspect(server, tool)`（或直接用 `file_read` 读缓存 Schema）：按需加载单个 Lazy 工具的参数 Schema。
     - `call_mcp_tool(server, tool, arguments)`：校验缓存 Schema、过 `ToolPolicy` 与 `PreToolUse` Hook 后路由至对应 MCP Server 执行。
     - `read_mcp_resource(server, uri)` / `list_mcp_resources(server?)`：打通 MCP 数据资源读取。

---

### A2. 分层定制引擎：Rules · 目录级 Skills · Plugins

#### 现状痛点
- `crates/skill/src/sop.rs` 已实现 `SKILL.md` frontmatter 解析与 `skill_load` 按需加载，但仅扫描全局 `<skills>/sop/*.md` 与 `<skills>/*/SKILL.md`：
  - 缺少**工作区级向上递归发现**（切换不同项目时无法自动加载项目专属规范 `AGENTS.md` 与项目专属 SOP）。
  - 单个 `SKILL.md` 无法携带配套 `references/`（详尽文档）和 `scripts/`（辅助可执行脚本）。
  - 缺少**插件包 (`Plugin`)** 概念，无法把一组关联的“规则 + SOP + MCP 配置 + Hooks”打包分发与一键启停。

#### 演进设计
1. **五级发现优先级（高优先级同名覆盖低优先级）**：
   1. 工作区层级发现：从当前工作区根目录（或当前操作子目录）向上遍历至 Git 仓库根，扫描 `.rustclaw/` 与兼容目录 `.agents/`（以及根目录 `AGENTS.md`）。
   2. 工作区显式声明：`.rustclaw/plugins.toml`。
   3. Profile 级全局目录：`Config::skills_dir()` / `Config::config_path()` 同级 `rules/`、`plugins/`（遵循 `RUSTCLAW_PROFILE` 隔离）。
   4. 内置默认（Built-in SOPs，如 `deep-web-research`、`codebase-investigation`）。
2. **上下文感知 Rules (`RuleEngine`)**：
   - 支持 frontmatter 触发器：
     - `trigger: always_on`：注入稳定系统前缀（排在 `base_system_prompt` 后，保证 Anthropic/Gemini Prompt Cache 命中）。
     - `trigger: glob` (`globs: ["crates/**/*.rs"]`)：当会话触及匹配路径时动态挂载。
     - `trigger: model_decision` (`description: "..."`)：与 `SKILL.md` 同构，仅暴露 1 行摘要供模型按需拉取。
   - **规范化路径去重 (`canonicalize`)**：同一规则文件在单轮推理中绝不重复注入。
3. **复合目录型 `SKILL.md`**：
   - 标准布局：`skills/<name>/{SKILL.md, references/*.md, scripts/*, examples/*}`。
   - `skill_load(name)` 返回 `SKILL.md` 正文的同时返回 `skill_root_dir` 绝对路径（并将其自动加入该会话的只读路径白名单），Agent 仅在需要深层细节时调用 `file_read("<skill_root_dir>/references/api.md")`——实现**二级渐进式披露**。
4. **轻量级 Plugin 组合包 (`plugins/<plugin_name>/plugin.json`)**：
   - 一个目录即可同时封装 `rules/AGENTS.md`、`skills/*/SKILL.md`、`mcp_config.json`、`hooks.json`。
   - 启停状态仅记录在用户 `config.toml` 的 `[plugins.<name>] enabled = true|false` 中，不污染插件自身目录（升级/重装插件不丢配置）。

---

### A3. 确定性生命周期钩子 (Lifecycle Hooks)

#### 现状痛点
- 提示词约束（如“提交前跑 clippy”、“不要泄露密钥”、“必须完成所有清单步骤再结束”）依赖模型自觉，属于概率性软约束。
- 现有 `ToolPolicy` 只能按工具名做静态允许/拒绝/人工审批，无法检查命令参数动态改写，也无法在 Agent 准备退出循环时做确定性验收拦截。

#### 演进设计
在 `crates/agent` 引入 `HookRegistry`，支持从工作区 `.rustclaw/hooks.json` 与已启用 Plugin 加载 6 类生命周期事件，通过受控子进程（`stdin` 输入 JSON 上下文，`stdout` 解析严格 JSON 响应，带默认 10s 超时）执行：

| 事件点 | 触发时机 | 核心输出契约与作用 | 失败策略 |
|-------|---------|-------------------|---------|
| `SessionStart` | 新会话首次建立 | `inject_messages`: 注入环境状态或欢迎上下文 | Fail-open |
| `PreInvocation` | 每次调用 LLM 前（带 `invocation_num` 防多轮重复注入） | `inject_messages` / `terminate`: 动态门禁或阈值提醒 | Fail-open |
| `PreToolUse` | 工具参数校验后、执行前（支持正则 `matcher`，如 `"shell_.*\|mcp__.*"`） | `decision`: `"allow" \| "deny" \| "ask" \| "force_ask"`；`overwrite`: 顶层参数覆写（自动向模型回注参数被 Hook 改写的提示）；`permission_overrides` | 用户/工作区默认 Fail-open；安全级策略标记 `fail_closed = true` |
| `PostToolUse` | 工具执行完成后、写入历史前 | `overwrite_result`: 敏感信息脱敏、自动追加 lint 报错摘要 | Fail-open |
| `PostInvocation` | 单轮工具批次执行完毕后 | `force_continue` / `terminate` | Fail-open |
| `Stop` | Agent 即将终止本轮循环时（无工具调用或达软上限） | 输入含 `termination_reason`、`fully_idle`（后台任务是否全空）、`continuation_active`（防死循环标记）；输出 `{"decision": "continue", "reason": "..."}` 阻止早停并回灌原因 | Fail-open |

---

### A4. 响应式异步任务总线 (`WaitMsBeforeAsync` + `TaskManager` + 动态 `Schedule`)

#### 现状痛点
- 当前 `AgentRuntime::process_with_loop_budget` 在单轮内同步 `join_all` 所有工具调用，期间一直持有会话 `tokio::sync::Mutex`。
- 若运行耗时编译、长爬虫、开发服务器或慢速子任务，要么撞上 `tool_timeout_ms` 失败，要么长时间卡死该会话导致用户发新消息排队等待。
- `[[schedules]]` 只能在网关启动时从 `config.toml` 静态读取，Agent 无法在对话中自主设定“15 分钟后检查部署状态”或“每天早上 9 点汇总日报”的动态定时器。

#### 演进设计
1. **`WaitMsBeforeAsync` 前后台平滑晋升 (`crates/tool/src/task_manager.rs`)**：
   - 为 `shell_exec`（以及长耗时异步工具）增加可选参数 `wait_ms_before_async: u64`（范围 `500..=10000`，默认同步等待；传 `is_daemon: true` 用于常驻服务）与 `notification_timeout_secs: Option<u64>`。
   - 若进程在 `wait_ms_before_async` 内结束，直接按普通同步工具返回 stdout/stderr；若仍未结束，立即转入 `TaskManager` 托管，生成 `task_id`，将标准输出持续写入 `<data_dir>/sessions/<sid>/tasks/<task_id>.log`，并**立即向模型返回挂起句柄**，使当轮循环可正常收尾并**释放会话锁**！
2. **后台任务交互工具 `manage_task`**：
   - `action = "list" | "status" | "send_input" | "kill"`：查询运行中任务及尾部日志、向交互式进程 stdin 写入输入、终止后台进程（会话过期驱逐时自动回收关联非守护进程）。
3. **Agent 可调用的动态 `schedule` 工具**：
   - 支持一次性延时触发（`duration_seconds` + `timer_condition: "never" | "any" | "<task_id>"` 收到目标消息即提前自动取消定时器，彻底消灭 `sleep` 轮询反模式）与标准 5 段 `cron_expression`（支持 `max_iterations`、默认随机抖动防并发尖峰、持久化至 SQLite `dynamic_schedules` 表重启不丢）。
4. **Reactive Session Wakeup（免轮询响应式唤醒）**：
   - 当后台任务退出、超 `notification_timeout_secs` 仍在运行、子代理完成或动态定时器触发时，事件总线构造系统唤醒帧 `Envelope(channel="system_wakeup", session_key=...)` 推入 Gateway 调度器，自动唤醒目标会话向 LLM 交付结果并主动推送至飞书/微信/WS 客户端。

---

### A5. 有状态多智能体编排、模型分级路由、写隔离与确定性 Workflow

#### 现状痛点
- `crates/agent/src/builtin_tools.rs` 的 `SubAgentTool` 目前是**一次性无状态函数**：每次调用新建 `sub:<uuid>` 跑完最多 10 步即丢弃句柄，父 Agent 无法对同一子代理追问（“顺便再核实一下刚才第二个文件”）。
- 父子代理共用同一个 `ProviderClient` 主模型——并发扇出 4 个简单网页摘要/代码扫描子代理时，全部消耗昂贵的旗舰推理模型额度。
- `mode = "general"` 的多个并行子代理直接在父进程同一工作区路径读写，存在文件覆写冲突风险。
- 当编排逻辑本身是确定性的（如“遍历 20 个模块逐个审查 → 过滤有问题的模块 → 汇总成表”），由主 Agent 用自然语言多轮调度极其缓慢且浪费上下文。

#### 演进设计
1. **自定义与有状态多轮 Subagent**：
   - `define_subagent`: 会话内动态注册专用角色（自定义 `system_prompt`、`enable_write_tools`、`enable_mcp_tools`）。
   - `invoke_subagent`（兼容并升级现有 `spawn_subagent`）：支持同步等待（`wait_ms_before_async`）或后台异步运行，返回持久化 `subagent_session_key`。
   - `send_message(recipient_session_key, message)`：向已有子代理发送后续指令，**复用其已暖机的上下文缓存**；配 `manage_subagents(list | kill | kill_all)` 管理生命周期。
2. **模型分级路由 (`ModelTier`)**：
   - `ProviderConfig` 与 `[agent.model_tiers]` 增加四档逻辑映射：`inherit`（默认沿用调用方）、`lite`（极速低成本，处理高并发提取/分类）、`fast`（均衡轻量模型，用于常规 `research` 子代理）、`pro`（旗舰深度推理模型）。
   - `invoke_subagent` 支持指定 `model_tier = "inherit" | "lite" | "fast" | "pro"`，在保持主 Agent 高智商决策的同时把扇出 Token 成本降低 60%–80%。
3. **三级工作区隔离 (`WorkspaceMode`)**：
   - `inherit`（默认，适用于只读 `research` 与单线程编辑）：共享当前工作区路径。
   - `worktree`（对应 Antigravity `share`）：通过 `git worktree add --detach <scratch>/wt-<sub_id>` 秒级创建共享 `.git` 对象库的独立工作树，供多个写操作子代理并行修改/编译互不干扰；子代理合并补丁并 `kill` 时自动 `git worktree remove`。
   - `clone`（对应 Antigravity `branch`）：完全独立克隆副本。
4. **脚本化确定性编排工具 `run_workflow`（进阶 P2）**：
   - 执行沙箱化 Python 编排脚本，通过本地临时 Unix Domain Socket（带一次性随机 Bearer Token）回调网关原语：`await agent(prompt, schema, role, workspace, model_tier)`、`await parallel(items, fn)`、`await pipeline(items, fn)`、`await call_tool(name, **args)`、`await trajectory(...)`。
   - 每个 `agent(...)` 强制通过内置 `finish(result)` 工具提交符合给定 `schema` 的结构化 JSON 结果，把循环、分支、过滤与聚合留在确定性代码中，不污染主 Agent 上下文。

---

### A6. 多通道结构化人机协同 (`ask_question`) 与三维权限缓存

#### 现状痛点
- 遇到需求歧义时，Agent 只能在正文里打字提问；在飞书/微信/前端界面缺乏结构化单选/多选契约。
- 工具审批只有“免审”或“每次调用都弹 `/approve <id>`”两档；用户在一次重构任务中执行 10 次安全的命令或某类 MCP 调用需要手动审批 10 次，体验割裂。

#### 演进设计
1. **协议中立的 `ask_question` 工具**：
   - Schema: `questions: [{ question, options: ["(Recommended) ...", ...], is_multi_select: bool }]`。
   - 执行机制：复用并扩展 `ApprovalRegistry` 为通用的 `InteractionRegistry`（挂起 `oneshot::Sender<UserAnswer>`，**挂起前释放或拆分会话执行阶段，避免死锁通道命令**）：
     - **飞书通道**：自动渲染为飞书交互卡片（按钮组 / 多选表单卡片，点击即回调网关解挂）。
     - **个人微信通道**：自动格式化为编号菜单（`请回复序号，如 1 或 1,3 / 直接输入自定义内容`），网关锁前拦截器捕获回复即解挂。
     - **WebSocket / REST**：推送 `{"type": "ask_question", "interactionId": "...", "questions": [...]}`，经 `POST /api/interactions/:id` 或 WS 帧提交答案。
2. **三维细粒度权限矩阵与会话授权缓存 (`PermissionEngine`)**：
   - 将 `ToolPolicy` 从一维工具名扩展为三维判定：
     - **文件边界维度**：`workspace_files` (`allow`) vs `non_workspace_files` (`ask` | `deny`)。
     - **命令前缀与网络域名维度**：`command_allowlist` / `command_denylist`（基于解析后 argv 前缀匹配）、`network_domain_allowlist`。
     - **授权缓存等级**：审批裁决支持返回 `allow_once` | `allow_for_session`（带具体作用域，如 `command(cargo test*)` 或 `path(/opt/projects/lab/myclaw/**)`）| `deny`；**唯一例外**：`dyn_skill_*` 动态生成脚本保持 `force_ask` 不可被缓存豁免，坚守安全底线。

---

### A7. 双轨无损轨迹 (`Dual-Track Transcript`) 与结构化产物目录 (`Artifacts`)

#### 现状痛点
- `AgentConfig.max_tool_result_chars`（默认 16,000）对超大网页或日志做头尾截断后直接存入 `Session` 与 SQLite，被截掉的中间原始字节**永久丢失**；若模型随后需要查阅被截断部分的某一行，只能重新发起网络请求或重跑命令。
- Agent 生成的深度调研报告、架构方案、导出图表或临时分析脚本缺乏规范落盘位置，容易散落在项目根目录。

#### 演进设计
1. **每会话隔离沙盒目录 (`<data_dir>/sessions/<sanitized_session_key>/`)**：
   - `artifacts/`：存放面向用户的结构化交付物（长篇调研报告、设计方案 Markdown、生成的图表/音频）。新增 `GET /api/session/:id/artifacts` 与通道自动投递钩子（如飞书自动上传文件或渲染富文本卡片摘要）。
   - `scratch/`：存放一次性中间脚本、临时数据与 Hook 状态文件，会话清理（TTL 90 天）时随目录一并回收，保持用户代码仓零污染。
2. **双轨 JSONL 轨迹与无损溢出回查**：
   - `logs/transcript.jsonl`（紧凑轨）：与发往 LLM 的上下文对齐，超长工具输出按 `max_tool_result_chars` 保头保尾截断。
   - `logs/transcript_full.jsonl`（全量轨）：仅追加（append-only）记录未经截断的原始 `ToolResult`（设硬上限如 2MB 防磁盘打爆）。
   - 当发生截断时，紧凑轨中的截断提示自动附带精确回查指针：
     `[... 已省略中间 38,420 字符；完整原始输出见 <session_dir>/logs/transcript_full.jsonl 第 14 行，可用 file_read / grep_search 按需检索 ...]`
   - 既保住了上下文窗口预算，又实现了 **100% 无损按需回溯**（与 `user_global` 推崇的沙箱按需派生理念完全契合）。

---

## 五、分阶段演进路线建议 (Phase 25 – Phase 29)

按**“先解耦减负（省 Token、去硬编码）→ 再打通异步与定制 → 最后做重编排”**的投入产出比排序：

| 阶段 | 对应方案 | 核心交付物 | 验收标准 (Goal-Driven Verification) | 状态 |
|------|---------|-----------|------------------------------------|:----:|
| **Phase 25** | **A1 + A7** | 通用 `mcp_config` (`stdio` + `Streamable HTTP`) + **Eager/Lazy Schema 按需加载** (`call_mcp_tool`) + **双轨无损轨迹与 `artifacts/`/`scratch/` 目录** | 1. 零改 Rust 代码挂载外部 `stdio` MCP Server；<br>2. Lazy 模式下 20+ MCP 工具仅占 <300 prompt tokens；<br>3. >16k 工具输出截断后可通过 `transcript_full.jsonl` 精确找回中间行 | ✅ 已完成 (`mcp_host.rs` / `transcript.rs`) |
| **Phase 26** | **A2 + A3** | 工作区层级发现 (`AGENTS.md` Rules + 目录型 `SKILL.md` 含 `references/`/`scripts/` + `plugin.json`) + **Lifecycle Hooks (`PreToolUse`/`PostToolUse`/`Stop`)** | 1. CWD 向上自动发现 `.rustclaw/` 与 `.agents/` 并按路径去重；<br>2. `PreToolUse` Hook 可拦截危险参数、动态覆写参数；<br>3. `Stop` Hook 可在验证未通过时强制续跑且不死循环 | ✅ 已完成 (`customization.rs` / `hooks.rs`) |
| **Phase 27** | **A4** | **响应式异步任务总线**：`WaitMsBeforeAsync` + `TaskManager` (`manage_task`) + 动态 `schedule` 工具 + **Reactive Inbox 唤醒** | 1. >2s 长命令自动转后台并立即释放会话锁；<br>2. 后台任务结束自动唤醒会话并推送通道通知；<br>3. 动态定时器支持 `timer_condition` 提前取消与 SQLite 持久化 | ✅ 已完成 (`task_manager.rs` / `schedule_tool.rs`) |
| **Phase 28** | **A6** | **`ask_question` 结构化多通道追问**（飞书卡片/微信序号菜单/WS）+ **三维边界权限矩阵与会话级 `"Always Allow"` 授权缓存** | 1. `ask_question` 挂起期间不阻塞 `/stop` 等通道指令；<br>2. 工作区内安全读写免审、外部路径 `ask`、同会话同类授权可缓存、`dyn_skill_*` 仍强制逐次审批 | ✅ 已完成 (`interaction.rs` / `permission.rs`) |
| **Phase 29** | **A5** | **有状态多轮 Subagent** (`define_subagent` / `send_message`) + **`ModelTier` 分级路由** (`lite/fast/pro`) + **`git worktree` 写隔离** + `run_workflow` 脚本编排 | 1. `send_message` 可多轮复用同一子代理上下文；<br>2. `research` 子代理自动路由至 `fast` 模型；<br>3. 两个 `worktree` 模式子代理并行改同一文件无竞态冲突 | ✅ 已完成 (`multi_agent.rs`) |
