# RustClaw 技术架构文档

> **当前基线版本**: v0.60.0 (300 workspace tests · `cargo clippy --all-targets` 0 warnings)
> **更新日期**: 2026-12-15
> **架构谱系**: 参考 OpenClaw (多通道网关控制平面) · Nous Research Hermes Agent (三层记忆与自进化闭环) · **Google Antigravity** (渐进式定制、懒加载工具与响应式多智能体运行时)
> **配套文档**:
> - [ANTIGRAVITY_ARCHITECTURE_EVOLUTION.md](ANTIGRAVITY_ARCHITECTURE_EVOLUTION.md) — 对标 Antigravity 的 v0.60.0 架构演进实装规范 (A1–A7 全部落地)
> - [PRODUCTION_READINESS.md](PRODUCTION_READINESS.md) — 生产加固阻塞项清单与实测验证记录
> - [FRAMEWORK_GAP_ANALYSIS.md](FRAMEWORK_GAP_ANALYSIS.md) — v0.48 对标 Hermes / OpenClaw 历史差距闭环记录 (G1–G12)
> - [roadmap.md](roadmap.md) — 阶段交付进度与后续演进路线图

---

## 一、项目定位与核心特性

### 1.1 项目定位

**RustClaw** 是一个基于 Rust (Tokio + Axum) 构建的高性能、低资源占用、本地优先的 **个人 AI 智能体网关 (Personal AI Agent Gateway)**。长驻守护进程统一接收来自飞书、个人微信、WebSocket、Webhook 与 REST API 的多模态消息，驱动具备工具治理、长短期记忆、自我进化技能与子代理编排能力的推理循环，并将状态持久化至本地 SQLite (WAL + FTS5)。

### 1.2 核心能力矩阵 (v0.56.0 实装基线)

| 领域 | 已落地核心能力 | 状态 |
|------|---------------|------|
| **多通道入站与幂等** | HTTP REST、通用 `/ws`、Webhook (同步 / `callback_url` 异步)、飞书 WebSocket 长连接与交互卡片、个人微信外部连接器契约；基于 SQLite `processed_events` 原子判重 | ✅ v0.45–v0.53 |
| **会话并发与三重预算** | 同会话 per-session `tokio::Mutex` 串行、跨会话并行；迭代上限 / 墙钟超时 (`max_loop_duration_ms`) / 协作式取消 (`CancellationToken`) 均优雅返回**部分成果**；锁前处理 `/clear` `/stop` `/approve` `/reject` | ✅ v0.48–v0.53 |
| **原生工具体系 (31 个)** | **9 个工作区与执行原语** (`file_read` 行区间、`file_edit` 精确补丁、`dir_list`、`grep_search`、免审批只读 `shell_inspect`、`file_write`、`shell_exec`、`opencode_generate`、`resume_read`) + **16 个 Agent-Reach 工具** (含零配置联网 `search_reach` / `weather_reach` / `image_gen` 等) + **6 个高阶认知工具** (`plan_manage`、`memory`、`session_search`、`skill_load`、`skill_manage`、`spawn_subagent`) | ✅ v0.56 |
| **工具治理与可用性门控** | `is_available()` 动态隐藏未配置/离线工具；JSON Schema 参数预校验回灌自修复；单轮多工具 `join_all` 并发执行与保序回放；`max_tool_result_chars` 保头保尾截断；`ToolPolicy` 黑白名单 + `principal` 级策略覆盖 + `ApprovalRegistry` 聊天内/REST 双轨人工审批 (fail-closed) | ✅ v0.49–v0.56 |
| **双模技能引擎** | **声明式 `SKILL.md` 专家 SOP**（系统提示词仅注入 1 行目录，经免审批 `skill_load` 按需懒加载正文，支持 `create_sop` 自沉淀）+ **动态可执行脚本**（生成 → `pending` → 审批 → `active` → 注册为 `dyn_skill_*`，沙箱内联执行且前缀强制逐次人工审批） | ✅ v0.54–v0.56 |
| **多 Provider 韧性与缓存** | 原生 **Google Gemini** (`GeminiProvider` + `thought_signature` 跨厂商兼容拍平)、OpenAI、Anthropic (顶层 `system`+`tools` `cache_control` 缓存断点)、NVIDIA NIM、OpenAI Responses API；指数退避重试 + 按错误码冷却熔断器 (429/401/5xx 自动切备) | ✅ v0.49–v0.55 |
| **三层记忆与安全压缩** | `MemoryProvider` 抽象 + `MEMORY.md`/`USER.md` 持久笔记 (带 Prompt 注入与泄密扫描) + SQLite FTS5 (CJK 分词 + BM25) `session_search` 跨会话检索；按 Token 预算触发压缩，`clean_old_tool_results` 省略旧输出、`sanitize_pairing` 保证 `tool_use`/`tool_result` 严格配对，并对丢弃历史生成结构化摘要防失忆 | ✅ v0.48–v0.56 |
| **上下文隔离子代理** | `spawn_subagent` 默认 `mode="research"` (严格只读工具集 + 独立会话吸收原始噪音)，支持 `tasks` 最多 4 路并发扇出、RAII 槽位守卫与迭代预算钳制 (≤10) | ✅ v0.52–v0.56 |
| **安全沙箱与多租户隔离** | `SandboxExecutor` (命令黑名单 + 30s 超时 + 内存上限，支持 `local` / `docker:IMG` / `docker+net:IMG`)；`env:VARNAME` 密钥间接引用；`RUSTCLAW_PROFILE` 全路径隔离 (`config`/`skills`/`logs`/`data`) | ✅ v0.50–v0.53 |
| **调度、观测与数据出口** | `[[schedules]]` 周期任务与跨通道通知；`GET /metrics` (Prometheus)、`GET /api/usage` (按模型 Token 统计)、`GET /api/tools`；`rustclaw sessions --export sharegpt` 轨迹导出 | ✅ v0.51–v0.54 |

---

## 二、整体系统架构

### 2.1 分层架构图 (v0.56.0 真实拓扑)

