use axum::{
    extract::State,
    routing::get,
    Json, Router,
    response::sse::{Event, Sse},
    http::{StatusCode, HeaderValue},
};
use futures::stream::Stream;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::convert::Infallible;
use tokio::sync::broadcast;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tracing::{info, error, warn};

use rustclaw_protocol::{JsonRpcRequest, Envelope, Message, Role, Content};
use rustclaw_agent::{AgentRuntime, AgentConfig, AgentResponse};
use rustclaw_skill::{SkillManager, SkillConfig, SkillLanguage, SkillApprovalRequest};
use rustclaw_config::{Config, ProviderConfig};
use rustclaw_provider::{
    ProviderClient, OpenAiProvider, AnthropicProvider, GeminiProvider, LlmProvider,
    DEFAULT_PROVIDER_TIMEOUT_MS,
};
use rustclaw_feishu::{FeishuChannel, FeishuConfig, WebSocketManager};
use rustclaw_wechat::{WeChatChannel, WeChatConfig, WeChatGroupConfig};
use rustclaw_channel::{Channel, ChannelEvent};
use rustclaw_compression::ContextCompressor;
use rustclaw_memory::MemoryManager;
use rustclaw_storage::SQLiteSessionStore;

const APPROVAL_CHANNEL_CAPACITY: usize = 64;

fn api_success(data: serde_json::Value) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "success": true, "data": data }))
}

#[allow(dead_code)]
fn api_error(msg: &str) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "success": false, "error": msg }))
}

#[derive(Clone)]
pub struct Gateway {
    config: GatewayConfig,
    full_config: Config,
    config_path: std::path::PathBuf,
    sessions: Arc<RwLock<HashMap<String, GatewaySession>>>,
    agent: Arc<AgentRuntime>,
    skill_manager: Arc<SkillManager>,
    mcp_host: Arc<rustclaw_tool::McpHost>,
    approval_broadcaster: broadcast::Sender<SkillApprovalRequest>,
    channels: Arc<RwLock<HashMap<String, ChannelInfo>>>,
    #[allow(dead_code)]
    feishu_channel: Option<Arc<FeishuChannel>>,
    #[allow(dead_code)]
    feishu_ws: Option<Arc<WebSocketManager>>,
    wechat_channel: Option<Arc<WeChatChannel>>,
    approval_registry: Arc<ApprovalRegistry>,
    /// P0-4: 入站事件判重用的持久化存储 (与 Agent 共用同一个 SQLite)
    store: Option<Arc<SQLiteSessionStore>>,
    /// P1-8: Agent 运行事件广播 (通道侧订阅后推送进度)
    agent_events: broadcast::Sender<rustclaw_agent::AgentEvent>,
    /// A4/A6: WebSocket 会话级服务端主动推送总线 `(session_key, json_frame)`
    ws_push_tx: broadcast::Sender<(String, serde_json::Value)>,
}

pub struct GatewayConfig {
    pub host: String,
    pub port: u16,
    pub device_id: String,
}

impl Clone for GatewayConfig {
    fn clone(&self) -> Self {
        Self {
            host: self.host.clone(),
            port: self.port,
    device_id: self.device_id.clone(),
    }
    }
}

pub struct GatewaySession {
    pub id: String,
    pub channel: String,
    pub authenticated: bool,
    pub agent_session_key: Option<String>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct ChannelInfo {
    pub name: String,
    pub channel_type: String,
    pub enabled: bool,
    pub config: HashMap<String, serde_json::Value>,
}

/// G1 + A6: 一条待处理的工具审批请求 (供操作员经 REST/SSE/聊天审批,支持会话级作用域缓存)。
#[derive(Clone, serde::Serialize)]
pub struct ToolApprovalRequest {
    pub id: String,
    pub tool_name: String,
    pub arguments: serde_json::Value,
    pub created_at: i64,
    /// P1-9: 发起审批的会话,用于把审批请求推回对应聊天
    #[serde(default)]
    pub session_key: String,
    /// A6: 可缓存的授权作用域键（如 `command:cargo test` 或 `path:/etc`）
    #[serde(default)]
    pub scope_key: String,
}

/// G1 + A6: 工具审批登记处 —— Agent 的审批 hook 在此挂起,等待操作员裁决 (`AllowOnce` / `AllowForSession` / `Deny`) 或超时。
pub struct ApprovalRegistry {
    pending: parking_lot::Mutex<HashMap<String, tokio::sync::oneshot::Sender<rustclaw_tool::ApprovalDecision>>>,
    meta: parking_lot::Mutex<HashMap<String, ToolApprovalRequest>>,
    broadcaster: broadcast::Sender<ToolApprovalRequest>,
    timeout: std::time::Duration,
}

impl ApprovalRegistry {
    fn new(timeout: std::time::Duration) -> Self {
        let (tx, _) = broadcast::channel(APPROVAL_CHANNEL_CAPACITY);
        Self {
            pending: parking_lot::Mutex::new(HashMap::new()),
            meta: parking_lot::Mutex::new(HashMap::new()),
            broadcaster: tx,
            timeout,
        }
    }

    /// 发起一次审批请求并等待裁决;超时或通道关闭则默认拒绝 (fail-closed)。
    async fn request_scoped(
        &self,
        tool_name: String,
        arguments: serde_json::Value,
        session_key: String,
        scope_key: String,
    ) -> rustclaw_tool::ApprovalDecision {
        let id = uuid::Uuid::new_v4().to_string();
        let req = ToolApprovalRequest {
            id: id.clone(),
            tool_name: tool_name.clone(),
            arguments,
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0),
            session_key,
            scope_key,
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending.lock().insert(id.clone(), tx);
        self.meta.lock().insert(id.clone(), req.clone());
        let _ = self.broadcaster.send(req);
        warn!("tool '{}' awaiting approval (id={}, timeout={:?})", tool_name, id, self.timeout);

        let decision = match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(dec)) => dec,
            _ => rustclaw_tool::ApprovalDecision::Deny,
        };
        self.pending.lock().remove(&id);
        self.meta.lock().remove(&id);
        decision
    }

    /// 操作员裁决一个挂起的审批;返回是否命中。
    fn resolve(&self, id: &str, decision: rustclaw_tool::ApprovalDecision) -> bool {
        self.meta.lock().remove(id);
        if let Some(tx) = self.pending.lock().remove(id) {
            let _ = tx.send(decision);
            true
        } else {
            false
        }
    }

    fn list(&self) -> Vec<ToolApprovalRequest> {
        self.meta.lock().values().cloned().collect()
    }

    /// P1-9: 订阅审批请求 (供通道侧把审批推给聊天用户)
    fn subscribe(&self) -> broadcast::Receiver<ToolApprovalRequest> {
        self.broadcaster.subscribe()
    }
}

/// Create an approval subscription stream that yields approval requests
fn create_approval_stream(
    mut rx: tokio::sync::broadcast::Receiver<SkillApprovalRequest>,
) -> impl Stream<Item = Result<Event, Infallible>> {
    async_stream::stream! {
        while let Ok(request) = rx.recv().await {
            let json = serde_json::to_string(&request).unwrap_or_default();
            yield Ok(Event::default().data(json));
        }
    }
}

/// P0-4: 入站事件判重的共享实现。无持久化存储时一律放行 (宁可重复,也不吞消息)。
fn event_is_new(store: &Option<Arc<SQLiteSessionStore>>, event_id: &str) -> bool {
    match store {
        Some(store) => store.mark_event_seen(event_id),
        None => true,
    }
}

