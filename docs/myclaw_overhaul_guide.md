# `myclaw` (RustClaw) 个人智能体架构手术报告与 `0.10` 部署指南

## 1. 为什么此前“两个模型没一个能用、完全不像 Agent”？

通过对仓库全部核心模块逐行审计，此前部署在 `100.64.0.10` 的版本存在 **5 个致命架构断层**，叠加在一起直接导致双模型集体瘫痪、实时查询退化为“无工具盲答”：

> [!CAUTION]
> **根因 1：Gateway 层把 `google`/`gemini` 静默丢弃、把 `nvidia` 发往错误的 OpenAI 地址**
> - CLI (`rustclaw providers`) 引导配置 `provider_type = "google"` 和 `provider_type = "nvidia"`，但原 `Gateway::create_provider_client` 只匹配 `"openai" | "nvidia"` / `"anthropic"` / `"openai-responses"`，遇到 `"google"` 或 `"gemini"` 直接走 `_ => continue` **无日志静默丢弃**。
> - 当 `provider_type = "nvidia"` 且未显式写 `base_url` 时，网关默认回退到了 `https://api.openai.com`；即便填了 `https://integrate.api.nvidia.com`，`OpenAiProvider` 直接拼接 `/chat/completions`（**漏掉 `/v1`**）导致 HTTP 404。
> - 所有 Provider 均使用裸 `reqwest::Client::new()`（**无连接与请求超时**），一旦上游出现连接挂起，整条会话直接卡死 10 分钟无法触发降级。

> [!WARNING]
> **根因 2：双模型跨回合 `thought_signature` 互相投毒 + 429 无熔断**
> - **Gemini → NVIDIA 投毒**：`gemini-4-hydrogen` 返回工具调用时携带 `extra_content.google.thought_signature`。一旦后续轮次降级到 `nvidia/nemotron-3.5-lightning-30b-a3b`，原 `OpenAiProvider` 仍把 Google 私有字段 `extra_content` 发给 NVIDIA NIM / vLLM，直接触发 `400 Bad Request (Extra inputs are not permitted)`。
> - **NVIDIA → Gemini 反向投毒**：Nemotron 执行工具调用后落盘的 `ToolUse` 没有 `thought_signature`。下一轮迭代 `ProviderClient` 又从 `providers[0]`（Gemini 4 Hydrogen）开始尝试，Gemini 看到历史工具调用缺少 `thought_signature` 立即返回 `400 INVALID_ARGUMENT: Function call is missing a thought_signature`。
> - **无熔断冷却**：主模型触发 `429 RateLimited` 后，`ProviderClient` 在**每一次工具循环迭代**都先对主模型重试 3 次才切到备选，多步 Agent 循环延迟暴涨。

> [!IMPORTANT]
> **根因 3：Nemotron 3.5 的 `<think>` 思考链与 Qwen3 `<tool_call>` 标签未处理**
> - `nvidia/nemotron-3.5-lightning-30b-a3b` 会输出 `<think>...</think>` 推理过程，底层工具格式与 Qwen3 同源（`<tool_call><function=...><parameter=...>...</tool_call>`）。
> - 旧版 `AgentRuntime` 未剥离 `<think>`，不仅把内部草稿直接吐给用户/语音工牌，还让兜底正则误把 `<think>` 里的思考片段当成工具调用，却无法解析真正的 `<tool_call><function=...>`。

> [!IMPORTANT]
> **根因 4：工具层“开箱零搜索、无天气、满屏僵尸工具”**
> - **无免 Key 搜索**：旧 `search_reach` 在未配置付费 `exa_api_key` 时 `is_available() == false` 自动隐藏；即便配了 Exa，请求体也漏传 `contents.text` / `highlights`，只返回裸标题无摘要。
> - **无天气工具**：网页搜“佛山天气”容易命中纯 JS 渲染的 SEO 壳页面；`web_reach` 只能读已知 URL 不能搜索，且一旦 `r.jina.ai` 限流就彻底报错。
> - **僵尸工具污染上下文**：6 个未启动的本地 `127.0.0.1:8080..8085` MCP 工具（小红书、BOSS直聘、公众号、抖音等）以及假桩实现（`twitter_reach` / `weibo_reach` 的 `search` 动作直接返回“需要认证”字符串）全部常驻发给模型，诱骗 30B 模型反复撞墙；而在无交互审批能力的 HTTP/工牌网关通道上暴露 `shell_exec` 还会导致 120 秒审批挂起超时。