```
┌───────────────────────────────────────────────────────────────────────────────┐
│                           Ingress / Egress (多通道接入层)                      │
│  ┌────────────┐ ┌────────────┐ ┌──────────────┐ ┌────────────┐ ┌────────────┐ │
│  │ HTTP REST  │ │ WebSocket  │ │   Webhook    │ │ 飞书长连接  │ │ 个人微信   │ │
│  │ /api/*     │ │ GET /ws    │ │ sync / async │ │ WS + 卡片  │ │ 连接器契约 │ │
│  └─────┬──────┘ └─────┬──────┘ └──────┬───────┘ └─────┬──────┘ └─────┬──────┘ │
└────────┼──────────────┼───────────────┼───────────────┼──────────────┼────────┘
         └──────────────┴───────────────┼───────┬───────┴──────────────┘
                                        ▼       ▼
┌───────────────────────────────────────────────────────────────────────────────┐
│                        Gateway Control Plane (crates/gateway)                 │
│  • Bearer 鉴权与 CORS           • 入站事件幂等判重 (processed_events)          │
│  • 锁前控制指令拦截 (/clear /stop /approve /reject — 永不被运行中任务阻塞)    │
│  • ApprovalRegistry 审批广播    • [[schedules]] 定时调度器与结果通道回推       │
│  • 进度节流推送 (≥5s/会话)      • 60s 周期会话 TTL 维护 + 指标与管理 REST API  │
└───────────────────────────────────────┬───────────────────────────────────────┘
                                        ▼
┌───────────────────────────────────────────────────────────────────────────────┐
│                       Agent Execution Plane (crates/agent)                    │
│  • 会话并发控制: DashMap<SessionKey, Mutex> (同会话串行 / 跨会话并行)          │
│  • 协作取消与三重预算: max_loop_iterations · max_loop_duration_ms · watch 取消 │
│  • Prompt 稳定前缀组装: [base_system + 日期, memory, SOP 目录, 当前步骤计划]  │
│  • 认知闭环: plan_manage 步骤追踪 · spawn_subagent 只读/并发扇出 · 经验提示    │
└───────────┬───────────────────────────┬───────────────────────────┬───────────┘
            ▼                           ▼                           ▼
┌───────────────────────┐   ┌───────────────────────┐   ┌───────────────────────┐
│  Tool & Skill Plane   │   │    Provider Plane     │   │ Memory & Context Plane│
│ (crates/tool, skill)  │   │  (crates/provider)    │   │(memory/compress/store)│
│ • 31 原生工具注册表   │   │ • Gemini (原生+签名)  │   │ • MemoryProvider trait│
│ • is_available() 门控 │   │ • Anthropic (缓存断点)│   │ • MEMORY.md / USER.md │
│ • ToolPolicy+Principal│   │ • OpenAI / Responses  │   │ • 注入/泄密安全扫描   │
│ • JSON Schema 预校验  │   │ • NVIDIA NIM          │   │ • Token 级配对安全压缩│
│ • join_all 并发执行   │   │ • 指数退避 + 冷却熔断 │   │   (sanitize_pairing)  │
│ • SKILL.md SOP 懒加载 │   │   自动主备故障转移    │   │ • SQLite WAL + FTS5   │
│ • dyn_skill_* 沙箱闭环│   │ • Usage 全局原子统计  │   │   BM25 跨会话检索     │
└───────────────────────┘   └───────────────────────┘   └───────────────────────┘
```

> **架构演进纠偏说明**：早期版本 (v0.2–v0.47) 设计的 `LaneRouter` / `QueueHandler` 队列子系统及无工具的 `process_stream` 旁路已在 v0.48–v0.53 移除。当前真实并发模型为 **per-session `tokio::sync::Mutex` + 每请求独立 Tokio Task**，`route_lane(session_key)` 仅保留 `lane_0..lane_9` 可观测性分组标签。

### 2.2 端到端请求生命周期

1. **入站解析与幂等过滤**：通道层将外部事件归一化为 `Envelope { id, channel, session_key, message, timestamp, principal }`；飞书 `message_id`、微信 `msg_id`、Webhook `event_id` 经 `SQLiteSessionStore::mark_event_seen` (`INSERT OR IGNORE`) 原子判重，重推事件直接幂等丢弃。
2. **锁前控制面拦截**：`Gateway::handle_chat_command` 在获取会话锁**之前**拦截 `/stop` (`/cancel`)、`/approve <id>`、`/reject <id>`、`/clear`，确保会话正忙于长工具循环时用户依然能即时打断或放行审批。
3. **会话加锁与上下文装配**：获取 `session_locks[session_key]`，注册当轮 `cancel_tokens`；按稳定缓存顺序构造前缀（基础身份准则 → `MEMORY.md` 长期记忆 → 可用 `SKILL.md` SOP 1 行目录 → `session_plans` 当前活跃步骤清单）+ 历史对话消息。
4. **预算守护下的推理-工具循环 (`process_with_loop_budget`)**：
   - 每轮迭代前校验三重预算（取消信号、墙钟 deadline、剩余迭代数）；若触发预算边界，汇总已完成进展并返回带明确状态前缀（`[已取消]` / `[未完成 · 超时]` / `[未完成 · 达到迭代上限]`）的**部分结果**而非丢弃成果。
   - 若历史估算 Token 超过 `context_window_tokens * compression_threshold`，执行两阶段配对安全压缩，对丢弃区间调用 LLM（失败降级本地规则）生成摘要写回头部并经 `replace_messages` 落盘。
   - 调用 `ProviderClient::complete_with_tools`（内部处理重试、冷却熔断与多厂商故障转移，且与 `cancel_rx` 竞速）。
   - 若模型产出 `tool_calls`：持久化 `Content::ToolUse`，并发 (`join_all`) 执行当轮全部工具调用（每项工具依次过 JSON Schema 校验 → `ToolPolicy::for_principal` 允许检查 → `requires_approval` 异步审批挂起 → 超时包裹执行 → `max_tool_result_chars` 保头保尾截断），按原请求顺序回灌 `Role::Tool` (`Content::ToolResult`) 并进入下一轮。
5. **收尾与持久化**：模型给出纯文本最终答复后写入内存会话与 SQLite `messages` + `messages_fts` 索引，触发通道消息发送/飞书卡片完结更新，并释放会话锁。

---

## 三、Workspace 模块拓扑

Cargo Workspace 共包含 **14 个子 Crate**，依赖流向严格分层，禁止底层反向依赖上层：

