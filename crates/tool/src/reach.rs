use crate::{Tool, ToolError, ToolSchema};
use async_trait::async_trait;
use governor::{clock::DefaultClock, Quota, RateLimiter};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::num::NonZeroU32;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RateLimitConfig {
    pub requests_per_minute: u32,
    pub burst_capacity: u32,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            requests_per_minute: 30,
            burst_capacity: 10,
        }
    }
}

#[allow(clippy::type_complexity)]
pub struct RateLimiterManager {
    limiters: RwLock<HashMap<String, Arc<RateLimiter<governor::state::NotKeyed, governor::state::InMemoryState, DefaultClock>>>>,
    default_config: RateLimitConfig,
}

impl Default for RateLimiterManager {
    fn default() -> Self {
        Self::new(RateLimitConfig::default())
    }
}

impl RateLimiterManager {
    pub fn new(default_config: RateLimitConfig) -> Self {
        Self {
            limiters: RwLock::new(HashMap::new()),
            default_config,
        }
    }

    pub fn get_or_create(&self, platform: &str) -> Arc<RateLimiter<governor::state::NotKeyed, governor::state::InMemoryState, DefaultClock>> {
        {
            let limiters = self.limiters.read();
            if let Some(limiter) = limiters.get(platform) {
                return limiter.clone();
            }
        }

        let config = self.get_platform_config(platform);
        let quota = Quota::per_minute(NonZeroU32::new(config.requests_per_minute).unwrap())
            .allow_burst(NonZeroU32::new(config.burst_capacity).unwrap());

        let limiter = Arc::new(RateLimiter::direct(quota));

        {
            let mut limiters = self.limiters.write();
            limiters.insert(platform.to_string(), limiter.clone());
        }

        limiter
    }

    pub fn check_rate_limit(&self, platform: &str) -> Result<(), ToolError> {
        let limiter = self.get_or_create(platform);
        match limiter.check() {
            Ok(_) => Ok(()),
            Err(_) => Err(ToolError::ExecutionFailed(
                "Rate limit exceeded. Please wait before making more requests.".to_string(),
            )),
        }
    }

    fn get_platform_config(&self, platform: &str) -> RateLimitConfig {
        match platform {
            "twitter" => RateLimitConfig {
                requests_per_minute: 30,
                burst_capacity: 10,
            },
            "reddit" => RateLimitConfig {
                requests_per_minute: 60,
                burst_capacity: 20,
            },
            "weibo" => RateLimitConfig {
                requests_per_minute: 30,
                burst_capacity: 10,
            },
            "web" => RateLimitConfig {
                requests_per_minute: 120,
                burst_capacity: 30,
            },
            "github" => RateLimitConfig {
                requests_per_minute: 60,
                burst_capacity: 20,
            },
            _ => self.default_config.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReachConfig {
    pub web_endpoint: String,
    pub web_timeout_ms: u64,
    pub video_timeout_ms: u64,
    pub github_timeout_ms: u64,
    pub social_timeout_ms: u64,
    pub reddit_user_agent: String,
    pub weibo_api_base: String,
    pub mcp_endpoint: String,
    pub linkedin_mcp_endpoint: String,
    pub wechat_mcp_endpoint: String,
    pub boss_mcp_endpoint: String,
    pub podcast_mcp_endpoint: String,
    pub boss_cookie: Option<String>,
    pub exa_api_key: Option<String>,
    #[serde(default)]
    pub tavily_api_key: Option<String>,
    #[serde(default)]
    pub brave_api_key: Option<String>,
    #[serde(default)]
    pub searxng_url: Option<String>,
    #[serde(default)]
    pub gemini_api_key: Option<String>,
    #[serde(default)]
    pub gemini_base_url: Option<String>,
    #[serde(default)]
    pub gemini_grounding_model: Option<String>,
    pub xhs_mcp_endpoint: String,
    pub xhs_cookie: Option<String>,
    pub image_gen_base_url: Option<String>,
    pub image_gen_api_key: Option<String>,
    pub image_gen_model: Option<String>,
    pub image_gen_output_dir: Option<String>,
}

impl Default for ReachConfig {
    fn default() -> Self {
        Self {
            web_endpoint: "https://r.jina.ai".to_string(),
            web_timeout_ms: 30000,
            video_timeout_ms: 60000,
            github_timeout_ms: 30000,
            social_timeout_ms: 30000,
            reddit_user_agent: "RustClaw/0.4.0".to_string(),
            weibo_api_base: "https://weibo.com/ajax".to_string(),
            mcp_endpoint: "http://127.0.0.1:8080".to_string(),
            linkedin_mcp_endpoint: "http://127.0.0.1:8081".to_string(),
            wechat_mcp_endpoint: "http://127.0.0.1:8082".to_string(),
            boss_mcp_endpoint: "http://127.0.0.1:8083".to_string(),
            podcast_mcp_endpoint: "http://127.0.0.1:8084".to_string(),
            boss_cookie: None,
            exa_api_key: None,
            tavily_api_key: None,
            brave_api_key: None,
            searxng_url: None,
            gemini_api_key: None,
            gemini_base_url: None,
            gemini_grounding_model: None,
            xhs_mcp_endpoint: "http://127.0.0.1:8085".to_string(),
            xhs_cookie: None,
            image_gen_base_url: None,
            image_gen_api_key: None,
            image_gen_model: None,
            image_gen_output_dir: None,
        }
    }
}

/// 检测外部 CLI 二进制是否存在于 PATH (进程内缓存,避免每次组装工具 schema 重复遍历文件系统)。
pub fn binary_in_path(bin: &str) -> bool {
    static BIN_CACHE: std::sync::OnceLock<RwLock<HashMap<String, bool>>> =
        std::sync::OnceLock::new();
    let cache = BIN_CACHE.get_or_init(|| RwLock::new(HashMap::new()));
    if let Some(found) = cache.read().get(bin).copied() {
        return found;
    }
    let found = if bin.contains(std::path::MAIN_SEPARATOR) {
        std::path::Path::new(bin).is_file()
    } else {
        std::env::var_os("PATH")
            .map(|paths| {
                std::env::split_paths(&paths).any(|dir| dir.join(bin).is_file())
            })
            .unwrap_or(false)
    };
    cache.write().insert(bin.to_string(), found);
    found
}

pub struct McpClient {
    client: reqwest::Client,
    endpoint: String,
    #[allow(dead_code)]
    timeout_ms: u64,
}

impl Default for McpClient {
    fn default() -> Self {
        Self::new("http://127.0.0.1:8080".to_string(), 30000)
    }
}

impl McpClient {
    pub fn new(endpoint: String, timeout_ms: u64) -> Self {
        let mut builder = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(timeout_ms));

        // Local MCP bridge should not be routed via http_proxy/https_proxy.
        if endpoint.contains("127.0.0.1") || endpoint.contains("localhost") {
            builder = builder.no_proxy();
        }

        let client = builder
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { client, endpoint, timeout_ms }
    }

    /// 检测本地 MCP 端口是否实际存活 (15 秒 TTL 缓存)。
    /// 未部署的 `127.0.0.1:808x` MCP 服务自动从 LLM 工具 schema 隐藏,不再诱导模型撞 `Connection refused`。
    pub fn is_reachable(&self) -> bool {
        let Ok(parsed) = url::Url::parse(&self.endpoint) else {
            return false;
        };
        let Some(host) = parsed.host_str() else {
            return false;
        };
        let is_loopback = matches!(host, "127.0.0.1" | "localhost" | "::1");
        if !is_loopback {
            return true;
        }
        let port = parsed.port_or_known_default().unwrap_or(80);
        let key = format!("127.0.0.1:{}", port);

        static MCP_PROBE_CACHE: std::sync::OnceLock<
            RwLock<HashMap<String, (std::time::Instant, bool)>>,
        > = std::sync::OnceLock::new();
        let cache = MCP_PROBE_CACHE.get_or_init(|| RwLock::new(HashMap::new()));
        let ttl = std::time::Duration::from_secs(15);
        if let Some((checked_at, ok)) = cache.read().get(&key).copied() {
            if checked_at.elapsed() < ttl {
                return ok;
            }
        }
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let ok = std::net::TcpStream::connect_timeout(
            &addr,
            std::time::Duration::from_millis(25),
        )
        .is_ok();
        cache
            .write()
            .insert(key, (std::time::Instant::now(), ok));
        ok
    }

    pub async fn call(&self, method: &str, params: serde_json::Value) -> Result<serde_json::Value, ToolError> {
        let request_id = uuid::Uuid::new_v4().to_string();

        // 凭据保护: 过滤敏感参数用于日志
        let safe_params = Self::filter_sensitive_params(&params);

        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
            "id": request_id
        });

        tracing::debug!("MCP request: method={}, params={:?}", method, safe_params);

        let response = self
            .client
            .post(&self.endpoint)
            .json(&request)
            .send()
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("MCP request failed: {}", e)))?;

        let status = response.status();
        let raw_body = response
            .text()
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("Failed to read MCP response body: {}", e)))?;

        if !status.is_success() {
            return Err(ToolError::ExecutionFailed(format!(
                "MCP error: status={}, body={}",
                status,
                raw_body
            )));
        }

        let result: serde_json::Value = serde_json::from_str(&raw_body)
            .map_err(|e| ToolError::ExecutionFailed(format!(
                "Failed to parse MCP response: {}, raw_body={} ",
                e, raw_body
            )))?;

        if let Some(error) = result.get("error") {
            let error_msg = if let Some(msg) = error.get("message").and_then(|m| m.as_str()) {
                msg.to_string()
            } else {
                error.to_string()
            };
            return Err(ToolError::ExecutionFailed(format!(
                "MCP error: {} (full={})",
                error_msg,
                error
            )));
        }

        Ok(result.get("result").cloned().unwrap_or(result))
    }

    fn filter_sensitive_params(params: &serde_json::Value) -> serde_json::Value {
        let sensitive_keys = ["cookie", "password", "token", "api_key", "secret", "credential"];
        let mut filtered = params.clone();

        if let Some(obj) = filtered.as_object_mut() {
            for key in sensitive_keys {
                if obj.contains_key(key) {
                    obj.insert(key.to_string(), serde_json::Value::String("***REDACTED***".to_string()));
                }
            }
        }

        filtered
    }
}

pub struct WebReachTool {
    client: reqwest::Client,
    config: ReachConfig,
}

impl Default for WebReachTool {
    fn default() -> Self {
        Self::new(ReachConfig::default())
    }
}

impl WebReachTool {
    pub fn new(config: ReachConfig) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(8))
            .timeout(std::time::Duration::from_millis(config.web_timeout_ms))
            .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { client, config }
    }

    fn validate_url_against_ssrf(&self, url: &str) -> Result<(), ToolError> {
        validate_public_http_url(url)
    }
}

/// 校验 URL 为公开 http/https 地址 (阻止访问本机/内网/Tailscale CGNAT/云元数据)。
fn validate_public_http_url(url: &str) -> Result<(), ToolError> {
    let parsed = url::Url::parse(url)
        .map_err(|e| ToolError::InvalidParams(format!("Invalid URL: {}", e)))?;

    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(ToolError::InvalidParams("Only http/https URLs allowed".to_string()));
    }

    if let Some(host) = parsed.host_str() {
        let lower = host.to_lowercase();
        let blocked_hosts = [
            "localhost", "127.", "0.0.0.0", "::1",
            "169.254.", "100.64.",
            "10.", "192.168.", "172.16.", "172.17.", "172.18.", "172.19.",
            "172.20.", "172.21.", "172.22.", "172.23.", "172.24.", "172.25.",
            "172.26.", "172.27.", "172.28.", "172.29.", "172.30.", "172.31.",
            "::", "0:0:0:0:0:0:0:1",
        ];

        for blocked in &blocked_hosts {
            if lower == *blocked || lower.starts_with(blocked) {
                return Err(ToolError::InvalidParams(
                    format!("Access to internal network resources is blocked: {}", host)
                ));
            }
        }
    }

    Ok(())
}

/// 解码常见 HTML/XML 实体。
fn decode_html_entities(s: &str) -> String {
    s.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#039;", "'")
        .replace("&apos;", "'")
        .replace("&#x27;", "'")
        .replace("&mdash;", "—")
        .replace("&ndash;", "–")
}

/// 零依赖高性能 HTML → 纯文本提取器 (当 Jina Reader 不可用/限流时作为可靠回退,也用于清洗 RSS 摘要)。
pub fn html_to_clean_text(html: &str) -> String {
    // 1. 剥离 <script> / <style> / <noscript> / <svg> 整块内容 (大小写不敏感)
    let mut buf = html.to_string();
    for tag in ["script", "style", "noscript", "svg", "nav", "footer", "header", "aside"] {
        let open_pat = format!("<{}", tag);
        let close_pat = format!("</{}>", tag);
        loop {
            let lower = buf.to_ascii_lowercase();
            let Some(start) = lower.find(&open_pat) else {
                break;
            };
            // 确保标签名边界 (后面是空白或 >)
            let next_byte = lower.as_bytes().get(start + open_pat.len()).copied();
            if !matches!(next_byte, Some(b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/')) {
                // 跳过此伪前缀: 为防死循环直接跳出该 tag
                break;
            }
            if let Some(rel_end) = lower[start..].find(&close_pat) {
                let end = start + rel_end + close_pat.len();
                buf.replace_range(start..end, " ");
            } else {
                buf.truncate(start);
                break;
            }
        }
    }

    // 2. 单遍剥离其余 HTML 标签,块级标签换行
    let mut out = String::with_capacity(buf.len() / 2);
    let mut in_tag = false;
    let mut tag_name = String::new();
    let mut collecting_tag_name = false;

    for ch in buf.chars() {
        if !in_tag {
            if ch == '<' {
                in_tag = true;
                tag_name.clear();
                collecting_tag_name = true;
            } else {
                out.push(ch);
            }
        } else if ch == '>' {
            in_tag = false;
            let t = tag_name.trim_start_matches('/').to_ascii_lowercase();
            if matches!(
                t.as_str(),
                "p" | "div" | "br" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                    | "article" | "section" | "blockquote" | "pre"
            ) {
                out.push('\n');
            } else {
                out.push(' ');
            }
        } else if collecting_tag_name {
            if ch.is_ascii_whitespace() {
                collecting_tag_name = false;
            } else if tag_name.len() < 16 {
                tag_name.push(ch);
            }
        }
    }

    let decoded = decode_html_entities(&out);
    // 3. 折叠空白与多余空行
    let mut lines: Vec<String> = Vec::new();
    for line in decoded.lines() {
        let collapsed: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            if lines.last().map(|l| !l.is_empty()).unwrap_or(false) {
                lines.push(String::new());
            }
        } else {
            lines.push(collapsed);
        }
    }
    lines.join("\n").trim().to_string()
}

/// 优先经 Jina Reader 抓取干净 Markdown;若 Jina 超时/429/不可达则自动回退到直连 HTML 正文提取。
async fn fetch_webpage_readable(
    client: &reqwest::Client,
    jina_endpoint: &str,
    target_url: &str,
    timeout_ms: u64,
) -> Result<(String, &'static str), ToolError> {
    validate_public_http_url(target_url)?;

    let jina_url = format!("{}/{}", jina_endpoint.trim_end_matches('/'), target_url);
    let jina_timeout = std::time::Duration::from_millis(timeout_ms.min(12_000));
    if let Ok(Ok(resp)) = tokio::time::timeout(
        jina_timeout,
        client
            .get(&jina_url)
            .header("Accept", "text/plain")
            .header("X-Return-Format", "markdown")
            .send(),
    )
    .await
    {
        if resp.status().is_success() {
            if let Ok(text) = resp.text().await {
                let trimmed = text.trim();
                if trimmed.len() >= 60 && !trimmed.contains("RateLimitExceeded") {
                    return Ok((trimmed.to_string(), "jina_reader"));
                }
            }
        }
    }

    // 回退: 直连目标网页并提取干净正文
    let direct_resp = tokio::time::timeout(
        std::time::Duration::from_millis(timeout_ms),
        client
            .get(target_url)
            .header(
                "Accept",
                "text/html,application/xhtml+xml,text/plain;q=0.9,*/*;q=0.8",
            )
            .send(),
    )
    .await
    .map_err(|_| ToolError::Timeout)?
    .map_err(|e| ToolError::ExecutionFailed(format!("Direct webpage request failed: {}", e)))?;

    if !direct_resp.status().is_success() {
        return Err(ToolError::ExecutionFailed(format!(
            "HTTP error fetching {}: {}",
            target_url,
            direct_resp.status()
        )));
    }

    let content_type = direct_resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let raw = direct_resp
        .text()
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("Failed to read response: {}", e)))?;

    let cleaned = if content_type.contains("json") || content_type.contains("plain") {
        raw
    } else {
        html_to_clean_text(&raw)
    };
    Ok((cleaned, "direct_html"))
}

#[async_trait]
impl Tool for WebReachTool {
    fn name(&self) -> &str {
        "web_reach"
    }