> [!NOTE]
> **根因 5：System Prompt 无当前时间且反向抑制工具调用**
> - 旧版英文 Prompt 既没有注入**当前日期**（模型不知道今天是 2026 年 12 月，看到“GPT 6.3”直接凭旧权重瞎猜“尚未发布”），又写死 `"Only use tools when necessary. If you have enough information, answer the user directly"`，还把原生 Function Calling 与手写 `<invoke>` 混在一起干扰小模型。

---

## 2. 第二阶段：对标 `agy` / `codex` 的四大核心能力升级（项 2 / 3 / 4 / 5）

在打通双模型与基础工具链后，通过 **Phantom Room** 跨节点协同 `node13/agy`、`@node10/codex` 与 `@node10/agy`，将 `myclaw` 全面补齐了与一线 Agent（`agy` / `codex`）在架构层面的四道核心代差（`commit 15168e2`，全仓 **286 项单测与集成测试 100% 通过**，`clippy -D warnings` 零警告）：

```mermaid
flowchart TD
    GW["Gateway 入站 (HTTP / WS / Webhook / 飞书 / 微信 / 工牌 badge-*)"] --> AR["AgentRuntime 认知闭环"]
    AR --> PLAN["plan_manage: 结构化步骤状态机 (自动注入未完成步骤清单)"]
    AR --> SOP["SKILL.md 专家 SOP 引擎: 系统提示仅注入单行目录 + skill_load 免审批按需懒加载"]
    AR --> MEM["双层长时记忆: session_search (SQLite FTS5 中文短语 + BM25 跨会话召回) + memory search"]
    AR --> SUB["spawn_subagent: 默认 research 只读隔离沙箱 + tasks 四路并发扇出"]
    AR --> WORK["正交工作区原语: file_read(行范围) / file_edit(精确补丁) / dir_list / grep_search / shell_inspect(免审批只读 argv)"]
    AR --> SEARCH["search_reach: Gemini 原生 Google Search Grounding (复用 Gemini Key + 429 熔断) + 中英双语扩展多源重排"]
    AR --> WEATHER["weather_reach: 免 Key Open-Meteo + wttr.in + 中国地级市人口/行政级别消歧"]
    AR --> PC["ProviderClient 双模型弹性引擎 (Gemini 4 Hydrogen 原生 + NVIDIA Nemotron 3.5 30B 秒级熔断降级)"]
```

### 四项架构升级明细