```
rustclaw-cli / rustclaw-gateway
        │
        ▼
  rustclaw-agent  (聚合编排层: 唯一同时组合 tool/skill/provider/memory/compression/storage 的运行时)
        │
        ├──► rustclaw-tool        (工具抽象、工作区原语、沙箱后端、策略引擎、Reach 工具族)
        ├──► rustclaw-skill       (SKILL.md 声明式 SOP 引擎 + 动态脚本生成/校验/审批/SkillTool)
        ├──► rustclaw-provider    (Gemini / OpenAI / Anthropic / NVIDIA / Responses + 熔断降级)
        ├──► rustclaw-memory      (MemoryProvider trait + 双文件记忆 + 注入/泄密扫描)
        ├──► rustclaw-compression (Token 估算 + 配对安全清洗 sanitize_pairing + 压缩摘要)
        ├──► rustclaw-feishu      (飞书 WS 长连接、消息/图片收发、交互卡片流式更新)
        ├──► rustclaw-wechat      (个人微信连接器无关 HTTP 入站/出站通道实现)
        └──► rustclaw-channel     (通道通用 Trait 与事件类型定义)
                │
                ▼
  rustclaw-protocol · rustclaw-config · rustclaw-storage (基础协议、Profile 路径配置、SQLite WAL/FTS5)
```

| Crate (`crates/*`) | 核心职责与关键入口文件 |
|--------------------|-----------------------|
| `gateway` | Axum 0.7 HTTP/WS 控制平面、REST 路由、认证中间件、`ApprovalRegistry`、飞书/微信事件循环、`[[schedules]]` 定时器。入口：`crates/gateway/src/lib.rs` |
| `agent` | `AgentRuntime`、`SessionManager`、预算与取消循环 (`crates/agent/src/lib.rs`)、6 个高阶内置工具 (`builtin_tools.rs`)、Prometheus 原子计数器 (`metrics.rs`) |
| `tool` | `Tool` trait、`ToolRegistry`、`SandboxExecutor` (`Local`/`Docker`)、`ToolPolicy` (`lib.rs`)、正交工作区工具与只读 `shell_inspect` (`workspace_ops.rs`)、16 个外部触达工具 (`reach.rs`) |
| `skill` | 双模技能管理：`SopSkill` frontmatter 解析与内置/磁盘 SOP 发现 (`sop.rs`)、动态代码技能生命周期 (`lib.rs`)、`dyn_skill_*` 可调用沙箱包装器 (`skill_tool.rs`) |
| `provider` | `LlmProvider` trait、`ProviderClient` 有序故障转移与冷却熔断器、`GeminiProvider` / `OpenAiProvider` / `AnthropicProvider` / `OpenAiResponsesProvider`、进程级 `Usage` 统计 |
| `memory` | `MemoryProvider` trait、`MemoryManager` (`MEMORY.md` 2200 字 / `USER.md` 1375 字上限)、Prompt 注入与敏感凭据外泄正则扫描器 |
| `compression` | 中英混合 Token 估算 (`estimate_tokens`)、旧工具输出省略、`sanitize_pairing` 配对修复、压缩摘要生成素材 |
| `storage` | `SQLiteSessionStore` (Rusqlite Bundled + WAL + CJK FTS5 全文检索 + BM25 排序)、`processed_events` 入站幂等表、ShareGPT JSONL 导出 (`session_to_sharegpt`) |
| `feishu` | 飞书开放平台长连接 (`WebSocketManager`)、群聊/私聊白名单与 `@` 触发、图片资源上传下载、交互式状态卡片 |
| `wechat` | `WeChatChannel`：对接外部微信连接器的稳定 HTTP 入站 (`ingest`) 与回调发送 (`connector_send_url`)、群聊/私聊权限与多模态图片透传 |
| `channel` | `Channel` 抽象接口与基础通道元数据定义 |
| `protocol` | `Envelope` (含 `principal`)、`Message`、`Role`、`Content` (`Text` / `Image` / `ToolUse` / `ToolResult` / `Parts`)、`ToolCallSpec` (含可选 `thought_signature`) |
| `config` | `Config` TOML 反序列化、`env:VARNAME` 密钥解析、`RUSTCLAW_PROFILE` 隔离路径访问器 (`config_path` / `skills_dir` / `active_skills_dir` / `pending_skills_dir` / `data_dir` / `logs_dir`) |
| `cli` | `rustclaw` 命令行管理端：网关启停守护、会话查询与导出、配置读写、模型与技能管理、健康自检 (`doctor`) |

---

## 四、智能体运行时与执行闭环

### 4.1 会话并发与取消机制

- **同会话串行，跨会话并行**：`AgentRuntime` 维护 `session_locks: DashMap<String, Arc<tokio::sync::Mutex<()>>>`。不同用户或不同群聊的会话完全并发；同一会话的并发请求按锁排队，防止历史读写竞态。
- **协作式即时取消**：每轮任务开始时在 `cancel_tokens` 注册 `tokio::sync::watch::Sender<bool>`。无论是 `POST /api/session/:id/cancel` 还是聊天内发送 `/stop`，均绕过会话锁直接向 `watch` 通道发信号，中断正在等待的 LLM 请求或工具批次。
- **后台内存回收**：Gateway 每 60 秒调用 `AgentRuntime::maintenance()`，驱逐超过 `session_ttl_seconds` (默认 3600s) 或超出内存上限的冷会话并回收对应锁句柄；SQLite 持久化历史保留 90 天。

### 4.2 协议化工具转录与并发批次

- 历史消息严格采用结构化枚举而非拼凑系统提示文本：
  - Assistant 发起调用：`Content::ToolUse { text, tool_calls: Vec<ToolCallSpec> }`
  - 工具执行结果：`Role::Tool` + `Content::ToolResult { tool_call_id, name, output }`
- 单轮若包含多个工具调用（例如并行搜索多个关键词或同时读取多个文件），运行时通过 `futures_util::future::join_all` **并发执行**，收集完毕后严格按模型请求的原始顺序写回会话历史，兼顾低延迟与 Provider 配对确定性。

### 4.3 高阶认知原语 (v0.56.0)