    fn description(&self) -> &str {
        "Read and extract clean full-text content from a specific webpage URL (uses Jina Reader with automatic direct-HTML extraction fallback). Note: requires a concrete http/https URL; to search by keywords use search_reach first."
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "web_reach".to_string(),
            description: "Read full webpage content from a specific URL (not a search engine; use search_reach for keyword search)".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "url": {
                        "type": "string",
                        "description": "The full http/https URL to read (e.g., https://openai.com/index/...)"
                    }
                },
                "required": ["url"]
            }),
        }
    }

    async fn execute(&self, params: serde_json::Value) -> Result<serde_json::Value, ToolError> {
        let url = params
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'url' parameter".to_string()))?;

        self.validate_url_against_ssrf(url)?;

        let (content, extractor) = fetch_webpage_readable(
            &self.client,
            &self.config.web_endpoint,
            url,
            self.config.web_timeout_ms,
        )
        .await?;

        Ok(serde_json::json!({
            "success": true,
            "url": url,
            "content": content,
            "extractor": extractor
        }))
    }
}

pub struct VideoReachTool {
    config: ReachConfig,
}

impl Default for VideoReachTool {
    fn default() -> Self {
        Self::new(ReachConfig::default())
    }
}

impl VideoReachTool {
    pub fn new(config: ReachConfig) -> Self {
        Self { config }
    }
}

#[async_trait]
impl Tool for VideoReachTool {
    fn name(&self) -> &str {
        "video_reach"
    }

    fn description(&self) -> &str {
        "Extract subtitles and metadata from YouTube/Bilibili videos using yt-dlp. Returns video title, description, and subtitles."
    }

    fn is_available(&self) -> bool {
        binary_in_path("yt-dlp")
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "video_reach".to_string(),
            description: "Extract video subtitles via yt-dlp (YouTube, Bilibili, etc.)".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "url": {
                        "type": "string",
                        "description": "Video URL (YouTube or Bilibili)"
                    },
                    "extract_subtitles": {
                        "type": "boolean",
                        "description": "Whether to extract subtitles (default: true)"
                    }
                },
                "required": ["url"]
            }),
        }
    }

    async fn execute(&self, params: serde_json::Value) -> Result<serde_json::Value, ToolError> {
        let url = params
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'url' parameter".to_string()))?;
        
        validate_url(url)?;

        let extract_subtitles = params
            .get("extract_subtitles")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        let timeout = std::time::Duration::from_millis(self.config.video_timeout_ms);

        let mut cmd = tokio::process::Command::new("yt-dlp");
        cmd.arg("--dump-json");

        if extract_subtitles {
            cmd.arg("--write-sub").arg("--skip-download");
        }

        cmd.arg("--no-playlist").arg(url);

        let output = tokio::time::timeout(timeout, cmd.output())
            .await
            .map_err(|_| ToolError::Timeout)?
            .map_err(|e| ToolError::ExecutionFailed(format!("yt-dlp failed: {}", e)))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(ToolError::ExecutionFailed(format!(
                "yt-dlp error: {}",
                stderr
            )));
        }

        let json_str = String::from_utf8_lossy(&output.stdout);
        let metadata: serde_json::Value = serde_json::from_str(&json_str)
            .map_err(|e| ToolError::ExecutionFailed(format!("Failed to parse JSON: {}", e)))?;

        Ok(serde_json::json!({
            "success": true,
            "url": url,
            "title": metadata.get("title").and_then(|v| v.as_str()).unwrap_or(""),
            "description": metadata.get("description").and_then(|v| v.as_str()).unwrap_or(""),
            "duration": metadata.get("duration").and_then(|v| v.as_u64()).unwrap_or(0),
            "uploader": metadata.get("uploader").and_then(|v| v.as_str()).unwrap_or(""),
            "subtitles_available": metadata.get("subtitles").is_some()
        }))
    }
}

pub struct GitHubReachTool {
    config: ReachConfig,
}

impl Default for GitHubReachTool {
    fn default() -> Self {
        Self::new(ReachConfig::default())
    }
}

impl GitHubReachTool {
    pub fn new(config: ReachConfig) -> Self {
        Self { config }
    }
}

#[async_trait]
impl Tool for GitHubReachTool {
    fn name(&self) -> &str {
        "github_reach"
    }

    fn description(&self) -> &str {
        "Read GitHub repository content, search code, and get repository information using gh CLI."
    }

    fn is_available(&self) -> bool {
        binary_in_path("gh")
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "github_reach".to_string(),
            description: "Access GitHub repos via gh CLI".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["view", "search", "info"],
                        "description": "Action to perform: view (read file), search (search code), info (repo info)"
                    },
                    "repo": {
                        "type": "string",
                        "description": "Repository in format 'owner/repo' (e.g., 'rust-lang/rust')"
                    },
                    "path": {
                        "type": "string",
                        "description": "File path for 'view' action"
                    },
                    "query": {
                        "type": "string",
                        "description": "Search query for 'search' action"
                    }
                },
                "required": ["action", "repo"]
            }),
        }
    }

    async fn execute(&self, params: serde_json::Value) -> Result<serde_json::Value, ToolError> {
        let action = params
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'action' parameter".to_string()))?;

        let repo = params
            .get("repo")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'repo' parameter".to_string()))?;
        
        validate_repo(repo)?;

        let timeout = std::time::Duration::from_millis(self.config.github_timeout_ms);

        match action {
            "view" => {
                let path = params
                    .get("path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("Missing 'path' for view action".to_string()))?;
                
                validate_path(path)?;

                let output = tokio::time::timeout(
                    timeout,
                    tokio::process::Command::new("gh")
                        .arg("api")
                        .arg(format!("repos/{}/contents/{}", repo, path))
                        .output()
                )
                .await
                .map_err(|_| ToolError::Timeout)?
                .map_err(|e| ToolError::ExecutionFailed(format!("gh failed: {}", e)))?;

                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    return Err(ToolError::ExecutionFailed(format!("gh error: {}", stderr)));
                }

                let response: serde_json::Value = serde_json::from_slice(&output.stdout)
                    .map_err(|e| ToolError::ExecutionFailed(format!("Failed to parse JSON: {}", e)))?;

                if let Some(content_b64) = response.get("content").and_then(|v| v.as_str()) {
                    let content = base64_decode(content_b64);
                    Ok(serde_json::json!({
                        "success": true,
                        "repo": repo,
                        "path": path,
                        "content": content,
                        "encoding": "utf-8"
                    }))
                } else {
                    Ok(serde_json::json!({
                        "success": true,
                        "repo": repo,
                        "path": path,
                        "response": response
                    }))
                }
            }
            "search" => {
                let query = params
                    .get("query")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("Missing 'query' for search action".to_string()))?;

                let output = tokio::time::timeout(
                    timeout,
                    tokio::process::Command::new("gh")
                        .arg("search")
                        .arg("code")
                        .arg(query)
                        .arg("--repo")
                        .arg(repo)
                        .arg("--json")
                        .arg("path,name,score")
                        .output()
                )
                .await
                .map_err(|_| ToolError::Timeout)?
                .map_err(|e| ToolError::ExecutionFailed(format!("gh failed: {}", e)))?;

                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    return Err(ToolError::ExecutionFailed(format!("gh error: {}", stderr)));
                }

                let results: serde_json::Value = serde_json::from_slice(&output.stdout)
                    .map_err(|e| ToolError::ExecutionFailed(format!("Failed to parse JSON: {}", e)))?;

                Ok(serde_json::json!({
                    "success": true,
                    "repo": repo,
                    "query": query,
                    "results": results
                }))
            }
            "info" => {
                let output = tokio::time::timeout(
                    timeout,
                    tokio::process::Command::new("gh")
                        .arg("repo")
                        .arg("view")
                        .arg(repo)
                        .arg("--json")
                        .arg("name,description,stargazersCount,forkCount,primaryLanguage,updatedAt")
                        .output()
                )
                .await
                .map_err(|_| ToolError::Timeout)?
                .map_err(|e| ToolError::ExecutionFailed(format!("gh failed: {}", e)))?;

                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    return Err(ToolError::ExecutionFailed(format!("gh error: {}", stderr)));
                }

                let info: serde_json::Value = serde_json::from_slice(&output.stdout)
                    .map_err(|e| ToolError::ExecutionFailed(format!("Failed to parse JSON: {}", e)))?;

                Ok(serde_json::json!({
                    "success": true,
                    "repo": repo,
                    "info": info
                }))
            }
            _ => Err(ToolError::InvalidParams(format!(
                "Unknown action: {}",
                action
            ))),
        }
    }
}

pub struct FeedReachTool {
    client: reqwest::Client,
    #[allow(dead_code)]
    config: ReachConfig,
}

impl Default for FeedReachTool {
    fn default() -> Self {
        Self::new(ReachConfig::default())
    }
}

impl FeedReachTool {
    pub fn new(config: ReachConfig) -> Self {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(config.web_timeout_ms))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { client, config }
    }
}

#[derive(Debug, Serialize)]
pub struct FeedEntry {
    pub title: Option<String>,
    pub link: Option<String>,
    pub summary: Option<String>,
    pub published: Option<String>,
    pub author: Option<String>,
}

#[async_trait]
impl Tool for FeedReachTool {
    fn name(&self) -> &str {
        "feed_reach"
    }

    fn description(&self) -> &str {
        "Read and parse RSS/Atom feeds. Returns structured feed entries with title, link, summary, and publication date."
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "feed_reach".to_string(),
            description: "Parse RSS/Atom feeds".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "url": {
                        "type": "string",
                        "description": "RSS/Atom feed URL"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum number of entries to return (default: 10)"
                    }
                },
                "required": ["url"]
            }),
        }
    }

    async fn execute(&self, params: serde_json::Value) -> Result<serde_json::Value, ToolError> {
        let url = params
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'url' parameter".to_string()))?;

        let limit = params
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(10) as usize;

        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("Request failed: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            return Err(ToolError::ExecutionFailed(format!(
                "HTTP error: {}",
                status
            )));
        }

        let content = response
            .bytes()
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("Failed to read response: {}", e)))?;

        let feed = feed_rs::parser::parse(&content[..])
            .map_err(|e| ToolError::ExecutionFailed(format!("Failed to parse feed: {}", e)))?;

        let entries: Vec<FeedEntry> = feed
            .entries
            .into_iter()
            .take(limit)
            .map(|entry| FeedEntry {
                title: entry.title.map(|t| t.content),
                link: entry.links.first().map(|l| l.href.clone()),
                summary: entry.summary.map(|s| s.content),
                published: entry.published.map(|d| format!("{}", d)),
                author: entry.authors.first().map(|a| a.name.clone()),
            })
            .collect();

        Ok(serde_json::json!({
            "success": true,
            "url": url,
            "title": feed.title.map(|t| t.content),
            "entries": entries,
            "count": entries.len()
        }))
    }
}

fn base64_decode(input: &str) -> String {
    use base64::Engine;
    let input = input.replace('\n', "");
    base64::engine::general_purpose::STANDARD
        .decode(input)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_default()
}

fn validate_url(url: &str) -> Result<(), ToolError> {
    let blocked_schemes = ["file://", "ftp://", "data:"];
    for scheme in blocked_schemes {
        if url.to_lowercase().starts_with(scheme) {
            return Err(ToolError::InvalidParams(format!("URL scheme '{}' is not allowed", scheme)));
        }
    }
    if url.contains('\0') {
        return Err(ToolError::InvalidParams("URL contains null byte".to_string()));
    }
    Ok(())
}

fn validate_repo(repo: &str) -> Result<(), ToolError> {
    if repo.is_empty() {
        return Err(ToolError::InvalidParams("Repository cannot be empty".to_string()));
    }
    let parts: Vec<&str> = repo.split('/').collect();
    if parts.len() != 2 {
        return Err(ToolError::InvalidParams("Repository must be in format 'owner/repo'".to_string()));
    }
    for part in parts {
        if part.is_empty() || part.contains('\0') || part.contains(' ') {
            return Err(ToolError::InvalidParams("Invalid repository name".to_string()));
        }
    }
    Ok(())
}

fn validate_path(path: &str) -> Result<(), ToolError> {
    if path.contains('\0') {
        return Err(ToolError::InvalidParams("Path contains null byte".to_string()));
    }
    if path.contains("..") {
        return Err(ToolError::InvalidParams("Path traversal not allowed".to_string()));
    }
    Ok(())
}

/// 文生图工具 (OpenAI 兼容 /images/generations)。生成图片落盘到本地媒体目录,
/// 返回文件路径 (不把 base64 灌回 LLM 上下文); 路径可直接传给 xhs_reach publish。
pub struct ImageGenTool {
    config: ReachConfig,
    client: reqwest::Client,
}

impl Default for ImageGenTool {
    fn default() -> Self {
        Self::new(ReachConfig::default())
    }
}

impl ImageGenTool {
    pub fn new(config: ReachConfig) -> Self {
        Self { config, client: reqwest::Client::new() }
    }

    fn output_dir(&self) -> std::path::PathBuf {
        if let Some(d) = &self.config.image_gen_output_dir {
            return std::path::PathBuf::from(d);
        }
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
        let root = std::path::Path::new(&home).join(".rustclaw");
        // G7: 与 Config::data_dir() 一致地按 profile 隔离 (tool crate 不依赖 config crate,故内联)
        let root = match std::env::var("RUSTCLAW_PROFILE") {
            Ok(p) if !p.trim().is_empty() && p.trim() != "default" => {
                root.join("profiles").join(p.trim())
            }
            _ => root,
        };
        root.join("media").join("generated")
    }
}

#[async_trait]
impl Tool for ImageGenTool {
    fn name(&self) -> &str {
        "image_gen"
    }

    fn description(&self) -> &str {
        "Generate images from a text prompt (OpenAI-compatible text-to-image). Saves PNG files locally and returns their paths, which can be passed to xhs_reach action=publish image_paths."
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "image_gen".to_string(),
            description: "Text-to-image generation; returns local file paths".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "Image generation prompt" },
                    "n": { "type": "integer", "description": "Number of images (default 1)" },
                    "size": { "type": "string", "description": "Image size, e.g. 1024x1024 (default)" }
                },
                "required": ["prompt"]
            }),
        }
    }

    /// G4: 仅当文生图后端 (base_url + api_key) 已配置时可用。
    fn is_available(&self) -> bool {
        self.config.image_gen_base_url.as_deref().map(|s| !s.is_empty()).unwrap_or(false)
            && self.config.image_gen_api_key.as_deref().map(|s| !s.is_empty()).unwrap_or(false)
    }

    async fn execute(&self, params: serde_json::Value) -> Result<serde_json::Value, ToolError> {
        use base64::Engine as _;

        let base_url = self.config.image_gen_base_url.as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::ExecutionFailed("image_gen_base_url 未配置".to_string()))?;
        let api_key = self.config.image_gen_api_key.as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::ExecutionFailed("image_gen_api_key 未配置".to_string()))?;
        let model = self.config.image_gen_model.as_deref().unwrap_or("gpt-image-1");

        let prompt = params.get("prompt").and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'prompt'".to_string()))?;
        let n = params.get("n").and_then(|v| v.as_u64()).unwrap_or(1).clamp(1, 4);
        let size = params.get("size").and_then(|v| v.as_str()).unwrap_or("1024x1024");

        let url = format!("{}/images/generations", base_url.trim_end_matches('/'));
        let req_body = serde_json::json!({
            "model": model,
            "prompt": prompt,
            "n": n,
            "size": size,
            "response_format": "b64_json"
        });

        let resp = self.client.post(&url)
            .header("Authorization", format!("Bearer {}", api_key))
            .json(&req_body)
            .send().await
            .map_err(|e| ToolError::ExecutionFailed(format!("image gen request failed: {}", e)))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(ToolError::ExecutionFailed(format!("image gen HTTP {}: {}", status, body)));
        }

        let json: serde_json::Value = resp.json().await
            .map_err(|e| ToolError::ExecutionFailed(format!("image gen parse failed: {}", e)))?;

        let data = json.get("data").and_then(|v| v.as_array())
            .ok_or_else(|| ToolError::ExecutionFailed("image gen: no 'data' in response".to_string()))?;

        let dir = self.output_dir();
        std::fs::create_dir_all(&dir)
            .map_err(|e| ToolError::ExecutionFailed(format!("create output dir failed: {}", e)))?;

        let mut images = Vec::new();
        for item in data {
            let bytes = if let Some(b64) = item.get("b64_json").and_then(|v| v.as_str()) {
                base64::engine::general_purpose::STANDARD.decode(b64)
                    .map_err(|e| ToolError::ExecutionFailed(format!("b64 decode failed: {}", e)))?
            } else if let Some(img_url) = item.get("url").and_then(|v| v.as_str()) {
                let r = self.client.get(img_url).send().await
                    .map_err(|e| ToolError::ExecutionFailed(format!("fetch image url failed: {}", e)))?;
                r.bytes().await
                    .map_err(|e| ToolError::ExecutionFailed(format!("read image bytes failed: {}", e)))?
                    .to_vec()
            } else {
                continue;
            };
            let path = dir.join(format!("{}.png", uuid::Uuid::new_v4()));
            std::fs::write(&path, &bytes)
                .map_err(|e| ToolError::ExecutionFailed(format!("write image failed: {}", e)))?;
            images.push(serde_json::json!({ "path": path.to_string_lossy(), "prompt": prompt }));
        }

        if images.is_empty() {
            return Err(ToolError::ExecutionFailed("image gen: no images returned".to_string()));
        }

        Ok(serde_json::json!({ "success": true, "count": images.len(), "images": images }))
    }
}

