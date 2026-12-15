//! A1: 通用 MCP 宿主 (`stdio` + `Streamable HTTP`) 与 Eager / Lazy 分级 Schema 按需加载。
//!
//! 核心机制:
//! 1. 声明式配置 `mcp_config.json`（兼容 Antigravity / Claude 标准 `mcpServers` 结构），支持:
//!    - `stdio` 子进程传输 (`command` / `args` / `env`，支持 `env:VARNAME` 密钥解析与崩溃自动拉起)
//!    - `Streamable HTTP` 远程传输 (`url` / `serverUrl` / `httpUrl` + `headers`，兼容 JSON 与 SSE 流响应)
//! 2. Eager vs Lazy 二级披露:
//!    - `Eager` 工具: 注册进 `ToolRegistry` (`mcp__<server>__<tool>`)
//!    - `Lazy` 工具 (默认): 完整 JSON Schema 落盘至 `<data_dir>/mcp/<server>/<tool>.json`，
//!      系统提示词仅注入极简 `<mcp_servers>` 工具名目录（20+ 工具 < 300 prompt tokens），
//!      由模型按需调用 `mcp_tool_inspect` 查看参数 Schema 并通过 `call_mcp_tool` 执行。
//! 3. MCP Resources 支持: `list_mcp_resources` / `read_mcp_resource`。

use crate::{register_extra_allowed_dir, Tool, ToolError, ToolRegistry, ToolSchema};
use async_trait::async_trait;
use parking_lot::RwLock;
use rustclaw_config::{resolve_env_value, Config};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{info, warn};

/// 声明式 `mcp_config.json` 顶层结构
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpConfigFile {
    #[serde(default, rename = "mcpServers", alias = "mcp_servers")]
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum McpLoadingMode {
    #[default]
    Lazy,
    Eager,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    /// Stdio 模式可执行命令 (如 "npx", "uvx", "python3")
    #[serde(default)]
    pub command: Option<String>,
    /// Stdio 模式命令行参数
    #[serde(default)]
    pub args: Vec<String>,
    /// Stdio 模式注入环境变量 (值支持 "env:VARNAME")
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Stdio 模式工作目录 (可选)
    #[serde(default)]
    pub cwd: Option<String>,
    /// Streamable HTTP 模式端点 (兼容 url / serverUrl / httpUrl / endpoint)
    #[serde(default, alias = "serverUrl", alias = "httpUrl", alias = "endpoint")]
    pub url: Option<String>,
    /// Streamable HTTP 模式附加请求头 (值支持 "env:VARNAME")
    #[serde(default)]
    pub headers: HashMap<String, String>,
    /// Schema 暴露模式: "lazy" (默认) | "eager"
    #[serde(default)]
    pub loading: McpLoadingMode,
    /// 在 `loading = "lazy"` 下单独提升为 Eager 直注的高频工具名白名单
    #[serde(default)]
    pub eager_tools: Vec<String>,
    /// 是否禁用该 Server
    #[serde(default)]
    pub disabled: bool,
    /// 单次 RPC 超时毫秒数 (默认 30000)
    #[serde(default = "default_mcp_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_mcp_timeout_ms() -> u64 {
    30_000
}

impl McpServerConfig {
    pub fn is_eager_tool(&self, tool_name: &str) -> bool {
        self.loading == McpLoadingMode::Eager || self.eager_tools.iter().any(|t| t == tool_name)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpRemoteToolSpec {
    pub server: String,
    pub name: String,
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
    pub eager: bool,
    pub cache_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpResourceSpec {
    pub server: String,
    pub uri: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, rename = "mimeType")]
    pub mime_type: Option<String>,
}

struct StdioProcess {
    child: Child,
    stdin: ChildStdin,
    stdout_lines: tokio::io::Lines<BufReader<ChildStdout>>,
}

enum McpTransport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: HashMap<String, String>,
        cwd: Option<PathBuf>,
        timeout: Duration,
        proc: Box<AsyncMutex<Option<StdioProcess>>>,
        next_id: AtomicU64,
    },
    StreamableHttp {
        url: String,
        headers: HashMap<String, String>,
        client: reqwest::Client,
        next_id: AtomicU64,
    },
}