impl Gateway {
    pub fn new(config: Config) -> Self {
        let provider_client =
            Self::create_provider_client_with_tiers(&config.providers, &config.agent.model_tiers);

        let agent_config = AgentConfig {
            max_loop_iterations: config.agent.max_loop_iterations,
            tool_timeout_ms: config.agent.tool_timeout_ms,
            session_ttl_seconds: 3600,
            max_concurrent_per_lane: config.agent.max_concurrent_sessions,
            max_loop_duration_ms: config.agent.max_loop_duration_ms,
            max_tool_result_chars: config.agent.max_tool_result_chars,
            custom_system_prompt: config.agent.system_prompt.clone(),
        };
        
        let (auto_gemini_key, auto_gemini_base, auto_gemini_model) =
            Self::resolve_gemini_grounding_from_providers(&config.providers);
        let reach_config = rustclaw_tool::ReachConfig {
            web_endpoint: config.tools.reach.web_endpoint.clone(),
            web_timeout_ms: config.tools.reach.web_timeout_ms,
            video_timeout_ms: config.tools.reach.video_timeout_ms,
            github_timeout_ms: config.tools.reach.github_timeout_ms,
            social_timeout_ms: config.tools.reach.social_timeout_ms,
            reddit_user_agent: config.tools.reach.reddit_user_agent.clone(),
            weibo_api_base: config.tools.reach.weibo_api_base.clone(),
            mcp_endpoint: config.tools.reach.mcp_endpoint.clone(),
            linkedin_mcp_endpoint: config.tools.reach.linkedin_mcp_endpoint.clone(),
            wechat_mcp_endpoint: config.tools.reach.wechat_mcp_endpoint.clone(),
            boss_mcp_endpoint: config.tools.reach.boss_mcp_endpoint.clone(),
            podcast_mcp_endpoint: config.tools.reach.podcast_mcp_endpoint.clone(),
            boss_cookie: config.tools.reach.boss_cookie.clone(),
            exa_api_key: config.tools.reach.exa_api_key.clone(),
            tavily_api_key: config.tools.reach.tavily_api_key.clone(),
            brave_api_key: config.tools.reach.brave_api_key.clone(),
            searxng_url: config.tools.reach.searxng_url.clone(),
            gemini_api_key: config.tools.reach.gemini_api_key.clone().or(auto_gemini_key),
            gemini_base_url: config.tools.reach.gemini_base_url.clone().or(auto_gemini_base),
            gemini_grounding_model: config
                .tools
                .reach
                .gemini_grounding_model
                .clone()
                .or(auto_gemini_model),
            xhs_mcp_endpoint: config.tools.reach.xhs_mcp_endpoint.clone(),
            xhs_cookie: config.tools.reach.xhs_cookie.clone(),
            image_gen_base_url: config.tools.reach.image_gen_base_url.clone(),
            image_gen_api_key: config.tools.reach.image_gen_api_key.clone(),
            image_gen_model: config.tools.reach.image_gen_model.clone(),
            image_gen_output_dir: config.tools.reach.image_gen_output_dir.clone(),
        };

        let mut agent_builder = AgentRuntime::new_with_reach_config(agent_config, Some(reach_config))
            .with_provider(provider_client);

        // G7: 数据目录按 profile 隔离 (RUSTCLAW_PROFILE)
        let data_dir = Config::data_dir();
        std::fs::create_dir_all(&data_dir).ok();

        // 1. ContextCompressor (P0-3: 预算单位是 token,来自配置而非硬编码)
        let compressor = Arc::new(ContextCompressor::new(
            config.agent.compression_threshold,
            config.agent.context_window_tokens,
        ));
        agent_builder = agent_builder.with_compressor(compressor);

        // 2. MemoryManager
        let memory_path = data_dir.join("memories").join("MEMORY.md");
        let memory_manager = Arc::new(MemoryManager::new(&memory_path, 2200, 1375));
        agent_builder = agent_builder.with_memory(memory_manager);

        // 3. SQLiteSessionStore
        let db_path = data_dir.join("state.db");
        let store: Option<Arc<SQLiteSessionStore>> = match SQLiteSessionStore::new(&db_path) {
            Ok(store) => {
                let store_arc = Arc::new(store);
                agent_builder = agent_builder.with_session_store(store_arc.clone());
                Some(store_arc)
            }
            Err(e) => {
                warn!("SQLite store unavailable ({}); event de-duplication disabled", e);
                None
            }
        };

        // 4. SkillManager (含 A2 五层定制发现: Rules + 复合 SKILL.md + Plugins)
        let cwd_opt = std::env::current_dir().ok();
        let skill_manager = Arc::new(
            SkillManager::new(SkillConfig::default()).with_customization_options(
                rustclaw_skill::CustomizationDiscoveryOptions {
                    workspace_dir: cwd_opt.clone(),
                    profile_rules_dir: Config::rules_dir(),
                    profile_skills_dir: Config::skills_dir(),
                    profile_plugins_dir: Config::plugins_dir(),
                    user_plugin_toggles: config.plugins.clone(),
                },
            ),
        );
        let custom_snap = skill_manager.refresh_customizations();
        let (plugin_mcp_paths, plugin_hook_paths) = match &custom_snap {
            Some(snap) => (snap.plugin_mcp_configs(), snap.plugin_hook_configs()),
            None => (Vec::new(), Vec::new()),
        };
        agent_builder = agent_builder.with_skill_manager(skill_manager.clone());

        // 4.5 A1: 通用 MCP 宿主 — 自动发现 Plugin + Profile 级 + 当前工作区 `.rustclaw/mcp_config.json`
        let mcp_host = Arc::new(rustclaw_tool::McpHost::default());
        let mcp_paths =
            rustclaw_tool::McpHost::discover_config_paths(cwd_opt.as_deref(), &plugin_mcp_paths);
        if !mcp_paths.is_empty() {
            if let Err(e) = mcp_host.load_config_files(&mcp_paths) {
                warn!("Failed to load mcp_config.json: {}", e);
            }
        }
        agent_builder = agent_builder.with_mcp_host(mcp_host.clone());

        // 4.6 A3: 确定性生命周期钩子 — 自动发现 Plugin + Profile 级 + 当前工作区 `.rustclaw/hooks.json`
        let hook_registry = Arc::new(rustclaw_agent::hooks::HookRegistry::new());
        let hook_paths = rustclaw_agent::hooks::HookRegistry::discover_config_paths(
            cwd_opt.as_deref(),
            &plugin_hook_paths,
        );
        if !hook_paths.is_empty() {
            if let Err(e) = hook_registry.load_config_files(&hook_paths) {
                warn!("Failed to load hooks.json: {}", e);
            }
        }
        agent_builder = agent_builder.with_hook_registry(hook_registry);

        // 5. G1: 工具策略 + 审批 hook。
        // 仅接 disabled_tools(拒绝) 与 require_approval;不把 enabled_tools 当硬白名单
        // (其默认值是过时的 4 项子集,会误杀其余工具)。
        let mut tool_policy = rustclaw_tool::ToolPolicy::permissive()
            .with_denied_tools(config.tools.disabled_tools.clone())
            .with_require_approval(config.tools.require_approval.clone());
        // P2-17: 按调用者的策略覆盖 (config.toml `[tools.principals.<id>]`)
        for (principal, over) in &config.tools.principals {
            tool_policy = tool_policy.with_principal(
                principal,
                rustclaw_tool::PrincipalPolicy {
                    allowed_tools: over.allowed_tools.clone(),
                    denied_tools: over.denied_tools.clone(),
                    require_approval: over.require_approval.clone(),
                },
            );
        }
        agent_builder = agent_builder
            .with_tool_policy(tool_policy)
            .with_permission_engine(rustclaw_tool::PermissionEngine::from_config(
                &config.tools.permissions,
                cwd_opt.clone(),
            ));

        let approval_timeout = std::time::Duration::from_secs(120);
        let approval_registry = Arc::new(ApprovalRegistry::new(approval_timeout));
        {
            let reg = approval_registry.clone();
            let hook: rustclaw_agent::ScopedApprovalHook =
                Arc::new(move |tool_name, args, session_key, scope_key| {
                    let reg = reg.clone();
                    Box::pin(async move {
                        // 工牌等无交互回推能力的网关会话若意外触发需审批工具,立即拒绝而非阻塞 HTTP 请求 120s
                        if session_key.starts_with("badge-") {
                            warn!(
                                "tool '{}' requires interactive approval, fast-rejecting for badge session {}",
                                tool_name, session_key
                            );
                            return rustclaw_tool::ApprovalDecision::Deny;
                        }
                        reg.request_scoped(tool_name, args, session_key, scope_key)
                            .await
                    })
                });
            agent_builder = agent_builder.with_scoped_approval_hook(hook);
        }

        // P1-8: Agent 事件广播 — 通道侧据此给用户推送"正在调用 X"的进度,
        // 否则多工具任务里用户要静默等好几分钟。
        let (agent_events, _) = broadcast::channel::<rustclaw_agent::AgentEvent>(256);
        let (ws_push_tx, _) = broadcast::channel::<(String, serde_json::Value)>(256);
        {
            let tx = agent_events.clone();
            agent_builder = agent_builder.with_event_callback(Box::new(move |event| {
                let _ = tx.send(event); // 无订阅者时忽略
            }));
        }

        let agent = Arc::new(agent_builder);
        // G10: 注册 spawn_subagent (需 Arc 后接线,工具持 Weak)
        agent.enable_subagent();
        // X-3: 把工具注册表交给 SkillManager,已批准的 Shell/Python 技能才能真正被调用。
        // 实际注册发生在 start() 里的 skill_manager.init() (重启后重新上线) 与每次批准时。
        skill_manager.set_tool_registry(agent.tool_registry().clone());

        let gateway_config = GatewayConfig {
            host: config.gateway.host.clone(),
            port: config.gateway.port,
            device_id: config.gateway.device_id.clone(),
        };
        let (approval_tx, _) = broadcast::channel(APPROVAL_CHANNEL_CAPACITY);

        let config_path = Config::config_path();
        
        let mut channels = HashMap::new();
        channels.insert("http".to_string(), ChannelInfo {
            name: "http".to_string(),
            channel_type: "http".to_string(),
            enabled: true,
            config: HashMap::new(),
        });
        channels.insert("websocket".to_string(), ChannelInfo {
            name: "websocket".to_string(),
            channel_type: "websocket".to_string(),
            enabled: true,
            config: HashMap::new(),
        });
        channels.insert("webhook".to_string(), ChannelInfo {
            name: "webhook".to_string(),
            channel_type: "webhook".to_string(),
            enabled: true,
            config: HashMap::new(),
        });
        if config.channels.wechat.as_ref().map(|w| w.enabled).unwrap_or(false) {
            channels.insert("wechat".to_string(), ChannelInfo {
                name: "wechat".to_string(),
                channel_type: "wechat".to_string(),
                enabled: true,
                config: HashMap::new(),
            });
        }

        // 初始化飞书通道 (如果配置了)
        let feishu_channel = config.channels.feishu.as_ref().map(|fc| {
            let feishu_config = FeishuConfig {
                app_id: fc.app_id.clone(),
                app_secret: fc.app_secret.clone(),
                verification_token: fc.verification_token.clone(),
                encrypt_key: fc.encrypt_key.clone(),
                default_model: fc.default_model.clone(),
                system_prompt: fc.system_prompt.clone(),
                dm_enabled: fc.dm_enabled,
                group_enabled: fc.group_enabled,
                allowed_groups: fc.allowed_groups.clone(),
                allowed_users: fc.allowed_users.clone(),
                group_configs: fc.group_configs.clone().unwrap_or_default().into_iter().map(|gc| {
                    rustclaw_feishu::config::GroupConfig {
                        group_id: gc.group_id,
                        allowed_users: gc.allowed_users,
                        bound_skills: gc.bound_skills,
                        system_prompt: gc.system_prompt,
                        rate_limit_per_minute: gc.rate_limit_per_minute.unwrap_or(60),
                    }
                }).collect(),
            };
            Arc::new(FeishuChannel::new(feishu_config))
        });

        let feishu_ws = feishu_channel.as_ref().map(|ch| {
            let ws = WebSocketManager::new(
                FeishuConfig {
                    app_id: config.channels.feishu.as_ref().map(|c| c.app_id.clone()).unwrap_or_default(),
                    app_secret: config.channels.feishu.as_ref().map(|c| c.app_secret.clone()).unwrap_or_default(),
                    verification_token: config.channels.feishu.as_ref().map(|c| c.verification_token.clone()).unwrap_or_default(),
                    encrypt_key: config.channels.feishu.as_ref().and_then(|c| c.encrypt_key.clone()),
                    default_model: config.channels.feishu.as_ref().and_then(|c| c.default_model.clone()),
                    system_prompt: config.channels.feishu.as_ref().and_then(|c| c.system_prompt.clone()),
                    dm_enabled: config.channels.feishu.as_ref().map(|c| c.dm_enabled).unwrap_or(true),
                    group_enabled: config.channels.feishu.as_ref().map(|c| c.group_enabled).unwrap_or(false),
                    allowed_groups: config.channels.feishu.as_ref().map(|c| c.allowed_groups.clone()).unwrap_or_default(),
                    allowed_users: config.channels.feishu.as_ref().map(|c| c.allowed_users.clone()).unwrap_or_default(),
                    group_configs: config.channels.feishu.as_ref().and_then(|c| c.group_configs.clone()).unwrap_or_default().into_iter().map(|gc| {
                        rustclaw_feishu::config::GroupConfig {
                            group_id: gc.group_id,
                            allowed_users: gc.allowed_users,
                            bound_skills: gc.bound_skills,
                            system_prompt: gc.system_prompt,
                            rate_limit_per_minute: gc.rate_limit_per_minute.unwrap_or(60),
                        }
                    }).collect(),
                },
                ch.clone(),
            );
            Arc::new(ws)
        });

        // Feishu channel is now handled via WebSocket, no need to set_agent

        // 个人微信通道 (经外部连接器, 自定义 HTTP 契约)
        let wechat_channel = config.channels.wechat.as_ref().filter(|wc| wc.enabled).map(|wc| {
            let wechat_config = WeChatConfig {
                connector_send_url: wc.connector_send_url.clone(),
                send_token: wc.send_token.clone(),
                bot_wxid: wc.bot_wxid.clone(),
                require_at_in_group: wc.require_at_in_group,
                dm_enabled: wc.dm_enabled,
                group_enabled: wc.group_enabled,
                allowed_users: wc.allowed_users.clone(),
                allowed_groups: wc.allowed_groups.clone(),
                system_prompt: wc.system_prompt.clone(),
                group_configs: wc.group_configs.clone().unwrap_or_default().into_iter().map(|gc| {
                    WeChatGroupConfig {
                        group_id: gc.group_id,
                        allowed_users: gc.allowed_users,
                        system_prompt: gc.system_prompt,
                    }
                }).collect(),
            };
            Arc::new(WeChatChannel::new(wechat_config))
        });

        Self {
            config: gateway_config,
            full_config: config,
            config_path,
            sessions: Arc::new(RwLock::new(HashMap::with_capacity(64))),
            agent,
            skill_manager,
            mcp_host,
            approval_broadcaster: approval_tx,
            channels: Arc::new(RwLock::new(channels)),
            feishu_channel,
            feishu_ws,
            wechat_channel,
            approval_registry,
            store,
            agent_events,
            ws_push_tx,
        }
    }

    /// P1-5/P1-9: 聊天内控制命令。返回 `Some(回执)` 表示命令已处理,不应再进 Agent 循环。
    /// 这些命令必须在拿会话锁之前处理 —— 否则 "停止" / "批准" 会排在正在跑的任务后面,
    /// 永远等不到执行。
    fn handle_chat_command(&self, session_key: &str, text: &str) -> Option<String> {
        let text = text.trim();
        let (cmd, arg) = match text.split_once(char::is_whitespace) {
            Some((c, a)) => (c, a.trim()),
            None => (text, ""),
        };
        match cmd {
            "/clear" => {
                self.agent.session_manager().delete(session_key);
                Some("会话已清空".to_string())
            }
            "/stop" | "/cancel" => {
                if self.agent.cancel_session(session_key) {
                    Some("已请求中止,当前步骤结束后会返回已完成的部分结果。".to_string())
                } else {
                    Some("当前没有正在运行的任务。".to_string())
                }
            }
            "/approve" | "/reject" => {
                if arg.is_empty() {
                    return Some(format!("用法: {} <审批ID> [always]", cmd));
                }
                let mut parts = arg.split_whitespace();
                let id = parts.next().unwrap_or("");
                let mode_tok = parts.next().unwrap_or("").to_ascii_lowercase();
                let decision = if cmd == "/reject" {
                    rustclaw_tool::ApprovalDecision::Deny
                } else if matches!(mode_tok.as_str(), "always" | "session") {
                    rustclaw_tool::ApprovalDecision::AllowForSession
                } else {
                    rustclaw_tool::ApprovalDecision::AllowOnce
                };
                if self.approval_registry.resolve(id, decision) {
                    let label = match decision {
                        rustclaw_tool::ApprovalDecision::AllowOnce => "已批准 (本次)",
                        rustclaw_tool::ApprovalDecision::AllowForSession => {
                            "已批准 (本会话同类操作免审；注: dyn_skill_* 仍需逐次审批)"
                        }
                        rustclaw_tool::ApprovalDecision::Deny => "已拒绝",
                    };
                    Some(format!("审批 {} {}", id, label))
                } else {
                    Some(format!("审批 {} 不存在或已超时", id))
                }
            }
            "/answer" => {
                if arg.is_empty() {
                    return Some("用法: /answer <选项序号或自定义回答>".to_string());
                }
                if let Some(ask_id) = self
                    .agent
                    .interaction_registry()
                    .resolve_for_session_text(session_key, arg)
                {
                    Some(format!("✅ 已提交问题 {} 的回答，正在继续执行。", ask_id))
                } else {
                    Some("当前会话没有等待回答的结构化追问。".to_string())
                }
            }
            _ => {
                // A6: 若当前会话正挂起等待 `ask_question` 且用户直接回复了非斜杠命令（如微信/飞书回复序号 "1" 或 "1,3"），
                // 在会话锁之前直接捕获解挂，既零心智负担又不阻塞 `/stop`！
                if !cmd.starts_with('/') {
                    if let Some(ask_id) = self
                        .agent
                        .interaction_registry()
                        .resolve_for_session_text(session_key, text)
                    {
                        return Some(format!("✅ 已收到选择 ({})，继续处理中...", ask_id));
                    }
                }
                None
            }
        }
    }