pub fn register_reach_tools(registry: &crate::ToolRegistry, config: Option<ReachConfig>) {
    let config = config.unwrap_or_default();
    registry.register(std::sync::Arc::new(SearchReachTool::new(config.clone())));
    registry.register(std::sync::Arc::new(WeatherReachTool::new(config.clone())));
    registry.register(std::sync::Arc::new(WebReachTool::new(config.clone())));
    registry.register(std::sync::Arc::new(VideoReachTool::new(config.clone())));
    registry.register(std::sync::Arc::new(GitHubReachTool::new(config.clone())));
    registry.register(std::sync::Arc::new(FeedReachTool::new(config.clone())));
    registry.register(std::sync::Arc::new(TwitterReachTool::new(config.clone())));
    registry.register(std::sync::Arc::new(RedditReachTool::new(config.clone())));
    registry.register(std::sync::Arc::new(WeiboReachTool::new(config.clone())));
    registry.register(std::sync::Arc::new(XhsReachTool::new(config.clone())));
    registry.register(std::sync::Arc::new(ImageGenTool::new(config.clone())));
    registry.register(std::sync::Arc::new(DouyinReachTool::new(config.clone())));
    registry.register(std::sync::Arc::new(LinkedInReachTool::new(config.clone())));
    registry.register(std::sync::Arc::new(WeChatReachTool::new(config.clone())));
    registry.register(std::sync::Arc::new(BossZhipinReachTool::new(config.clone())));
    registry.register(std::sync::Arc::new(PodcastReachTool::new(config)));
}

pub struct TwitterReachTool {
    config: ReachConfig,
}

impl Default for TwitterReachTool {
    fn default() -> Self {
        Self::new(ReachConfig::default())
    }
}

impl TwitterReachTool {
    pub fn new(config: ReachConfig) -> Self {
        Self { config }
    }
}

#[async_trait]
impl Tool for TwitterReachTool {
    fn name(&self) -> &str {
        "twitter_reach"
    }

    fn description(&self) -> &str {
        "Read tweets, search Twitter/X, and get user timelines using xreach CLI or direct API."
    }

    fn is_available(&self) -> bool {
        binary_in_path("xreach")
            || std::env::var("TWITTER_BEARER_TOKEN")
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false)
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "twitter_reach".to_string(),
            description: "Access Twitter/X data via xreach CLI or API".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["tweet", "user", "search", "timeline"],
                        "description": "Action: tweet (read tweet), user (user info), search (search tweets), timeline (user timeline)"
                    },
                    "tweet_id": {
                        "type": "string",
                        "description": "Tweet ID for 'tweet' action"
                    },
                    "username": {
                        "type": "string",
                        "description": "Username for 'user' or 'timeline' action"
                    },
                    "query": {
                        "type": "string",
                        "description": "Search query for 'search' action"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Number of results (default: 20)"
                    }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, params: serde_json::Value) -> Result<serde_json::Value, ToolError> {
        let action = params
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'action' parameter".to_string()))?;

        let limit = params
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(20);

        let timeout = std::time::Duration::from_millis(self.config.social_timeout_ms);

        match action {
            "tweet" => {
                let tweet_id = params
                    .get("tweet_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("Missing 'tweet_id' for tweet action".to_string()))?;

                let url = format!("https://api.twitter.com/2/tweets/{}?tweet.fields=created_at,public_metrics,author_id", tweet_id);
                
                let output = tokio::time::timeout(
                    timeout,
                    tokio::process::Command::new("curl")
                        .arg("-s")
                        .arg("-H")
                        .arg("Content-Type: application/json")
                        .arg(&url)
                        .output()
                )
                .await
                .map_err(|_| ToolError::Timeout)?
                .map_err(|e| ToolError::ExecutionFailed(format!("curl failed: {}", e)))?;

                let response: serde_json::Value = serde_json::from_slice(&output.stdout)
                    .unwrap_or_else(|_| serde_json::json!({"error": "Failed to parse response"}));

                Ok(serde_json::json!({
                    "success": true,
                    "action": action,
                    "data": response
                }))
            }
            "search" => {
                let query = params
                    .get("query")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("Missing 'query' for search action".to_string()))?;

                Ok(serde_json::json!({
                    "success": true,
                    "action": action,
                    "query": query,
                    "note": "Twitter search requires API authentication. Use xreach CLI or configure API keys."
                }))
            }
            "user" | "timeline" => {
                let username = params
                    .get("username")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams(format!("Missing 'username' for {} action", action)))?;

                Ok(serde_json::json!({
                    "success": true,
                    "action": action,
                    "username": username,
                    "limit": limit,
                    "note": "Twitter user data requires API authentication. Use xreach CLI or configure API keys."
                }))
            }
            _ => Err(ToolError::InvalidParams(format!("Unknown action: {}", action))),
        }
    }
}

pub struct RedditReachTool {
    client: reqwest::Client,
    #[allow(dead_code)]
    config: ReachConfig,
}

impl Default for RedditReachTool {
    fn default() -> Self {
        Self::new(ReachConfig::default())
    }
}

impl RedditReachTool {
    pub fn new(config: ReachConfig) -> Self {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(config.social_timeout_ms))
            .user_agent(&config.reddit_user_agent)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { client, config }
    }
}

#[async_trait]
impl Tool for RedditReachTool {
    fn name(&self) -> &str {
        "reddit_reach"
    }

    fn description(&self) -> &str {
        "Read Reddit posts, comments, and search subreddits using the Reddit JSON API."
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "reddit_reach".to_string(),
            description: "Access Reddit data via JSON API (no auth required)".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["post", "subreddit", "search", "user"],
                        "description": "Action: post (read post), subreddit (list posts), search (search), user (user info)"
                    },
                    "url": {
                        "type": "string",
                        "description": "Full Reddit URL for 'post' action"
                    },
                    "subreddit": {
                        "type": "string",
                        "description": "Subreddit name for 'subreddit' action"
                    },
                    "query": {
                        "type": "string",
                        "description": "Search query for 'search' action"
                    },
                    "username": {
                        "type": "string",
                        "description": "Username for 'user' action"
                    },
                    "sort": {
                        "type": "string",
                        "enum": ["hot", "new", "top", "rising"],
                        "description": "Sort method for subreddit posts (default: hot)"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Number of results (default: 25)"
                    }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, params: serde_json::Value) -> Result<serde_json::Value, ToolError> {
        let action = params
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'action' parameter".to_string()))?;

        let limit = params
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(25);

        match action {
            "post" => {
                let url = params
                    .get("url")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("Missing 'url' for post action".to_string()))?;

                let json_url = if url.ends_with(".json") { url.to_string() } else { format!("{}.json", url.trim_end_matches('/')) };

                let response = self
                    .client
                    .get(&json_url)
                    .send()
                    .await
                    .map_err(|e| ToolError::ExecutionFailed(format!("Request failed: {}", e)))?;

                if !response.status().is_success() {
                    return Err(ToolError::ExecutionFailed(format!("HTTP error: {}", response.status())));
                }

                let data: serde_json::Value = response
                    .json()
                    .await
                    .map_err(|e| ToolError::ExecutionFailed(format!("Failed to parse JSON: {}", e)))?;

                Ok(serde_json::json!({
                    "success": true,
                    "action": action,
                    "data": data
                }))
            }
            "subreddit" => {
                let subreddit = params
                    .get("subreddit")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("Missing 'subreddit' for subreddit action".to_string()))?;

                let sort = params
                    .get("sort")
                    .and_then(|v| v.as_str())
                    .unwrap_or("hot");

                let url = format!(
                    "https://www.reddit.com/r/{}.json?sort={}&limit={}",
                    subreddit, sort, limit
                );

                let response = self
                    .client
                    .get(&url)
                    .send()
                    .await
                    .map_err(|e| ToolError::ExecutionFailed(format!("Request failed: {}", e)))?;

                if !response.status().is_success() {
                    return Err(ToolError::ExecutionFailed(format!("HTTP error: {}", response.status())));
                }

                let data: serde_json::Value = response
                    .json()
                    .await
                    .map_err(|e| ToolError::ExecutionFailed(format!("Failed to parse JSON: {}", e)))?;

                let posts: Vec<serde_json::Value> = data["data"]["children"]
                    .as_array()
                    .map(|arr| arr.iter().map(|p| {
                        let pd = &p["data"];
                        serde_json::json!({
                            "id": pd["id"],
                            "title": pd["title"],
                            "author": pd["author"],
                            "score": pd["score"],
                            "url": pd["url"],
                            "selftext": pd["selftext"],
                            "created_utc": pd["created_utc"],
                        })
                    }).collect())
                    .unwrap_or_default();

                Ok(serde_json::json!({
                    "success": true,
                    "action": action,
                    "subreddit": subreddit,
                    "sort": sort,
                    "posts": posts,
                    "count": posts.len()
                }))
            }
            "search" => {
                let query = params
                    .get("query")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("Missing 'query' for search action".to_string()))?;

                let subreddit = params.get("subreddit").and_then(|v| v.as_str());

                let url = match subreddit {
                    Some(sr) => format!(
                        "https://www.reddit.com/r/{}/search.json?q={}&restrict_sr=1&limit={}",
                        sr, query, limit
                    ),
                    None => format!(
                        "https://www.reddit.com/search.json?q={}&limit={}",
                        query, limit
                    ),
                };

                let response = self
                    .client
                    .get(&url)
                    .send()
                    .await
                    .map_err(|e| ToolError::ExecutionFailed(format!("Request failed: {}", e)))?;

                if !response.status().is_success() {
                    return Err(ToolError::ExecutionFailed(format!("HTTP error: {}", response.status())));
                }

                let data: serde_json::Value = response
                    .json()
                    .await
                    .map_err(|e| ToolError::ExecutionFailed(format!("Failed to parse JSON: {}", e)))?;

                Ok(serde_json::json!({
                    "success": true,
                    "action": action,
                    "query": query,
                    "subreddit": subreddit,
                    "data": data
                }))
            }
            "user" => {
                let username = params
                    .get("username")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("Missing 'username' for user action".to_string()))?;

                let url = format!("https://www.reddit.com/user/{}/about.json", username);

                let response = self
                    .client
                    .get(&url)
                    .send()
                    .await
                    .map_err(|e| ToolError::ExecutionFailed(format!("Request failed: {}", e)))?;

                if !response.status().is_success() {
                    return Err(ToolError::ExecutionFailed(format!("HTTP error: {}", response.status())));
                }

                let data: serde_json::Value = response
                    .json()
                    .await
                    .map_err(|e| ToolError::ExecutionFailed(format!("Failed to parse JSON: {}", e)))?;

                Ok(serde_json::json!({
                    "success": true,
                    "action": action,
                    "data": data
                }))
            }
            _ => Err(ToolError::InvalidParams(format!("Unknown action: {}", action))),
        }
    }
}

pub struct WeiboReachTool {
    client: reqwest::Client,
    config: ReachConfig,
}

impl Default for WeiboReachTool {
    fn default() -> Self {
        Self::new(ReachConfig::default())
    }
}

impl WeiboReachTool {
    pub fn new(config: ReachConfig) -> Self {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(config.social_timeout_ms))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { client, config }
    }
}

#[async_trait]
impl Tool for WeiboReachTool {
    fn name(&self) -> &str {
        "weibo_reach"
    }

    fn description(&self) -> &str {
        "Fetch Weibo real-time trending hot-search list (微博热搜榜). For general web/news search, use search_reach instead."
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "weibo_reach".to_string(),
            description: "Fetch Weibo real-time hot-search trending topics (action='hot'). Do NOT use for general keyword search; use search_reach instead.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["hot"],
                        "description": "Action: hot (fetch Weibo trending hot-search list)"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Number of results (default: 20)"
                    }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, params: serde_json::Value) -> Result<serde_json::Value, ToolError> {
        let action = params
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'action' parameter".to_string()))?;

        let limit = params
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(20);

        match action {
            "hot" => {
                let url = format!("{}/topicon/getTopIcon", self.config.weibo_api_base);
                
                let response = self
                    .client
                    .get(&url)
                    .send()
                    .await
                    .map_err(|e| ToolError::ExecutionFailed(format!("Request failed: {}", e)))?;

                let data: serde_json::Value = if response.status().is_success() {
                    response
                        .json()
                        .await
                        .map_err(|e| ToolError::ExecutionFailed(format!("Failed to parse JSON: {}", e)))?
                } else {
                    let backup_url = "https://weibo.com/ajax/side/hotSearch";
                    let backup_response = self
                        .client
                        .get(backup_url)
                        .send()
                        .await
                        .map_err(|e| ToolError::ExecutionFailed(format!("Backup request failed: {}", e)))?;
                    
                    backup_response
                        .json()
                        .await
                        .map_err(|e| ToolError::ExecutionFailed(format!("Failed to parse backup JSON: {}", e)))?
                };

                Ok(serde_json::json!({
                    "success": true,
                    "action": action,
                    "data": data,
                    "note": "Weibo hot search may require authentication for full data"
                }))
            }
            "user" => {
                let uid = params
                    .get("uid")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("Missing 'uid' for user action".to_string()))?;

                Ok(serde_json::json!({
                    "success": true,
                    "action": action,
                    "uid": uid,
                    "note": "Weibo user data requires authentication. Configure cookies for full access."
                }))
            }
            "search" => {
                let query = params
                    .get("query")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("Missing 'query' for search action".to_string()))?;

                Ok(serde_json::json!({
                    "success": true,
                    "action": action,
                    "query": query,
                    "limit": limit,
                    "note": "Weibo search requires authentication. Configure cookies for access."
                }))
            }
            "status" => {
                let id = params
                    .get("id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("Missing 'id' for status action".to_string()))?;

                let _url = format!(
                    "{}/statuses/show?id={}",
                    self.config.weibo_api_base, id
                );

                Ok(serde_json::json!({
                    "success": true,
                    "action": action,
                    "id": id,
                    "note": "Weibo status requires authentication. Configure cookies for access."
                }))
            }
            _ => Err(ToolError::InvalidParams(format!("Unknown action: {}", action))),
        }
    }
}

pub struct XhsReachTool {
    mcp_client: McpClient,
    #[allow(dead_code)]
    config: ReachConfig,
}

impl Default for XhsReachTool {
    fn default() -> Self {
        Self::new(ReachConfig::default())
    }
}

impl XhsReachTool {
    pub fn new(config: ReachConfig) -> Self {
        // 登录/发布需较长时间, 取 max(120s, social_timeout)
        let timeout = config.social_timeout_ms.max(120_000);
        let mcp_client = McpClient::new(config.xhs_mcp_endpoint.clone(), timeout);
        Self { mcp_client, config }
    }

    /// 业务结果封装: 服务端在 cookie 缺失/失效时返回 status="auth_required"(login_method="sms"),
    /// 直接透传给 Agent 编排短信登录; 否则包装为成功结果。
    fn wrap_result(&self, action: &str, result: serde_json::Value, extra: serde_json::Value) -> serde_json::Value {
        if result.get("status").and_then(|v| v.as_str()) == Some("auth_required") {
            let mut r = result;
            if let Some(obj) = r.as_object_mut() {
                obj.insert("action".to_string(), serde_json::Value::String(action.to_string()));
            }
            return r;
        }
        let mut base = serde_json::json!({ "success": true, "action": action, "data": result });
        if let (Some(b), Some(e)) = (base.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                b.insert(k.clone(), v.clone());
            }
        }
        base
    }
}

#[async_trait]
impl Tool for XhsReachTool {
    fn name(&self) -> &str {
        "xhs_reach"
    }

    fn description(&self) -> &str {
        "Xiaohongshu (小红书) via MCP bridge: read/search notes, list hot top-N, and publish a note. Login is phone+SMS two-step: on status=\"auth_required\" call action=login_send_sms, ask the user for the code, then login_submit_sms(code), and retry. To publish: write title/body/topics, generate images with the image_gen tool, then action=publish with image_paths."
    }