对标现代自主 Agent 范式，`crates/agent/src/builtin_tools.rs` 内置三大上下文治理机制：
1. **结构化任务清单 (`plan_manage`)**：3 步以上复杂任务建立 `pending` / `in_progress` / `done` / `failed` / `skipped` 步骤表，活跃计划每轮自动注入系统上下文，防止长链路推理偏航。
2. **只读隔离子代理与并发扇出 (`spawn_subagent`)**：
   - 默认 `mode = "research"`：子代理在独立 `sub:<uuid>` 会话中运行，工具策略强制收窄为只读工具集（禁止写文件、禁止 `shell_exec`、禁止发帖等副作用，且禁止递归再派生子代理），由子代理消化数万字原始网页/代码噪音后仅向父会话返回高信噪比结论。
   - 支持 `tasks: [...]` 一次并发扇出最多 4 个子任务，由原子槽位守卫 `SubAgentSlotGuard` (RAII `Drop`) 严格限制全局并发子代理总数 ≤ 4、单子代理迭代 ≤ 10。
3. **跨会话长时记忆召回 (`session_search`)**：对历史会话做中英文混合分词（ASCII 词元 + CJK 单字切分）写入 SQLite FTS5 虚拟表，按 BM25 相关性召回过往会话片段（自动排除当前会话与 `sub:*` 临时子代理会话）。

---

## 五、工具体系、双模技能与多 Provider 韧性

### 5.1 31 个原生工具全景分类表

除动态注册的 `dyn_skill_<name>` 外，系统默认装配 **31 个原生工具**，由 `Tool::is_available()` 结合 `ToolPolicy` 动态裁剪发往模型的 Schema 列表：

| 分类 | 工具名称 | 免审批 | 可用性门控 (`is_available`) 与核心说明 |
|------|---------|:------:|---------------------------------------|
| **工作区与执行原语 (9)** | `file_read` | ✅ | 常驻；支持 1-based `start_line` / `end_line` 精确行区间读取 |
| | `file_edit` | ✅ | 常驻；精确唯一子串替换或批量互不重叠 `edits` 原子补丁 |
| | `dir_list` | ✅ | 常驻；深度受控目录遍历，自动跳过 `.git` / `target` / `node_modules` |
| | `grep_search` | ✅ | 常驻；工作区文本/正则快速检索，自动跳过二进制与构建产物 |
| | `shell_inspect` | ✅ | 常驻；**纯只读命令白名单** (`ls`/`pwd`/`ps`/`df`/`rg`/`grep`/`git status\|log\|diff\|show\|branch` 等)，直接 `Command` argv 执行（禁 `sh -c` 元字符与 git hooks） |
| | `file_write` | ✅ | 常驻；受 `allowed_dirs` 路径穿越保护的文件创建/覆写 |
| | `shell_exec` | ❌ 默认需审 | 常驻；经 `SandboxExecutor` (`Local` / `Docker`) 执行任意 Shell 命令 |
| | `opencode_generate` | ✅ | 仅当 `PATH` 检测到 `opencode` 二进制时暴露 |
| | `resume_read` | ✅ | 常驻；结构化读取本地 Markdown 简历供招聘匹配使用 |
| **高阶认知与自进化 (6)** | `plan_manage` | ✅ | 常驻；维护当前会话多步执行计划 |
| | `memory` | ✅ | 挂载 `MemoryProvider` 时启用；`add`/`replace`/`remove`/`list`/`search` 持久记忆 |
| | `session_search` | ✅ | 挂载 `SQLiteSessionStore` 时启用；FTS5 + BM25 跨会话历史检索 |
| | `skill_load` | ✅ | 挂载 `SkillManager` 时启用；按名称懒加载 `SKILL.md` 专家 SOP 全文 |
| | `skill_manage` | ✅* | 挂载 `SkillManager` 时启用；`create_sop`/`delete_sop` 即时生效，`create` 代码技能进入 `pending` 待人工审批 |
| | `spawn_subagent` | ✅ | `enable_subagent()` 激活后常驻；支持 `research`/`general` 与 1–4 路 `tasks` 并行 |
| **外部触达 Agent-Reach (16)** | `search_reach` | ✅ | **零配置常驻**；级联降级链：Tavily → Brave → Exa → SearXNG → **Gemini 原生 `google_search` Grounding** → 内置零密钥中英双语多源 RSS 并发检索 + 相关性重排 + Top-2 正文摘录 |
| | `weather_reach` | ✅ | **零配置常驻**；Open-Meteo (含中国城市人口/行政级别消歧) + `wttr.in` 降级 |
| | `web_reach` | ✅ | 常驻；Jina Reader 网页正文提取（内置内网/环回/云元数据 IP SSRF 拦截） |
| | `feed_reach` | ✅ | 常驻；RSS / Atom 订阅源解析 |
| | `reddit_reach` | ✅ | 常驻；Reddit JSON 接口检索与热帖读取 |
| | `weibo_reach` | ✅ | 常驻；微博热搜榜与公开动态抓取 |
| | `video_reach` | ✅ | 仅当本机安装 `yt-dlp` 时暴露 |
| | `github_reach` | ✅ | 仅当本机安装 `gh` CLI 时暴露 |
| | `twitter_reach` | ✅ | 仅当本机安装 `xreach` CLI 时暴露 |
| | `image_gen` | ✅ | 仅当配置 `image_gen_base_url` + `image_gen_api_key` 时暴露 |
| | `xhs_reach` | ✅ | 远端端点或本地 MCP 端口 (`127.0.0.1:8080` 等 TCP 探活缓存命中) 在线时暴露 |
| | `douyin_reach` | ✅ | 同上，按 MCP 端点在线状态自动显隐 |
| | `linkedin_reach` | ✅ | 同上，按 MCP 端点在线状态自动显隐 |
| | `wechat_reach` | ✅ | 同上（微信公众号内容检索 MCP 桥接） |
| | `boss_zhipin_reach` | ✅ | 同上；支持职位搜索、手机号+短信两步登录与自动投递 |
| | `podcast_reach` | ✅ | 同上（小宇宙播客 MCP 桥接） |

> 注：在非交互式通道（如无人值守定时任务或无审批回调上下文）中，运行时还会自动从发给 LLM 的工具 Schema 列表里滤除当前调用者必须人工审批的工具，避免模型发起注定超时的阻塞调用。

### 5.2 双模技能引擎 (`SKILL.md` SOP vs `dyn_skill_*`)

RustClaw 严格区分**声明式知识流程 (零代码执行风险)** 与 **动态生成代码 (不可信宿主执行风险)**：