    /// P1-8/P1-9: 按会话所属通道把一条文本推给用户 (进度 / 审批提示 / 取消回执)。
    /// 会话不存在或所属通道未启用时静默丢弃。
    async fn notify_session(&self, session_key: &str, text: &str) {
        self.notify_target(session_key, None, text).await
    }

    /// P2-16: 向指定会话推送文本。`channel` 为 None 时按会话元数据推断所属通道
    /// (定时任务的推送目标可能还没有会话记录,必须允许显式指定)。
    async fn notify_target(&self, session_key: &str, channel: Option<&str>, text: &str) {
        let channel = match channel {
            Some(c) => c.to_string(),
            None => match self.agent.get_session(session_key) {
                Some(s) => s.metadata.channel.clone(),
                None => return,
            },
        };
        let message = Message {
            role: Role::Assistant,
            content: Content::text(text.to_string()),
        };
        match channel.as_str() {
            "feishu" => {
                if let Some(ch) = self.feishu_channel.as_ref() {
                    let env = Envelope::new("feishu", session_key, message);
                    if let Err(e) = ch.send(env).await {
                        warn!("notify_session (feishu) failed: {}", e);
                    }
                }
            }
            "wechat" => {
                if let Some(ch) = self.wechat_channel.as_ref() {
                    let env = Envelope::new("wechat", session_key, message);
                    if let Err(e) = ch.send(env).await {
                        warn!("notify_session (wechat) failed: {}", e);
                    }
                }
            }
            _ => {} // http/webhook 为请求-响应模型,无带外推送通道
        }
        // A4/A6: 同步广播给订阅该 sessionKey 的活跃 WebSocket 客户端
        let _ = self.ws_push_tx.send((
            session_key.to_string(),
            serde_json::json!({
                "type": "notification",
                "sessionKey": session_key,
                "content": text,
            }),
        ));
    }

    /// P0-4: 入站事件判重。`true` = 首次见到,应当处理;`false` = 重复投递,必须丢弃。
    fn is_new_event(&self, event_id: &str) -> bool {
        event_is_new(&self.store, event_id)
    }