    fn is_available(&self) -> bool {
        self.mcp_client.is_reachable()
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "xhs_reach".to_string(),
            description: "Access Xiaohongshu data and publish notes via MCP bridge".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["note", "search", "user", "hot", "login_send_sms", "login_submit_sms", "publish"],
                        "description": "Action: note/search/user (read), hot (top-N hot notes), login_send_sms (send SMS to XHS_PHONE), login_submit_sms (submit code), publish (create+publish a note)"
                    },
                    "note_id": { "type": "string", "description": "Note ID for 'note' action" },
                    "query": { "type": "string", "description": "Search query for 'search' action" },
                    "user_id": { "type": "string", "description": "User ID for 'user' action" },
                    "limit": { "type": "integer", "description": "Result count (search default 20, hot default 10)" },
                    "phone": { "type": "string", "description": "Optional phone override for 'login_send_sms' (defaults to server XHS_PHONE)" },
                    "code": { "type": "string", "description": "SMS code for 'login_submit_sms' (from the user)" },
                    "title": { "type": "string", "description": "Note title for 'publish'" },
                    "body": { "type": "string", "description": "Note body text for 'publish'" },
                    "topics": { "type": "array", "items": { "type": "string" }, "description": "Hashtag topics for 'publish' (without #)" },
                    "image_paths": { "type": "array", "items": { "type": "string" }, "description": "Local image file paths for 'publish' (use image_gen to create them)" }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, params: serde_json::Value) -> Result<serde_json::Value, ToolError> {
        let action = params
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'action' parameter".to_string()))?;

        let limit = params
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(20);

        match action {
            "note" => {
                let note_id = params
                    .get("note_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("Missing 'note_id' for note action".to_string()))?;

                let result = self.mcp_client.call("xhs.get_note", serde_json::json!({
                    "note_id": note_id
                })).await?;

                Ok(serde_json::json!({
                    "success": true,
                    "action": action,
                    "data": result
                }))
            }
            "search" => {
                let query = params
                    .get("query")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("Missing 'query' for search action".to_string()))?;

                let result = self.mcp_client.call("xhs.search", serde_json::json!({
                    "query": query,
                    "limit": limit
                })).await?;

                Ok(serde_json::json!({
                    "success": true,
                    "action": action,
                    "query": query,
                    "data": result
                }))
            }
            "user" => {
                let user_id = params
                    .get("user_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("Missing 'user_id' for user action".to_string()))?;

                let result = self.mcp_client.call("xhs.get_user", serde_json::json!({
                    "user_id": user_id
                })).await?;

                Ok(serde_json::json!({
                    "success": true,
                    "action": action,
                    "data": result
                }))
            }
            "hot" => {
                let hot_limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(10);
                let cookie = self.config.xhs_cookie.as_deref().unwrap_or("");
                let result = self.mcp_client.call("xhs.get_hot", serde_json::json!({
                    "limit": hot_limit,
                    "cookie": cookie
                })).await?;
                Ok(self.wrap_result(action, result, serde_json::json!({ "limit": hot_limit })))
            }
            "login_send_sms" => {
                let mut call_params = serde_json::json!({});
                if let Some(phone) = params.get("phone").and_then(|v| v.as_str()) {
                    call_params["phone"] = serde_json::Value::String(phone.to_string());
                }
                let result = self.mcp_client.call("xhs.login_send_sms", call_params).await?;
                Ok(self.wrap_result(action, result, serde_json::json!({})))
            }
            "login_submit_sms" => {
                let code = params
                    .get("code")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("Missing 'code' for login_submit_sms".to_string()))?;
                let result = self.mcp_client.call("xhs.login_submit_sms", serde_json::json!({
                    "code": code
                })).await?;
                Ok(self.wrap_result(action, result, serde_json::json!({})))
            }
            "publish" => {
                let title = params.get("title").and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("Missing 'title' for publish".to_string()))?;
                let body = params.get("body").and_then(|v| v.as_str()).unwrap_or("");
                let topics = params.get("topics").cloned().unwrap_or_else(|| serde_json::json!([]));
                let image_paths = params.get("image_paths").cloned().unwrap_or_else(|| serde_json::json!([]));
                if image_paths.as_array().map(|a| a.is_empty()).unwrap_or(true) {
                    return Err(ToolError::InvalidParams(
                        "publish 需要至少一张图片 (image_paths); 可先用 image_gen 生成".to_string(),
                    ));
                }
                let cookie = self.config.xhs_cookie.as_deref().unwrap_or("");
                let result = self.mcp_client.call("xhs.publish", serde_json::json!({
                    "title": title,
                    "body": body,
                    "topics": topics,
                    "image_paths": image_paths,
                    "cookie": cookie
                })).await?;
                Ok(self.wrap_result(action, result, serde_json::json!({ "title": title })))
            }
            _ => Err(ToolError::InvalidParams(format!("Unknown action: {}", action))),
        }
    }
}

pub struct DouyinReachTool {
    mcp_client: McpClient,
    #[allow(dead_code)]
    config: ReachConfig,
}

impl Default for DouyinReachTool {
    fn default() -> Self {
        Self::new(ReachConfig::default())
    }
}

impl DouyinReachTool {
    pub fn new(config: ReachConfig) -> Self {
        let mcp_client = McpClient::new(config.mcp_endpoint.clone(), config.video_timeout_ms);
        Self { mcp_client, config }
    }
}

#[async_trait]
impl Tool for DouyinReachTool {
    fn name(&self) -> &str {
        "douyin_reach"
    }

    fn description(&self) -> &str {
        "Parse and download Douyin (TikTok China) videos via MCP bridge."
    }

    fn is_available(&self) -> bool {
        self.mcp_client.is_reachable()
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "douyin_reach".to_string(),
            description: "Access Douyin video data via MCP bridge".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["video", "user", "search"],
                        "description": "Action: video (parse video), user (user info), search (search videos)"
                    },
                    "url": {
                        "type": "string",
                        "description": "Video URL for 'video' action"
                    },
                    "user_id": {
                        "type": "string",
                        "description": "User ID for 'user' action"
                    },
                    "query": {
                        "type": "string",
                        "description": "Search query for 'search' action"
                    }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, params: serde_json::Value) -> Result<serde_json::Value, ToolError> {
        let action = params
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'action' parameter".to_string()))?;

        match action {
            "video" => {
                let url = params
                    .get("url")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("Missing 'url' for video action".to_string()))?;

                let result = self.mcp_client.call("douyin.parse", serde_json::json!({
                    "url": url
                })).await?;

                Ok(serde_json::json!({
                    "success": true,
                    "action": action,
                    "data": result
                }))
            }
            "user" => {
                let user_id = params
                    .get("user_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("Missing 'user_id' for user action".to_string()))?;

                let result = self.mcp_client.call("douyin.get_user", serde_json::json!({
                    "user_id": user_id
                })).await?;

                Ok(serde_json::json!({
                    "success": true,
                    "action": action,
                    "data": result
                }))
            }
            "search" => {
                let query = params
                    .get("query")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("Missing 'query' for search action".to_string()))?;

                let result = self.mcp_client.call("douyin.search", serde_json::json!({
                    "query": query
                })).await?;

                Ok(serde_json::json!({
                    "success": true,
                    "action": action,
                    "query": query,
                    "data": result
                }))
            }
_ => Err(ToolError::InvalidParams(format!("Unknown action: {}", action))),
}
}
}

pub struct LinkedInReachTool {
mcp_client: McpClient,
#[allow(dead_code)]
config: ReachConfig,
}

impl Default for LinkedInReachTool {
fn default() -> Self {
Self::new(ReachConfig::default())
}
}

impl LinkedInReachTool {
pub fn new(config: ReachConfig) -> Self {
let mcp_client = McpClient::new(config.linkedin_mcp_endpoint.clone(), config.social_timeout_ms);
Self { mcp_client, config }
}
}

#[async_trait]
impl Tool for LinkedInReachTool {
fn name(&self) -> &str {
"linkedin_reach"
}

fn description(&self) -> &str {
"Access LinkedIn profiles, company pages, and job listings via MCP bridge."
}

fn is_available(&self) -> bool {
self.mcp_client.is_reachable()
}

fn schema(&self) -> ToolSchema {
ToolSchema {
name: "linkedin_reach".to_string(),
description: "Access LinkedIn data via MCP bridge".to_string(),
parameters: serde_json::json!({
"type": "object",
"properties": {
"action": {
"type": "string",
"enum": ["profile", "company", "job", "search"],
"description": "Action: profile (user profile), company (company page), job (job listing), search (search)"
},
"profile_id": {
"type": "string",
"description": "LinkedIn profile ID or URL for 'profile' action"
},
"company_id": {
"type": "string",
"description": "Company ID or name for 'company' action"
},
"job_id": {
"type": "string",
"description": "Job ID for 'job' action"
},
"query": {
"type": "string",
"description": "Search query for 'search' action"
},
"limit": {
"type": "integer",
"description": "Number of results (default: 20)"
}
},
"required": ["action"]
}),
}
}

async fn execute(&self, params: serde_json::Value) -> Result<serde_json::Value, ToolError> {
let action = params
.get("action")
.and_then(|v| v.as_str())
.ok_or_else(|| ToolError::InvalidParams("Missing 'action' parameter".to_string()))?;

let limit = params
.get("limit")
.and_then(|v| v.as_u64())
.unwrap_or(20);

match action {
"profile" => {
let profile_id = params
.get("profile_id")
.and_then(|v| v.as_str())
.ok_or_else(|| ToolError::InvalidParams("Missing 'profile_id' for profile action".to_string()))?;

let result = self.mcp_client.call("linkedin.get_profile", serde_json::json!({
"profile_id": profile_id
})).await?;

Ok(serde_json::json!({
"success": true,
"action": action,
"data": result
}))
}
"company" => {
let company_id = params
.get("company_id")
.and_then(|v| v.as_str())
.ok_or_else(|| ToolError::InvalidParams("Missing 'company_id' for company action".to_string()))?;

let result = self.mcp_client.call("linkedin.get_company", serde_json::json!({
"company_id": company_id
})).await?;

Ok(serde_json::json!({
"success": true,
"action": action,
"data": result
}))
}
"job" => {
let job_id = params
.get("job_id")
.and_then(|v| v.as_str())
.ok_or_else(|| ToolError::InvalidParams("Missing 'job_id' for job action".to_string()))?;

let result = self.mcp_client.call("linkedin.get_job", serde_json::json!({
"job_id": job_id
})).await?;

Ok(serde_json::json!({
"success": true,
"action": action,
"data": result
}))
}
"search" => {
let query = params
.get("query")
.and_then(|v| v.as_str())
.ok_or_else(|| ToolError::InvalidParams("Missing 'query' for search action".to_string()))?;

let result = self.mcp_client.call("linkedin.search", serde_json::json!({
"query": query,
"limit": limit
})).await?;

Ok(serde_json::json!({
"success": true,
"action": action,
"query": query,
"data": result
}))
}
_ => Err(ToolError::InvalidParams(format!("Unknown action: {}", action))),
}
}
}

pub struct WeChatReachTool {
mcp_client: McpClient,
#[allow(dead_code)]
config: ReachConfig,
}

impl Default for WeChatReachTool {
fn default() -> Self {
Self::new(ReachConfig::default())
}
}

impl WeChatReachTool {
pub fn new(config: ReachConfig) -> Self {
let mcp_client = McpClient::new(config.wechat_mcp_endpoint.clone(), config.social_timeout_ms);
Self { mcp_client, config }
}
}

#[async_trait]
impl Tool for WeChatReachTool {
fn name(&self) -> &str {
"wechat_reach"
}

fn description(&self) -> &str {
"Access WeChat Official Account articles and content via MCP bridge."
}

fn is_available(&self) -> bool {
self.mcp_client.is_reachable()
}

fn schema(&self) -> ToolSchema {
ToolSchema {
name: "wechat_reach".to_string(),
description: "Access WeChat Official Account data via MCP bridge".to_string(),
parameters: serde_json::json!({
"type": "object",
"properties": {
"action": {
"type": "string",
"enum": ["article", "search", "account"],
"description": "Action: article (read article), search (search articles), account (account info)"
},
"url": {
"type": "string",
"description": "Article URL for 'article' action"
},
"query": {
"type": "string",
"description": "Search query for 'search' action"
},
"account_id": {
"type": "string",
"description": "Official Account ID for 'account' action"
},
"limit": {
"type": "integer",
"description": "Number of results (default: 20)"
}
},
"required": ["action"]
}),
}
}

async fn execute(&self, params: serde_json::Value) -> Result<serde_json::Value, ToolError> {
let action = params
.get("action")
.and_then(|v| v.as_str())
.ok_or_else(|| ToolError::InvalidParams("Missing 'action' parameter".to_string()))?;

let limit = params
.get("limit")
.and_then(|v| v.as_u64())
.unwrap_or(20);

match action {
"article" => {
let url = params
.get("url")
.and_then(|v| v.as_str())
.ok_or_else(|| ToolError::InvalidParams("Missing 'url' for article action".to_string()))?;

let result = self.mcp_client.call("wechat.get_article", serde_json::json!({
"url": url
})).await?;

Ok(serde_json::json!({
"success": true,
"action": action,
"data": result
}))
}
"search" => {
let query = params
.get("query")
.and_then(|v| v.as_str())
.ok_or_else(|| ToolError::InvalidParams("Missing 'query' for search action".to_string()))?;

let result = self.mcp_client.call("wechat.search", serde_json::json!({
"query": query,
"limit": limit
})).await?;

Ok(serde_json::json!({
"success": true,
"action": action,
"query": query,
"data": result
}))
}
"account" => {
let account_id = params
.get("account_id")
.and_then(|v| v.as_str())
.ok_or_else(|| ToolError::InvalidParams("Missing 'account_id' for account action".to_string()))?;

let result = self.mcp_client.call("wechat.get_account", serde_json::json!({
"account_id": account_id
})).await?;

Ok(serde_json::json!({
"success": true,
"action": action,
"data": result
}))
}
_ => Err(ToolError::InvalidParams(format!("Unknown action: {}", action))),
}
}
}

pub struct BossZhipinReachTool {
mcp_client: McpClient,
#[allow(dead_code)]
config: ReachConfig,
}

impl Default for BossZhipinReachTool {
fn default() -> Self {
Self::new(ReachConfig::default())
}
}

impl BossZhipinReachTool {
pub fn new(config: ReachConfig) -> Self {
// Boss MCP often needs longer latency budget due to anti-bot challenge pages.
let boss_timeout_ms = config.social_timeout_ms.max(120_000);
let mcp_client = McpClient::new(config.boss_mcp_endpoint.clone(), boss_timeout_ms);
Self { mcp_client, config }
}

/// 业务结果封装。服务端在 cookie 缺失/失效时返回 status="auth_required"
/// (login_method="sms"),此时直接透传给 Agent,由 Agent 编排短信登录;
/// 否则包装为成功结果。`extra` 中的字段会并入成功响应顶层。
fn wrap_boss_result(&self, action: &str, result: serde_json::Value, extra: serde_json::Value) -> serde_json::Value {
    if result.get("status").and_then(|v| v.as_str()) == Some("auth_required") {
        let mut r = result;
        if let Some(obj) = r.as_object_mut() {
            obj.insert("action".to_string(), serde_json::Value::String(action.to_string()));
        }
        return r;
    }
    let mut base = serde_json::json!({ "success": true, "action": action, "data": result });
    if let (Some(b), Some(e)) = (base.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            b.insert(k.clone(), v.clone());
        }
    }
    base
}
}

#[async_trait]
impl Tool for BossZhipinReachTool {
fn name(&self) -> &str {
"boss_zhipin_reach"
}

fn description(&self) -> &str {
    "Access Boss Zhipin (BOSS直聘) for job searching, retrieving job/company details, and applying for jobs. Login uses phone number + SMS code in two steps: when a business call returns status=\"auth_required\" (login_method=\"sms\"), call action=\"login_send_sms\" to send the code (server uses the configured BOSS_PHONE), ask the user for the code they received, then call action=\"login_submit_sms\" with code=... ; on success retry the business action. QR-code scan via Feishu remains only as an automatic fallback when SMS hits a slider captcha."
}

fn is_available(&self) -> bool {
    self.mcp_client.is_reachable()
}
fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "boss_zhipin_reach".to_string(),
            description: "Access Boss Zhipin job data and perform recruitment actions via MCP bridge".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["search", "job", "company", "apply", "check_auth", "login_send_sms", "login_submit_sms", "get_qrcode", "wait_login"],
                        "description": "Action: search (search jobs), job (job detail), company (company info), apply (apply for job), check_auth (check login status), login_send_sms (send SMS code to BOSS_PHONE), login_submit_sms (submit the SMS code via 'code' param), get_qrcode (fallback: get QR code), wait_login (fallback: wait for scan login)"
                    },
                    "code": {
                        "type": "string",
                        "description": "SMS verification code for 'login_submit_sms' action (provided by the user)"
                    },
                    "phone": {
                        "type": "string",
                        "description": "Optional phone override for 'login_send_sms'; defaults to server BOSS_PHONE env"
                    },
                    "query": {
                        "type": "string",
                        "description": "Job search query for 'search' action"
                    },
                    "job_id": {
                        "type": "string",
                        "description": "Job ID for 'job' or 'apply' action"
                    },
                    "company_id": {
                        "type": "string",
                        "description": "Company ID for 'company' action"
                    },
                    "city": {
                        "type": "string",
                        "description": "City filter for search (e.g., '北京', '上海')"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Number of results (default: 20)"
                    },
                    "resume_id": {
                        "type": "string",
                        "description": "Optional Resume ID for 'apply' action"
                    },
                    "timeout": {
                        "type": "integer",
                        "description": "Timeout in seconds for 'wait_login' action (default: 120)"
                    }
                },
                "required": ["action"]
            }),
        }
    }