1. **声明式专家 SOP (`crates/skill/src/sop.rs`)**：
   - 采用带 YAML frontmatter (`name`, `description`, `tags`) 的 Markdown 文件，按优先级加载：内置默认 SOP (`deep-web-research`、`codebase-investigation`、`daily-briefing`) → `<skills>/sop/*.md` → `<skills>/*/SKILL.md`（磁盘同名文件可覆盖内置 SOP）。
   - **渐进式披露 (Progressive Disclosure)**：系统提示词仅注入紧凑的 1 行目录（名称 + 适用场景描述），不消耗长篇 Prompt Token；模型识别到匹配任务时调用免审批的 `skill_load` 按需读取完整操作手册。
2. **动态可执行脚本技能 (`crates/skill/src/skill_tool.rs`)**：
   - Agent 通过 `skill_manage(action="create")` 提交的脚本写入 `Config::pending_skills_dir()/<id>.json`（经过名称合法性、不可见控制字符与危险命令静态检查）。
   - 经用户审批 (`POST /api/skill/:id/approve`) 后移至 `Config::active_skills_dir()/<id>.json`，Shell 与 Python 技能即时封装为 `SkillTool` 注册进 `ToolRegistry`，工具名为 `dyn_skill_<sanitized_name>`（网关重启时 `SkillManager::init()` 自动重新上线，删除即注销；Rust/JS 暂仅归档不注册为可调用工具）。
   - **双重安全边界**：
     - 源码与单个 JSON 参数均经严格的 POSIX 单引号转义后内联进 `SandboxExecutor` (`sh -c '<src>' <name> '<json>'` / `python3 -c '<src>' '<json>'`)，不依赖宿主机临时文件挂载，确保 `local` 与 `docker:IMG` 后端行为完全一致且参数绝无法逃逸为代码。
     - `ToolPolicy::requires_approval` 对 `dyn_skill_` 前缀**硬编码无条件返回 `true`**（任何配置文件均无法豁免），每次调用仍需人工确认（`/approve <id>` 或 REST）。前缀刻意不用 `skill_`，避免误伤内置的 `skill_manage` 与 `skill_load`。

### 5.3 多 Provider 架构与冷却熔断器

`ProviderClient` 持有按优先级排序的 `Vec<Arc<dyn LlmProvider>>`（主模型 + 任意个备用模型）：
- **支持 5 类协议后端**：
  - `gemini` / `google` (`GeminiProvider`)：原生对接 Google Generative Language `generateContent` 接口，完整保留 Gemini 推理模型的 `thought_signature` 签名；当发生跨厂商主备切换回放历史时，自动将非 Gemini 产生的无签名历史工具轮次安全拍平为文本上下文，避免 Gemini 思维模型返回 400 签名校验错误。
  - `anthropic` (`AnthropicProvider`)：自动提取前导 `System` 消息提升至顶层 `system` 数组并在末块及 `tools` 末项注入 `cache_control: {"type": "ephemeral"}`，稳定命中 Prompt Cache。
  - `openai` (`OpenAiProvider`)：标准 `/v1/chat/completions`（兼容 DeepSeek、Moonshot、vLLM 等端点）。
  - `nvidia` / `nim`：预设 `https://integrate.api.nvidia.com/v1` 与 NVIDIA 模型超时参数。
  - `openai-responses` (`OpenAiResponsesProvider`)：对接 `/v1/responses` 扁平条目协议。
- **冷却熔断器 (Cooldown Circuit-Breaker)**：除了单次调用对 429/5xx 做指数退避重试外，每个 Provider 实例维护原子冷却截止时间戳（遇 429 限流冷却 30s、遇 401/403 鉴权失败冷却 300s、重试耗尽的 5xx 冷却 15s）。在多步工具循环的后续轮次中，熔断期内的主节点会被零延迟跳过，直接路由至健康的备用 Provider。

---

## 六、三层记忆、配对安全压缩与数据持久化

### 6.1 三层记忆架构

1. **Layer 1 — 会话工作记忆 (In-Memory + SQLite)**：`SessionManager` 维护活跃会话消息栈，每次变更同步落盘 `state.db`。
2. **Layer 2 — 持久画像与笔记 (`crates/memory`)**：通过 `MemoryProvider` trait 解耦（便于扩展向量库后端）。默认实现 `MemoryManager` 管理 `<data_dir>/memories/MEMORY.md` (Agent 长期工作笔记) 与 `USER.md` (用户偏好画像)。写入前必过安全扫描器，拦截 Prompt Injection 诱导指令与私钥/Token 外泄模式。
3. **Layer 3 — 跨会话语义与关键词召回 (`crates/storage`)**：SQLite WAL 模式下的 `messages_fts` (FTS5) 索引，通过 `session_search` 实现跨历史会话的 BM25 检索，并通过 `parent_session_id` 追踪父子代理会话谱系。

### 6.2 配对安全上下文压缩 (`crates/compression`)

针对长任务多轮工具调用极易撑爆窗口且粗暴截断会导致 Provider 返回 `400 Bad Request`（孤儿 `tool_use` / `tool_result`）的核心痛点，压缩管线遵循三条硬不变量：
1. **中英感知 Token 预算**：`estimate_tokens` 按 ASCII ≈ 4 chars/token、CJK ≈ 1 char/token 估算，消除按 UTF-8 字节数将中文高估 3 倍的缺陷。
2. **两阶段无孤儿裁剪**：
   - 阶段一 (`clean_old_tool_results`)：保留最近 3 条工具结果的完整输出，更早的 `ToolResult` **仅将正文替换为省略占位符而不删除消息条目**，天然维持配对结构。
   - 阶段二 (窗口截断 + `sanitize_pairing`)：若仍超阈值则切除头部旧对话，随后强制过 `sanitize_pairing()`——移除开头无配对的孤儿 `ToolResult`，并为被切掉结果的孤儿 `ToolUse` 合成占位 `ToolResult`。
3. **防失忆结构化摘要**：被切除的消息区间 (`CompressionResult.dropped`) 在落盘前交由 LLM 提炼为结构化进展摘要（LLM 异常时降级为 `ContextCompressor::local_summary` 提取已调用工具与关键结论），作为 `System` 消息锚定在历史头部，避免 Agent 遗忘已执行的副作用操作（如重复发帖或重复投递）。

---

## 七、多通道接入、安全治理与运维隔离

### 7.1 入站通道与聊天控制面