| 升级项 | 协同节点 | 涉及文件 | 架构突破点 |
|---|---|---|---|
| **项 2：原生 AI Grounding 搜索与双语重排** | `node13/agy` | [crates/tool/src/reach.rs](../crates/tool/src/reach.rs), [crates/gateway/src/lib.rs](../crates/gateway/src/lib.rs), [crates/config/src/lib.rs](../crates/config/src/lib.rs) | 自动从 `[[providers]]` 继承 Gemini 凭据（配合 `0.10` Tailscale Exit Node 无需额外代理或付费搜索 Key），在 `search_reach` 内独立调用 Gemini `/v1beta/models/...:generateContent` + `google_search` Grounding 工具（彻底规避主循环 `functionDeclarations` 冲突，且即使主模型降级到 NVIDIA Nemotron 也能照常使用 Google 原生搜索接地！）；内置 429 30s 熔断降级、中英科技词自动扩展（如 `"查gpt 6.3是否已经发布"` → 并行扩展英文 `"gpt 6.3 release"`）与版本号权重重排 |
| **项 3：正交工作区与免审批只读终端原语** | `node10/codex` | [crates/tool/src/workspace_ops.rs](../crates/tool/src/workspace_ops.rs), [crates/tool/src/lib.rs](../crates/tool/src/lib.rs), [crates/tool/src/tests.rs](../crates/tool/src/tests.rs) | `file_read` 支持 1-based `start_line`/`end_line` 行区间精读；新增 `file_edit` 精确/批量补丁替换、`dir_list` 深度受控目录树、`grep_search` 正则/文件名过滤代码检索；新增免审批严格只读终端 `shell_inspect`（禁止一切 shell 连接符与重定向，本地直接走 `Command` argv 执行并结合 Linux Landlock 封死 `git` hooks/`ext-diff`，同时保留 `shell_exec` 的人工审批安全边界） |
| **项 4：`SKILL.md` 专家 SOP 懒加载体系** | `node10/agy` + `node13/agy` | [crates/skill/src/sop.rs](../crates/skill/src/sop.rs), [crates/skill/src/lib.rs](../crates/skill/src/lib.rs), [crates/agent/src/builtin_tools.rs](../crates/agent/src/builtin_tools.rs) | 摆脱“技能 = 每次调用都要人工审批的 `dyn_skill_*` 脚本”桎梏：支持带 YAML Frontmatter 的 `SKILL.md` 声明式 SOP（内置 `deep-web-research` / `codebase-investigation` / `daily-briefing` 并自动扫描 `<skills>/sop/*.md` 与 `<skills>/*/SKILL.md`）；System Prompt 仅注入一行极简目录，模型通过免审批的 `skill_load` 按需懒加载完整专家手册，且可通过 `skill_manage` (`create_sop`) 沉淀新 SOP |
| **项 5：任务规划、隔离研究子代理与 FTS5 跨会话记忆** | `node13/agy` | [crates/agent/src/builtin_tools.rs](../crates/agent/src/builtin_tools.rs), [crates/agent/src/lib.rs](../crates/agent/src/lib.rs), [crates/storage/src/lib.rs](../crates/storage/src/lib.rs), [crates/memory/src/lib.rs](../crates/memory/src/lib.rs) | 新增 `plan_manage` 每会话步骤状态机并动态注入推理上下文，稳住 30B/轻量模型多步长链路执行；`spawn_subagent` 默认启用 `mode="research"` 只读上下文隔离（剥离一切写盘/命令/递归工具，吸收网页与代码原始噪音）并支持 `tasks` 最多 4 路并发扇出；`SQLiteSessionStore` 新增汉字单字分词短语 + `bm25()` 排序的 `sessions_fts` FTS5 倒排索引，暴露为 `session_search` 跨会话记忆检索工具（自动排除当前会话与 `sub:*` 临时子会话），同时为 `memory` 工具新增 `search` 动作 |

---

## 3. 第一阶段基础架构修复回顾 (`commit e270d07`)

```mermaid
flowchart TD
    GW["Gateway 入站 (HTTP / WS / Webhook / 工牌 badge-*)"] --> AR["AgentRuntime 核心循环"]
    AR --> PROMPT["动态接地 System Prompt (注入东八区日期 + 强制实时核实准则 + 工牌口语适配)"]
    AR --> TG["智能工具门控 (过滤离线 MCP / 未装 CLI / 非交互通道审批工具)"]
    TG --> S1["search_reach: Tavily/Brave/Exa/SearXNG + 免Key多源并发(Bing News/Google News/Bing Web) + Top2正文自动摘录"]
    TG --> S2["weather_reach: 免Key Open-Meteo + wttr.in 双源 + 中国地级市人口/行政级别消歧"]
    TG --> S3["web_reach: Jina Reader + 直连 HTML 正文提取自动回退"]
    AR --> PC["ProviderClient 双模型弹性引擎 (30s 限流熔断冷却 + 秒切备选)"]
    PC --> P1["主: GeminiProvider 原生 API / OpenAI兼容层 (严格保留 thoughtSignature + 自动折叠无签名跨模型历史)"]
    PC --> P2["备: NVIDIA NIM OpenAiProvider (剥离 Google extra_content + 清洗历史 think + 8192 token 预算)"]
    P1 --> CLEAN["输出净化器: 剥离 <think> 思考块 + 解析 Qwen3/Nemotron <tool_call> + 重复调用防死循环收敛"]
    P2 --> CLEAN
```

### 核心代码改动文件