async fn execute(&self, params: serde_json::Value) -> Result<serde_json::Value, ToolError> {
    let action = params
        .get("action")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ToolError::InvalidParams("Missing 'action' parameter".to_string()))?;

    let limit = params
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(20);

    match action {
        "search" => {
            let query = params
            .get("query")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'query' for search action".to_string()))?;

        let city = params
            .get("city")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        // cookie 可空: 服务端会复用已缓存 cookie, 失效则返回 auth_required(sms)
        let cookie = self.config.boss_cookie.as_deref().unwrap_or("");
        let result = self.mcp_client.call("boss.search_jobs", serde_json::json!({
            "query": query,
            "city": city,
            "limit": limit,
            "cookie": cookie
        })).await?;

            Ok(self.wrap_boss_result(action, result, serde_json::json!({ "query": query })))
        }
                "job" => {
                    let job_id = params
                        .get("job_id")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| ToolError::InvalidParams("Missing 'job_id' for job action".to_string()))?;

                    let cookie = self.config.boss_cookie.as_deref().unwrap_or("");
                    let result = self.mcp_client.call("boss.get_job", serde_json::json!({
                        "job_id": job_id,
                        "cookie": cookie
                    })).await?;

                    Ok(self.wrap_boss_result(action, result, serde_json::json!({})))
                }
                "company" => {
                    let company_id = params
                        .get("company_id")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| ToolError::InvalidParams("Missing 'company_id' for company action".to_string()))?;

                    let cookie = self.config.boss_cookie.as_deref().unwrap_or("");
                    let result = self.mcp_client.call("boss.get_company", serde_json::json!({
                        "company_id": company_id,
                        "cookie": cookie
                    })).await?;

                    Ok(self.wrap_boss_result(action, result, serde_json::json!({})))
                }
                "apply" => {
                    let job_id = params
                        .get("job_id")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| ToolError::InvalidParams("Missing 'job_id' for apply action".to_string()))?;

                    let resume_id = params.get("resume_id").and_then(|v| v.as_str());

                    let cookie = self.config.boss_cookie.as_deref().unwrap_or("");
                    let result = self.mcp_client.call("boss.apply_job", serde_json::json!({
                        "job_id": job_id,
                        "resume_id": resume_id,
                        "cookie": cookie
                    })).await?;

                    Ok(self.wrap_boss_result(action, result, serde_json::json!({ "job_id": job_id })))
                }
                "check_auth" => {
                    let cookie = self.config.boss_cookie.as_deref().unwrap_or("");
                    let result = self.mcp_client.call("boss.check_auth", serde_json::json!({
                        "cookie": cookie
                    })).await?;

                    Ok(serde_json::json!({
                        "success": true,
                        "action": action,
                        "data": result
                    }))
                }
                "login_send_sms" => {
                    // 第一步: 服务端用 BOSS_PHONE 打开登录页并发送验证码
                    let mut call_params = serde_json::json!({});
                    if let Some(phone) = params.get("phone").and_then(|v| v.as_str()) {
                        call_params["phone"] = serde_json::Value::String(phone.to_string());
                    }
                    let result = self.mcp_client.call("boss.login_send_sms", call_params).await?;
                    Ok(self.wrap_boss_result(action, result, serde_json::json!({})))
                }
                "login_submit_sms" => {
                    // 第二步: 提交用户经飞书回复的验证码完成登录
                    let code = params
                        .get("code")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| ToolError::InvalidParams("Missing 'code' for login_submit_sms action".to_string()))?;
                    let result = self.mcp_client.call("boss.login_submit_sms", serde_json::json!({
                        "code": code
                    })).await?;
                    Ok(self.wrap_boss_result(action, result, serde_json::json!({})))
                }
        "get_qrcode" => {
            // Phase 17.5: 获取登录二维码 (Base64图片)
            let result = self.mcp_client.call("boss.get_qrcode", serde_json::json!({})).await?;

            // 检查是否已登录
            if let Some(is_login) = result.get("is_login").and_then(|v| v.as_bool()) {
                if is_login {
                    return Ok(serde_json::json!({
                        "success": true,
                        "action": action,
                        "status": "already_logged_in",
                        "message": "已登录，无需扫码"
                    }));
                }
            }

            // 返回二维码图片数据
            let qrcode_base64 = result.get("qrcode_base64").and_then(|v| v.as_str()).unwrap_or("");
            let image_type = result.get("image_type").and_then(|v| v.as_str()).unwrap_or("png");
            let description = result.get("description").and_then(|v| v.as_str()).unwrap_or("请使用Boss直聘APP扫描此二维码登录");

            Ok(serde_json::json!({
                "success": true,
                "action": action,
                "status": "qrcode_ready",
                "qrcode_image": {
                    "image_data": qrcode_base64,
                    "image_type": image_type,
                    "description": description
                },
                "note": "请使用 rustclaw-protocol Content::Image 发送此二维码到飞书"
            }))
        }
        "wait_login" => {
            // Phase 17.5: 等待扫码登录
            let timeout = params
                .get("timeout")
                .and_then(|v| v.as_u64())
                .unwrap_or(120) as i64;

            let result = self.mcp_client.call("boss.wait_login", serde_json::json!({
                "timeout": timeout
            })).await?;

            let success = result.get("success").and_then(|v| v.as_bool()).unwrap_or(false);
            let message = result.get("message").and_then(|v| v.as_str()).unwrap_or("");
            let cookie = result.get("cookie").and_then(|v| v.as_str()).unwrap_or("");

            if success {
                Ok(serde_json::json!({
                    "success": true,
                    "action": action,
                    "status": "login_success",
                    "message": message,
                    "cookie": cookie,
                    "note": "登录成功，返回了新 cookie，请更新 boss_cookie 配置"
                }))
            } else {
                Ok(serde_json::json!({
                    "success": false,
                    "action": action,
                    "status": "login_timeout",
                    "message": message
                }))
            }
        }
        _ => Err(ToolError::InvalidParams(format!("Unknown action: {}", action))),
    }
}
}
pub struct PodcastReachTool {
mcp_client: McpClient,
#[allow(dead_code)]
config: ReachConfig,
}

impl Default for PodcastReachTool {
fn default() -> Self {
Self::new(ReachConfig::default())
}
}

impl PodcastReachTool {
pub fn new(config: ReachConfig) -> Self {
let mcp_client = McpClient::new(config.podcast_mcp_endpoint.clone(), config.video_timeout_ms);
Self { mcp_client, config }
}
}

#[async_trait]
impl Tool for PodcastReachTool {
fn name(&self) -> &str {
"podcast_reach"
}

fn description(&self) -> &str {
"Access Xiaoyuzhou (小宇宙) podcast content and transcripts via MCP bridge."
}

fn is_available(&self) -> bool {
self.mcp_client.is_reachable()
}

fn schema(&self) -> ToolSchema {
ToolSchema {
name: "podcast_reach".to_string(),
description: "Access podcast data via MCP bridge".to_string(),
parameters: serde_json::json!({
"type": "object",
"properties": {
"action": {
"type": "string",
"enum": ["episode", "transcript", "search", "podcast"],
"description": "Action: episode (get episode), transcript (get transcript), search (search), podcast (podcast info)"
},
"episode_id": {
"type": "string",
"description": "Episode ID for 'episode' action"
},
"podcast_id": {
"type": "string",
"description": "Podcast ID for 'podcast' action"
},
"query": {
"type": "string",
"description": "Search query for 'search' action"
},
"limit": {
"type": "integer",
"description": "Number of results (default: 20)"
}
},
"required": ["action"]
}),
}
}

async fn execute(&self, params: serde_json::Value) -> Result<serde_json::Value, ToolError> {
let action = params
.get("action")
.and_then(|v| v.as_str())
.ok_or_else(|| ToolError::InvalidParams("Missing 'action' parameter".to_string()))?;

let limit = params
.get("limit")
.and_then(|v| v.as_u64())
.unwrap_or(20);

match action {
"episode" => {
let episode_id = params
.get("episode_id")
.and_then(|v| v.as_str())
.ok_or_else(|| ToolError::InvalidParams("Missing 'episode_id' for episode action".to_string()))?;

let result = self.mcp_client.call("podcast.get_episode", serde_json::json!({
"episode_id": episode_id
})).await?;

Ok(serde_json::json!({
"success": true,
"action": action,
"data": result
}))
}
"transcript" => {
let episode_id = params
.get("episode_id")
.and_then(|v| v.as_str())
.ok_or_else(|| ToolError::InvalidParams("Missing 'episode_id' for transcript action".to_string()))?;

let result = self.mcp_client.call("podcast.get_transcript", serde_json::json!({
"episode_id": episode_id
})).await?;

Ok(serde_json::json!({
"success": true,
"action": action,
"data": result
}))
}
"search" => {
let query = params
.get("query")
.and_then(|v| v.as_str())
.ok_or_else(|| ToolError::InvalidParams("Missing 'query' for search action".to_string()))?;

let result = self.mcp_client.call("podcast.search", serde_json::json!({
"query": query,
"limit": limit
})).await?;

Ok(serde_json::json!({
"success": true,
"action": action,
"query": query,
"data": result
}))
}
"podcast" => {
let podcast_id = params
.get("podcast_id")
.and_then(|v| v.as_str())
.ok_or_else(|| ToolError::InvalidParams("Missing 'podcast_id' for podcast action".to_string()))?;

let result = self.mcp_client.call("podcast.get_podcast", serde_json::json!({
"podcast_id": podcast_id
})).await?;

Ok(serde_json::json!({
"success": true,
"action": action,
"data": result
}))
}
_ => Err(ToolError::InvalidParams(format!("Unknown action: {}", action))),
}
}
}

// ---------------------------------------------------------------------------
// 实时天气与多天预报工具 (weather_reach — 免 API Key, Open-Meteo + wttr.in 双源回退)
// ---------------------------------------------------------------------------

pub struct WeatherReachTool {
    client: reqwest::Client,
    #[allow(dead_code)]
    config: ReachConfig,
}

impl Default for WeatherReachTool {
    fn default() -> Self {
        Self::new(ReachConfig::default())
    }
}

impl WeatherReachTool {
    pub fn new(config: ReachConfig) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(6))
            .timeout(std::time::Duration::from_millis(config.web_timeout_ms.min(15_000)))
            .user_agent("RustClaw/0.55")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { client, config }
    }
}

/// WMO 天气代码 → 自然中文天气现象描述。
pub fn wmo_weather_desc_zh(code: i64) -> &'static str {
    match code {
        0 => "晴",
        1 => "大部晴朗",
        2 => "多云",
        3 => "阴",
        45 | 48 => "雾",
        51 => "轻微毛毛雨",
        53 => "毛毛雨",
        55 => "较强毛毛雨",
        56 | 57 => "冻毛毛雨",
        61 => "小雨",
        63 => "中雨",
        65 => "大雨",
        66 | 67 => "冻雨",
        71 => "小雪",
        73 => "中雪",
        75 => "大雪",
        77 => "雪粒",
        80 => "小阵雨",
        81 => "中阵雨",
        82 => "强阵雨",
        85 | 86 => "阵雪",
        95 => "雷阵雨",
        96 | 99 => "雷阵雨伴冰雹",
        _ => "未知天气",
    }
}

/// 解析类似 `"广东佛山"` / `"广东省佛山市"` / `"佛山"` 的中文地名,拆出可选省区提示与核心城市名。
fn split_cn_region_and_city(raw: &str) -> (Option<String>, String) {
    let trimmed = raw.trim();
    const PROVINCES: &[&str] = &[
        "黑龙江", "内蒙古", "广东", "广西", "湖南", "湖北", "河南", "河北", "山东", "山西",
        "江苏", "浙江", "福建", "江西", "安徽", "四川", "云南", "贵州", "陕西", "甘肃",
        "青海", "海南", "台湾", "辽宁", "吉林", "新疆", "西藏", "宁夏", "北京", "上海",
        "天津", "重庆", "香港", "澳门",
    ];
    for prov in PROVINCES {
        if let Some(rest) = trimmed.strip_prefix(prov) {
            let rest = rest
                .trim_start_matches('省')
                .trim_start_matches("自治区")
                .trim_start_matches("特别行政区")
                .trim();
            if !rest.is_empty() {
                return (Some((*prov).to_string()), rest.to_string());
            }
        }
    }
    (None, trimmed.to_string())
}

/// 对 Open-Meteo Geocoding 候选地点打分:
/// 确保 `"佛山"` 命中广东佛山市 (PPLA2, 904万人口),绝不误选同名乡镇 (PPLA4/PPL)。
pub fn rank_geocode_candidate(item: &serde_json::Value, region_hint: Option<&str>) -> i64 {
    let pop = item.get("population").and_then(|v| v.as_i64()).unwrap_or(0);
    let feature = item.get("feature_code").and_then(|v| v.as_str()).unwrap_or("");
    let feature_bonus: i64 = match feature {
        "PPLC" => 5_000_000,  // 首都
        "PPLA" => 3_000_000,  // 省会/直辖市
        "PPLA2" => 2_000_000, // 地级市 (如佛山市)
        "PPLA3" => 800_000,   // 区/县级市 (如顺德区)
        "ADM1" | "ADM2" | "ADM3" => 600_000,
        "PPLA4" | "PPL" => 0,
        _ => 100_000,
    };
    let region_bonus: i64 = match region_hint {
        Some(hint) if !hint.is_empty() => {
            let a1 = item.get("admin1").and_then(|v| v.as_str()).unwrap_or("");
            let a2 = item.get("admin2").and_then(|v| v.as_str()).unwrap_or("");
            let country = item.get("country").and_then(|v| v.as_str()).unwrap_or("");
            if a1.contains(hint) || a2.contains(hint) || country.contains(hint) {
                20_000_000
            } else {
                -5_000_000
            }
        }
        _ => 0,
    };
    pop + feature_bonus + region_bonus
}

fn percent_encode_query(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[async_trait]
impl Tool for WeatherReachTool {
    fn name(&self) -> &str {
        "weather_reach"
    }

    fn description(&self) -> &str {
        "Query real-time weather conditions (temperature, feels-like, humidity, wind, precipitation) and multi-day forecast for any city worldwide (supports Chinese & English city names like '佛山', '广东佛山', '北京', 'Tokyo'). Free, fast, no API key needed — ALWAYS use this tool for weather queries."
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "weather_reach".to_string(),
            description: "Get real-time weather and 1-7 day forecast for any city (e.g. '佛山', '深圳', '北京', 'Seattle')".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "location": {
                        "type": "string",
                        "description": "City or district name (e.g. '佛山', '广东佛山', '顺德', '北京', 'Tokyo')"
                    },
                    "days": {
                        "type": "integer",
                        "description": "Forecast days from 1 to 7 (default: 5)"
                    }
                },
                "required": ["location"]
            }),
        }
    }

    async fn execute(&self, params: serde_json::Value) -> Result<serde_json::Value, ToolError> {
        let raw_location = params
            .get("location")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'location' parameter".to_string()))?;
        let days = params
            .get("days")
            .and_then(|v| v.as_u64())
            .unwrap_or(5)
            .clamp(1, 7);

        let (region_hint, core_city) = split_cn_region_and_city(raw_location);
        let has_cjk = !core_city.is_ascii();
        let mut variants = vec![core_city.clone()];
        if has_cjk
            && !["市", "区", "县", "省", "州", "旗", "盟"]
                .iter()
                .any(|suf| core_city.ends_with(suf))
        {
            variants.insert(0, format!("{}市", core_city));
            variants.push(format!("{}区", core_city));
        }

        // 并发查询地名候选并择优定位
        let geo_futs = variants.iter().map(|name| {
            let url = format!(
                "https://geocoding-api.open-meteo.com/v1/search?name={}&count=10&language=zh&format=json",
                percent_encode_query(name)
            );
            let client = self.client.clone();
            async move {
                let resp = client.get(&url).send().await.ok()?;
                if !resp.status().is_success() {
                    return None;
                }
                resp.json::<serde_json::Value>().await.ok()
            }
        });
        let geo_responses = futures_util::future::join_all(geo_futs).await;
        let mut candidates: Vec<serde_json::Value> = Vec::new();
        for resp in geo_responses.into_iter().flatten() {
            if let Some(arr) = resp.get("results").and_then(|v| v.as_array()) {
                candidates.extend(arr.iter().cloned());
            }
        }

        candidates.sort_by_key(|c| std::cmp::Reverse(rank_geocode_candidate(c, region_hint.as_deref())));

        if let Some(best) = candidates.first() {
            if let (Some(lat), Some(lon)) = (
                best.get("latitude").and_then(|v| v.as_f64()),
                best.get("longitude").and_then(|v| v.as_f64()),
            ) {
                let forecast_url = format!(
                    "https://api.open-meteo.com/v1/forecast?latitude={}&longitude={}&current=temperature_2m,relative_humidity_2m,apparent_temperature,precipitation,weather_code,wind_speed_10m&daily=weather_code,temperature_2m_max,temperature_2m_min,precipitation_sum,precipitation_probability_max&timezone=auto&forecast_days={}",
                    lat, lon, days
                );
                if let Ok(resp) = self.client.get(&forecast_url).send().await {
                    if resp.status().is_success() {
                        if let Ok(fc) = resp.json::<serde_json::Value>().await {
                            let cur = &fc["current"];
                            let cur_code = cur["weather_code"].as_i64().unwrap_or(-1);
                            let mut daily_items = Vec::new();
                            if let Some(dates) = fc["daily"]["time"].as_array() {
                                for (i, d) in dates.iter().enumerate() {
                                    let d_code = fc["daily"]["weather_code"]
                                        .get(i)
                                        .and_then(|v| v.as_i64())
                                        .unwrap_or(-1);
                                    daily_items.push(serde_json::json!({
                                        "date": d.as_str().unwrap_or(""),
                                        "weather": wmo_weather_desc_zh(d_code),
                                        "temp_max_c": fc["daily"]["temperature_2m_max"].get(i),
                                        "temp_min_c": fc["daily"]["temperature_2m_min"].get(i),
                                        "precipitation_mm": fc["daily"]["precipitation_sum"].get(i),
                                        "precipitation_probability_percent": fc["daily"]["precipitation_probability_max"].get(i),
                                    }));
                                }
                            }
                            return Ok(serde_json::json!({
                                "success": true,
                                "source": "open-meteo",
                                "resolved_location": {
                                    "name": best["name"],
                                    "admin1": best["admin1"],
                                    "admin2": best["admin2"],
                                    "country": best["country"],
                                    "latitude": lat,
                                    "longitude": lon,
                                    "timezone": fc["timezone"],
                                },
                                "current": {
                                    "observation_time": cur["time"],
                                    "weather": wmo_weather_desc_zh(cur_code),
                                    "temperature_c": cur["temperature_2m"],
                                    "feels_like_c": cur["apparent_temperature"],
                                    "humidity_percent": cur["relative_humidity_2m"],
                                    "wind_speed_kmh": cur["wind_speed_10m"],
                                    "precipitation_mm": cur["precipitation"],
                                },
                                "daily_forecast": daily_items,
                            }));
                        }
                    }
                }
            }
        }

        // 回退: wttr.in JSON 接口
        let wttr_url = format!(
            "https://wttr.in/{}?format=j1&lang=zh",
            percent_encode_query(&core_city)
        );
        let resp = self
            .client
            .get(&wttr_url)
            .send()
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("Weather query failed: {}", e)))?;
        if !resp.status().is_success() {
            return Err(ToolError::ExecutionFailed(format!(
                "Weather service HTTP error: {}",
                resp.status()
            )));
        }
        let data: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("Weather parse error: {}", e)))?;
        Ok(serde_json::json!({
            "success": true,
            "source": "wttr.in",
            "query": raw_location,
            "current": data.pointer("/current_condition/0").cloned().unwrap_or_default(),
            "daily_forecast": data.get("weather").cloned().unwrap_or_default(),
        }))
    }
}