| 通道 | 接入方式 | 权限与交互特性 |
|------|---------|---------------|
| **HTTP REST** | `POST /api/message` | Bearer Token 鉴权，同步返回 JSON 响应 |
| **WebSocket** | `GET /ws` | 长连接双向帧；未传 `sessionKey` 时按连接自动复用会话 |
| **Webhook** | `POST /webhook`、`POST /webhook/:source` | 兼容多字段文本提取 (`text`/`content`/`message`/`query`/`prompt`)；传 `callback_url` 自动切换 `202 Accepted` 异步回调；按 `event_id`/`id` 判重 |
| **飞书 (Feishu)** | 官方开放平台 WebSocket 长连接 (`crates/feishu`) | 无需公网 IP；支持私聊/群聊白名单、`@机器人` 触发、入站图片自动转 `Content::Image` 多模态、出站渲染图片自动上传、Thinking/Generating/Complete 交互状态卡片、进度与审批推送 |
| **个人微信** | 连接器无关 HTTP 契约 (`crates/wechat`) | 外部连接器推送至 `POST /channel/wechat/inbound`（按 `msg_id` 判重），网关回复回调 `connector_send_url`；复用私聊/群聊白名单、`@` 规则与多模态图片链路 |
| **定时调度** | `config.toml` `[[schedules]]` | `every = "30s" \| "10m" \| "2h" \| "1d"` (下限 10s)；共享 `schedule:<name>` 会话上下文，支持配置 `notify_session` / `notify_channel` 主动推送执行结果与失败告警 |

### 7.2 纵深安全模型与 Profile 隔离

- **网络与认证边界**：默认仅监听 `127.0.0.1:18789`；配置 `[gateway.auth] api_key` 后，除 `GET /health` 外所有端点强制校验 `Authorization: Bearer <key>`。`WebReachTool` 内置 DNS/IP 校验拒绝访问私有网段、环回地址与云厂商 `169.254.169.254` 元数据端点。
- **按调用者工具策略 (`PrincipalPolicy`)**：`Envelope.principal` 记录真实发起人标识（如飞书 `open_id`、微信 `wxid`），`[tools.principals.<id>]` 可精细覆盖每个用户在群聊或私聊中允许调用的工具集与审批要求。
- **密钥零明文落盘**：所有配置项密钥（Provider `api_key`、网关 `api_key`、飞书 `app_secret`、微信 `send_token`、搜索与生图 Key、平台 Cookie）全面支持 `"env:VARNAME"` 语法，加载时由 `Config::resolve_secret_refs()` 从环境变量动态注入。
- **严格 Profile 隔离 (`RUSTCLAW_PROFILE`)**：设置 `RUSTCLAW_PROFILE=<name>`（仅允许 `[A-Za-z0-9_-]`）后，配置、技能、日志与 SQLite 数据目录全部隔离至独立命名空间；全仓所有路径解析强制收敛于 `Config::config_path()`、`skills_dir()`、`active_skills_dir()`、`pending_skills_dir()`、`logs_dir()` 与 `data_dir()`，杜绝跨角色凭据串号。

---

## 八、API 端点参考

> **路由语法注意**：项目固定依赖 `axum = "0.7"`，代码中路径参数必须写成 `:id` / `:name` / `:source`（在 axum 0.7 中写 `{id}` 会被当作字面量路径导致 404）。下表 `{id}` 仅作文档占位阅读。
> 启用 `[gateway.auth] api_key` 时，除 `/health` 外均需请求头 `Authorization: Bearer <api_key>`。

| 方法 | 路径 | 功能说明 |
|------|------|---------|
| `GET` | `/health` | 免鉴权健康检查，返回网关状态与版本号 |
| `GET` | `/metrics` | Prometheus 文本格式运行指标（循环次数、迭代数、工具调用/失败数、Provider 错误、压缩次数与 Token 累计） |
| `GET` | `/api/usage` | 进程级 Token 消耗统计（总计及按模型明细） |
| `GET` | `/ws` | 通用 WebSocket 升级端点，文本或 JSON `{ "sessionKey": "...", "content": "..." }` 驱动对话 |
| `POST` | `/api/message` | 标准 REST 对话入口 |
| `POST` | `/webhook` | 通用外部事件入站（支持同步返回或 `callback_url` 202 异步回调，`event_id` 幂等判重） |
| `POST` | `/webhook/{source}` | 按路径指定 `source` 标识的 Webhook 入站 |
| `POST` | `/channel/wechat/inbound` | 个人微信外部连接器消息推送入站端点（按 `msg_id` 幂等判重） |
| `POST` | `/api/meetings/lookup` | 免工具直连的限定证据会议问答端点（校验 1–4 条 `evidence`、总长 ≤32KB） |
| `POST` | `/api/meetings/draft` | 免工具直连的会议纪要草拟端点（`transcript` ≤200KB） |
| `GET` | `/api/session` | 列出活跃内存会话元数据 |
| `GET` | `/api/session/{id}` | 查看指定会话详情 |
| `DELETE` | `/api/session/{id}` | 删除指定会话并清理内存状态 |
| `POST` | `/api/session/{id}/cancel` | 协作式中止指定会话正在执行的推理/工具循环（返回部分结果） |
| `GET` | `/api/session/{id}/artifacts` | 列出指定会话 `artifacts/` 目录下的交付产物（支持 `?file=<rel_path>` 安全读取正文） |
| `GET` | `/api/agent` | 列出所有 Agent 会话运行视图 |
| `GET` | `/api/agent/{id}` | 获取指定 Agent 会话详情与完整消息列表 |
| `GET` | `/api/tools` | 列出当前注册表的**真实可调用工具清单**（含 `is_skill` / `available` / `allowed` / `requires_approval` 状态） |
| `GET` | `/api/mcp` | 查看声明式 `mcp_config.json` 已挂载 MCP Servers 及 Lazy 目录状态 |
| `GET` | `/api/tools/approvals` | 查询当前挂起等待裁决的工具调用审批请求 |
| `POST` | `/api/tools/approvals/{id}` | 裁决挂起的工具调用：`{ "approved": true \| false, "always_allow": true \| false }` |
| `GET` | `/api/interactions` | 查询当前挂起等待回答的结构化人机追问 (`ask_question`) |
| `POST` | `/api/interactions/{id}` | 提交结构化追问答案解挂会话 |
| `GET` | `/api/skill` | 列出动态技能（`active` + `pending`）与已加载 SOP |
| `POST` | `/api/skill` | 提交新的动态技能进入 `pending` 队列 |
| `POST` | `/api/skill/{id}/approve` | 批准 `pending` 技能移入 `active`；Shell/Python 技能即时上线为 `dyn_skill_*` 可调用工具 |
| `POST` | `/api/skill/{id}/reject` | 拒绝并移除 `pending` 技能 |
| `GET` | `/api/skill/approval/subscribe` | 订阅技能审批请求实时 SSE 事件流 |
| `GET` / `POST` | `/api/config` | 读取脱敏运行配置 / 校验配置更新字段 |
| `POST` | `/api/config/save` | 持久化保存配置变更至当前 Profile 的 `config.toml` |
| `POST` | `/api/config/model` | 切换默认模型名称并写回配置 |
| `GET` | `/api/channel` | 列出全部已注册通道开关状态 |
| `GET` / `POST` | `/api/channel/{name}` | 查看或更新指定通道配置 |
| `GET` | `/api/channel/feishu/status` | 查询飞书长连接在线状态与统计信息 |
| `GET` | `/api/memory/status` | 查看三层记忆后端挂载状态 |
| `GET` | `/api/memory/stats` | 查看 `MEMORY.md` / `USER.md` 条目数与字符配额使用率 |
| `GET` | `/api/security/audit` | 运行配置与沙箱策略安全自检报告 |
| `GET` | `/api/system/version` | 查询系统版本构建信息 |
| `GET` | `/api/system/update/check` | 检查版本更新信息 |