    /// 自动从已配置的 `[[providers]]` 中提取 Gemini 原生凭据供 `search_reach` 启用 Google Search Grounding。
    fn resolve_gemini_grounding_from_providers(
        providers: &[ProviderConfig],
    ) -> (Option<String>, Option<String>, Option<String>) {
        for p in providers {
            let ptype = p.provider_type.trim().to_ascii_lowercase();
            let pname = p.name.trim().to_ascii_lowercase();
            let model_hint = p.default_model.as_deref().unwrap_or("").to_ascii_lowercase();
            let is_gemini = matches!(ptype.as_str(), "gemini" | "google")
                || pname.contains("gemini")
                || pname.contains("google")
                || model_hint.contains("gemini")
                || model_hint.contains("hydrogen");
            if !is_gemini {
                continue;
            }
            let api_key = p
                .api_key
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| std::env::var("GEMINI_API_KEY").ok())
                .or_else(|| std::env::var("GOOGLE_API_KEY").ok())
                .filter(|s| !s.trim().is_empty());
            if api_key.is_none() {
                continue;
            }
            let native_base = p.base_url.as_deref().map(|b| {
                let trimmed = b.trim().trim_end_matches('/');
                trimmed
                    .strip_suffix("/v1beta/openai")
                    .or_else(|| trimmed.strip_suffix("/openai"))
                    .or_else(|| trimmed.strip_suffix("/v1beta"))
                    .unwrap_or(trimmed)
                    .to_string()
            });
            let model = p
                .default_model
                .clone()
                .filter(|s| !s.trim().is_empty());
            return (api_key, native_base, model);
        }
        (None, None, None)
    }

    fn create_provider_client(providers: &[ProviderConfig]) -> ProviderClient {
        // G3: 构造全部已配置 provider (首个为主,其余为降级备选),完整支持 Gemini/Google 原生与兼容层、NVIDIA NIM、OpenAI、Anthropic、Local。
        let mut clients: Vec<Arc<dyn LlmProvider>> = Vec::new();
        for p in providers {
            let ptype = p.provider_type.trim().to_ascii_lowercase();
            let pname = p.name.trim().to_ascii_lowercase();
            let model_hint = p.default_model.as_deref().unwrap_or("").to_ascii_lowercase();
            let timeout_ms = p.timeout_ms.unwrap_or(DEFAULT_PROVIDER_TIMEOUT_MS);

            let is_gemini_hint = matches!(ptype.as_str(), "gemini" | "google")
                || pname.contains("gemini")
                || pname.contains("google")
                || model_hint.contains("gemini")
                || model_hint.contains("hydrogen");
            let is_nvidia_hint = matches!(ptype.as_str(), "nvidia" | "nim")
                || pname.contains("nvidia")
                || model_hint.contains("nemotron")
                || model_hint.starts_with("nvidia/");

            let api_key = p
                .api_key
                .clone()
                .filter(|k| !k.trim().is_empty())
                .or_else(|| {
                    if is_gemini_hint {
                        std::env::var("GEMINI_API_KEY")
                            .ok()
                            .or_else(|| std::env::var("GOOGLE_API_KEY").ok())
                    } else if is_nvidia_hint {
                        std::env::var("NVIDIA_API_KEY")
                            .ok()
                            .or_else(|| std::env::var("NGC_API_KEY").ok())
                    } else if ptype == "anthropic" {
                        std::env::var("ANTHROPIC_API_KEY").ok()
                    } else if matches!(ptype.as_str(), "local" | "ollama") {
                        Some("ollama".to_string())
                    } else {
                        None
                    }
                })
                .or_else(|| std::env::var("OPENAI_API_KEY").ok());

            info!(
                "Provider config: name={}, type={}, model={:?}, base_url={:?}, timeout_ms={}",
                p.name, p.provider_type, p.default_model, p.base_url, timeout_ms
            );

            let Some(key) = api_key else {
                warn!(
                    "Provider '{}' (type='{}') skipped: API key missing",
                    p.name, p.provider_type
                );
                continue;
            };

            let provider: Arc<dyn LlmProvider> = match ptype.as_str() {
                "gemini" | "google" => {
                    let model = p.default_model.as_deref().unwrap_or("gemini-4-hydrogen");
                    let base = p.base_url.as_deref().unwrap_or("https://generativelanguage.googleapis.com");
                    if base.trim_end_matches('/').ends_with("/openai") {
                        info!("Creating Gemini OpenAI-compat provider: model={}, base_url={}", model, base);
                        Arc::new(
                            OpenAiProvider::new(key, model)
                                .with_base_url(base)
                                .with_timeout_ms(timeout_ms),
                        )
                    } else {
                        info!("Creating native Gemini provider: model={}, base_url={}", model, base);
                        Arc::new(
                            GeminiProvider::new(key, model)
                                .with_base_url(base)
                                .with_timeout_ms(timeout_ms),
                        )
                    }
                }
                "nvidia" | "nim" => {
                    let model = p
                        .default_model
                        .as_deref()
                        .unwrap_or("nvidia/nemotron-3.5-lightning-30b-a3b");
                    let base = p
                        .base_url
                        .as_deref()
                        .unwrap_or("https://integrate.api.nvidia.com/v1");
                    info!("Creating NVIDIA NIM provider: model={}, base_url={}", model, base);
                    Arc::new(
                        OpenAiProvider::new(key, model)
                            .with_base_url(base)
                            .with_timeout_ms(timeout_ms),
                    )
                }
                "openai" | "openai-compatible" | "local" | "ollama" => {
                    let model = p.default_model.as_deref().unwrap_or("gpt-4o");
                    if p.base_url.is_none() && is_gemini_hint {
                        info!(
                            "Provider '{}' uses Gemini model '{}' without base_url — routing to native GeminiProvider",
                            p.name, model
                        );
                        Arc::new(GeminiProvider::new(key, model).with_timeout_ms(timeout_ms))
                    } else {
                        let default_base = if is_nvidia_hint {
                            "https://integrate.api.nvidia.com/v1"
                        } else if matches!(ptype.as_str(), "local" | "ollama") {
                            "http://127.0.0.1:11434/v1"
                        } else {
                            "https://api.openai.com/v1"
                        };
                        let base = p.base_url.as_deref().unwrap_or(default_base);
                        info!("Creating OpenAI-compat provider: model={}, base_url={}", model, base);
                        Arc::new(
                            OpenAiProvider::new(key, model)
                                .with_base_url(base)
                                .with_timeout_ms(timeout_ms),
                        )
                    }
                }
                "anthropic" => {
                    let model = p.default_model.as_deref().unwrap_or("claude-3-5-sonnet-20241022");
                    let mut prov = AnthropicProvider::new(key, model).with_timeout_ms(timeout_ms);
                    if let Some(ref base) = p.base_url {
                        prov = prov.with_base_url(base);
                    }
                    Arc::new(prov)
                }
                "openai-responses" | "responses" => {
                    let model = p.default_model.as_deref().unwrap_or("gpt-4o");
                    Arc::new(
                        rustclaw_provider::OpenAiResponsesProvider::new(key, model)
                            .with_base_url(p.base_url.as_deref().unwrap_or("https://api.openai.com"))
                            .with_timeout_ms(timeout_ms),
                    )
                }
                other => {
                    let model = p.default_model.as_deref().unwrap_or("gpt-4o");
                    let base = p.base_url.as_deref().unwrap_or("https://api.openai.com/v1");
                    warn!(
                        "Unknown provider_type '{}' for provider '{}' — falling back to OpenAI-compatible ({})",
                        other, p.name, base
                    );
                    Arc::new(
                        OpenAiProvider::new(key, model)
                            .with_base_url(base)
                            .with_timeout_ms(timeout_ms),
                    )
                }
            };
            clients.push(provider);
        }
        if clients.is_empty() {
            warn!("No provider configured - API key missing or no providers defined");
            return ProviderClient::new(None);
        }
        info!("Provider client: {} provider(s) (primary + {} fallback)", clients.len(), clients.len() - 1);
        ProviderClient::with_providers(clients)
    }

    /// A5: 构造带 `[agent.model_tiers]` (`lite` / `fast` / `pro`) 分级路由的 `ProviderClient`。
    /// 档位值既可填写已配置的 provider `name`（如 `fast = "nvidia"`），也可直接填写模型名（复用主 Provider 凭据与协议）。
    fn create_provider_client_with_tiers(
        providers: &[ProviderConfig],
        tiers: &rustclaw_config::ModelTiersConfig,
    ) -> ProviderClient {
        let mut client = Self::create_provider_client(providers);
        if providers.is_empty() {
            return client;
        }
        for (tier_name, spec_opt) in [
            ("lite", tiers.lite.as_deref()),
            ("fast", tiers.fast.as_deref()),
            ("pro", tiers.pro.as_deref()),
        ] {
            let Some(spec) = spec_opt.map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let tier_cfg = if let Some(named) = providers
                .iter()
                .find(|p| p.name.eq_ignore_ascii_case(spec))
            {
                named.clone()
            } else {
                let mut primary = providers[0].clone();
                primary.default_model = Some(spec.to_string());
                primary
            };
            // 通过单元素 create_provider_client 复用全套凭据与协议解析逻辑
            let single = Self::create_provider_client(&[tier_cfg]);
            if let Some(prov) = single.first_provider() {
                client = client.with_tier_provider(tier_name, prov);
            }
        }
        client
    }

    pub fn with_agent(mut self, agent: Arc<AgentRuntime>) -> Self {
        self.agent = agent;
        self
    }

    pub fn with_skill_manager(mut self, skill_manager: Arc<SkillManager>) -> Self {
        self.skill_manager = skill_manager;
        self
    }

    pub async fn start(&self) -> anyhow::Result<()> {
        self.skill_manager.init().await?;
        let mcp_synced = self
            .mcp_host
            .sync_tools(Some(self.agent.tool_registry()))
            .await;
        if mcp_synced > 0 {
            info!("MCP host synced {} tool(s) across configured servers", mcp_synced);
        }

        // A4: 启动 Reactive Session Wakeup 总线（恢复持久化动态 Cron，后台任务/定时器/子代理完成时自动唤醒会话并推送至通道）
        {
            let gw = self.clone();
            let outbound: rustclaw_agent::WakeupOutboundHook =
                Arc::new(move |session_key, message| {
                    let gw = gw.clone();
                    Box::pin(async move {
                        let text = content_to_text(message.content);
                        if !text.trim().is_empty() {
                            gw.notify_session(&session_key, &text).await;
                            let _ = gw.ws_push_tx.send((
                                session_key.clone(),
                                serde_json::json!({
                                    "type": "wakeup_response",
                                    "sessionKey": session_key,
                                    "content": text,
                                }),
                            ));
                        }
                    })
                });
            self.agent.start_reactive_wakeup_loop(Some(outbound));
        }

        // R1/R3: 周期性维护 — 清理过期/超限会话并回收会话锁。
        // 此前 cleanup_expired 无任何调用方,会话与锁均无界增长。
        {
            let agent = self.agent.clone();
            let store = self.store.clone();
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
                let mut ticks: u64 = 0;
                loop {
                    ticker.tick().await;
                    let removed = agent.maintenance();
                    if removed > 0 {
                        tracing::debug!("session maintenance: evicted {} sessions", removed);
                    }
                    // P0-4: 每小时清一次判重表 (保留 7 天,覆盖任何平台的重推窗口)
                    ticks += 1;
                    if ticks.is_multiple_of(60) {
                        if let Some(ref store) = store {
                            let _ = store.cleanup_events(7 * 24 * 3600);
                        }
                    }
                }
            });
        }

        // G8: 定时任务 — 每条 [[schedules]] 按固定间隔驱动一次 Agent 循环。
        for sched in self.full_config.schedules.iter().filter(|s| s.enabled) {
            let interval = match rustclaw_config::parse_interval(&sched.every) {
                Some(d) => d,
                None => {
                    warn!("schedule '{}': invalid interval '{}', skipped (use 30s/10m/2h/1d, min 10s)",
                        sched.name, sched.every);
                    continue;
                }
            };
            if sched.prompt.trim().is_empty() {
                warn!("schedule '{}': empty prompt, skipped", sched.name);
                continue;
            }
            let agent = self.agent.clone();
            let name = sched.name.clone();
            let prompt = sched.prompt.clone();
            let session_key = sched
                .session_key
                .clone()
                .unwrap_or_else(|| format!("schedule:{}", name));
            // P2-16: 结果/失败推送目标 (未配置则退回只写日志的老行为)
            let notify_session = sched.notify_session.clone();
            let notify_channel = sched.notify_channel.clone();
            let gw = self.clone();
            info!("schedule '{}': every {:?} → session {}", name, interval, session_key);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(interval).await;
                    let envelope = Envelope::new(
                        "schedule",
                        &session_key,
                        Message { role: Role::User, content: Content::text(prompt.clone()) },
                    );
                    let text = match agent.process_with_loop(envelope).await {
                        Ok(resp) => {
                            let body = content_to_text(resp.message.content);
                            info!(
                                "schedule '{}' fired: {}",
                                name,
                                body.chars().take(200).collect::<String>()
                            );
                            format!("⏰ 定时任务 [{}]\n{}", name, body)
                        }
                        Err(e) => {
                            error!("schedule '{}' failed: {}", name, e);
                            format!("⏰ 定时任务 [{}] 执行失败: {}", name, e)
                        }
                    };
                    // P2-16: 失败也要推,否则定时任务静默挂掉没人发现
                    if let Some(ref target) = notify_session {
                        gw.notify_target(target, notify_channel.as_deref(), &text).await;
                    }
                }
            });
        }

        let host = self.config.host.parse()
            .map_err(|e| anyhow::anyhow!("Invalid host '{}': {}", self.config.host, e))?;
        let addr = SocketAddr::new(host, self.config.port);

        // CORS 配置收紧: 仅允许配置的来源
        let cors = if self.full_config.gateway.auth.allowed_origins.is_empty() {
            CorsLayer::new()
                .allow_origin(AllowOrigin::exact(HeaderValue::from_static("http://localhost:18789")))
                .allow_methods([axum::http::Method::GET, axum::http::Method::POST, axum::http::Method::DELETE])
                .allow_headers([axum::http::header::AUTHORIZATION, axum::http::header::CONTENT_TYPE])
        } else {
            let origins: Vec<HeaderValue> = self.full_config.gateway.auth.allowed_origins
                .iter()
                .filter_map(|o| o.parse().ok())
                .collect();
            CorsLayer::new()
                .allow_origin(AllowOrigin::list(origins))
                .allow_methods([axum::http::Method::GET, axum::http::Method::POST, axum::http::Method::DELETE])
                .allow_headers([axum::http::header::AUTHORIZATION, axum::http::header::CONTENT_TYPE])
        };

        let app = Router::new()
            .route("/health", get(health_handler))
            .route("/ws", get(ws_handler))
            .route("/webhook", axum::routing::post(webhook_handler))
            .route("/webhook/:source", axum::routing::post(webhook_source_handler))
            .route("/channel/wechat/inbound", axum::routing::post(wechat_inbound_handler))
            .route("/api/meetings/lookup", axum::routing::post(meeting_lookup_handler))
            .route("/api/meetings/draft", axum::routing::post(meeting_draft_handler))
            .route("/api/message", axum::routing::post(message_handler))
            .route("/api/session", axum::routing::get(session_list_handler))
            .route("/api/session/:id", axum::routing::delete(session_delete_handler))
            .route("/api/session/:id/cancel", axum::routing::post(session_cancel_handler))
            .route("/api/session/:id/artifacts", axum::routing::get(session_artifacts_handler))
            .route("/api/usage", axum::routing::get(usage_handler))
            .route("/metrics", get(metrics_handler))
            .route("/api/session/:id", axum::routing::get(session_get_handler))
            .route("/api/agent", axum::routing::get(agent_list_handler))
            .route("/api/agent/:id", axum::routing::get(agent_get_handler))
            .route("/api/config", axum::routing::get(config_get_handler))
            .route("/api/config", axum::routing::post(config_update_handler))
            .route("/api/config/save", axum::routing::post(config_save_handler))
            .route("/api/config/model", axum::routing::post(config_model_handler))
            .route("/api/channel/feishu/status", get(feishu_status_handler))
            .route("/api/channel", axum::routing::get(channel_list_handler))
            .route("/api/channel/:name", axum::routing::get(channel_get_handler))
            .route("/api/channel/:name", axum::routing::post(channel_update_handler))
            .route("/api/security/audit", axum::routing::get(security_audit_handler))
            .route("/api/memory/status", axum::routing::get(memory_status_handler))
            .route("/api/memory/stats", axum::routing::get(memory_stats_handler))
            .route("/api/system/version", axum::routing::get(system_version_handler))
            .route("/api/system/update/check", axum::routing::get(system_update_check_handler))
            .route("/api/skill", axum::routing::get(skill_list_handler))
            .route("/api/skill", axum::routing::post(skill_create_handler))
            .route("/api/skill/:id/approve", axum::routing::post(skill_approve_handler))
            .route("/api/skill/:id/reject", axum::routing::post(skill_reject_handler))
            .route("/api/skill/approval/subscribe", get(skill_approval_subscribe_handler))
            .route("/api/tools", axum::routing::get(tools_list_handler))
            .route("/api/mcp", axum::routing::get(mcp_status_handler))
            .route("/api/tools/approvals", axum::routing::get(tool_approvals_list_handler))
            .route("/api/tools/approvals/:id", axum::routing::post(tool_approval_resolve_handler))
            .route("/api/interactions", axum::routing::get(interactions_list_handler))
            .route("/api/interactions/:id", axum::routing::post(interaction_resolve_handler))
            .layer(cors)
            .layer(axum::middleware::from_fn_with_state(Arc::new(self.clone()), api_key_auth))
            .with_state(Arc::new(self.clone()));

        info!("Starting Gateway on {}", addr);

        // P1-8: Agent 进度推送 — 订阅事件,把"正在调用 X"按会话推给用户 (带节流)
        {
            let gw = self.clone();
            let mut rx = self.agent_events.subscribe();
            tokio::spawn(async move {
                let mut last_sent: HashMap<String, std::time::Instant> = HashMap::new();
                const MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
                loop {
                    match rx.recv().await {
                        Ok(rustclaw_agent::AgentEvent::ToolStart { session, tool_name, .. }) => {
                            let now = std::time::Instant::now();
                            // 首个工具立即通知,之后每会话至少间隔 5s,避免刷屏
                            let due = last_sent
                                .get(&session)
                                .map(|t| now.duration_since(*t) >= MIN_INTERVAL)
                                .unwrap_or(true);
                            if !due {
                                continue;
                            }
                            last_sent.insert(session.clone(), now);
                            gw.notify_session(&session, &format!("⏳ 正在调用工具: {}", tool_name))
                                .await;
                        }
                        Ok(rustclaw_agent::AgentEvent::Status { session, status }) => {
                            if status == "completed" || status == "cancelled" {
                                last_sent.remove(&session);
                            }
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            warn!("agent event subscriber lagged, dropped {} events", n);
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
        }

        // P1-9: 工具审批推送 — 审批请求直接发到发起它的聊天,用户回复 /approve|/reject 即可。
        // 此前审批只能走 REST,聊天用户无从批准,require_approval 的工具等于永久禁用。
        {
            let gw = self.clone();
            let mut rx = self.approval_registry.subscribe();
            tokio::spawn(async move {
                while let Ok(req) = rx.recv().await {
                    if req.session_key.is_empty() {
                        continue;
                    }
                    let args = {
                        let raw = req.arguments.to_string();
                        let t: String = raw.chars().take(300).collect();
                        t
                    };
                    let is_dyn_skill = req.tool_name.starts_with(rustclaw_tool::SKILL_TOOL_PREFIX);
                    let always_hint = if is_dyn_skill {
                        ""
                    } else {
                        "\n或回复 `/approve <ID> always` 在本会话内对同作用域操作免审"
                    };
                    let text = format!(
                        "⚠️ 需要审批\n工具: {}\n作用域: {}\n参数: {}\n\n回复 `/approve {}` 批准本次{}，或 `/reject {}` 拒绝 (超时自动拒绝)",
                        req.tool_name, req.scope_key, args, req.id, always_hint, req.id
                    );
                    gw.notify_session(&req.session_key, &text).await;
                }
            });
        }

        // A6: 结构化追问 `ask_question` 多通道广播（飞书/微信推送交互菜单，WebSocket 推送结构化 JSON 事件）
        {
            let gw = self.clone();
            let mut rx = self.agent.interaction_registry().subscribe();
            tokio::spawn(async move {
                while let Ok(item) = rx.recv().await {
                    if item.session_key.is_empty() {
                        continue;
                    }
                    let menu = item.format_chat_menu();
                    gw.notify_session(&item.session_key, &menu).await;
                    let _ = gw.ws_push_tx.send((
                        item.session_key.clone(),
                        serde_json::json!({
                            "type": "ask_question",
                            "interactionId": item.id,
                            "sessionKey": item.session_key,
                            "questions": item.questions,
                            "menu": menu,
                        }),
                    ));
                }
            });
        }

        // 启动飞书消息处理循环 (在启动连接之前, 确保消息能被处理)
        if let Some(feishu_ch) = self.feishu_channel.as_ref() {
            let feishu_ch = feishu_ch.clone();
            let agent = self.agent.clone();
            let store = self.store.clone();
            let gw = self.clone();
            tokio::spawn(async move {
                use futures_util::StreamExt;
                let mut events = feishu_ch.events();
                while let Some(event) = events.next().await {
                    if let ChannelEvent::Message(envelope) = event {
                        info!("Feishu message received: session_key={}", envelope.session_key);

                        // P0-4: 飞书会重推事件,重复投递必须丢弃,否则副作用动作会执行两次
                        if !event_is_new(&store, &format!("feishu:{}", envelope.id)) {
                            warn!("duplicate feishu event {} dropped", envelope.id);
                            continue;
                        }
                        
                        // P1-5/P1-9: 控制命令 (/clear /stop /approve /reject) 不进 Agent 循环,
                        // 否则会排在正在跑的任务之后 (会话锁) 而永远等不到执行。
                        if let Content::Text(ref text) = envelope.message.content {
                            if let Some(reply) = gw.handle_chat_command(&envelope.session_key, text) {
                                let response = rustclaw_agent::AgentResponse {
                                    session_key: envelope.session_key.clone(),
                                    message: Message {
                                        role: Role::Assistant,
                                        content: Content::text(reply),
                                    },
                                    tool_calls: vec![],
                                };
                                let _ = feishu_ch.send_response(&response, &envelope.session_key).await;
                                continue;
                            }
                        }

                        let ch = feishu_ch.clone();
                        let ag = agent.clone();
                        tokio::spawn(async move {
                            let session_key = envelope.session_key.clone();
                            info!("Processing feishu message in loop: session_key={}", session_key);
                            match ag.process_with_loop(envelope).await {
                                Ok(response) => {
                                    info!("Feishu message processed, sending response: session_key={}", response.session_key);
                                    let response_env = Envelope::new(
                                        "feishu",
                                        &response.session_key,
                                        response.message,
                                    );
                                    if let Err(e) = ch.send(response_env).await {
                                        error!("Failed to send response to feishu: {}", e);
                                    }
                                }
                                Err(e) => {
                                    error!("Failed to process feishu message: {}", e);
                                    // 给用户一个错误反馈，防止“没反应”
                                    let error_msg = Message {
                                        role: Role::Assistant,
                                        content: Content::Text(format!("抱歉，处理您的请求时发生了错误：{}", e)),
                                    };
                                    let error_env = Envelope::new("feishu", &session_key, error_msg);
                                    let _ = ch.send(error_env).await;
                                }
                            }
                        });
                    }
                }
            });
        }

        // 启动飞书 WebSocket 连接 (如果配置了)
        if let Some(ref ws) = self.feishu_ws {
            info!("Starting Feishu WebSocket connection...");
            match ws.start().await {
                Ok(()) => info!("Feishu WebSocket started (connecting in background)"),
                Err(e) => warn!("Failed to start Feishu WebSocket: {}", e),
            }
        }

        // Note: Feishu event processor is now handled via WebSocket connection

        // 个人微信通道事件循环 (入站经 /channel/wechat/inbound 推入 channel 队列)
        if let Some(wechat_ch) = self.wechat_channel.as_ref() {
            let wechat_ch = wechat_ch.clone();
            let agent = self.agent.clone();
            let store = self.store.clone();
            let gw = self.clone();
            tokio::spawn(async move {
                use futures_util::StreamExt;
                let mut events = wechat_ch.events();
                while let Some(event) = events.next().await {
                    if let ChannelEvent::Message(envelope) = event {
                        info!("WeChat message received: session_key={}", envelope.session_key);

                        // P0-4: 连接器重试的同一 msg_id 必须丢弃
                        if !event_is_new(&store, &format!("wechat:{}", envelope.id)) {
                            warn!("duplicate wechat event {} dropped", envelope.id);
                            continue;
                        }

                        // P1-5/P1-9: 控制命令 (/clear /stop /approve /reject) 不进 Agent 循环
                        if let Content::Text(ref text) = envelope.message.content {
                            if let Some(reply) = gw.handle_chat_command(&envelope.session_key, text) {
                                let resp_env = Envelope::new(
                                    "wechat",
                                    &envelope.session_key,
                                    Message {
                                        role: Role::Assistant,
                                        content: Content::text(reply),
                                    },
                                );
                                let _ = wechat_ch.send(resp_env).await;
                                continue;
                            }
                        }

                        let ch = wechat_ch.clone();
                        let ag = agent.clone();
                        tokio::spawn(async move {
                            let session_key = envelope.session_key.clone();
                            match ag.process_with_loop(envelope).await {
                                Ok(response) => {
                                    let response_env = Envelope::new("wechat", &response.session_key, response.message);
                                    if let Err(e) = ch.send(response_env).await {
                                        error!("Failed to send response to wechat: {}", e);
                                    }
                                }
                                Err(e) => {
                                    error!("Failed to process wechat message: {}", e);
                                    let error_msg = Message {
                                        role: Role::Assistant,
                                        content: Content::Text(format!("抱歉，处理您的请求时发生了错误：{}", e)),
                                    };
                                    let error_env = Envelope::new("wechat", &session_key, error_msg);
                                    let _ = ch.send(error_env).await;
                                }
                            }
                        });
                    }
                }
            });
        }

        let listener = tokio::net::TcpListener::bind(addr).await?;
        axum::serve(listener, app).await?;

        Ok(())
    }

    pub fn sessions(&self) -> &Arc<RwLock<HashMap<String, GatewaySession>>> {
        &self.sessions
    }

    pub fn agent(&self) -> &Arc<AgentRuntime> {
        &self.agent
    }

    pub fn skill_manager(&self) -> &Arc<SkillManager> {
        &self.skill_manager
    }
}

async fn health_handler() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "status": "ok",
        "service": "rustclaw-gateway",
        "version": env!("CARGO_PKG_VERSION")
    }))
}