| 模块 | 文件 | 关键架构改造 |
|---|---|---|
| Provider 引擎 | [crates/provider/src/lib.rs](../crates/provider/src/lib.rs) | 新增原生 `GeminiProvider` (`/v1beta/models/{model}:generateContent`)；修复 `OpenAiProvider` `/v1` 与 `/v1beta/openai` 路径归一化；跨模型 `thought_signature` 双向安全隔离（发往 NIM 自动剥离 `extra_content`，发往 Gemini 自动将无签名历史折叠为文本）；全客户端超时保护；`ProviderClient` 429/鉴权/5xx 熔断冷却秒切；导出 `strip_thinking_blocks` |
| 工具与实时检索 | [crates/tool/src/reach.rs](../crates/tool/src/reach.rs), [crates/tool/src/lib.rs](../crates/tool/src/lib.rs) | 新增免 Key 实时天气工具 `weather_reach`（解决“佛山”误匹配云南同名乡镇问题，精准命中广东佛山市）；重构 `search_reach` 为开箱常驻多引擎搜索（自动解包 Bing News 跳转链接并并发抓取前 2 篇权威报道正文摘录，修复 Exa `contents`）；`web_reach` 增加直连 HTML 提取回退；本地 MCP 端口 (`127.0.0.1:808x`) 15s 缓存存活探测与外部 CLI (`gh`/`yt-dlp`/`opencode`/`xreach`) 自动门控 |
| Agent 运行时 | [crates/agent/src/lib.rs](../crates/agent/src/lib.rs) | 重写中文接地 System Prompt（注入北京时间日期、强制实时核实纪律、`badge-*` 语音场景带工具口语化适配）；剥离 `<think>` 防止草稿污染；支持 Qwen3/Nemotron `<tool_call><function=...>` 解析并清理历史标签；新增同参数重复工具调用拦截与自动无工具收敛；非交互通道自动隐藏 `require_approval` 工具 |
| 网关与配置 | [crates/gateway/src/lib.rs](../crates/gateway/src/lib.rs), [crates/config/src/lib.rs](../crates/config/src/lib.rs), [crates/cli/src/main.rs](../crates/cli/src/main.rs) | `create_provider_client` 完整支持 `google`/`gemini` 与 `nvidia`/`nim`（含按模型名智能识别与 `GEMINI_API_KEY`/`NVIDIA_API_KEY` 自动回退）；`badge-*` 会话审批快速拒绝防 120s 假死；新增 `tavily_api_key` / `brave_api_key` / `searxng_url` / `timeout_ms` / `agent.system_prompt` 配置项 |

---

## 4. 工具链直测结果（免额外搜索 Key 开箱直测）

用真实网络执行两个原题烟雾测试（`test_live_smoke_search_and_weather`）：

1. **原题 1：`"查gpt 6.3是否已经发布"` (`search_reach`)**
   - 自动清洗口语前后缀并发起多源新闻检索，**单轮调用直接命中 5 篇权威一手报道并提取正文摘录**：
     - CNBC (`2026-12-11`): *OpenAI announces GPT-6.3 Astra after lukewarm reception to its previous model*
     - Mashable (`2026-12-12`): *OpenAI releases GPT-6.3 Astra — available for all paying subscribers of ChatGPT and Codex (Plus, Pro, Business, Edu, Enterprise), featuring native motion & sound perception*
     - The Verge / MacRumors / MSN 同步交叉印证。
2. **原题 2：`"佛山最近的天气如何"` (`weather_reach`)**
   - 自动将 `"佛山"` 解析定位至 **`中国 · 广东 · 佛山市` (`23.03°N, 113.13°E`)**，毫秒级返回实时实况（温度、体感、湿度、风速）与未来 5 天逐日天气、最高/最低温及降水概率。

---

## 5. `100.64.0.10` 部署配置模板与实机验收结果