---

## 九、CLI 与目录布局参考

### 9.1 双二进制协作架构

- `rustclaw-gateway`：纯网关服务端进程，可独立部署于 systemd / 容器中。
- `rustclaw` (`crates/cli`)：运维与交互 CLI，既负责守护管理 `rustclaw-gateway` 生命周期，也通过 HTTP API 与网关通信；`sessions --export` 等离线子命令可直接读取本地 SQLite 库无需网关在线。

```bash
# 服务生命周期
rustclaw start [--detach] [--port 18789]
rustclaw stop | restart | status | health | doctor

# 配置、模型与工具检视
rustclaw config --show | --path | --get KEY | --set KEY=VALUE
rustclaw models list | switch <model>
rustclaw tools list | info <tool_name>

# 会话管理与训练轨迹导出
rustclaw sessions list | show <session_key>
rustclaw sessions --export sharegpt [--session <key>] [--output trajectories.jsonl]
```

### 9.2 标准目录结构 (支持 `RUSTCLAW_PROFILE` 隔离)

默认 Profile (`default` 或未设置环境变量) 路径如下；设置 `RUSTCLAW_PROFILE=<name>` 时自动映射至各自目录下的 `profiles/<name>/` 子目录：

```text
~/.config/rustclaw/                   # Config::config_path().parent()
├── config.toml                       # 主配置文件 (密钥用 "env:VARNAME")
└── skills/                           # Config::skills_dir()
    ├── pending/<id>.json             # 待人工审批的动态生成代码技能
    ├── active/<id>.json              # 已批准激活的动态技能 (启动自动注册 dyn_skill_*)
    ├── sop/*.md                      # 用户/Agent 创建的 SKILL.md 专家 SOP
    └── <skill_name>/SKILL.md         # 目录型专家 SOP

~/.rustclaw/                          # Config::data_dir()
├── state.db                          # SQLite WAL 库 (sessions / messages / messages_fts / processed_events)
├── memories/
│   ├── MEMORY.md                     # Agent 持久笔记
│   └── USER.md                       # 用户偏好画像
└── images/                           # image_gen 默认生成图片输出目录

~/.local/share/rustclaw/logs/         # Config::logs_dir() (按平台 data_local_dir 解析)
```

---

## 十、对标 Google Antigravity 的七大高阶架构能力 (v0.60.0 已落地)

在完成 Hermes Agent 与 OpenClaw 能力闭环的基础上，RustClaw 在 Phase 25–29 (v0.60.0) 完整落地了参考 **Google Antigravity** 的 **7 项核心运行时与定制化架构升级**（完整契约、流程图与 YAGNI 边界详见 [ANTIGRAVITY_ARCHITECTURE_EVOLUTION.md](ANTIGRAVITY_ARCHITECTURE_EVOLUTION.md)）：

1. **A1 · 通用 MCP 宿主与 Eager/Lazy 分级 Schema 加载 (P0)**
   以声明式 `mcp_config.json`（同时支持本地 `stdio` 子进程托管与远程 `Streamable HTTP`）替代 `reach.rs` 中按平台硬编码的 6 个 HTTP `McpClient`。默认采用 **Lazy 模式**：仅在系统提示词注入 `<server>: <tool>` 极简名称目录，将完整 JSON Schema 缓存于磁盘，由模型按需检视并经通用 `call_mcp_tool` / `read_mcp_resource` 调用，大幅削减多 MCP 场景的常驻 Prompt Token 消耗。
2. **A2 · 五级分层定制引擎：Rules · 复合目录型 Skills · Plugins (P0)**
   从当前工作区向上递归发现 `.rustclaw/`（兼容 `.agents/` 与 `AGENTS.md`），建立 `Workspace > Profile > Builtin` 覆盖优先级：支持 `always_on` / `glob` / `model_decision` 条件触发与路径去重的 **Rules**；支持携带 `references/` 与 `scripts/` 子目录做二级渐进式披露的复合 **Skills**；以及一键打包 `rules + skills + hooks + mcp_config` 的 **Plugin** 组合包。
3. **A3 · 确定性生命周期钩子 (`Lifecycle Hooks`, P0)**
   引入 `hooks.json` 在 `SessionStart`、`PreInvocation`、`PreToolUse`（支持正则 `matcher`、四态决策 `allow|deny|ask|force_ask` 与 `overwrite` 参数覆写）、`PostToolUse`（输出脱敏/追加诊断）与 `Stop`（完成度校验阻止早停）五个关键切面植入确定性脚本守卫。
4. **A4 · 响应式异步任务总线 (`WaitMsBeforeAsync` + Reactive Inbox, P1)**
   为长耗时命令与子任务引入 `wait_ms_before_async` 平滑晋升机制：快任务当前轮内联返回，慢任务自动转入 `TaskManager` 后台运行并**立即释放会话锁**；配套 `manage_task` (状态/stdin/终止) 与 Agent 可调用的动态 `schedule` 工具（支持 `timer_condition` 消息到达提前取消），后台完成通过 **Reactive Inbox** 自动唤醒会话推送结果，彻底消除阻塞轮询。