/// 把响应 Content 折叠为可在 WS/REST 文本通道发送的字符串。
fn content_to_text(content: Content) -> String {
    match content {
        Content::Text(s) => s,
        Content::Structured { text, .. } => text.unwrap_or_default(),
        Content::Image { description, .. } => {
            format!("[Image: {}]", description.as_deref().filter(|d| !d.is_empty()).unwrap_or("图片消息"))
        }
        Content::ToolUse { text, .. } => text.unwrap_or_default(),
        Content::ToolResult { output, .. } => output,
    }
}

/// 通用 WebSocket 入站端点 — 每个文本帧驱动一次 Agent 循环并回送响应。
/// 接受纯文本,或 JSON `{"sessionKey": "...", "content": "..."}`;
/// 未提供 sessionKey 时,同一连接复用一个会话。
async fn ws_handler(
    State(state): State<Arc<Gateway>>,
    ws: axum::extract::ws::WebSocketUpgrade,
) -> axum::response::Response {
    ws.on_upgrade(move |socket| handle_ws_connection(socket, state))
}

async fn handle_ws_connection(mut socket: axum::extract::ws::WebSocket, state: Arc<Gateway>) {
    use axum::extract::ws::Message as WsMessage;
    use std::collections::HashSet;

    let conn_session = uuid::Uuid::new_v4().to_string();
    info!("WebSocket client connected: conn_session={}", conn_session);

    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<WsMessage>();
    let mut push_rx = state.ws_push_tx.subscribe();
    let mut watched_sessions: HashSet<String> = HashSet::from([conn_session.clone()]);

    loop {
        tokio::select! {
            Some(frame) = out_rx.recv() => {
                if socket.send(frame).await.is_err() {
                    break;
                }
            }
            Ok((target_session, payload)) = push_rx.recv() => {
                if watched_sessions.contains(&target_session)
                    && socket.send(WsMessage::Text(payload.to_string())).await.is_err()
                {
                    break;
                }
            }
            incoming = socket.recv() => {
                let Some(Ok(msg)) = incoming else {
                    break;
                };
                match msg {
                    WsMessage::Text(text) => {
                        let (session_key, content) = match serde_json::from_str::<serde_json::Value>(&text) {
                            Ok(v) if v.is_object() => {
                                let sk = v.get("sessionKey")
                                    .and_then(|s| s.as_str())
                                    .map(|s| s.to_string())
                                    .unwrap_or_else(|| conn_session.clone());
                                let c = v.get("content").and_then(|s| s.as_str()).unwrap_or("").to_string();
                                (sk, c)
                            }
                            _ => (conn_session.clone(), text.to_string()),
                        };

                        if content.trim().is_empty() {
                            continue;
                        }
                        watched_sessions.insert(session_key.clone());

                        // 锁前控制命令 (/stop /approve /reject /answer /clear) 立即处理，绝不被运行中的任务阻塞
                        if let Some(reply) = state.handle_chat_command(&session_key, &content) {
                            let cmd_payload = serde_json::json!({
                                "type": "command_ack",
                                "sessionKey": session_key,
                                "content": reply,
                            });
                            let _ = out_tx.send(WsMessage::Text(cmd_payload.to_string()));
                            continue;
                        }

                        let st = state.clone();
                        let tx = out_tx.clone();
                        tokio::spawn(async move {
                            let envelope = Envelope::new(
                                "websocket",
                                &session_key,
                                Message { role: Role::User, content: Content::text(content) },
                            );
                            let payload = match st.agent.process_with_loop(envelope).await {
                                Ok(AgentResponse { session_key, message, .. }) => serde_json::json!({
                                    "type": "response",
                                    "sessionKey": session_key,
                                    "content": content_to_text(message.content),
                                }),
                                Err(e) => serde_json::json!({ "type": "error", "error": e.to_string() }),
                            };
                            let _ = tx.send(WsMessage::Text(payload.to_string()));
                        });
                    }
                    WsMessage::Close(_) => break,
                    WsMessage::Ping(p) => {
                        let _ = out_tx.send(WsMessage::Pong(p));
                    }
                    _ => {}
                }
            }
        }
    }
    info!("WebSocket client disconnected: conn_session={}", conn_session);
}

/// 个人微信入站端点。外部连接器把收到的微信消息 POST 到这里, 推入 WeChatChannel 队列。
/// 返回 200 {accepted}; 被权限/规则忽略时 accepted=false (避免连接器重试风暴)。
async fn wechat_inbound_handler(
    State(state): State<Arc<Gateway>>,
    Json(body): Json<serde_json::Value>,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(ch) = state.wechat_channel.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "accepted": false, "error": "wechat channel not enabled" })),
        );
    };
    match ch.ingest(body).await {
        Ok(accepted) => (StatusCode::OK, Json(serde_json::json!({ "accepted": accepted }))),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "accepted": false, "error": e.to_string() })),
        ),
    }
}

/// 从 webhook JSON 负载中尽力提取消息文本 (兼容常见字段)。
fn extract_webhook_text(body: &serde_json::Value) -> Option<String> {
    // 顶层常见字段
    for key in ["text", "content", "message", "msg", "query", "prompt"] {
        if let Some(s) = body.get(key).and_then(|v| v.as_str()) {
            if !s.trim().is_empty() {
                return Some(s.to_string());
            }
        }
    }
    // 嵌套 data.{text|content}
    if let Some(data) = body.get("data") {
        for key in ["text", "content", "message"] {
            if let Some(s) = data.get(key).and_then(|v| v.as_str()) {
                if !s.trim().is_empty() {
                    return Some(s.to_string());
                }
            }
        }
    }
    // 整个 body 就是字符串
    if let Some(s) = body.as_str() {
        if !s.trim().is_empty() {
            return Some(s.to_string());
        }
    }
    None
}

/// 通用 Webhook 入站端点。外部系统 POST JSON 推送消息, 路由到 Agent。
/// - 文本字段兼容 text/content/message/msg/query/prompt 及 data.{text,content}
/// - sessionKey/session_key 可选, 缺省按 source 生成
/// - 提供 callback_url 时转为异步: 立即返回 202, Agent 处理完再 POST 回调
async fn webhook_handler(
    State(state): State<Arc<Gateway>>,
    Json(body): Json<serde_json::Value>,
) -> (StatusCode, Json<serde_json::Value>) {
    process_webhook(state, None, body).await
}

async fn webhook_source_handler(
    State(state): State<Arc<Gateway>>,
    axum::extract::Path(source): axum::extract::Path<String>,
    Json(body): Json<serde_json::Value>,
) -> (StatusCode, Json<serde_json::Value>) {
    process_webhook(state, Some(source), body).await
}