// ---------------------------------------------------------------------------
// 全网与新闻搜索工具 (search_reach — 开箱即用多引擎融合: Tavily/Brave/Exa/SearXNG + 免Key多源RSS)
// ---------------------------------------------------------------------------

pub struct SearchReachTool {
    client: reqwest::Client,
    config: ReachConfig,
}

impl Default for SearchReachTool {
    fn default() -> Self {
        Self::new(ReachConfig::default())
    }
}

/// 解包搜索引擎跳转链接 (如 Bing News `apiclick.aspx?...&url=https%3a%2f%2f...`) 为真实原文 URL。
pub fn unwrap_search_redirect_url(raw_url: &str) -> String {
    if let Ok(parsed) = url::Url::parse(raw_url) {
        if parsed.path().contains("apiclick.aspx") || parsed.path().contains("/url") {
            for (k, v) in parsed.query_pairs() {
                if (k == "url" || k == "q" || k == "uddg")
                    && (v.starts_with("http://") || v.starts_with("https://"))
                {
                    return v.into_owned();
                }
            }
        }
    }
    raw_url.to_string()
}

/// 过滤搜索引擎偶发返回的登录壳/空白壳 URL。
fn is_noise_search_url(url: &str, title: &str) -> bool {
    let u = url.to_ascii_lowercase();
    let t = title.trim().to_ascii_lowercase();
    u.contains("/auth/login")
        || u.contains("accounts.google.com")
        || u == "https://chatgpt.com/"
        || u == "https://chatgpt.com"
        || t.is_empty()
}

/// 若模型传入了口语化中文句子 (如 `"查一下gpt 6.3是否已经发布"`),提取去口语前缀后的高信噪比检索词。
fn clean_conversational_query(raw: &str) -> String {
    let mut s = raw.trim();
    for prefix in [
        "请帮我查一下", "帮我查一下", "请查一下", "查一下", "帮我搜索", "搜索一下",
        "帮我查查", "查查", "请问", "查询", "查",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            let rest = rest.trim();
            if rest.chars().count() >= 3 {
                s = rest;
                break;
            }
        }
    }
    let mut owned = s.to_string();
    for suffix in ["是否已经发布", "有没有发布", "发布了吗", "怎么样了", "如何"] {
        if owned.ends_with(suffix) && owned.chars().count() > suffix.chars().count() + 2 {
            // 保留实体 + "发布/release" 关键语义,去掉疑问虚词
            if suffix.contains("发布") {
                owned = format!("{} 发布 release", owned.trim_end_matches(suffix).trim());
            }
            break;
        }
    }
    owned.trim().trim_matches(|c: char| matches!(c, '?' | '？' | '。' | '!')).to_string()
}

/// 当中文检索词同时包含英文科技实体/模型版本号时 (如 `"查gpt 6.3是否已经发布"` / `"Claude 4.5 评测"`),
/// 自动提炼高信噪比的纯英文并行检索词 (如 `"gpt 6.3 release"` / `"Claude 4.5 benchmark"`),
/// 让英文一手科技信源也能被同时检索命中。
pub fn expand_bilingual_tech_query(raw: &str) -> Option<String> {
    let has_cjk = raw.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c));
    if !has_cjk {
        return None;
    }
    let cleaned = clean_conversational_query(raw);
    let mut ascii_tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    for ch in cleaned.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | '+') {
            current.push(ch);
        } else if !current.is_empty() {
            let trimmed = current.trim_matches(|c: char| matches!(c, '.' | '-' | '_'));
            if !trimmed.is_empty() {
                ascii_tokens.push(trimmed.to_string());
            }
            current.clear();
        }
    }
    if !current.is_empty() {
        let trimmed = current.trim_matches(|c: char| matches!(c, '.' | '-' | '_'));
        if !trimmed.is_empty() {
            ascii_tokens.push(trimmed.to_string());
        }
    }
    // 至少包含一个英文字母实体 (排除纯数字如 "2026年12月")
    if !ascii_tokens
        .iter()
        .any(|t| t.chars().any(|c| c.is_ascii_alphabetic()))
    {
        return None;
    }

    const INTENT_MAP: &[(&str, &str)] = &[
        ("发布", "release"),
        ("上线", "launch"),
        ("更新", "update"),
        ("新特性", "features"),
        ("提升", "improvements"),
        ("价格", "pricing"),
        ("定价", "pricing"),
        ("评测", "benchmark"),
        ("跑分", "benchmark"),
        ("对比", "comparison"),
        ("开源", "open source"),
        ("文档", "documentation"),
        ("漏洞", "vulnerability"),
    ];
    for (zh, en) in INTENT_MAP {
        if raw.contains(zh)
            && !ascii_tokens
                .iter()
                .any(|t| t.eq_ignore_ascii_case(en))
        {
            ascii_tokens.push((*en).to_string());
        }
    }

    let expanded = ascii_tokens.join(" ");
    (expanded.len() >= 3).then_some(expanded)
}

/// 拆分查询词为用于相关性打分的 token 列表 (保留形如 `6.3` 的版本号、英文词与中文二元词组)。
fn extract_query_scoring_tokens(query: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let lower = query.to_lowercase();
    let mut ascii_buf = String::new();
    let mut cjk_buf: Vec<char> = Vec::new();

    let flush_ascii = |buf: &mut String, out: &mut Vec<String>| {
        let t = buf.trim_matches(|c: char| matches!(c, '.' | '-' | '_'));
        if t.len() >= 2 && !matches!(t, "the" | "and" | "for" | "with" | "how" | "what") {
            out.push(t.to_string());
        }
        buf.clear();
    };
    let flush_cjk = |buf: &mut Vec<char>, out: &mut Vec<String>| {
        if buf.len() == 2 {
            out.push(buf.iter().collect());
        } else if buf.len() > 2 {
            for win in buf.windows(2) {
                let bi: String = win.iter().collect();
                if !matches!(bi.as_str(), "是否" | "已经" | "一下" | "什么" | "怎么" | "如何") {
                    out.push(bi);
                }
            }
        }
        buf.clear();
    };

    for ch in lower.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-') {
            flush_cjk(&mut cjk_buf, &mut tokens);
            ascii_buf.push(ch);
        } else if ('\u{4e00}'..='\u{9fff}').contains(&ch) {
            flush_ascii(&mut ascii_buf, &mut tokens);
            cjk_buf.push(ch);
        } else {
            flush_ascii(&mut ascii_buf, &mut tokens);
            flush_cjk(&mut cjk_buf, &mut tokens);
        }
    }
    flush_ascii(&mut ascii_buf, &mut tokens);
    flush_cjk(&mut cjk_buf, &mut tokens);
    tokens.sort();
    tokens.dedup();
    tokens
}

/// 对搜索候选条目进行多维相关性打分 (关键词覆盖 + 版本号精确命中 + 摘要信息密度 + 可直抓原文 URL 加权)。
pub fn score_search_item(
    query: &str,
    expanded_en: Option<&str>,
    title: &str,
    snippet: &str,
    url: &str,
    published: Option<&str>,
) -> i64 {
    let mut tokens = extract_query_scoring_tokens(query);
    if let Some(en) = expanded_en {
        for t in extract_query_scoring_tokens(en) {
            if !tokens.contains(&t) {
                tokens.push(t);
            }
        }
    }

    let title_lower = title.to_lowercase();
    let snippet_lower = snippet.to_lowercase();
    let url_lower = url.to_ascii_lowercase();
    // 把 "gpt-6.3" / "gpt 6.3" 归一化比较辅助字符串
    let title_norm = title_lower.replace('-', " ");
    let snippet_norm = snippet_lower.replace('-', " ");

    let mut score: i64 = 0;
    for tok in &tokens {
        let is_version = tok.contains('.') && tok.chars().any(|c| c.is_ascii_digit());
        let title_weight = if is_version { 65 } else { 35 };
        let snippet_weight = if is_version { 25 } else { 12 };

        if title_lower.contains(tok) || title_norm.contains(tok) {
            score += title_weight;
        } else if url_lower.contains(&tok.replace('.', "-")) || url_lower.contains(tok) {
            score += title_weight / 2;
        }
        if snippet_lower.contains(tok) || snippet_norm.contains(tok) {
            score += snippet_weight;
        }
    }

    if snippet.chars().count() >= 60 {
        score += 10;
    }
    if !url_lower.contains("news.google.com/rss/articles") {
        score += 12;
    }
    if published.is_some_and(|p| !p.trim().is_empty()) {
        score += 5;
    }
    score
}

/// 解析 Google Gemini `generateContent` + `google_search` Grounding 响应:
/// 返回 `(grounded_answer, web_search_queries, Vec<(title, url, supporting_snippet)>)`。
pub fn parse_gemini_grounding_response(
    json: &serde_json::Value,
) -> Option<(String, Vec<String>, Vec<(String, String, String)>)> {
    let candidate = json.pointer("/candidates/0")?;
    let mut answer_parts: Vec<&str> = Vec::new();
    if let Some(parts) = candidate.pointer("/content/parts").and_then(|v| v.as_array()) {
        for part in parts {
            // 跳过 Gemini 内部思考分片 (thought: true)
            if part.get("thought").and_then(|v| v.as_bool()).unwrap_or(false) {
                continue;
            }
            if let Some(txt) = part.get("text").and_then(|v| v.as_str()) {
                if !txt.trim().is_empty() {
                    answer_parts.push(txt.trim());
                }
            }
        }
    }
    let answer = answer_parts.join("\n").trim().to_string();

    let meta = candidate.get("groundingMetadata");
    let queries: Vec<String> = meta
        .and_then(|m| m.get("webSearchQueries"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|q| q.as_str().map(str::trim))
                .filter(|q| !q.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    // 按 chunk 下标聚合 groundingSupports 里的证据原句,赋予每条引用真实的支撑摘要
    let mut chunk_support_texts: HashMap<usize, Vec<String>> = HashMap::new();
    if let Some(supports) = meta
        .and_then(|m| m.get("groundingSupports"))
        .and_then(|v| v.as_array())
    {
        for sup in supports {
            let seg_text = sup
                .pointer("/segment/text")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            if seg_text.is_empty() {
                continue;
            }
            if let Some(indices) = sup.get("groundingChunkIndices").and_then(|v| v.as_array()) {
                for idx in indices.iter().filter_map(|v| v.as_u64()) {
                    let entry = chunk_support_texts.entry(idx as usize).or_default();
                    if entry.len() < 3 && !entry.iter().any(|s| s == seg_text) {
                        entry.push(seg_text.to_string());
                    }
                }
            }
        }
    }

    let mut citations: Vec<(String, String, String)> = Vec::new();
    if let Some(chunks) = meta
        .and_then(|m| m.get("groundingChunks"))
        .and_then(|v| v.as_array())
    {
        for (idx, ch) in chunks.iter().enumerate() {
            if let Some(web) = ch.get("web") {
                let Some(uri) = web
                    .get("uri")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|u| !u.is_empty())
                else {
                    continue;
                };
                let title = web
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .unwrap_or(uri)
                    .to_string();
                let snippet = chunk_support_texts
                    .remove(&idx)
                    .map(|v| v.join(" "))
                    .unwrap_or_default();
                citations.push((title, uri.to_string(), snippet));
            }
        }
    }

    if answer.is_empty() && citations.is_empty() {
        None
    } else {
        Some((answer, queries, citations))
    }
}

/// 纯算术计算当前 UTC+8 东八区日期字符串 (`YYYY-MM-DD`),无需额外引入时间库依赖。
fn current_beijing_ymd() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
        + 8 * 3600;
    let z = secs.div_euclid(86_400) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02}", year, m, d)
}

#[derive(Clone, Debug, Serialize)]
struct SearchItem {
    title: String,
    url: String,
    snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    published: Option<String>,
    source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_excerpt: Option<String>,
}