```toml
[gateway]
host = "127.0.0.1"
port = 18789
device_id = "samspc-0-10"

[gateway.auth]
require_pairing = false
allowed_devices = []
# api_key = "env:RUSTCLAW_API_KEY"

[agent]
max_concurrent_sessions = 100
default_model = "gemini-4-hydrogen"
max_loop_iterations = 12
tool_timeout_ms = 30000
max_loop_duration_ms = 120000
max_tool_result_chars = 16000
context_window_tokens = 128000
compression_threshold = 0.6

[tools]
enabled_tools = ["search_reach", "weather_reach", "web_reach", "feed_reach", "memory"]
disabled_tools = ["file_write", "opencode_generate", "skill_manage"]
require_approval = ["shell_exec", "file_edit"]
sandbox_enabled = true
max_memory_mb = 512
max_timeout_ms = 30000

[tools.reach]
web_endpoint = "https://r.jina.ai"
web_timeout_ms = 20000
social_timeout_ms = 15000
# 可选：若后续有 Tavily / Brave / Exa Key 可随时填入进一步增强，不填即走 Gemini 原生 Grounding + 内置双语多源引擎
# tavily_api_key = "env:TAVILY_API_KEY"
# exa_api_key = "env:EXA_API_KEY"

# 主模型：Google Gemini 4 Hydrogen（走原生 GeminiProvider，且自动为 search_reach 提供 Google Search Grounding！）
# 注：0.10 已通过 Tailscale Exit Node 透明出网，无需配置 HTTPS_PROXY
[[providers]]
name = "gemini-hydrogen"
provider_type = "gemini"
api_key = "env:GEMINI_API_KEY"
base_url = "https://generativelanguage.googleapis.com"
default_model = "gemini-4-hydrogen"
timeout_ms = 45000

# 备选降级模型：英伟达 NIM Nemotron 3.5 Lightning 30B-A3B（主模型 429/超时时自动 30s 熔断秒切）
[[providers]]
name = "nvidia-nemotron"
provider_type = "nvidia"
api_key = "env:NVIDIA_API_KEY"
base_url = "https://integrate.api.nvidia.com/v1"
default_model = "nvidia/nemotron-3.5-lightning-30b-a3b"
timeout_ms = 60000
```

### `100.64.0.10` (`node10`) 线上实机部署与端到端验收结果 (`commit 15168e2`)

通过 Phantom Room 协同 `node10/codex` 与 `node10/agy`，已在 `100.64.0.10` 完成拉取、构建、配置校准与线上服务重启：
- **服务与配置校准**：`/opt/projects/lab/myclaw` 更新至 `origin/master` (`15168e2`)，编译 `target/debug/rustclaw-gateway`；线上 `template.toml` 已备份为 `template.toml.bak-20261214`，并切换至原生 `provider_type = "gemini"`、`max_loop_iterations = 6`，放开 `search_reach` / `web_reach` / `file_read` / `spawn_subagent`（对 `file_edit` 启用 `require_approval`）；重启 `systemctl --user restart badge-myclaw.service` 后服务 `active`（线上监听 `127.0.0.1:18793`）。
- **工具表核验**：`GET /health` 返回 `200 OK`；`GET /api/tools` 共 31 项工具，`file_read`、`file_edit`、`dir_list`、`grep_search`、`shell_inspect`、`skill_load`、`plan_manage`、`session_search`、`spawn_subagent`、`search_reach`、`web_reach`、`weather_reach` 全部 `present=true & available=true & allowed=true`。
- **端到端实测（两题共触发 5 轮迭代、11 次工具调用，`tool_failures=0`，`provider_errors=0`）**：
  1. **`"查gpt 6.3是否已经发布"`**：Agent 自动调用 `skill_load` 懒加载 `deep-web-research` 专家 SOP 并联网核验一手报道，精准输出 OpenAI 已于 **2026-12-11** 正式发布 **GPT-6.3 Astra**（原生音视频理解 LVBench 90.6%、24h+ Persistent 模式、Terminal-Bench 4.1 67.3%、1.05M 上下文、$8/$40 每百万 token，附 `openai.com` 官方公告引用）。
  2. **`"佛山最近的天气如何"`**（14.8s）：调用 `weather_reach` 返回广东佛山 Open-Meteo 实时实况（17.5℃、湿度 62%）与 12 月 14 日～20 日 7 天预报（周三至周六有雨、周末降温至 6.4℃～12.7℃）及带伞防寒建议。