async fn process_webhook(
    state: Arc<Gateway>,
    path_source: Option<String>,
    body: serde_json::Value,
) -> (StatusCode, Json<serde_json::Value>) {
    let text = match extract_webhook_text(&body) {
        Some(t) => t,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "success": false,
                    "error": "no message text found (expected one of: text/content/message/msg/query/prompt)"
                })),
            );
        }
    };

    let source = path_source
        .or_else(|| body.get("source").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .unwrap_or_else(|| "webhook".to_string());

    let session_key = body
        .get("sessionKey")
        .or_else(|| body.get("session_key"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("{}:{}", source, uuid::Uuid::new_v4()));

    let callback_url = body
        .get("callback_url")
        .or_else(|| body.get("callbackUrl"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    // P0-4: 调用方带 event_id/id 时判重。Webhook 重试是常态,不判重会重复执行副作用动作。
    // 未提供 id 的请求不判重 (调用方自负重试语义)。
    if let Some(event_id) = body
        .get("event_id")
        .or_else(|| body.get("eventId"))
        .or_else(|| body.get("id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        if !state.is_new_event(&format!("webhook:{}:{}", source, event_id)) {
            warn!("duplicate webhook event {} dropped", event_id);
            return (
                StatusCode::OK,
                Json(serde_json::json!({
                    "success": true,
                    "data": { "duplicate": true, "event_id": event_id }
                })),
            );
        }
    }

    let envelope = Envelope::new(
        "webhook",
        &session_key,
        Message { role: Role::User, content: Content::text(text) },
    );

    // 异步模式: 有 callback_url 则后台处理, 立即返回 202
    if let Some(cb) = callback_url {
        let agent = state.agent.clone();
        let sk = session_key.clone();
        let src = source.clone();
        tokio::spawn(async move {
            let payload = match agent.process_with_loop(envelope).await {
                Ok(AgentResponse { session_key, message, .. }) => serde_json::json!({
                    "success": true,
                    "sessionKey": session_key,
                    "source": src,
                    "response": content_to_text(message.content),
                }),
                Err(e) => serde_json::json!({
                    "success": false,
                    "sessionKey": sk,
                    "source": src,
                    "error": e.to_string(),
                }),
            };
            match reqwest::Client::new().post(&cb).json(&payload).send().await {
                Ok(resp) => info!("Webhook callback POST {} -> {}", cb, resp.status()),
                Err(e) => error!("Webhook callback POST {} failed: {}", cb, e),
            }
        });
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({
                "accepted": true,
                "sessionKey": session_key,
                "source": source,
                "mode": "async_callback"
            })),
        );
    }

    // 同步模式: 处理并直接返回 Agent 响应
    match state.agent.process_with_loop(envelope).await {
        Ok(AgentResponse { session_key, message, .. }) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "success": true,
                "sessionKey": session_key,
                "source": source,
                "response": content_to_text(message.content),
            })),
        ),
        Err(rustclaw_agent::AgentError::RateLimited) => (
            StatusCode::TOO_MANY_REQUESTS,
            api_error("provider rate limited"),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "success": false,
                "sessionKey": session_key,
                "source": source,
                "error": e.to_string(),
            })),
        ),
    }
}

async fn session_list_handler(
    State(state): State<Arc<Gateway>>,
) -> Json<serde_json::Value> {
    let agent_sessions = state.agent.list_sessions();
    Json(serde_json::json!({
        "success": true,
        "sessions": agent_sessions.iter().map(|s| serde_json::json!({
            "key": s.key,
            "lane": s.lane,
            "channel": s.metadata.channel,
            "message_count": s.messages.len(),
            "created_at": s.metadata.created_at,
            "updated_at": s.metadata.updated_at,
        })).collect::<Vec<_>>()
    }))
}