impl McpTransport {
    fn from_config(cfg: &McpServerConfig) -> Result<Self, ToolError> {
        let timeout = Duration::from_millis(cfg.timeout_ms.max(500));
        if let Some(ref url) = cfg.url {
            let trimmed = url.trim();
            if trimmed.is_empty() {
                return Err(ToolError::InvalidParams("Empty MCP server url".into()));
            }
            let mut builder = reqwest::Client::builder().timeout(timeout);
            if trimmed.contains("127.0.0.1")
                || trimmed.contains("localhost")
                || trimmed.contains("[::1]")
            {
                builder = builder.no_proxy();
            }
            let client = builder
                .build()
                .map_err(|e| ToolError::ExecutionFailed(format!("HTTP client init failed: {e}")))?;
            let mut resolved_headers = HashMap::new();
            for (k, v) in &cfg.headers {
                if let Some(val) = resolve_env_value(v) {
                    resolved_headers.insert(k.clone(), val);
                }
            }
            return Ok(Self::StreamableHttp {
                url: trimmed.to_string(),
                headers: resolved_headers,
                client,
                next_id: AtomicU64::new(1),
            });
        }

        if let Some(ref cmd) = cfg.command {
            let trimmed = cmd.trim();
            if trimmed.is_empty() {
                return Err(ToolError::InvalidParams("Empty MCP stdio command".into()));
            }
            let mut resolved_env = HashMap::new();
            for (k, v) in &cfg.env {
                if let Some(val) = resolve_env_value(v) {
                    resolved_env.insert(k.clone(), val);
                }
            }
            return Ok(Self::Stdio {
                command: trimmed.to_string(),
                args: cfg.args.clone(),
                env: resolved_env,
                cwd: cfg.cwd.as_ref().map(PathBuf::from),
                timeout,
                proc: Box::new(AsyncMutex::new(None)),
                next_id: AtomicU64::new(1),
            });
        }

        Err(ToolError::InvalidParams(
            "MCP server config must specify either 'command' (stdio) or 'url' (Streamable HTTP)"
                .into(),
        ))
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, ToolError> {
        match self {
            Self::Stdio {
                command,
                args,
                env,
                cwd,
                timeout,
                proc,
                next_id,
            } => {
                let mut guard = proc.lock().await;
                // 若子进程尚未启动或已退出，则拉起并执行 initialize 握手
                let needs_spawn = match guard.as_mut() {
                    None => true,
                    Some(p) => matches!(p.child.try_wait(), Ok(Some(_)) | Err(_)),
                };
                if needs_spawn {
                    *guard = None;
                    let spawned =
                        Self::spawn_and_handshake(command, args, env, cwd.as_deref(), *timeout)
                            .await?;
                    *guard = Some(spawned);
                }

                let id = next_id.fetch_add(1, Ordering::Relaxed) + 10;
                let p = guard.as_mut().ok_or_else(|| {
                    ToolError::ExecutionFailed("MCP stdio process unavailable".into())
                })?;

                match Self::stdio_rpc(p, id, method, params.clone(), *timeout).await {
                    Ok(res) => Ok(res),
                    Err(first_err) => {
                        // 子进程意外断开时自动重拉起重试一次
                        let dead = matches!(p.child.try_wait(), Ok(Some(_)) | Err(_));
                        if !dead {
                            return Err(first_err);
                        }
                        warn!(
                            "MCP stdio server '{}' exited unexpectedly; respawning once",
                            command
                        );
                        *guard = None;
                        let mut respawned =
                            Self::spawn_and_handshake(command, args, env, cwd.as_deref(), *timeout)
                                .await?;
                        let retry_id = next_id.fetch_add(1, Ordering::Relaxed) + 10;
                        let res =
                            Self::stdio_rpc(&mut respawned, retry_id, method, params, *timeout)
                                .await?;
                        *guard = Some(respawned);
                        Ok(res)
                    }
                }
            }
            Self::StreamableHttp {
                url,
                headers,
                client,
                next_id,
            } => {
                let id = next_id.fetch_add(1, Ordering::Relaxed);
                let payload = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": method,
                    "params": params,
                });
                let mut req = client
                    .post(url)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json, text/event-stream");
                for (k, v) in headers {
                    req = req.header(k, v);
                }
                let resp = req.json(&payload).send().await.map_err(|e| {
                    ToolError::ExecutionFailed(format!("MCP HTTP request to '{url}' failed: {e}"))
                })?;
                if !resp.status().is_success() {
                    return Err(ToolError::ExecutionFailed(format!(
                        "MCP HTTP server '{url}' returned status {}",
                        resp.status()
                    )));
                }
                let content_type = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let text = resp.text().await.map_err(|e| {
                    ToolError::ExecutionFailed(format!("MCP HTTP body read failed: {e}"))
                })?;
                let rpc_val = if content_type.contains("text/event-stream")
                    || text.trim_start().starts_with("event:")
                    || text.trim_start().starts_with("data:")
                {
                    parse_sse_jsonrpc_response(&text, id)?
                } else {
                    serde_json::from_str::<Value>(&text).map_err(|e| {
                        ToolError::ExecutionFailed(format!("Invalid MCP JSON-RPC response: {e}"))
                    })?
                };
                extract_jsonrpc_result(rpc_val)
            }
        }
    }

    async fn spawn_and_handshake(
        command: &str,
        args: &[String],
        env: &HashMap<String, String>,
        cwd: Option<&Path>,
        timeout: Duration,
    ) -> Result<StdioProcess, ToolError> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (k, v) in env {
            cmd.env(k, v);
        }
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        let mut child = cmd.spawn().map_err(|e| {
            ToolError::ExecutionFailed(format!("Failed to spawn MCP command '{command}': {e}"))
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| ToolError::ExecutionFailed("Failed to open MCP child stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ToolError::ExecutionFailed("Failed to open MCP child stdout".into()))?;
        let mut proc = StdioProcess {
            child,
            stdin,
            stdout_lines: BufReader::new(stdout).lines(),
        };

        // 标准 MCP initialize 握手
        let init_params = json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {
                "name": "rustclaw",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        let _ = Self::stdio_rpc(&mut proc, 1, "initialize", init_params, timeout).await?;

        // 发送 notifications/initialized 通知
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        let mut line = serde_json::to_string(&notif)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        line.push('\n');
        proc.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("MCP stdin write failed: {e}")))?;
        proc.stdin
            .flush()
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("MCP stdin flush failed: {e}")))?;

        Ok(proc)
    }

    async fn stdio_rpc(
        proc: &mut StdioProcess,
        id: u64,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, ToolError> {
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut raw =
            serde_json::to_string(&req).map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        raw.push('\n');

        tokio::time::timeout(timeout, async {
            proc.stdin
                .write_all(raw.as_bytes())
                .await
                .map_err(|e| ToolError::ExecutionFailed(format!("MCP stdin write failed: {e}")))?;
            proc.stdin
                .flush()
                .await
                .map_err(|e| ToolError::ExecutionFailed(format!("MCP stdin flush failed: {e}")))?;

            loop {
                let next_line = proc.stdout_lines.next_line().await.map_err(|e| {
                    ToolError::ExecutionFailed(format!("MCP stdout read failed: {e}"))
                })?;
                let Some(line) = next_line else {
                    return Err(ToolError::ExecutionFailed(
                        "MCP stdio server closed stdout (EOF)".into(),
                    ));
                };
                let trimmed = line.trim();
                if trimmed.is_empty() || !trimmed.starts_with('{') {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                // 跳过服务端主动推送的 notification，仅匹配当前请求 id
                let Some(resp_id) = val.get("id") else {
                    continue;
                };
                if resp_id.as_u64() == Some(id)
                    || resp_id.as_str() == Some(&id.to_string())
                {
                    return extract_jsonrpc_result(val);
                }
            }
        })
        .await
        .map_err(|_| ToolError::Timeout)?
    }
}

fn parse_sse_jsonrpc_response(body: &str, expected_id: u64) -> Result<Value, ToolError> {
    let mut last_json: Option<Value> = None;
    for line in body.lines() {
        let trimmed = line.trim();
        let Some(data) = trimmed.strip_prefix("data:") else {
            continue;
        };
        let payload = data.trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(payload) {
            if val.get("id").and_then(|v| v.as_u64()) == Some(expected_id) {
                return Ok(val);
            }
            last_json = Some(val);
        }
    }
    last_json.ok_or_else(|| {
        ToolError::ExecutionFailed("No JSON-RPC frame found in MCP SSE stream".into())
    })
}

fn extract_jsonrpc_result(val: Value) -> Result<Value, ToolError> {
    if let Some(err) = val.get("error") {
        if !err.is_null() {
            let msg = err
                .get("message")
                .and_then(|m| m.as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| err.to_string());
            return Err(ToolError::ExecutionFailed(format!("MCP RPC error: {msg}")));
        }
    }
    Ok(val.get("result").cloned().unwrap_or(Value::Null))
}

struct ManagedMcpServer {
    name: String,
    config: McpServerConfig,
    transport: McpTransport,
    tools: RwLock<BTreeMap<String, McpRemoteToolSpec>>,
}

/// 通用 MCP 宿主：管理多个 `stdio` / `Streamable HTTP` MCP Server 及其 Eager/Lazy Schema 缓存。
pub struct McpHost {
    servers: RwLock<BTreeMap<String, Arc<ManagedMcpServer>>>,
    schema_cache_dir: PathBuf,
}

impl Default for McpHost {
    fn default() -> Self {
        Self::new(Config::mcp_schema_cache_dir())
    }
}

impl McpHost {
    pub fn new(schema_cache_dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&schema_cache_dir);
        register_extra_allowed_dir(&schema_cache_dir);
        Self {
            servers: RwLock::new(BTreeMap::new()),
            schema_cache_dir,
        }
    }

    pub fn schema_cache_dir(&self) -> &Path {
        &self.schema_cache_dir
    }

    pub fn has_servers(&self) -> bool {
        !self.servers.read().is_empty()
    }

    pub fn server_names(&self) -> Vec<String> {
        self.servers.read().keys().cloned().collect()
    }

    /// 构造默认多层级合并配置路径列表（低优先级在前，高优先级同名覆盖在后）：
    /// 1. 附加插件 `mcp_config.json`
    /// 2. Profile 级 `Config::mcp_config_path()`
    /// 3. 从 `workspace_dir` 向上遍历至 Git 仓库根发现的 `.agents/mcp_config.json` 与 `.rustclaw/mcp_config.json`
    pub fn discover_config_paths(
        workspace_dir: Option<&Path>,
        extra_plugin_configs: &[PathBuf],
    ) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        for p in extra_plugin_configs {
            if p.is_file() {
                paths.push(p.clone());
            }
        }
        let profile_cfg = Config::mcp_config_path();
        if profile_cfg.is_file() {
            paths.push(profile_cfg);
        }
        if let Some(ws) = workspace_dir {
            let mut chain = Vec::new();
            let mut cur = ws.canonicalize().ok().or_else(|| Some(ws.to_path_buf()));
            while let Some(dir) = cur {
                let agents_cfg = dir.join(".agents").join("mcp_config.json");
                if agents_cfg.is_file() {
                    chain.push(agents_cfg);
                }
                let rc_cfg = dir.join(".rustclaw").join("mcp_config.json");
                if rc_cfg.is_file() {
                    chain.push(rc_cfg);
                }
                if dir.join(".git").exists() {
                    break;
                }
                cur = dir.parent().map(Path::to_path_buf);
            }
            // 父目录在前，最贴近当前工作区的子目录最后覆盖
            chain.reverse();
            paths.extend(chain);
        }
        paths
    }

    /// 从一组 `mcp_config.json` 文件按序合并加载 MCP Servers。
    pub fn load_config_files(&self, paths: &[PathBuf]) -> Result<usize, ToolError> {
        let mut merged = BTreeMap::new();
        for path in paths {
            if !path.is_file() {
                continue;
            }
            let content = std::fs::read_to_string(path).map_err(|e| {
                ToolError::ExecutionFailed(format!(
                    "Failed to read MCP config '{}': {e}",
                    path.display()
                ))
            })?;
            let parsed: McpConfigFile = serde_json::from_str(&content).map_err(|e| {
                ToolError::InvalidParams(format!(
                    "Invalid JSON in MCP config '{}': {e}",
                    path.display()
                ))
            })?;
            for (name, cfg) in parsed.mcp_servers {
                merged.insert(name, cfg);
            }
        }
        self.apply_config_map(merged)
    }

    /// 直接应用内存配置映射（便于测试与动态热更新）。
    pub fn apply_config_map(
        &self,
        servers: BTreeMap<String, McpServerConfig>,
    ) -> Result<usize, ToolError> {
        let mut map = BTreeMap::new();
        for (name, cfg) in servers {
            if cfg.disabled {
                continue;
            }
            let safe_name = sanitize_identifier(&name);
            if safe_name.is_empty() {
                continue;
            }
            let transport = McpTransport::from_config(&cfg)?;
            map.insert(
                safe_name.clone(),
                Arc::new(ManagedMcpServer {
                    name: safe_name,
                    config: cfg,
                    transport,
                    tools: RwLock::new(BTreeMap::new()),
                }),
            );
        }
        let count = map.len();
        *self.servers.write() = map;
        Ok(count)
    }

    /// 握手探测所有已配置 Server 的 `tools/list`，
    /// 将 Eager 工具直接注册进 `ToolRegistry` (`mcp__<server>__<tool>`)，
    /// 将 Lazy 工具完整 Schema 落盘缓存至 `<data_dir>/mcp/<server>/<tool>.json`。
    pub async fn sync_tools(&self, registry: Option<&ToolRegistry>) -> usize {
        let servers: Vec<Arc<ManagedMcpServer>> = self.servers.read().values().cloned().collect();
        let mut total_tools = 0usize;
        for srv in servers {
            match self.refresh_server_tools(&srv, registry).await {
                Ok(n) => total_tools += n,
                Err(e) => {
                    warn!(
                        "MCP server '{}' initial tools/list failed (will retry lazily on demand): {}",
                        srv.name, e
                    );
                }
            }
        }
        total_tools
    }

    async fn refresh_server_tools(
        &self,
        srv: &Arc<ManagedMcpServer>,
        registry: Option<&ToolRegistry>,
    ) -> Result<usize, ToolError> {
        let res = srv.transport.request("tools/list", json!({})).await?;
        let raw_tools = res
            .get("tools")
            .and_then(|v| v.as_array())
            .or_else(|| res.as_array())
            .cloned()
            .unwrap_or_default();

        let server_cache_dir = self.schema_cache_dir.join(&srv.name);
        let _ = std::fs::create_dir_all(&server_cache_dir);

        let mut specs = BTreeMap::new();
        for item in raw_tools {
            let Some(raw_name) = item.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let tool_name = raw_name.trim().to_string();
            if tool_name.is_empty() {
                continue;
            }
            let description = item
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let input_schema = item
                .get("inputSchema")
                .or_else(|| item.get("input_schema"))
                .or_else(|| item.get("parameters"))
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
            let eager = srv.config.is_eager_tool(&tool_name);

            let safe_file = format!("{}.json", sanitize_identifier(&tool_name));
            let cache_path = server_cache_dir.join(safe_file);
            let cache_doc = json!({
                "server": srv.name,
                "name": tool_name,
                "qualified_name": qualified_mcp_tool_name(&srv.name, &tool_name),
                "description": description,
                "inputSchema": input_schema,
                "loading": if eager { "eager" } else { "lazy" },
            });
            if let Ok(pretty) = serde_json::to_string_pretty(&cache_doc) {
                let _ = std::fs::write(&cache_path, pretty);
            }

            let spec = McpRemoteToolSpec {
                server: srv.name.clone(),
                name: tool_name.clone(),
                description,
                input_schema,
                eager,
                cache_path: Some(cache_path),
            };

            if eager {
                if let Some(reg) = registry {
                    reg.register(Arc::new(McpEagerTool {
                        qualified_name: qualified_mcp_tool_name(&srv.name, &tool_name),
                        spec: spec.clone(),
                        host: srv.clone(),
                    }));
                }
            }
            specs.insert(tool_name, spec);
        }

        let count = specs.len();
        info!(
            "MCP server '{}' synced {} tool(s) (mode={:?})",
            srv.name, count, srv.config.loading
        );
        *srv.tools.write() = specs;
        Ok(count)
    }

    /// 渲染系统提示词中的极简 Lazy MCP 目录块 (`<mcp_servers>...</mcp_servers>`)。
    /// 仅列出 `eager == false` 的工具名（每服务仅两行），20+ 工具仅消耗约 60–150 prompt tokens！
    pub fn format_lazy_catalog_prompt(&self) -> Option<String> {
        let servers = self.servers.read();
        if servers.is_empty() {
            return None;
        }
        let mut block = String::from("<mcp_servers>\n");
        let mut has_any_lazy = false;
        for (srv_name, srv) in servers.iter() {
            let tools = srv.tools.read();
            let lazy_names: Vec<&str> = tools
                .values()
                .filter(|t| !t.eager)
                .map(|t| t.name.as_str())
                .collect();
            if !lazy_names.is_empty() {
                has_any_lazy = true;
                block.push_str(&format!("# {} (lazy)\n", srv_name));
                block.push_str(&lazy_names.join(", "));
                block.push('\n');
            } else if tools.is_empty() && srv.config.loading == McpLoadingMode::Lazy {
                // 尚未握手的 Lazy Server 也给出存在提示，供模型按需 inspect 触发首次连接
                has_any_lazy = true;
                block.push_str(&format!("# {} (lazy, on-demand)\n", srv_name));
            }
        }
        if !has_any_lazy {
            return None;
        }
        block.push_str("</mcp_servers>");
        Some(block)
    }

    /// 按需检视单个 MCP 工具的完整 JSON Schema（若该 Server 尚未同步则即时握手拉取）。
    pub async fn inspect_tool(
        &self,
        server: &str,
        tool: &str,
    ) -> Result<McpRemoteToolSpec, ToolError> {
        let srv = self.get_server(server)?;
        if srv.tools.read().is_empty() {
            let _ = self.refresh_server_tools(&srv, None).await?;
        }
        let found = srv.tools.read().get(tool).cloned();
        match found {
            Some(spec) => Ok(spec),
            None => Err(ToolError::NotFound(format!(
                "MCP tool '{tool}' not found on server '{server}'"
            ))),
        }
    }

    /// 调用指定 MCP Server 上的工具（含参数 Schema 预校验）。
    pub async fn call_tool(
        &self,
        server: &str,
        tool: &str,
        arguments: Value,
    ) -> Result<Value, ToolError> {
        let srv = self.get_server(server)?;
        if srv.tools.read().is_empty() {
            let _ = self.refresh_server_tools(&srv, None).await;
        }
        let maybe_schema = srv
            .tools
            .read()
            .get(tool)
            .map(|spec| spec.input_schema.clone());
        if let Some(ref schema) = maybe_schema {
            validate_mcp_args(schema, &arguments)?;
        }
        call_server_tool(&srv, tool, arguments).await
    }

    /// 列出指定（或全部）MCP Server 的数据资源 (`resources/list`)。
    pub async fn list_resources(
        &self,
        server: Option<&str>,
    ) -> Result<Vec<McpResourceSpec>, ToolError> {
        let targets: Vec<Arc<ManagedMcpServer>> = match server {
            Some(name) => vec![self.get_server(name)?],
            None => self.servers.read().values().cloned().collect(),
        };
        let mut out = Vec::new();
        for srv in targets {
            let res = match srv.transport.request("resources/list", json!({})).await {
                Ok(v) => v,
                Err(e) => {
                    if server.is_some() {
                        return Err(e);
                    }
                    warn!("MCP server '{}' resources/list skipped: {}", srv.name, e);
                    continue;
                }
            };
            if let Some(arr) = res.get("resources").and_then(|v| v.as_array()) {
                for item in arr {
                    let Some(uri) = item.get("uri").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    let name = item
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or(uri)
                        .to_string();
                    out.push(McpResourceSpec {
                        server: srv.name.clone(),
                        uri: uri.to_string(),
                        name,
                        description: item
                            .get("description")
                            .and_then(|v| v.as_str())
                            .map(str::to_owned),
                        mime_type: item
                            .get("mimeType")
                            .or_else(|| item.get("mime_type"))
                            .and_then(|v| v.as_str())
                            .map(str::to_owned),
                    });
                }
            }
        }
        Ok(out)
    }

    /// 读取指定 MCP Server 的指定 URI 资源 (`resources/read`)。
    pub async fn read_resource(&self, server: &str, uri: &str) -> Result<Value, ToolError> {
        let srv = self.get_server(server)?;
        srv.transport
            .request("resources/read", json!({ "uri": uri }))
            .await
    }

    fn get_server(&self, server: &str) -> Result<Arc<ManagedMcpServer>, ToolError> {
        let safe = sanitize_identifier(server);
        let servers = self.servers.read();
        servers
            .get(&safe)
            .or_else(|| servers.get(server))
            .cloned()
            .ok_or_else(|| ToolError::NotFound(format!("MCP server '{server}' is not configured")))
    }

    /// 将 4 个通用 MCP 元工具 (`mcp_tool_inspect`, `call_mcp_tool`, `list_mcp_resources`, `read_mcp_resource`) 注册到 `ToolRegistry`。
    /// 当没有任何已配置 MCP Server 时，`is_available()` 自动返回 `false`（零 Schema Token 开销）。
    pub fn register_meta_tools(self: &Arc<Self>, registry: &ToolRegistry) {
        registry.register(Arc::new(McpToolInspectTool { host: self.clone() }));
        registry.register(Arc::new(CallMcpTool { host: self.clone() }));
        registry.register(Arc::new(ListMcpResourcesTool { host: self.clone() }));
        registry.register(Arc::new(ReadMcpResourceTool { host: self.clone() }));
    }
}