impl SearchReachTool {
    pub fn new(config: ReachConfig) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(6))
            .timeout(std::time::Duration::from_millis(config.social_timeout_ms.min(20_000)))
            .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { client, config }
    }

    fn tavily_key(&self) -> Option<String> {
        self.config
            .tavily_api_key
            .clone()
            .or_else(|| std::env::var("TAVILY_API_KEY").ok())
            .filter(|s| !s.trim().is_empty())
    }

    fn brave_key(&self) -> Option<String> {
        self.config
            .brave_api_key
            .clone()
            .or_else(|| std::env::var("BRAVE_API_KEY").ok())
            .filter(|s| !s.trim().is_empty())
    }

    fn exa_key(&self) -> Option<String> {
        self.config
            .exa_api_key
            .clone()
            .or_else(|| std::env::var("EXA_API_KEY").ok())
            .filter(|s| !s.trim().is_empty())
    }

    fn searxng_base(&self) -> Option<String> {
        self.config
            .searxng_url
            .clone()
            .or_else(|| std::env::var("SEARXNG_URL").ok())
            .filter(|s| !s.trim().is_empty())
    }

    fn gemini_grounding_credentials(&self) -> Option<(String, String, String)> {
        let key = self
            .config
            .gemini_api_key
            .clone()
            .or_else(|| std::env::var("GEMINI_API_KEY").ok())
            .or_else(|| std::env::var("GOOGLE_API_KEY").ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())?;
        let base = self
            .config
            .gemini_base_url
            .clone()
            .or_else(|| std::env::var("GEMINI_BASE_URL").ok())
            .map(|s| {
                let t = s.trim().trim_end_matches('/');
                t.strip_suffix("/v1beta/openai")
                    .or_else(|| t.strip_suffix("/openai"))
                    .or_else(|| t.strip_suffix("/v1beta"))
                    .unwrap_or(t)
                    .to_string()
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "https://generativelanguage.googleapis.com".to_string());
        let model = self
            .config
            .gemini_grounding_model
            .clone()
            .or_else(|| std::env::var("GEMINI_GROUNDING_MODEL").ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "gemini-2.5-flash".to_string());
        Some((key, base, model))
    }

    /// 调用 Google Gemini 原生 `google_search` Grounding 接口执行服务端 AI 检索与事实核验。
    /// 内置 429 (30s) / 401-403 (300s) 熔断冷却: 免费额度受限时零延迟降级到内置多源检索,不拖慢响应。
    async fn search_via_gemini_grounding(
        &self,
        api_key: &str,
        base_url: &str,
        primary_model: &str,
        query: &str,
        limit: usize,
    ) -> Option<(Option<String>, Vec<String>, Vec<SearchItem>)> {
        static GROUNDING_COOLDOWN: std::sync::OnceLock<
            RwLock<HashMap<String, std::time::Instant>>,
        > = std::sync::OnceLock::new();
        let cooldowns = GROUNDING_COOLDOWN.get_or_init(|| RwLock::new(HashMap::new()));
        let cooldown_key = format!("{}|{}", base_url, &api_key[..api_key.len().min(8)]);
        if let Some(until) = cooldowns.read().get(&cooldown_key).copied() {
            if std::time::Instant::now() < until {
                return None;
            }
        }

        let today = current_beijing_ymd();
        let mut candidate_models = vec![primary_model.to_string()];
        if primary_model != "gemini-2.5-flash" {
            candidate_models.push("gemini-2.5-flash".to_string());
        }

        for (attempt_idx, model_raw) in candidate_models.iter().enumerate() {
            let model_id = model_raw.strip_prefix("models/").unwrap_or(model_raw);
            let url = format!(
                "{}/v1beta/models/{}:generateContent",
                base_url.trim_end_matches('/'),
                model_id
            );
            let body = serde_json::json!({
                "systemInstruction": {
                    "parts": [{
                        "text": format!(
                            "Today is {} (UTC+8). Always verify facts via Google Search before answering. Provide an accurate, concise factual synthesis with exact release dates, version numbers, and key details.",
                            today
                        )
                    }]
                },
                "contents": [{
                    "role": "user",
                    "parts": [{ "text": query }]
                }],
                "tools": [{ "google_search": {} }],
                "generationConfig": {
                    "temperature": 0.1,
                    "maxOutputTokens": 1024
                }
            });

            let Ok(Ok(resp)) = tokio::time::timeout(
                std::time::Duration::from_secs(12),
                self.client
                    .post(&url)
                    .header("x-goog-api-key", api_key)
                    .header("Content-Type", "application/json")
                    .json(&body)
                    .send(),
            )
            .await
            else {
                return None;
            };

            let status = resp.status().as_u16();
            if status == 429 {
                cooldowns.write().insert(
                    cooldown_key,
                    std::time::Instant::now() + std::time::Duration::from_secs(30),
                );
                return None;
            }
            if status == 401 || status == 403 {
                cooldowns.write().insert(
                    cooldown_key,
                    std::time::Instant::now() + std::time::Duration::from_secs(300),
                );
                return None;
            }
            // 若首选轻量模型不支持 google_search 工具 (400/404),自动切 gemini-2.5-flash 重试一次
            if (status == 400 || status == 404) && attempt_idx + 1 < candidate_models.len() {
                continue;
            }
            if !(200..300).contains(&status) {
                return None;
            }

            let Ok(json) = resp.json::<serde_json::Value>().await else {
                return None;
            };
            let Some((answer, search_queries, citations)) = parse_gemini_grounding_response(&json)
            else {
                return None;
            };

            let mut seen = std::collections::HashSet::new();
            let items: Vec<SearchItem> = citations
                .into_iter()
                .filter(|(_, u, _)| seen.insert(u.clone()))
                .take(limit)
                .map(|(title, url, snippet)| SearchItem {
                    title,
                    url,
                    snippet,
                    published: None,
                    source: "gemini_grounding".to_string(),
                    content_excerpt: None,
                })
                .collect();

            return Some(((!answer.is_empty()).then_some(answer), search_queries, items));
        }

        None
    }

    async fn search_via_tavily(
        &self,
        api_key: &str,
        query: &str,
        topic: &str,
        limit: usize,
    ) -> Option<(Option<String>, Vec<SearchItem>)> {
        let body = serde_json::json!({
            "api_key": api_key,
            "query": query,
            "topic": if topic == "news" { "news" } else { "general" },
            "search_depth": "basic",
            "include_answer": true,
            "max_results": limit,
        });
        let resp = self
            .client
            .post("https://api.tavily.com/search")
            .json(&body)
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let json: serde_json::Value = resp.json().await.ok()?;
        let answer = json
            .get("answer")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let items: Vec<SearchItem> = json
            .get("results")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .take(limit)
                    .filter_map(|r| {
                        let url = r.get("url")?.as_str()?.to_string();
                        let title = r.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        let snippet = r.get("content").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        let published = r
                            .get("published_date")
                            .and_then(|v| v.as_str())
                            .map(str::to_owned);
                        Some(SearchItem {
                            title,
                            url,
                            snippet,
                            published,
                            source: "tavily".to_string(),
                            content_excerpt: None,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        if items.is_empty() && answer.is_none() {
            None
        } else {
            Some((answer, items))
        }
    }

    async fn search_via_brave(&self, api_key: &str, query: &str, limit: usize) -> Option<Vec<SearchItem>> {
        let url = format!(
            "https://api.search.brave.com/res/v1/web/search?q={}&count={}",
            percent_encode_query(query),
            limit.min(20)
        );
        let resp = self
            .client
            .get(&url)
            .header("X-Subscription-Token", api_key)
            .header("Accept", "application/json")
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let json: serde_json::Value = resp.json().await.ok()?;
        let items: Vec<SearchItem> = json
            .pointer("/web/results")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .take(limit)
                    .filter_map(|r| {
                        let url = r.get("url")?.as_str()?.to_string();
                        let title = html_to_clean_text(r.get("title").and_then(|v| v.as_str()).unwrap_or(""));
                        let snippet = html_to_clean_text(r.get("description").and_then(|v| v.as_str()).unwrap_or(""));
                        let published = r.get("age").and_then(|v| v.as_str()).map(str::to_owned);
                        Some(SearchItem {
                            title,
                            url,
                            snippet,
                            published,
                            source: "brave".to_string(),
                            content_excerpt: None,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        (!items.is_empty()).then_some(items)
    }

    async fn search_via_exa(
        &self,
        api_key: &str,
        query: &str,
        category: Option<&str>,
        limit: usize,
    ) -> Option<Vec<SearchItem>> {
        // 关键修复: 必须请求 contents.text + highlights,否则 Exa 只返回裸标题与 URL、无正文摘要!
        let mut body = serde_json::json!({
            "query": query,
            "numResults": limit,
            "useAutoprompt": true,
            "contents": {
                "text": { "maxCharacters": 1500 },
                "highlights": true
            }
        });
        if let Some(cat) = category {
            body["category"] = serde_json::Value::String(cat.to_string());
        }
        let resp = self
            .client
            .post("https://api.exa.ai/search")
            .header("x-api-key", api_key)
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let json: serde_json::Value = resp.json().await.ok()?;
        let items: Vec<SearchItem> = json
            .get("results")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .take(limit)
                    .filter_map(|r| {
                        let url = r.get("url")?.as_str()?.to_string();
                        let title = r.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        let highlights = r
                            .get("highlights")
                            .and_then(|v| v.as_array())
                            .map(|hs| {
                                hs.iter()
                                    .filter_map(|h| h.as_str())
                                    .collect::<Vec<_>>()
                                    .join(" ... ")
                            })
                            .unwrap_or_default();
                        let text = r.get("text").and_then(|v| v.as_str()).unwrap_or("");
                        let snippet = if !highlights.is_empty() {
                            highlights
                        } else {
                            text.chars().take(500).collect()
                        };
                        let published = r
                            .get("publishedDate")
                            .and_then(|v| v.as_str())
                            .map(str::to_owned);
                        Some(SearchItem {
                            title,
                            url,
                            snippet,
                            published,
                            source: "exa".to_string(),
                            content_excerpt: (!text.is_empty())
                                .then(|| text.chars().take(1200).collect()),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        (!items.is_empty()).then_some(items)
    }

    async fn search_via_searxng(&self, base: &str, query: &str, limit: usize) -> Option<Vec<SearchItem>> {
        let url = format!(
            "{}/search?q={}&format=json",
            base.trim_end_matches('/'),
            percent_encode_query(query)
        );
        let resp = self.client.get(&url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let json: serde_json::Value = resp.json().await.ok()?;
        let items: Vec<SearchItem> = json
            .get("results")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .take(limit)
                    .filter_map(|r| {
                        let url = r.get("url")?.as_str()?.to_string();
                        let title = r.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        let snippet = r.get("content").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        let published = r.get("publishedDate").and_then(|v| v.as_str()).map(str::to_owned);
                        Some(SearchItem {
                            title,
                            url,
                            snippet,
                            published,
                            source: "searxng".to_string(),
                            content_excerpt: None,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        (!items.is_empty()).then_some(items)
    }

    async fn fetch_rss_search_source(
        &self,
        url: &str,
        cookie: Option<&str>,
        source_tag: &str,
        timeout_ms: u64,
    ) -> Vec<SearchItem> {
        let mut req = self.client.get(url);
        if let Some(c) = cookie {
            req = req.header("Cookie", c);
        }
        let Ok(Ok(resp)) =
            tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), req.send()).await
        else {
            return Vec::new();
        };
        if !resp.status().is_success() {
            return Vec::new();
        }
        let Ok(bytes) = resp.bytes().await else {
            return Vec::new();
        };
        let Ok(feed) = feed_rs::parser::parse(&bytes[..]) else {
            return Vec::new();
        };

        feed.entries
            .into_iter()
            .filter_map(|entry| {
                let raw_link = entry.links.first()?.href.clone();
                let clean_url = unwrap_search_redirect_url(&raw_link);
                let title = entry
                    .title
                    .map(|t| html_to_clean_text(&t.content))
                    .unwrap_or_default();
                if is_noise_search_url(&clean_url, &title) {
                    return None;
                }
                let snippet = entry
                    .summary
                    .map(|s| html_to_clean_text(&s.content))
                    .unwrap_or_default();
                let published = entry.published.map(|d| format!("{}", d));
                Some(SearchItem {
                    title,
                    url: clean_url,
                    snippet,
                    published,
                    source: source_tag.to_string(),
                    content_excerpt: None,
                })
            })
            .collect()
    }

    /// 内置免 API Key 多源并发搜索引擎 (带中英双语自动扩展 + 相关性多维重排):
    /// 并发聚合 Bing News RSS + Google News RSS (中文 & 英文科技扩展流) + Bing Web RSS。
    async fn search_zero_key_multi(&self, query: &str, limit: usize) -> Vec<SearchItem> {
        let cleaned = clean_conversational_query(query);
        let q = if cleaned.is_empty() { query } else { &cleaned };
        let enc = percent_encode_query(q);
        let expanded_en = expand_bilingual_tech_query(query);

        let bing_news_url = format!("https://www.bing.com/news/search?q={}&format=rss", enc);
        let bing_web_url = format!("https://www.bing.com/search?q={}&format=rss", enc);
        let cn_bing_web_url = format!("https://cn.bing.com/search?q={}&format=rss", enc);
        let google_news_url = format!(
            "https://news.google.com/rss/search?q={}&hl=zh-CN&gl=CN&ceid=CN:zh-Hans",
            enc
        );

        let en_fut = async {
            let Some(ref en_q) = expanded_en else {
                return Vec::new();
            };
            let en_enc = percent_encode_query(en_q);
            let en_bing_news =
                format!("https://www.bing.com/news/search?q={}&format=rss", en_enc);
            let en_google_news = format!(
                "https://news.google.com/rss/search?q={}&hl=en-US&gl=US&ceid=US:en",
                en_enc
            );
            let (mut a, b) = tokio::join!(
                self.fetch_rss_search_source(
                    &en_bing_news,
                    Some("_EDGE_S=mkt=en-us"),
                    "bing_news_en",
                    5_000,
                ),
                self.fetch_rss_search_source(&en_google_news, None, "google_news_en", 3_500),
            );
            a.extend(b);
            a
        };

        let (bing_news, google_news, bing_web, cn_bing_web, en_extra) = tokio::join!(
            self.fetch_rss_search_source(
                &bing_news_url,
                Some("_EDGE_S=mkt=en-us"),
                "bing_news",
                5_000,
            ),
            self.fetch_rss_search_source(&google_news_url, None, "google_news", 3_500),
            self.fetch_rss_search_source(
                &bing_web_url,
                Some("_EDGE_S=mkt=en-us"),
                "bing_web",
                5_000,
            ),
            self.fetch_rss_search_source(&cn_bing_web_url, None, "cn_bing_web", 5_000),
            en_fut,
        );

        let mut deduped: Vec<(usize, SearchItem)> = Vec::new();
        let mut seen_urls = std::collections::HashSet::new();
        let mut seen_titles = std::collections::HashSet::new();

        for (orig_idx, item) in en_extra
            .into_iter()
            .chain(bing_news)
            .chain(google_news)
            .chain(cn_bing_web)
            .chain(bing_web)
            .enumerate()
        {
            let norm_url = item.url.trim_end_matches('/').to_ascii_lowercase();
            let norm_title = item.title.to_lowercase();
            if seen_urls.contains(&norm_url) || seen_titles.contains(&norm_title) {
                continue;
            }
            seen_urls.insert(norm_url);
            seen_titles.insert(norm_title);
            deduped.push((orig_idx, item));
        }

        // 按查询词相关性 + 版本号精确命中 + 原文可抓取性重排,同分保留原始引擎排名
        deduped.sort_by(|(idx_a, a), (idx_b, b)| {
            let sa = score_search_item(
                q,
                expanded_en.as_deref(),
                &a.title,
                &a.snippet,
                &a.url,
                a.published.as_deref(),
            );
            let sb = score_search_item(
                q,
                expanded_en.as_deref(),
                &b.title,
                &b.snippet,
                &b.url,
                b.published.as_deref(),
            );
            sb.cmp(&sa).then_with(|| idx_a.cmp(idx_b))
        });

        deduped
            .into_iter()
            .take(limit)
            .map(|(_, item)| item)
            .collect()
    }
}

#[async_trait]
impl Tool for SearchReachTool {
    fn name(&self) -> &str {
        "search_reach"
    }

    fn description(&self) -> &str {
        "Search the live web and latest news articles by keywords or natural-language queries (works out-of-the-box without API keys; uses Tavily/Brave/Exa/SearXNG if configured, otherwise multi-source Bing News + Google News + Web search). ALWAYS call this tool to verify recent releases (e.g., GPT 6.3), current events, news, or facts beyond training memory."
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "search_reach".to_string(),
            description: "Live web & news search (supports Chinese and English queries; optional top-article full-text excerpt)".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Search keywords (e.g. 'OpenAI GPT 6.3 release' or '佛山 最新新闻'). Prefer concise keywords over full conversational sentences."
                    },
                    "topic": {
                        "type": "string",
                        "enum": ["general", "news"],
                        "description": "Search topic: 'news' for recent releases/events, 'general' for broad web info (default: 'news' for time-sensitive queries)"
                    },
                    "num_results": {
                        "type": "integer",
                        "description": "Maximum number of results to return (default: 8, max: 15)"
                    },
                    "include_content": {
                        "type": "boolean",
                        "description": "Fetch readable full-text excerpts from the top 2 result URLs in one turn (default: true)"
                    },
                    "category": {
                        "type": "string",
                        "enum": ["company", "research paper", "news", "github", "tweet", "personal site", "pdf"],
                        "description": "Optional Exa category filter when Exa backend is active"
                    }
                },
                "required": ["query"]
            }),
        }
    }

    /// 内置免 Key 多源搜索兜底,始终可用!
    fn is_available(&self) -> bool {
        true
    }

    async fn execute(&self, params: serde_json::Value) -> Result<serde_json::Value, ToolError> {
        let query = params
            .get("query")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'query' parameter".to_string()))?;

        let num_results = params
            .get("num_results")
            .and_then(|v| v.as_u64())
            .unwrap_or(8)
            .clamp(1, 15) as usize;
        let topic = params
            .get("topic")
            .and_then(|v| v.as_str())
            .unwrap_or("general");
        let include_content = params
            .get("include_content")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let category = params.get("category").and_then(|v| v.as_str());

        let mut direct_answer: Option<String> = None;
        let mut grounding_queries: Vec<String> = Vec::new();
        let mut backend_used = "builtin_multi_rss";
        let mut items: Vec<SearchItem> = Vec::new();

        if let Some(key) = self.tavily_key() {
            if let Some((ans, res)) = self.search_via_tavily(&key, query, topic, num_results).await {
                direct_answer = ans;
                items = res;
                backend_used = "tavily";
            }
        }
        if items.is_empty() && direct_answer.is_none() {
            if let Some(key) = self.brave_key() {
                if let Some(res) = self.search_via_brave(&key, query, num_results).await {
                    items = res;
                    backend_used = "brave";
                }
            }
        }
        if items.is_empty() && direct_answer.is_none() {
            if let Some(key) = self.exa_key() {
                if let Some(res) = self.search_via_exa(&key, query, category, num_results).await {
                    items = res;
                    backend_used = "exa";
                }
            }
        }
        if items.is_empty() && direct_answer.is_none() {
            if let Some(base) = self.searxng_base() {
                if let Some(res) = self.search_via_searxng(&base, query, num_results).await {
                    items = res;
                    backend_used = "searxng";
                }
            }
        }
        // Google Gemini 原生服务端 Search Grounding: 复用 Gemini 凭据直连 Google 搜索索引,
        // 即使主推理循环降级到 NVIDIA Nemotron 也能享受 Google 原生 AI 检索与引用核验!
        if items.is_empty() && direct_answer.is_none() {
            if let Some((g_key, g_base, g_model)) = self.gemini_grounding_credentials() {
                if let Some((ans, queries, grounded_items)) = self
                    .search_via_gemini_grounding(&g_key, &g_base, &g_model, query, num_results)
                    .await
                {
                    direct_answer = ans;
                    grounding_queries = queries;
                    items = grounded_items;
                    backend_used = "gemini_google_grounding";
                }
            }
        }
        if items.is_empty() && direct_answer.is_none() {
            items = self.search_zero_key_multi(query, num_results).await;
            backend_used = "builtin_multi_rss";
        } else if backend_used == "gemini_google_grounding" && items.is_empty() {
            // 若 Grounding 给出了核验结论但未附带 chunk 链接,补充多源 RSS 直达链接供阅读溯源
            items = self.search_zero_key_multi(query, num_results.min(4)).await;
        }

        // 对前 2 条带直接原文链接的结果并发抓取正文摘录 (若已有 Grounding 综述则跳过额外抓取以显著降低延迟)
        if include_content && direct_answer.is_none() && !items.is_empty() {
            let enrich_indices: Vec<usize> = items
                .iter()
                .enumerate()
                .filter(|(_, it)| {
                    it.content_excerpt.is_none()
                        && !it.url.contains("news.google.com/rss/articles")
                        && !it.url.contains("vertexaisearch.cloud.google.com")
                        && validate_public_http_url(&it.url).is_ok()
                })
                .take(2)
                .map(|(i, _)| i)
                .collect();

            let enrich_futs = enrich_indices.iter().map(|&idx| {
                let url = items[idx].url.clone();
                let client = self.client.clone();
                let jina_ep = self.config.web_endpoint.clone();
                async move {
                    let res = fetch_webpage_readable(&client, &jina_ep, &url, 4_500).await;
                    (idx, res.ok().map(|(txt, _)| txt.chars().take(1200).collect::<String>()))
                }
            });
            for (idx, excerpt) in futures_util::future::join_all(enrich_futs).await {
                if let Some(ex) = excerpt.filter(|s| !s.is_empty()) {
                    items[idx].content_excerpt = Some(ex);
                }
            }
        }

        let mut out = serde_json::json!({
            "success": true,
            "query": query,
            "backend": backend_used,
            "answer": direct_answer,
            "count": items.len(),
            "results": items,
        });
        if !grounding_queries.is_empty() {
            out["web_search_queries"] = serde_json::json!(grounding_queries);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolRegistry;

    #[test]
    fn test_web_reach_tool_schema() {
        let tool = WebReachTool::default();
        assert_eq!(tool.name(), "web_reach");
        let schema = tool.schema();
        assert!(schema.parameters.is_object());
    }

    #[test]
    fn test_video_reach_tool_schema() {
        let tool = VideoReachTool::default();
        assert_eq!(tool.name(), "video_reach");
        let schema = tool.schema();
        assert!(schema.parameters.is_object());
    }

    #[test]
    fn test_github_reach_tool_schema() {
        let tool = GitHubReachTool::default();
        assert_eq!(tool.name(), "github_reach");
        let schema = tool.schema();
        assert!(schema.parameters.is_object());
    }

    #[test]
    fn test_feed_reach_tool_schema() {
        let tool = FeedReachTool::default();
        assert_eq!(tool.name(), "feed_reach");
        let schema = tool.schema();
        assert!(schema.parameters.is_object());
    }

    #[test]
    fn test_twitter_reach_tool_schema() {
        let tool = TwitterReachTool::default();
        assert_eq!(tool.name(), "twitter_reach");
        let schema = tool.schema();
        assert!(schema.parameters.is_object());
    }

    #[test]
    fn test_reddit_reach_tool_schema() {
        let tool = RedditReachTool::default();
        assert_eq!(tool.name(), "reddit_reach");
        let schema = tool.schema();
        assert!(schema.parameters.is_object());
    }

    #[test]
    fn test_weibo_reach_tool_schema() {
        let tool = WeiboReachTool::default();
        assert_eq!(tool.name(), "weibo_reach");
        let schema = tool.schema();
        assert!(schema.parameters.is_object());
    }

    #[test]
    fn test_rate_limit_config_default() {
        let config = RateLimitConfig::default();
        assert_eq!(config.requests_per_minute, 30);
        assert_eq!(config.burst_capacity, 10);
    }

    #[test]
    fn test_rate_limiter_manager_creation() {
        let manager = RateLimiterManager::default();
        assert!(manager.limiters.read().is_empty());
    }

    #[test]
    fn test_rate_limiter_manager_get_or_create() {
        let manager = RateLimiterManager::default();
        
        let _limiter1 = manager.get_or_create("reddit");
        let _limiter2 = manager.get_or_create("reddit");
        
        assert_eq!(manager.limiters.read().len(), 1);
    }

    #[test]
    fn test_rate_limiter_manager_platform_configs() {
        let manager = RateLimiterManager::default();
        
        let reddit_config = manager.get_platform_config("reddit");
        assert_eq!(reddit_config.requests_per_minute, 60);
        assert_eq!(reddit_config.burst_capacity, 20);
        
        let twitter_config = manager.get_platform_config("twitter");
        assert_eq!(twitter_config.requests_per_minute, 30);
        assert_eq!(twitter_config.burst_capacity, 10);
        
        let unknown_config = manager.get_platform_config("unknown");
        assert_eq!(unknown_config.requests_per_minute, 30);
        assert_eq!(unknown_config.burst_capacity, 10);
    }

    #[test]
    fn test_rate_limiter_check() {
        let manager = RateLimiterManager::new(RateLimitConfig {
            requests_per_minute: 10,
            burst_capacity: 5,
        });
        
        for _ in 0..5 {
            assert!(manager.check_rate_limit("test").is_ok());
        }
    }

    #[test]
    fn test_reach_config_default() {
        let config = ReachConfig::default();
        assert_eq!(config.web_endpoint, "https://r.jina.ai");
        assert_eq!(config.web_timeout_ms, 30000);
        assert_eq!(config.social_timeout_ms, 30000);
    }

#[test]
fn test_register_reach_tools() {
let registry = ToolRegistry::new();
register_reach_tools(&registry, None);

assert!(registry.get("web_reach").is_some());
assert!(registry.get("video_reach").is_some());
assert!(registry.get("github_reach").is_some());
assert!(registry.get("feed_reach").is_some());
assert!(registry.get("twitter_reach").is_some());
assert!(registry.get("reddit_reach").is_some());
assert!(registry.get("weibo_reach").is_some());
assert!(registry.get("xhs_reach").is_some());
assert!(registry.get("douyin_reach").is_some());
assert!(registry.get("search_reach").is_some());
assert!(registry.get("linkedin_reach").is_some());
assert!(registry.get("wechat_reach").is_some());
assert!(registry.get("boss_zhipin_reach").is_some());
assert!(registry.get("podcast_reach").is_some());
}

    #[test]
    fn test_mcp_client_creation() {
        let client = McpClient::new("http://127.0.0.1:8080".to_string(), 30000);
        assert_eq!(client.endpoint, "http://127.0.0.1:8080");
    }

    #[test]
    fn test_xhs_reach_tool_schema() {
        let tool = XhsReachTool::default();
        assert_eq!(tool.name(), "xhs_reach");
        let schema = tool.schema();
        assert!(schema.parameters.is_object());
    }

    #[test]
    fn test_douyin_reach_tool_schema() {
        let tool = DouyinReachTool::default();
        assert_eq!(tool.name(), "douyin_reach");
        let schema = tool.schema();
        assert!(schema.parameters.is_object());
    }

#[test]
fn test_search_reach_tool_schema() {
let tool = SearchReachTool::default();
assert_eq!(tool.name(), "search_reach");
let schema = tool.schema();
assert!(schema.parameters.is_object());
}

#[test]
fn test_linkedin_reach_tool_schema() {
let tool = LinkedInReachTool::default();
assert_eq!(tool.name(), "linkedin_reach");
let schema = tool.schema();
assert!(schema.parameters.is_object());
}

#[test]
fn test_wechat_reach_tool_schema() {
let tool = WeChatReachTool::default();
assert_eq!(tool.name(), "wechat_reach");
let schema = tool.schema();
assert!(schema.parameters.is_object());
}

#[test]
fn test_boss_zhipin_reach_tool_schema() {
let tool = BossZhipinReachTool::default();
assert_eq!(tool.name(), "boss_zhipin_reach");
let schema = tool.schema();
assert!(schema.parameters.is_object());
}

#[test]
fn test_podcast_reach_tool_schema() {
let tool = PodcastReachTool::default();
assert_eq!(tool.name(), "podcast_reach");
let schema = tool.schema();
assert!(schema.parameters.is_object());
}

#[test]
fn test_reach_config_mcp_fields() {
let config = ReachConfig::default();
assert_eq!(config.mcp_endpoint, "http://127.0.0.1:8080");
assert_eq!(config.linkedin_mcp_endpoint, "http://127.0.0.1:8081");
assert_eq!(config.wechat_mcp_endpoint, "http://127.0.0.1:8082");
assert_eq!(config.boss_mcp_endpoint, "http://127.0.0.1:8083");
assert_eq!(config.podcast_mcp_endpoint, "http://127.0.0.1:8084");
assert!(config.exa_api_key.is_none());
}

#[test]
fn test_register_reach_tools_phase14() {
let registry = ToolRegistry::new();
register_reach_tools(&registry, None);
assert!(registry.get("linkedin_reach").is_some());
assert!(registry.get("wechat_reach").is_some());
assert!(registry.get("boss_zhipin_reach").is_some());
assert!(registry.get("podcast_reach").is_some());
}

#[test]
fn test_reach_config_xhs_image_defaults() {
let c = ReachConfig::default();
assert_eq!(c.xhs_mcp_endpoint, "http://127.0.0.1:8085");
assert!(c.xhs_cookie.is_none());
assert!(c.image_gen_base_url.is_none());
assert!(c.image_gen_api_key.is_none());
}

#[test]
fn test_register_includes_image_gen() {
let registry = ToolRegistry::new();
register_reach_tools(&registry, None);
assert!(registry.get("image_gen").is_some());
assert!(registry.get("xhs_reach").is_some());
}

#[test]
fn test_xhs_publish_requires_images() {
let tool = XhsReachTool::default();
let rt = tokio::runtime::Runtime::new().unwrap();
let res = rt.block_on(tool.execute(serde_json::json!({ "action": "publish", "title": "t" })));
assert!(res.is_err(), "publish without image_paths should error");
}

#[test]
fn test_image_gen_requires_config() {
let tool = ImageGenTool::default();
let rt = tokio::runtime::Runtime::new().unwrap();
let res = rt.block_on(tool.execute(serde_json::json!({ "prompt": "a cat" })));
assert!(res.is_err(), "image_gen without base_url/api_key should error");
}

#[test]
fn test_g4_image_gen_availability() {
    use crate::Tool;
    // 未配置 → 不可用
    assert!(!ImageGenTool::default().is_available());
    // 配齐 base_url + api_key → 可用
    let cfg = ReachConfig {
        image_gen_base_url: Some("https://api.example.com/v1".to_string()),
        image_gen_api_key: Some("sk-x".to_string()),
        ..ReachConfig::default()
    };
    assert!(ImageGenTool::new(cfg).is_available());
}

#[test]
fn test_g4_search_and_weather_reach_always_available() {
    use crate::Tool;
    // search_reach 与 weather_reach 具备免 Key 内置后端,开箱即可用
    assert!(SearchReachTool::default().is_available());
    assert!(WeatherReachTool::default().is_available());
    let cfg = ReachConfig { exa_api_key: Some("exa-x".to_string()), ..ReachConfig::default() };
    assert!(SearchReachTool::new(cfg).is_available());
}

#[test]
fn test_g4_available_schemas_filters_unconfigured() {
    // 默认配置下,未配置凭据的 image_gen 与未启动本地服务的 MCP 工具不应进入 LLM schema,
    // 而核心信息工具 search_reach / weather_reach / web_reach 必须始终在场。
    let reg = crate::ToolRegistry::new();
    register_reach_tools(&reg, None);
    let all = reg.list().len();
    let available = reg.available_schemas().len();
    assert!(available < all, "available ({}) should be fewer than all ({})", available, all);
    let avail_names: Vec<String> = reg.available_schemas().into_iter().map(|s| s.name).collect();
    assert!(!avail_names.contains(&"image_gen".to_string()));
    assert!(avail_names.contains(&"search_reach".to_string()));
    assert!(avail_names.contains(&"weather_reach".to_string()));
    assert!(avail_names.contains(&"web_reach".to_string()));
}

#[test]
fn test_unwrap_bing_redirect_and_html_cleaner() {
    let bing_link = "http://www.bing.com/news/apiclick.aspx?ref=FexRss&url=https%3a%2f%2fmashable.com%2ftech%2fopenai-releases-gpt-6-3-astra&mkt=en-us";
    assert_eq!(
        unwrap_search_redirect_url(bing_link),
        "https://mashable.com/tech/openai-releases-gpt-6-3-astra"
    );

    let html = "<html><head><style>body{color:red}</style><script>alert(1)</script></head><body><h1>GPT&nbsp;6.3</h1><p>Released &amp; live.</p></body></html>";
    let clean = html_to_clean_text(html);
    assert!(clean.contains("GPT 6.3"));
    assert!(clean.contains("Released & live."));
    assert!(!clean.contains("alert(1)"));
    assert!(!clean.contains("color:red"));
}

#[test]
fn test_foshan_geocode_ranking_prefers_prefecture_city_over_village() {
    let village = serde_json::json!({
        "name": "佛山",
        "admin1": "云南",
        "feature_code": "PPLA4",
        "population": 0
    });
    let city = serde_json::json!({
        "name": "佛山市",
        "admin1": "广东",
        "feature_code": "PPLA2",
        "population": 9042509
    });
    assert!(rank_geocode_candidate(&city, None) > rank_geocode_candidate(&village, None));
    assert!(rank_geocode_candidate(&city, Some("广东")) > rank_geocode_candidate(&village, Some("广东")));
    assert_eq!(wmo_weather_desc_zh(3), "阴");
}

#[test]
fn test_bilingual_tech_query_expansion_and_reranking() {
    assert_eq!(
        expand_bilingual_tech_query("查gpt 6.3是否已经发布"),
        Some("gpt 6.3 release".to_string())
    );
    assert_eq!(
        expand_bilingual_tech_query("Claude 4.5 评测"),
        Some("Claude 4.5 benchmark".to_string())
    );
    assert_eq!(expand_bilingual_tech_query("佛山最近天气如何"), None);
    assert_eq!(expand_bilingual_tech_query("OpenAI GPT 6.3 release"), None);

    let exact_hit = score_search_item(
        "gpt 6.3 发布 release",
        Some("gpt 6.3 release"),
        "OpenAI releases GPT-6.3 Astra with native audio-video reasoning",
        "OpenAI officially launched GPT-6.3 Astra on December 11, 2026 with persistent mode.",
        "https://techcrunch.com/2026/12/11/openai-gpt-6-3-astra",
        Some("2026-12-11T18:00:00Z"),
    );
    let stale_hit = score_search_item(
        "gpt 6.3 发布 release",
        Some("gpt 6.3 release"),
        "A look back at GPT-5 capabilities",
        "General overview of older OpenAI models.",
        "https://news.google.com/rss/articles/CBMi123",
        None,
    );
    assert!(
        exact_hit > stale_hit + 80,
        "exact version match ({}) should score far above generic hit ({})",
        exact_hit,
        stale_hit
    );
}

#[tokio::test]
async fn test_gemini_grounding_parser_and_mock_server() {
    use crate::Tool;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let sample = serde_json::json!({
        "candidates": [{
            "content": {
                "role": "model",
                "parts": [
                    { "thought": true, "text": "internal search reasoning" },
                    { "text": "OpenAI released GPT-6.3 Astra on December 11, 2026." }
                ]
            },
            "groundingMetadata": {
                "webSearchQueries": ["OpenAI GPT 6.3 release date", "GPT-6.3 Astra"],
                "groundingChunks": [
                    { "web": { "uri": "https://openai.com/index/gpt-6-3", "title": "Introducing GPT-6.3 Astra" } },
                    { "web": { "uri": "https://www.theverge.com/openai-gpt-6-3", "title": "OpenAI launches GPT-6.3" } }
                ],
                "groundingSupports": [
                    {
                        "segment": { "text": "OpenAI released GPT-6.3 Astra on December 11, 2026." },
                        "groundingChunkIndices": [0, 1]
                    }
                ]
            }
        }]
    });

    let (ans, queries, citations) =
        parse_gemini_grounding_response(&sample).expect("should parse grounding response");
    assert_eq!(ans, "OpenAI released GPT-6.3 Astra on December 11, 2026.");
    assert!(!ans.contains("internal search reasoning"));
    assert_eq!(queries.len(), 2);
    assert_eq!(citations.len(), 2);
    assert_eq!(citations[0].0, "Introducing GPT-6.3 Astra");
    assert!(citations[0].2.contains("December 11, 2026"));

    // 启动本地单次 HTTP 桩验证 SearchReachTool -> gemini_google_grounding 全链路
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body_str = sample.to_string();
    tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body_str.len(),
                body_str
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let cfg = ReachConfig {
        gemini_api_key: Some("test-grounding-key".to_string()),
        gemini_base_url: Some(format!("http://{}/v1beta/openai", addr)),
        gemini_grounding_model: Some("gemini-4-hydrogen".to_string()),
        ..ReachConfig::default()
    };
    let tool = SearchReachTool::new(cfg);
    let out = tool
        .execute(serde_json::json!({
            "query": "查gpt 6.3是否已经发布",
            "include_content": false
        }))
        .await
        .expect("grounded search should succeed");

    assert_eq!(out["backend"], "gemini_google_grounding");
    assert!(out["answer"]
        .as_str()
        .unwrap()
        .contains("GPT-6.3 Astra"));
    assert_eq!(out["count"], 2);
    assert_eq!(out["results"][0]["source"], "gemini_grounding");
    assert_eq!(out["web_search_queries"][0], "OpenAI GPT 6.3 release date");
}

#[tokio::test]
#[ignore]
async fn test_live_smoke_search_and_weather() {
    use crate::Tool;

    let reg = ToolRegistry::new();
    reg.register_all_tools();
    let avail: Vec<String> = reg.available_schemas().into_iter().map(|s| s.name).collect();
    println!("=== ACTIVE LLM TOOLS ({}) ===\n{:?}\n", avail.len(), avail);

    let weather_tool = WeatherReachTool::default();
    let weather_res = weather_tool
        .execute(serde_json::json!({ "location": "佛山", "days": 5 }))
        .await
        .expect("weather_reach should succeed");
    println!(
        "=== WEATHER FOSHAN ===\n{}\n",
        serde_json::to_string_pretty(&weather_res).unwrap()
    );
    assert_eq!(weather_res["resolved_location"]["admin1"], "广东");
    assert_eq!(weather_res["resolved_location"]["name"], "佛山市");

    let search_tool = SearchReachTool::default();
    let search_res = search_tool
        .execute(serde_json::json!({
            "query": "查gpt 6.3是否已经发布",
            "topic": "news",
            "num_results": 5,
            "include_content": true
        }))
        .await
        .expect("search_reach should succeed");
    println!(
        "=== SEARCH GPT 6.3 ===\n{}\n",
        serde_json::to_string_pretty(&search_res).unwrap()
    );
    assert!(search_res["count"].as_u64().unwrap_or(0) > 0);
}
}