async fn session_delete_handler(
    State(state): State<Arc<Gateway>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Json<serde_json::Value> {
    state.agent.delete_session(&id);
    api_success(serde_json::json!({ "deleted": id }))
}

/// P1-5: 取消一个正在运行的会话。协作式取消 —— Agent 在下一个检查点收工并返回部分结果。
async fn session_cancel_handler(
    State(state): State<Arc<Gateway>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Json<serde_json::Value> {
    let cancelled = state.agent.cancel_session(&id);
    api_success(serde_json::json!({ "session": id, "cancelled": cancelled }))
}

/// A7: 列出或读取指定会话 `artifacts/` 目录下的交付产物 (`GET /api/session/:id/artifacts[?file=...]`)。
async fn session_artifacts_handler(
    State(state): State<Arc<Gateway>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>,
) -> (StatusCode, Json<serde_json::Value>) {
    if let Some(file) = query.get("file") {
        return match state.agent.read_session_artifact(&id, file) {
            Ok(content) => (
                StatusCode::OK,
                api_success(serde_json::json!({
                    "session": id,
                    "file": file,
                    "content": content,
                })),
            ),
            Err(err) => (StatusCode::NOT_FOUND, api_error(&err)),
        };
    }
    let dirs = state.agent.session_sandbox().dirs_for(&id);
    let artifacts = state.agent.list_session_artifacts(&id);
    (
        StatusCode::OK,
        api_success(serde_json::json!({
            "session": id,
            "artifacts_dir": dirs.artifacts.to_string_lossy(),
            "scratch_dir": dirs.scratch.to_string_lossy(),
            "compact_transcript": dirs.compact_transcript.to_string_lossy(),
            "full_transcript": dirs.full_transcript.to_string_lossy(),
            "count": artifacts.len(),
            "artifacts": artifacts,
        })),
    )
}

/// A1: 查看已加载的声明式 MCP Servers 及 Lazy 目录状态 (`GET /api/mcp`)。
async fn mcp_status_handler(
    State(state): State<Arc<Gateway>>,
) -> Json<serde_json::Value> {
    api_success(serde_json::json!({
        "servers": state.mcp_host.server_names(),
        "schema_cache_dir": state.mcp_host.schema_cache_dir().to_string_lossy(),
        "lazy_catalog": state.mcp_host.format_lazy_catalog_prompt(),
    }))
}

/// P2-13: token 用量统计 (进程启动以来累计,含按模型细分)。
async fn usage_handler() -> Json<serde_json::Value> {
    let usage = rustclaw_provider::usage_snapshot();
    api_success(serde_json::to_value(usage).unwrap_or_default())
}

/// P2-14: Prometheus 文本格式指标。
async fn metrics_handler() -> impl axum::response::IntoResponse {
    let usage = rustclaw_provider::usage_snapshot();
    let mut body = rustclaw_agent::metrics::render();
    body.push_str(&format!(
        "# HELP rustclaw_llm_requests LLM requests with reported usage\n\
         # TYPE rustclaw_llm_requests counter\n\
         rustclaw_llm_requests {}\n\
         # HELP rustclaw_prompt_tokens Prompt tokens consumed\n\
         # TYPE rustclaw_prompt_tokens counter\n\
         rustclaw_prompt_tokens {}\n\
         # HELP rustclaw_completion_tokens Completion tokens produced\n\
         # TYPE rustclaw_completion_tokens counter\n\
         rustclaw_completion_tokens {}\n",
        usage.requests, usage.prompt_tokens, usage.completion_tokens
    ));
    (
        [(axum::http::header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        body,
    )
}

async fn meeting_lookup_handler(
    State(state): State<Arc<Gateway>>,
    Json(payload): Json<serde_json::Value>,
) -> (StatusCode, Json<serde_json::Value>) {
    let question = payload["question"].as_str().unwrap_or("").trim();
    let evidence = payload["evidence"].as_array();
    let material = payload.to_string();
    if question.is_empty() || evidence.is_none_or(|items| items.is_empty() || items.len() > 4) || material.len() > 32_000 {
        return (StatusCode::BAD_REQUEST, api_error("invalid lookup request"));
    }
    match state.agent.lookup_meeting(&material).await {
        Err(rustclaw_provider::ProviderError::RateLimited) => (
            StatusCode::TOO_MANY_REQUESTS,
            api_error("provider rate limited"),
        ),
        Ok(reply) if !reply.trim().is_empty() => (StatusCode::OK, Json(serde_json::json!({"response": reply}))),
        _ => (StatusCode::BAD_GATEWAY, api_error("lookup provider unavailable")),
    }
}

async fn meeting_draft_handler(
    State(state): State<Arc<Gateway>>,
    Json(payload): Json<serde_json::Value>,
) -> (StatusCode, Json<serde_json::Value>) {
    let text = payload["transcript"].as_str().unwrap_or("").trim();
    if text.is_empty() || text.len() > 200_000 {
        return (StatusCode::BAD_REQUEST, api_error("invalid transcript length"));
    }
    match state.agent.draft_meeting(text).await {
        Err(rustclaw_provider::ProviderError::RateLimited) => (
            StatusCode::TOO_MANY_REQUESTS,
            api_error("provider rate limited"),
        ),
        Ok(reply) if !reply.trim().is_empty() =>
            (StatusCode::OK, Json(serde_json::json!({"response": reply}))),
        _ => (StatusCode::BAD_GATEWAY, api_error("meeting draft provider unavailable")),
    }
}

async fn message_handler(
    State(state): State<Arc<Gateway>>,
    Json(payload): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let request: Result<JsonRpcRequest, _> = serde_json::from_value(payload);

    match request {
        Ok(JsonRpcRequest::Standard(req)) => {
            match req.method.as_str() {
                "message.send" => {
                    let channel = req.params.get("channel")
                        .and_then(|v| v.as_str())
                        .unwrap_or("http");
                    
                    let session_key = req.params.get("sessionKey")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                    
                    let content = req.params.get("content")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");

let envelope = Envelope::new(
    channel,
    &session_key,
    Message {
        role: Role::User,
        content: Content::text(content),
    },
);

    match state.agent.process_with_loop(envelope).await {
        Ok(AgentResponse { session_key, message, tool_calls }) => {
            let response_content = content_to_text(message.content);
            Json(serde_json::json!({
                "success": true,
                "sessionKey": session_key,
                "response": response_content,
                "toolCalls": tool_calls.len(),
            }))
        }
        Err(e) => {
            error!("Agent error: {}", e);
            Json(serde_json::json!({
                "success": false,
                "error": e.to_string()
            }))
        }
    }
}
"message.send_with_loop" => {
    let channel = req.params.get("channel")
                        .and_then(|v| v.as_str())
                        .unwrap_or("http");
                    
                    let session_key = req.params.get("sessionKey")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                    
                    let content = req.params.get("content")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");

let envelope = Envelope::new(
    channel,
    &session_key,
    Message {
        role: Role::User,
        content: Content::text(content),
    },
);

    match state.agent.process_with_loop(envelope).await {
        Ok(AgentResponse { session_key, message, tool_calls }) => {
            let response_content = content_to_text(message.content);
            Json(serde_json::json!({
                "success": true,
                "sessionKey": session_key,
                "response": response_content,
                "toolCalls": tool_calls.len(),
            }))
        }
        Err(e) => {
            error!("Agent error: {}", e);
            Json(serde_json::json!({
                "success": false,
                "error": e.to_string()
            }))
        }
    }
}
"session.list" => {
                    let sessions: Vec<_> = state.sessions.read().values()
                        .map(|s| serde_json::json!({
                            "id": s.id,
                            "channel": s.channel,
                            "authenticated": s.authenticated,
                        }))
                        .collect();
                    Json(serde_json::json!({ "sessions": sessions }))
                }
                _ => Json(serde_json::json!({ "error": "method not found", "method": req.method }))
            }
        }
        _ => Json(serde_json::json!({ "error": "invalid request" }))
    }
}

async fn skill_list_handler(
    State(state): State<Arc<Gateway>>,
) -> Json<serde_json::Value> {
    let pending = state.skill_manager.get_pending_skills();
    let active = state.skill_manager.get_active_skills();
    
    Json(serde_json::json!({
        "success": true,
        "pending": pending.iter().map(|s| serde_json::json!({
            "id": s.definition.id,
            "name": s.definition.name,
            "language": s.definition.language.to_string(),
            "status": "pending",
        })).collect::<Vec<_>>(),
        "active": active.iter().map(|s| serde_json::json!({
            "id": s.definition.id,
            "name": s.definition.name,
            "language": s.definition.language.to_string(),
            "status": "active",
        })).collect::<Vec<_>>()
    }))
}

async fn skill_create_handler(
    State(state): State<Arc<Gateway>>,
    Json(payload): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let name = payload.get("name")
    .and_then(|v| v.as_str())
    .unwrap_or("");

    let description = payload.get("description")
    .and_then(|v| v.as_str())
    .unwrap_or("");

    let language_str = payload.get("language")
    .and_then(|v| v.as_str())
    .unwrap_or("shell");

    let language = match language_str {
        "rust" => SkillLanguage::Rust,
        "python" => SkillLanguage::Python,
        "javascript" => SkillLanguage::JavaScript,
        _ => SkillLanguage::Shell,
    };

    let source_code = payload.get("source_code")
    .and_then(|v| v.as_str())
    .unwrap_or("");

    let parameters = payload.get("parameters").cloned().unwrap_or(serde_json::json!({}));

    match state.skill_manager.create_skill(name, description, language, source_code, parameters) {
        Ok(definition) => {
            let definition_clone = definition.clone();
            match state.skill_manager.submit_skill(definition).await {
                Ok(id) => {
                    let request = SkillApprovalRequest {
                        skill_id: id.clone(),
                        skill_name: definition_clone.name.clone(),
                        skill_definition: definition_clone,
                        requested_at: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as i64)
                            .unwrap_or(0),
                    };
                    let _ = state.approval_broadcaster.send(request);
                    
                    Json(serde_json::json!({
                        "success": true,
                        "skillId": id,
                        "message": "Skill submitted for approval"
                    }))
                }
                Err(e) => Json(serde_json::json!({
                    "success": false,
                    "error": e.to_string()
                })),
            }
        }
        Err(e) => Json(serde_json::json!({
            "success": false,
            "error": e.to_string()
        })),
    }
}

async fn skill_approve_handler(
    State(state): State<Arc<Gateway>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Json<serde_json::Value> {
    match state.skill_manager.approve_skill(&id, "admin").await {
        Ok(()) => api_success(serde_json::json!({ 
            "message": format!("Skill {} approved", id) 
        })),
        Err(e) => api_error(&e.to_string()),
    }
}

async fn skill_reject_handler(
    State(state): State<Arc<Gateway>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Json<serde_json::Value> {
    match state.skill_manager.reject_skill(&id, "admin", Some("Rejected by admin")).await {
        Ok(()) => api_success(serde_json::json!({
            "message": format!("Skill {} rejected", id)
        })),
        Err(e) => api_error(&e.to_string()),
    }
}

/// G1: 列出待审批的工具调用 (操作员视图)。
async fn tool_approvals_list_handler(
    State(state): State<Arc<Gateway>>,
) -> Json<serde_json::Value> {
    api_success(serde_json::json!({ "pending": state.approval_registry.list() }))
}

#[derive(serde::Deserialize)]
struct ApprovalDecisionBody {
    approved: bool,
    #[serde(default)]
    always_allow: bool,
}

/// G1 + A6: 操作员裁决一个待审批的工具调用（支持 `always_allow: true` 写入会话授权缓存）。
async fn tool_approval_resolve_handler(
    State(state): State<Arc<Gateway>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(body): Json<ApprovalDecisionBody>,
) -> Json<serde_json::Value> {
    let decision = if !body.approved {
        rustclaw_tool::ApprovalDecision::Deny
    } else if body.always_allow {
        rustclaw_tool::ApprovalDecision::AllowForSession
    } else {
        rustclaw_tool::ApprovalDecision::AllowOnce
    };
    if state.approval_registry.resolve(&id, decision) {
        api_success(serde_json::json!({
            "id": id,
            "approved": body.approved,
            "decision": decision,
        }))
    } else {
        api_error(&format!("no pending approval with id {}", id))
    }
}

/// A6: 列出当前挂起的结构化人机追问 (`GET /api/interactions`)。
async fn interactions_list_handler(
    State(state): State<Arc<Gateway>>,
) -> Json<serde_json::Value> {
    api_success(serde_json::json!({
        "pending": state.agent.interaction_registry().list(),
    }))
}

/// A6: 提交结构化追问答案 (`POST /api/interactions/:id`)。
async fn interaction_resolve_handler(
    State(state): State<Arc<Gateway>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(payload): Json<serde_json::Value>,
) -> (StatusCode, Json<serde_json::Value>) {
    if state.agent.interaction_registry().resolve(&id, payload) {
        (
            StatusCode::OK,
            api_success(serde_json::json!({ "id": id, "resolved": true })),
        )
    } else {
        (
            StatusCode::NOT_FOUND,
            api_error(&format!("no pending interaction with id {}", id)),
        )
    }
}

async fn skill_approval_subscribe_handler(
    State(state): State<Arc<Gateway>>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.approval_broadcaster.subscribe();
    let stream = create_approval_stream(rx);
    Sse::new(stream)
}

async fn session_get_handler(
    State(state): State<Arc<Gateway>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Json<serde_json::Value> {
    match state.agent.get_session(&id) {
        Some(session) => Json(serde_json::json!({
            "success": true,
            "session": {
                "key": session.key,
                "lane": session.lane,
                "channel": session.metadata.channel,
                "message_count": session.messages.len(),
                "created_at": session.metadata.created_at,
                "updated_at": session.metadata.updated_at,
                "tool_calls_enabled": session.metadata.tool_calls_enabled,
            }
        })),
        None => Json(serde_json::json!({
            "success": false,
            "error": format!("Session not found: {}", id)
        }))
    }
}

/// X-3: 当前**实际可被调用**的工具表 (含已上线的 skill_* 技能)。
/// `GET /api/skill` 只说明技能被登记了;能不能调用要看这里 ——
/// Rust/JS 技能会出现在前者、不会出现在这里。
async fn tools_list_handler(State(state): State<Arc<Gateway>>) -> Json<serde_json::Value> {
    let registry = state.agent.tool_registry();
    let available: std::collections::HashSet<String> = registry
        .available_schemas()
        .into_iter()
        .map(|s| s.name)
        .collect();
    let policy = state.agent.tool_policy();

    let tools: Vec<serde_json::Value> = registry
        .list()
        .into_iter()
        .map(|s| {
            serde_json::json!({
                "name": s.name,
                "description": s.description,
                "is_skill": s.name.starts_with(rustclaw_tool::SKILL_TOOL_PREFIX),
                "available": available.contains(&s.name),
                "allowed": policy.is_allowed(&s.name),
                "requires_approval": policy.requires_approval(&s.name),
            })
        })
        .collect();

    api_success(serde_json::json!({ "count": tools.len(), "tools": tools }))
}

async fn agent_list_handler(
    State(state): State<Arc<Gateway>>,
) -> Json<serde_json::Value> {
    let sessions = state.agent.list_sessions();
    Json(serde_json::json!({
        "success": true,
        "agents": sessions.iter().map(|s| serde_json::json!({
            "session_key": s.key,
            "lane": s.lane,
            "channel": s.metadata.channel,
            "status": "active",
            "message_count": s.messages.len(),
            "created_at": s.metadata.created_at,
            "updated_at": s.metadata.updated_at,
        })).collect::<Vec<_>>()
    }))
}

async fn agent_get_handler(
    State(state): State<Arc<Gateway>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Json<serde_json::Value> {
    match state.agent.get_session(&id) {
        Some(session) => Json(serde_json::json!({
            "success": true,
            "agent": {
                "session_key": session.key,
                "lane": session.lane,
                "channel": session.metadata.channel,
                "status": "active",
                "message_count": session.messages.len(),
                "created_at": session.metadata.created_at,
                "updated_at": session.metadata.updated_at,
                "tool_calls_enabled": session.metadata.tool_calls_enabled,
                "messages": session.messages.iter().map(|m| serde_json::json!({
                    "role": match m.role {
                        rustclaw_protocol::Role::User => "user",
                        rustclaw_protocol::Role::Assistant => "assistant",
                        rustclaw_protocol::Role::System => "system",
                        rustclaw_protocol::Role::Tool => "tool",
                    },
"content": match &m.content {
                    rustclaw_protocol::Content::Text(s) => s.to_string(),
                    rustclaw_protocol::Content::Structured { text, .. } => text.as_deref().unwrap_or("").to_string(),
                    rustclaw_protocol::Content::Image { description, .. } => {
                        let desc = description.as_deref().filter(|d| !d.is_empty()).unwrap_or("图片消息");
                        format!("[Image: {}]", desc)
                    }
                    rustclaw_protocol::Content::ToolUse { text, tool_calls } => {
                        let names: Vec<&str> = tool_calls.iter().map(|c| c.name.as_str()).collect();
                        format!("{}[tool_call: {}]", text.as_deref().unwrap_or(""), names.join(", "))
                    }
                    rustclaw_protocol::Content::ToolResult { name, output, .. } => {
                        format!("[tool_result {}: {}]", name, output)
                    }
                }
                })).collect::<Vec<_>>()
            }
        })),
        None => Json(serde_json::json!({
            "success": false,
            "error": format!("Agent session not found: {}", id)
        }))
    }
}

async fn config_get_handler(
    State(state): State<Arc<Gateway>>,
) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "success": true,
        "config": {
            "gateway": {
                "host": state.full_config.gateway.host,
                "port": state.full_config.gateway.port,
                "device_id": state.full_config.gateway.device_id,
                "auth": {
                    "require_pairing": state.full_config.gateway.auth.require_pairing,
                    "allowed_devices": state.full_config.gateway.auth.allowed_devices,
                }
            },
            "agent": {
                "max_concurrent_sessions": state.full_config.agent.max_concurrent_sessions,
                "default_model": state.full_config.agent.default_model,
                "max_loop_iterations": state.full_config.agent.max_loop_iterations,
                "tool_timeout_ms": state.full_config.agent.tool_timeout_ms,
            },
            "tools": {
                "enabled_tools": state.full_config.tools.enabled_tools,
                "disabled_tools": state.full_config.tools.disabled_tools,
                "require_approval": state.full_config.tools.require_approval,
                "sandbox_enabled": state.full_config.tools.sandbox_enabled,
                "max_memory_mb": state.full_config.tools.max_memory_mb,
                "max_timeout_ms": state.full_config.tools.max_timeout_ms,
            },
            "providers": state.full_config.providers.iter().map(|p| serde_json::json!({
                "name": p.name,
                "provider_type": p.provider_type,
                "default_model": p.default_model,
                "base_url": p.base_url,
            })).collect::<Vec<_>>()
        }
    }))
}

async fn config_update_handler(
    State(_state): State<Arc<Gateway>>,
    Json(payload): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let mut updated_fields = vec![];
    
    if payload.get("agent").is_some() {
        updated_fields.push("agent");
    }
    if payload.get("tools").is_some() {
        updated_fields.push("tools");
    }
    if payload.get("providers").is_some() {
        updated_fields.push("providers");
    }
    
    if updated_fields.is_empty() {
        return api_error("No valid configuration fields provided for update");
    }
    
    api_success(serde_json::json!({
        "message": format!("Configuration update received for: {}", updated_fields.join(", ")),
        "note": "Configuration changes require gateway restart to take effect."
    }))
}

async fn config_save_handler(
    State(state): State<Arc<Gateway>>,
    Json(payload): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let mut config = state.full_config.clone();
    
    if let Some(agent) = payload.get("agent") {
        if let Some(model) = agent.get("default_model").and_then(|m| m.as_str()) {
            config.agent.default_model = model.to_string();
        }
        if let Some(iterations) = agent.get("max_loop_iterations").and_then(|i| i.as_u64()) {
            config.agent.max_loop_iterations = iterations as u32;
        }
        if let Some(timeout) = agent.get("tool_timeout_ms").and_then(|t| t.as_u64()) {
            config.agent.tool_timeout_ms = timeout;
        }
    }
    
    if let Some(tools) = payload.get("tools") {
        if let Some(enabled) = tools.get("enabled_tools").and_then(|e| e.as_array()) {
            config.tools.enabled_tools = enabled.iter()
                .filter_map(|t| t.as_str().map(|s| s.to_string()))
                .collect();
        }
        if let Some(disabled) = tools.get("disabled_tools").and_then(|d| d.as_array()) {
            config.tools.disabled_tools = disabled.iter()
                .filter_map(|t| t.as_str().map(|s| s.to_string()))
                .collect();
        }
    }
    
    match config.save(Some(state.config_path.clone())) {
        Ok(()) => Json(serde_json::json!({
            "success": true,
            "message": "Configuration saved successfully",
            "path": state.config_path.to_string_lossy()
        })),
        Err(e) => Json(serde_json::json!({
            "success": false,
            "error": format!("Failed to save config: {}", e)
        }))
    }
}

async fn config_model_handler(
    State(state): State<Arc<Gateway>>,
    Json(payload): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let model = payload.get("model")
        .and_then(|m| m.as_str())
        .unwrap_or("gpt-4o");
    
    let provider_type = payload.get("provider_type")
        .and_then(|p| p.as_str())
        .unwrap_or("openai");
    
    let mut config = state.full_config.clone();
    config.agent.default_model = model.to_string();
    
    for provider in &mut config.providers {
        if provider.provider_type == provider_type {
            provider.default_model = Some(model.to_string());
        }
    }
    
    match config.save(Some(state.config_path.clone())) {
        Ok(()) => api_success(serde_json::json!({
            "message": format!("Model switched to {} for {}", model, provider_type),
            "note": "Gateway restart required for changes to take effect"
        })),
        Err(e) => api_error(&format!("Failed to save config: {}", e))
    }
}

async fn channel_list_handler(
    State(state): State<Arc<Gateway>>,
) -> Json<serde_json::Value> {
    let channels: Vec<_> = state.channels.read().values().cloned().collect();
    api_success(serde_json::json!({
        "channels": channels.iter().map(|c| serde_json::json!({
            "name": c.name,
            "type": c.channel_type,
            "enabled": c.enabled,
            "config": c.config
        })).collect::<Vec<_>>()
    }))
}

async fn channel_get_handler(
    State(state): State<Arc<Gateway>>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Json<serde_json::Value> {
    match state.channels.read().get(&name) {
        Some(channel) => Json(serde_json::json!({
            "success": true,
            "channel": {
                "name": channel.name,
                "type": channel.channel_type,
                "enabled": channel.enabled,
                "config": channel.config
            }
        })),
        None => Json(serde_json::json!({
            "success": false,
            "error": format!("Channel not found: {}", name)
        }))
    }
}

async fn channel_update_handler(
    State(state): State<Arc<Gateway>>,
    axum::extract::Path(name): axum::extract::Path<String>,
    Json(payload): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let mut channels = state.channels.write();
    
    match channels.get_mut(&name) {
        Some(channel) => {
            if let Some(enabled) = payload.get("enabled").and_then(|e| e.as_bool()) {
                channel.enabled = enabled;
            }
            if let Some(config) = payload.get("config").and_then(|c| c.as_object()) {
                for (k, v) in config {
                    channel.config.insert(k.clone(), v.clone());
                }
            }
            Json(serde_json::json!({
                "success": true,
                "message": format!("Channel {} updated", name)
            }))
        }
        None => Json(serde_json::json!({
            "success": false,
            "error": format!("Channel not found: {}", name)
        }))
    }
}

async fn security_audit_handler(
    State(state): State<Arc<Gateway>>,
) -> Json<serde_json::Value> {
    let mut findings: Vec<serde_json::Value> = vec![];
    let mut score = 100;
    
    if !state.full_config.tools.sandbox_enabled {
        findings.push(serde_json::json!({
            "severity": "warning",
            "message": "Sandbox execution is disabled",
            "recommendation": "Enable sandbox for safer tool execution"
        }));
        score -= 20;
    }
    
    if state.full_config.gateway.auth.allowed_devices.is_empty() {
        findings.push(serde_json::json!({
            "severity": "info",
            "message": "No devices are paired yet",
            "recommendation": "Pair devices for secure access"
        }));
    }
    
    for tool in &state.full_config.tools.require_approval {
        findings.push(serde_json::json!({
            "severity": "info",
            "message": format!("Tool '{}' requires approval", tool),
            "recommendation": "Consider removing approval for trusted tools"
        }));
    }
    
    for tool in &state.full_config.tools.disabled_tools {
        findings.push(serde_json::json!({
            "severity": "info",
            "message": format!("Tool '{}' is disabled", tool)
        }));
    }
    
    if state.full_config.tools.max_timeout_ms > 60000 {
        findings.push(serde_json::json!({
            "severity": "warning",
            "message": "Tool timeout is high",
            "recommendation": "Consider reducing timeout for better security"
        }));
        score -= 10;
    }
    
    let has_api_key = state.full_config.providers.iter().any(|p| p.api_key.is_some());
    if !has_api_key {
        findings.push(serde_json::json!({
            "severity": "error",
            "message": "No API key configured",
            "recommendation": "Configure API key for LLM provider"
        }));
        score -= 30;
    }
    
    Json(serde_json::json!({
        "success": true,
        "audit": {
            "score": score,
            "status": if score >= 80 { "good" } else if score >= 50 { "moderate" } else { "poor" },
            "findings": findings,
            "checks": {
                "sandbox_enabled": state.full_config.tools.sandbox_enabled,
                "auth_required": state.full_config.gateway.auth.require_pairing,
                "api_key_configured": has_api_key,
                "approval_tools": state.full_config.tools.require_approval.len(),
                "disabled_tools": state.full_config.tools.disabled_tools.len()
            }
        }
    }))
}

async fn memory_status_handler(
    State(state): State<Arc<Gateway>>,
) -> Json<serde_json::Value> {
    let sessions = state.agent.list_sessions();
    let total_messages: usize = sessions.iter().map(|s| s.messages.len()).sum();
    let total_sessions = sessions.len();
    
    let lanes: std::collections::HashSet<String> = sessions.iter().map(|s| s.lane.clone()).collect();
    
    let sessions_per_lane: std::collections::HashMap<String, usize> = lanes
        .iter()
        .map(|lane| {
            let count = sessions.iter().filter(|s| s.lane == *lane).count();
            (lane.clone(), count)
        })
        .collect();
    
    Json(serde_json::json!({
        "success": true,
        "memory": {
            "total_sessions": total_sessions,
            "total_messages": total_messages,
            "active_lanes": lanes.len(),
            "sessions_per_lane": sessions_per_lane,
            "oldest_session": sessions.iter().map(|s| s.metadata.created_at).min(),
            "newest_session": sessions.iter().map(|s| s.metadata.created_at).max(),
        }
    }))
}

/// 飞书通道状态查询
async fn feishu_status_handler(
    State(state): State<Arc<Gateway>>,
) -> Json<serde_json::Value> {
    let feishu_config = state.full_config.channels.feishu.as_ref();
    let is_configured = feishu_config.is_some() && feishu_config.map(|c| !c.app_id.is_empty()).unwrap_or(false);
    let is_connected = state.feishu_ws.as_ref().map(|ws| ws.is_connected()).unwrap_or(false);

    Json(serde_json::json!({
        "success": true,
        "feishu": {
            "configured": is_configured,
            "connected": is_connected,
            "dm_enabled": feishu_config.map(|c| c.dm_enabled).unwrap_or(false),
            "group_enabled": feishu_config.map(|c| c.group_enabled).unwrap_or(false),
            "allowed_groups_count": feishu_config.map(|c| c.allowed_groups.len()).unwrap_or(0),
            "allowed_users_count": feishu_config.map(|c| c.allowed_users.len()).unwrap_or(0),
            "group_configs_count": feishu_config.and_then(|c| c.group_configs.as_ref()).map(|c| c.len()).unwrap_or(0),
        }
    }))
}

async fn memory_stats_handler(
    State(state): State<Arc<Gateway>>,
) -> Json<serde_json::Value> {
    let sessions = state.agent.list_sessions();
    
    let mut stats = std::collections::HashMap::new();
    stats.insert("total_sessions", sessions.len());
    stats.insert("total_messages", sessions.iter().map(|s| s.messages.len()).sum());
    
    let by_channel: std::collections::HashMap<String, usize> = sessions
        .iter()
        .fold(std::collections::HashMap::new(), |mut acc, s| {
            *acc.entry(s.metadata.channel.clone()).or_insert(0) += 1;
            acc
        });
    
    let by_lane: std::collections::HashMap<String, usize> = sessions
        .iter()
        .fold(std::collections::HashMap::new(), |mut acc, s| {
            *acc.entry(s.lane.clone()).or_insert(0) += 1;
            acc
        });
    
    Json(serde_json::json!({
        "success": true,
        "stats": {
            "total_sessions": stats.get("total_sessions"),
            "total_messages": stats.get("total_messages"),
            "by_channel": by_channel,
            "by_lane": by_lane,
            "config": {
                "max_concurrent_sessions": state.full_config.agent.max_concurrent_sessions,
                "max_loop_iterations": state.full_config.agent.max_loop_iterations,
                "tool_timeout_ms": state.full_config.agent.tool_timeout_ms,
            }
        }
    }))
}

async fn system_version_handler() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "success": true,
        "version": {
            "current": env!("CARGO_PKG_VERSION"),
            "name": env!("CARGO_PKG_NAME"),
            "authors": env!("CARGO_PKG_AUTHORS"),
            "license": env!("CARGO_PKG_LICENSE"),
        }
    }))
}