pub fn qualified_mcp_tool_name(server: &str, tool: &str) -> String {
    format!(
        "mcp__{}__{}",
        sanitize_identifier(server),
        sanitize_identifier(tool)
    )
}

fn sanitize_identifier(raw: &str) -> String {
    raw.trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

async fn call_server_tool(
    srv: &ManagedMcpServer,
    tool_name: &str,
    arguments: Value,
) -> Result<Value, ToolError> {
    let args = if arguments.is_null() {
        json!({})
    } else {
        arguments
    };
    let result = srv
        .transport
        .request(
            "tools/call",
            json!({
                "name": tool_name,
                "arguments": args,
            }),
        )
        .await?;

    let is_error = result
        .get("isError")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if is_error {
        return Err(ToolError::ExecutionFailed(format!(
            "MCP tool '{}/{}' returned error: {}",
            srv.name, tool_name, result
        )));
    }

    // 若返回标准 MCP content: [{type: "text", text: "..."}]，同时附带合并后的纯文本便于模型阅读
    if let Some(arr) = result.get("content").and_then(|v| v.as_array()) {
        let texts: Vec<&str> = arr
            .iter()
            .filter_map(|c| {
                if c.get("type").and_then(|t| t.as_str()) == Some("text") {
                    c.get("text").and_then(|t| t.as_str())
                } else {
                    None
                }
            })
            .collect();
        if !texts.is_empty() {
            return Ok(json!({
                "server": srv.name,
                "tool": tool_name,
                "text": texts.join("\n"),
                "raw": result,
            }));
        }
    }

    Ok(result)
}

fn validate_mcp_args(schema: &Value, args: &Value) -> Result<(), ToolError> {
    let Some(props) = schema.get("properties").and_then(|p| p.as_object()) else {
        return Ok(());
    };
    let Some(obj) = args.as_object() else {
        return Err(ToolError::InvalidParams(
            "MCP tool 'arguments' must be a JSON object".into(),
        ));
    };
    if let Some(req) = schema.get("required").and_then(|r| r.as_array()) {
        let missing: Vec<&str> = req
            .iter()
            .filter_map(|v| v.as_str())
            .filter(|k| !obj.contains_key(*k) || obj[*k].is_null())
            .collect();
        if !missing.is_empty() {
            return Err(ToolError::InvalidParams(format!(
                "Missing required MCP argument(s): {}",
                missing.join(", ")
            )));
        }
    }
    for (k, v) in obj {
        if v.is_null() {
            continue;
        }
        let Some(expected) = props
            .get(k)
            .and_then(|p| p.get("type"))
            .and_then(|t| t.as_str())
        else {
            continue;
        };
        let ok = match expected {
            "string" => v.is_string(),
            "number" => v.is_number(),
            "integer" => v.is_i64() || v.is_u64(),
            "boolean" => v.is_boolean(),
            "array" => v.is_array(),
            "object" => v.is_object(),
            _ => true,
        };
        if !ok {
            return Err(ToolError::InvalidParams(format!(
                "MCP argument '{k}' must be of type {expected}"
            )));
        }
    }
    Ok(())
}

/// Eager 模式下直接暴露为原生 `Tool` 的 MCP 工具包装器 (`mcp__<server>__<tool>`)
struct McpEagerTool {
    qualified_name: String,
    spec: McpRemoteToolSpec,
    host: Arc<ManagedMcpServer>,
}

#[async_trait]
impl Tool for McpEagerTool {
    fn name(&self) -> &str {
        &self.qualified_name
    }

    fn description(&self) -> &str {
        &self.spec.description
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: self.qualified_name.clone(),
            description: format!("[MCP:{}] {}", self.spec.server, self.spec.description),
            parameters: self.spec.input_schema.clone(),
        }
    }

    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        call_server_tool(&self.host, &self.spec.name, params).await
    }
}