5. **A5 · 有状态多智能体、模型分级路由、写隔离与脚本化 Workflow (P2)**
   将一次性 `spawn_subagent` 升级为可动态定义角色 (`define_subagent`)、可通过 `send_message(session_key)` 多轮复用暖上下文的有状态子代理；新增 `ModelTier` (`lite` / `fast` / `pro` / `inherit`) 将高并发调研扇出自动路由至轻量低成本模型；为并行写子代理提供 `git worktree` 秒级隔离工作树；并引入基于本地 IPC 的 Python 确定性编排工具 `run_workflow` (`parallel` / `pipeline` / Schema 强校验 `finish`)。
6. **A6 · 多通道结构化追问 (`ask_question`) 与三维边界权限缓存 (P1)**
   新增协议中立的 `ask_question` 单选/多选工具（自动适配飞书交互按钮卡片、微信序号菜单与 WS 事件，挂起期间不阻塞控制指令）；将一维工具名审批升级为“工作区内外文件边界 × 命令前缀/网络域名 × 会话级 `"Always Allow"` 授权缓存”三维权限矩阵（`dyn_skill_*` 仍保持强制逐次审批）。
7. **A7 · 双轨无损轨迹与会话产物目录 (`Transcript Full` + `Artifacts`, P0)**
   建立 `<data_dir>/sessions/<sid>/{artifacts,scratch,logs}` 隔离目录：`transcript.jsonl` 保持紧凑截断以保护上下文窗口，同时 `transcript_full.jsonl` 无损追加原始超长工具输出并在截断处嵌入精确行号回查指针，配合独立 `artifacts/` 目录规范承载长篇报告与交付文件。

---

## 十一、版本演进历史

| 版本 | 日期 | 关键架构演进摘要 |
|------|------|-----------------|
| v0.1.0 – v0.3.0 | 2026-03 | Workspace 初始化、Axum WebSocket 网关、基础 Agent 循环、沙箱执行器、OpenCode CLI 与 NVIDIA 接入 |
| v0.4.0 – v0.14.1 | 2026-03 | Agent-Reach 工具族 (Web/Video/GitHub/Feed/社交/MCP 桥接)、`governor` 速率限制、REST 管理 API 与完整 CLI |
| v0.15.0 – v0.35.0 | 2026-04 | Phase 15 记忆与自进化：SQLite WAL 存储、三层记忆 (`MEMORY.md`/`USER.md`)、注入安全扫描、上下文压缩、Prompt 缓存策略、`SkillManageTool`、会话谱系 (147 tests) |
| v0.36.0 – v0.43.0 | 2026-04 | Phase 16–17.5 飞书 WebSocket 长连接与交互卡片、多模态图片协议 (`Content::Image`)、扫码登录自动化 |
| v0.45.0 – v0.47.0 | 2026-06 | 通用 `/ws` 与 `/webhook` (同步/异步回调)、个人微信通道 (`crates/wechat`)、BOSS/小红书短信两步登录与 `image_gen` 文生图 |
| v0.48.0 | 2026-06-20 | 原生 `Content::ToolUse`/`ToolResult` 转录重构、压缩结果持久化、移除未接线的 `Lane/Queue` 死代码 |
| v0.49.0 – v0.52.0 | 2026-07 – 08 | 对标 Hermes/OpenClaw 闭环 G1–G12：`ToolPolicy`+`ApprovalRegistry`、Anthropic 顶层 `cache_control`、多 Provider 重试降级、`is_available()` 门控、`Local`/`Docker` 执行后端、`MemoryProvider` trait、`RUSTCLAW_PROFILE`、`[[schedules]]`、`spawn_subagent`、ShareGPT 导出、OpenAI Responses API |
| v0.53.0 | 2026-08-14 | 生产上线加固 (P0–P2 + X1/X2)：`sanitize_pairing` 配对安全压缩与丢弃摘要、Token 级预算、`processed_events` 入站幂等、三重预算返回部分结果、锁前聊天指令、并发工具批次、参数 Schema 校验、`/metrics` 与 `/api/usage`、按 `principal` 权限覆盖、修复 axum 0.7 `:id` 路由与 Profile 路径隔离 |
| v0.54.0 | 2026-08-14 | 技能执行闭环：已批准 Shell/Python 技能注册为 `dyn_skill_*` 可调用沙箱工具、`dyn_skill_` 前缀无条件强制审批、`GET /api/tools` (254 tests) |
| v0.55.0 | 2026-12 | 原生 Google `GeminiProvider`、`thought_signature` 跨厂商隔离与历史拍平、多 Provider 按错误码冷却熔断器、免工具会议问答/纪要端点 (`/api/meetings/*`) |
| v0.56.0 | 2026-12 | 正交原语与专家 SOP 升级：新增 `file_edit` / `dir_list` / `grep_search` / 免审只读 `shell_inspect` 与 `file_read` 行区间；零密钥级联 `search_reach` (含 Gemini Native Search Grounding + 双语 RSS 重排) 与 `weather_reach`；`SKILL.md` 声明式 SOP 引擎与免审 `skill_load` 懒加载；`plan_manage` 步骤规划、`spawn_subagent` `research` 只读隔离与 `tasks` 并发扇出、`session_search` FTS5+BM25 跨会话召回 (287 tests) |
| **v0.60.0** | **2026-12-15** | **对标 Google Antigravity 架构全面升级 (Phase 25–29, A1–A7)**：通用 `mcp_config.json` (`stdio` + `Streamable HTTP`) 与 Eager/Lazy 分级 Schema 加载 (`mcp_tool_inspect`/`call_mcp_tool`/Resources)；五层递归定制发现 (`AGENTS.md` 条件 `Rules`、带 `references/`/`scripts/` 的复合目录 `SKILL.md`、`Plugin` 包)；6 类确定性 Lifecycle Hooks (`PreToolUse` 覆写/四态决策、`Stop` 防早停)；`WaitMsBeforeAsync` 异步任务总线 + `manage_task` + 动态 `schedule` (`timer_condition` 提前取消 + SQLite 持久化) + Reactive Wakeup；多通道结构化追问 `ask_question` + 三维边界权限与会话授权缓存；有状态多轮 Subagent (`define_subagent`/`invoke_subagent`/`send_message`/`manage_subagents`) + `ModelTier` 分级路由 + `git worktree` 并行写隔离 + Python IPC `run_workflow` (300 tests, clippy 0 warnings) |