async fn system_update_check_handler() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "success": true,
        "update": {
            "current_version": env!("CARGO_PKG_VERSION"),
            "latest_version": "check github releases",
            "update_available": false,
            "update_command": "cargo install --git https://github.com/Sam20180103/myclaw.git",
            "repository": "https://github.com/Sam20180103/myclaw"
        }
    }))
}

async fn api_key_auth(
    State(gateway): State<Arc<Gateway>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<axum::response::Response, StatusCode> {
    // Skip auth for health endpoint
    if request.uri().path() == "/health" {
        return Ok(next.run(request).await);
    }

    // If API key is configured, validate it
    if let Some(ref expected_key) = gateway.full_config.gateway.auth.api_key {
        let auth_header = request.headers()
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok());

        match auth_header {
            Some(header) if header.starts_with("Bearer ") => {
                let token = &header[7..];
                if token != expected_key {
                    warn!("Invalid API key attempt");
                    return Err(StatusCode::UNAUTHORIZED);
                }
            }
            _ => {
                warn!("Missing or invalid Authorization header");
                return Err(StatusCode::UNAUTHORIZED);
            }
        }
    }

    Ok(next.run(request).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustclaw_protocol::{Message, Role, Content};

    #[test]
    fn test_extract_webhook_text_top_level_fields() {
        for key in ["text", "content", "message", "msg", "query", "prompt"] {
            let body = serde_json::json!({ key: "hello" });
            assert_eq!(extract_webhook_text(&body).as_deref(), Some("hello"), "key={}", key);
        }
    }

    #[test]
    fn test_extract_webhook_text_nested_and_raw() {
        let nested = serde_json::json!({ "data": { "content": "hi there" } });
        assert_eq!(extract_webhook_text(&nested).as_deref(), Some("hi there"));

        let raw = serde_json::Value::String("just a string".to_string());
        assert_eq!(extract_webhook_text(&raw).as_deref(), Some("just a string"));
    }

    #[test]
    fn test_extract_webhook_text_missing_or_blank() {
        assert!(extract_webhook_text(&serde_json::json!({ "foo": "bar" })).is_none());
        assert!(extract_webhook_text(&serde_json::json!({ "text": "   " })).is_none());
        assert!(extract_webhook_text(&serde_json::json!({})).is_none());
    }

    #[test]
    fn test_gateway_session_structure() {
        let session = GatewaySession {
            id: "session-1".to_string(),
            channel: "http".to_string(),
            authenticated: true,
            agent_session_key: Some("agent-key".to_string()),
        };
        assert_eq!(session.channel, "http");
        assert_eq!(session.id, "session-1");
        assert!(session.authenticated);
        assert!(session.agent_session_key.is_some());
    }

    #[test]
    fn test_gateway_config_from_full_config() {
        let config = Config::default();
        assert_eq!(config.gateway.host, "127.0.0.1");
        assert_eq!(config.gateway.port, 18789);
    }

    #[test]
    fn test_health_response_structure() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let response = rt.block_on(health_handler());
        let body = serde_json::to_string(&response.0).unwrap();
        assert!(body.contains("ok"));
        assert!(body.contains("rustclaw-gateway"));
    }

    #[test]
    fn test_system_version_response() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let response = rt.block_on(system_version_handler());
        let body = serde_json::to_string(&response.0).unwrap();
        assert!(body.contains("version"));
        assert!(body.contains("rustclaw"));
    }

    #[test]
    fn test_system_update_check_response() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let response = rt.block_on(system_update_check_handler());
        let body = serde_json::to_string(&response.0).unwrap();
        assert!(body.contains("update"));
        assert!(body.contains("current_version"));
    }

    #[test]
    fn test_envelope_creation() {
        let message = Message {
            role: Role::User,
            content: Content::text("hello"),
        };
        let envelope = Envelope::new("http", "session-123", message);
        assert_eq!(envelope.channel, "http");
        assert_eq!(envelope.session_key, "session-123");
        assert!(!envelope.id.is_empty());
    }

    #[test]
    fn test_create_provider_client_supports_gemini_and_nvidia_together() {
        let providers = vec![
            ProviderConfig {
                name: "gemini".to_string(),
                provider_type: "google".to_string(),
                api_key: Some("AIza-fake-key".to_string()),
                base_url: None,
                default_model: Some("gemini-4-hydrogen".to_string()),
                timeout_ms: Some(30_000),
            },
            ProviderConfig {
                name: "nvidia".to_string(),
                provider_type: "nvidia".to_string(),
                api_key: Some("nvapi-fake-key".to_string()),
                base_url: None,
                default_model: Some("nvidia/nemotron-3.5-lightning-30b-a3b".to_string()),
                timeout_ms: Some(45_000),
            },
        ];
        let client = Gateway::create_provider_client(&providers);
        assert!(client.is_configured(), "gemini + nvidia providers must both register");
    }
}