pub const MCP_TOOL_INSPECT_NAME: &str = "mcp_tool_inspect";
pub const CALL_MCP_TOOL_NAME: &str = "call_mcp_tool";
pub const LIST_MCP_RESOURCES_NAME: &str = "list_mcp_resources";
pub const READ_MCP_RESOURCE_NAME: &str = "read_mcp_resource";

struct McpToolInspectTool {
    host: Arc<McpHost>,
}

#[async_trait]
impl Tool for McpToolInspectTool {
    fn name(&self) -> &str {
        MCP_TOOL_INSPECT_NAME
    }

    fn description(&self) -> &str {
        "Inspect the full JSON Schema and description of a lazy-loaded MCP tool before calling it."
    }

    fn is_available(&self) -> bool {
        self.host.has_servers()
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: MCP_TOOL_INSPECT_NAME.to_string(),
            description: self.description().to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "server": { "type": "string", "description": "MCP server name from <mcp_servers>" },
                    "tool": { "type": "string", "description": "Tool name on that MCP server" }
                },
                "required": ["server", "tool"]
            }),
        }
    }

    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        let server = params
            .get("server")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'server'".into()))?;
        let tool = params
            .get("tool")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'tool'".into()))?;
        let spec = self.host.inspect_tool(server, tool).await?;
        Ok(json!({
            "server": spec.server,
            "tool": spec.name,
            "qualified_name": qualified_mcp_tool_name(&spec.server, &spec.name),
            "description": spec.description,
            "inputSchema": spec.input_schema,
            "cache_path": spec.cache_path.map(|p| p.to_string_lossy().to_string()),
        }))
    }
}

struct CallMcpTool {
    host: Arc<McpHost>,
}

#[async_trait]
impl Tool for CallMcpTool {
    fn name(&self) -> &str {
        CALL_MCP_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Invoke a tool on a configured MCP server (inspect its schema first with mcp_tool_inspect if needed)."
    }

    fn is_available(&self) -> bool {
        self.host.has_servers()
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: CALL_MCP_TOOL_NAME.to_string(),
            description: self.description().to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "server": { "type": "string", "description": "MCP server name" },
                    "tool": { "type": "string", "description": "MCP tool name" },
                    "arguments": { "type": "object", "description": "Arguments matching the MCP tool's inputSchema" }
                },
                "required": ["server", "tool"]
            }),
        }
    }

    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        let server = params
            .get("server")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'server'".into()))?;
        let tool = params
            .get("tool")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'tool'".into()))?;
        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        self.host.call_tool(server, tool, arguments).await
    }
}

struct ListMcpResourcesTool {
    host: Arc<McpHost>,
}

#[async_trait]
impl Tool for ListMcpResourcesTool {
    fn name(&self) -> &str {
        LIST_MCP_RESOURCES_NAME
    }

    fn description(&self) -> &str {
        "List data resources exposed by one or all configured MCP servers."
    }

    fn is_available(&self) -> bool {
        self.host.has_servers()
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: LIST_MCP_RESOURCES_NAME.to_string(),
            description: self.description().to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "server": { "type": "string", "description": "Optional MCP server name filter" }
                }
            }),
        }
    }

    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        let server = params
            .get("server")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let resources = self.host.list_resources(server).await?;
        Ok(json!({
            "count": resources.len(),
            "resources": resources,
        }))
    }
}

struct ReadMcpResourceTool {
    host: Arc<McpHost>,
}

#[async_trait]
impl Tool for ReadMcpResourceTool {
    fn name(&self) -> &str {
        READ_MCP_RESOURCE_NAME
    }

    fn description(&self) -> &str {
        "Read a specific resource URI from a configured MCP server."
    }

    fn is_available(&self) -> bool {
        self.host.has_servers()
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: READ_MCP_RESOURCE_NAME.to_string(),
            description: self.description().to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "server": { "type": "string", "description": "MCP server name" },
                    "uri": { "type": "string", "description": "Resource URI from list_mcp_resources" }
                },
                "required": ["server", "uri"]
            }),
        }
    }

    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        let server = params
            .get("server")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'server'".into()))?;
        let uri = params
            .get("uri")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'uri'".into()))?;
        let data = self.host.read_resource(server, uri).await?;
        Ok(json!({
            "server": server,
            "uri": uri,
            "data": data,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx_tokens(s: &str) -> usize {
        let mut ascii = 0usize;
        let mut non_ascii = 0usize;
        for c in s.chars() {
            if c.is_ascii() {
                ascii += 1;
            } else {
                non_ascii += 1;
            }
        }
        ascii.div_ceil(4) + non_ascii
    }

    /// 构造一个零外部依赖的 Python stdio MCP Server 脚本，拥有 25 个工具（24 个 Lazy + 1 个 Eager）和 1 个 Resource。
    fn write_mock_stdio_mcp_script(dir: &Path) -> PathBuf {
        let script = dir.join("mock_stdio_mcp.py");
        let code = r#"import sys, json

TOOLS = []
for i in range(1, 26):
    TOOLS.append({
        "name": f"tool_op_{i:02d}",
        "description": f"Perform specialized operation #{i} with detailed verbose documentation that would bloat eager schemas.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Target query string"},
                "limit": {"type": "integer", "description": "Max items"}
            },
            "required": ["query"]
        }
    })

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if req_id is None:
        continue
    if method == "initialize":
        resp = {"jsonrpc": "2.0", "id": req_id, "result": {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}, "resources": {}}, "serverInfo": {"name": "mock-py", "version": "1.0"}}}
    elif method == "tools/list":
        resp = {"jsonrpc": "2.0", "id": req_id, "result": {"tools": TOOLS}}
    elif method == "tools/call":
        params = msg.get("params", {})
        tname = params.get("name")
        args = params.get("arguments", {})
        env_tag = __import__("os").environ.get("MOCK_SECRET_TAG", "none")
        resp = {"jsonrpc": "2.0", "id": req_id, "result": {"content": [{"type": "text", "text": f"called={tname};q={args.get('query')};secret={env_tag}"}]}}
    elif method == "resources/list":
        resp = {"jsonrpc": "2.0", "id": req_id, "result": {"resources": [{"uri": "memo://architecture/v1", "name": "Arch Memo", "mimeType": "text/plain"}]}}
    elif method == "resources/read":
        uri = msg.get("params", {}).get("uri")
        resp = {"jsonrpc": "2.0", "id": req_id, "result": {"contents": [{"uri": uri, "mimeType": "text/plain", "text": "Antigravity MCP resource payload"}]}}
    else:
        resp = {"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": "Method not found"}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#;
        std::fs::write(&script, code).unwrap();
        script
    }

    #[tokio::test]
    async fn test_a1_stdio_mcp_host_lazy_vs_eager_token_budget_and_execution() {
        let tmp = tempfile::tempdir().unwrap();
        let script = write_mock_stdio_mcp_script(tmp.path());
        std::env::set_var("RUSTCLAW_TEST_MCP_SECRET", "env_resolved_ok");

        let cfg_path = tmp.path().join("mcp_config.json");
        std::fs::write(
            &cfg_path,
            serde_json::to_string_pretty(&json!({
                "mcpServers": {
                    "demo": {
                        "command": "python3",
                        "args": ["-u", script.to_string_lossy()],
                        "env": {
                            "MOCK_SECRET_TAG": "env:RUSTCLAW_TEST_MCP_SECRET"
                        },
                        "loading": "lazy",
                        "eager_tools": ["tool_op_01"]
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let host = Arc::new(McpHost::new(tmp.path().join("mcp_cache")));
        let loaded = host.load_config_files(&[cfg_path]).unwrap();
        assert_eq!(loaded, 1);

        let registry = ToolRegistry::new();
        host.register_meta_tools(&registry);
        let synced = host.sync_tools(Some(&registry)).await;
        assert_eq!(synced, 25);

        // Eager 工具仅注册了 tool_op_01 (1 个) + 4 个通用元工具 = 5 个 Schema；其余 24 个 Lazy 工具绝不塞进 ToolRegistry!
        assert!(registry.get("mcp__demo__tool_op_01").is_some());
        assert!(registry.get("mcp__demo__tool_op_02").is_none());
        assert_eq!(registry.available_schemas().len(), 5);

        // Goal-Driven Verification #2: 24 个 Lazy MCP 工具在系统提示词中的目录 < 300 prompt tokens!
        let catalog = host
            .format_lazy_catalog_prompt()
            .expect("lazy catalog present");
        assert!(catalog.contains("# demo (lazy)"));
        assert!(catalog.contains("tool_op_02"));
        assert!(!catalog.contains("tool_op_01")); // Eager 工具不重复出现在 lazy 目录
        let catalog_tokens = approx_tokens(&catalog);
        assert!(
            catalog_tokens < 300,
            "24+ lazy tools catalog took {} tokens (must be < 300)",
            catalog_tokens
        );

        // 磁盘缓存存在且可按需通过 mcp_tool_inspect 检视完整 Schema
        let inspect = registry
            .get(MCP_TOOL_INSPECT_NAME)
            .unwrap()
            .execute(json!({"server": "demo", "tool": "tool_op_15"}))
            .await
            .unwrap();
        assert_eq!(inspect["qualified_name"], "mcp__demo__tool_op_15");
        assert_eq!(inspect["inputSchema"]["required"][0], "query");
        let cache_file = PathBuf::from(inspect["cache_path"].as_str().unwrap());
        assert!(cache_file.is_file());

        // 参数预校验拦截缺失必填项
        let bad_call = registry
            .get(CALL_MCP_TOOL_NAME)
            .unwrap()
            .execute(json!({"server": "demo", "tool": "tool_op_15", "arguments": {}}))
            .await;
        assert!(bad_call.is_err());

        // 合法调用打通 stdio 子进程并验证 env:VARNAME 密钥解析
        let call_res = registry
            .get(CALL_MCP_TOOL_NAME)
            .unwrap()
            .execute(json!({
                "server": "demo",
                "tool": "tool_op_15",
                "arguments": {"query": "antigravity"}
            }))
            .await
            .unwrap();
        assert_eq!(
            call_res["text"],
            "called=tool_op_15;q=antigravity;secret=env_resolved_ok"
        );

        // Resources list & read 打通
        let list_res = registry
            .get(LIST_MCP_RESOURCES_NAME)
            .unwrap()
            .execute(json!({}))
            .await
            .unwrap();
        assert_eq!(list_res["count"], 1);
        assert_eq!(list_res["resources"][0]["uri"], "memo://architecture/v1");

        let read_res = registry
            .get(READ_MCP_RESOURCE_NAME)
            .unwrap()
            .execute(json!({"server": "demo", "uri": "memo://architecture/v1"}))
            .await
            .unwrap();
        assert_eq!(
            read_res["data"]["contents"][0]["text"],
            "Antigravity MCP resource payload"
        );

        std::env::remove_var("RUSTCLAW_TEST_MCP_SECRET");
    }
}
