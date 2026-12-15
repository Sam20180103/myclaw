//! A6: 三维细粒度边界权限矩阵 (`PermissionEngine`) 与会话级作用域授权缓存 (`SessionPermissionCache`)。
//!
//! 三个正交判定维度:
//! 1. **文件工作区边界**: 工作区内路径 (`workspace_files`, 默认 `Allow`) vs 工作区外路径 (`non_workspace_files`, 默认 `Ask` 或 `Deny`)
//! 2. **命令前缀与网络域名**: 基于安全子命令拆解的 `command_allowlist` / `command_denylist` 与 URL Host `network_domain_allowlist` / `network_domain_denylist`
//! 3. **会话级 `"Always Allow"` 授权缓存**: 按 `(session_key, scope_key)` 缓存同类授权；
//!    **安全硬底线**: `dyn_skill_*` 动态生成代码工具永不可缓存豁免，每次调用强制人工审批 (`ForceAsk`)。

use crate::{is_extra_allowed_path, SKILL_TOOL_PREFIX};
use parking_lot::RwLock;
use rustclaw_config::PermissionPolicyConfig;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoundaryAction {
    Allow,
    Ask,
    Deny,
}

impl BoundaryAction {
    pub fn from_opt_str(s: Option<&str>, default: Self) -> Self {
        match s.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("allow") => Self::Allow,
            Some("ask") => Self::Ask,
            Some("deny") => Self::Deny,
            _ => default,
        }
    }
}

/// 审批裁决结果（支持单次放行与当前会话同作用域免审缓存）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    AllowOnce,
    AllowForSession,
    Deny,
}

impl ApprovalDecision {
    pub fn is_approved(self) -> bool {
        matches!(self, Self::AllowOnce | Self::AllowForSession)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionVerdict {
    /// 明确放行（甚至可豁免常规 `shell_exec` 默认审批，例如命中了安全的 `command_allowlist`）
    ExplicitAllow,
    /// 交由常规 `ToolPolicy` 继续判定
    Pass,
    /// 触发边界询问（携带可缓存的细粒度 `scope_key` 与原因）
    Ask { scope: String, reason: String },
    /// 强制逐次询问（不可使用或写入会话缓存，如 `dyn_skill_*`）
    ForceAsk { reason: String },
    /// 明确拒绝
    Deny { reason: String },
}

#[derive(Debug, Clone)]
pub struct PermissionEngine {
    pub workspace_root: Option<PathBuf>,
    pub workspace_files: BoundaryAction,
    pub non_workspace_files: BoundaryAction,
    pub command_allowlist: Vec<String>,
    pub command_denylist: Vec<String>,
    pub network_domain_allowlist: Vec<String>,
    pub network_domain_denylist: Vec<String>,
}

impl Default for PermissionEngine {
    fn default() -> Self {
        Self {
            workspace_root: None,
            workspace_files: BoundaryAction::Allow,
            non_workspace_files: BoundaryAction::Allow,
            command_allowlist: Vec::new(),
            command_denylist: Vec::new(),
            network_domain_allowlist: Vec::new(),
            network_domain_denylist: Vec::new(),
        }
    }
}

impl PermissionEngine {
    /// 以指定工作区根目录启用边界守护（工作区内默认 `Allow`，工作区外默认 `Ask`）。
    pub fn with_workspace_boundary(workspace_root: impl Into<PathBuf>) -> Self {
        let root = workspace_root.into();
        let canon = std::fs::canonicalize(&root).unwrap_or(root);
        Self {
            workspace_root: Some(canon),
            workspace_files: BoundaryAction::Allow,
            non_workspace_files: BoundaryAction::Ask,
            ..Self::default()
        }
    }

    pub fn from_config(cfg: &PermissionPolicyConfig, workspace_root: Option<PathBuf>) -> Self {
        let has_explicit_file_rule =
            cfg.workspace_files.is_some() || cfg.non_workspace_files.is_some();
        let default_non_ws = if has_explicit_file_rule {
            BoundaryAction::Ask
        } else {
            BoundaryAction::Allow
        };
        let canon_ws = workspace_root.map(|r| std::fs::canonicalize(&r).unwrap_or(r));
        Self {
            workspace_root: canon_ws,
            workspace_files: BoundaryAction::from_opt_str(
                cfg.workspace_files.as_deref(),
                BoundaryAction::Allow,
            ),
            non_workspace_files: BoundaryAction::from_opt_str(
                cfg.non_workspace_files.as_deref(),
                default_non_ws,
            ),
            command_allowlist: cfg.command_allowlist.clone(),
            command_denylist: cfg.command_denylist.clone(),
            network_domain_allowlist: cfg.network_domain_allowlist.clone(),
            network_domain_denylist: cfg.network_domain_denylist.clone(),
        }
    }

    /// 计算一次工具调用的细粒度授权作用域键（用于 `"Always Allow"` 会话缓存）。
    pub fn compute_scope_key(&self, qualified_tool_name: &str, args: &Value) -> String {
        if qualified_tool_name == "shell_exec" {
            if let Some(cmd) = args.get("command").and_then(|v| v.as_str()) {
                let prefix = extract_command_prefix_scope(cmd);
                return format!("command:{prefix}");
            }
        }
        if is_file_tool(qualified_tool_name) {
            if let Some(p) = args.get("path").and_then(|v| v.as_str()) {
                let resolved = self.resolve_candidate_path(p);
                let dir = resolved
                    .parent()
                    .map(|d| d.to_string_lossy().to_string())
                    .unwrap_or_else(|| resolved.to_string_lossy().to_string());
                return format!("path:{dir}");
            }
        }
        if let Some(url_str) = args.get("url").and_then(|v| v.as_str()) {
            if let Ok(parsed) = url::Url::parse(url_str) {
                if let Some(host) = parsed.host_str() {
                    return format!("domain:{}", host.to_ascii_lowercase());
                }
            }
        }
        format!("tool:{qualified_tool_name}")
    }

    /// 对工具调用做三维边界判定。
    pub fn evaluate(&self, qualified_tool_name: &str, args: &Value) -> PermissionVerdict {
        // 安全硬底线：动态生成代码工具 `dyn_skill_*` 永远 ForceAsk，不可被任何白名单或会话缓存豁免！
        if qualified_tool_name.starts_with(SKILL_TOOL_PREFIX) {
            return PermissionVerdict::ForceAsk {
                reason: "dynamic generated skill requires per-call human approval".to_string(),
            };
        }

        // 1. 命令前缀维度 (`shell_exec` / `shell_inspect`)
        if matches!(qualified_tool_name, "shell_exec" | "shell_inspect") {
            if let Some(cmd) = args.get("command").and_then(|v| v.as_str()) {
                // 黑名单检查（含复合链式子命令）
                let segments = split_shell_subcommands(cmd);
                for seg in &segments {
                    let norm = normalize_whitespace(seg);
                    for denied in &self.command_denylist {
                        let d_norm = normalize_whitespace(denied);
                        if !d_norm.is_empty() && prefix_word_matches(&norm, &d_norm) {
                            return PermissionVerdict::Deny {
                                reason: format!(
                                    "command '{}' denied by command_denylist rule '{}'",
                                    norm, d_norm
                                ),
                            };
                        }
                    }
                }
                // 白名单免审检查：若不含反引号/`$(` 命令替换且每一段链式子命令均命中 command_allowlist，则显式免审放行
                if !self.command_allowlist.is_empty()
                    && !cmd.contains('`')
                    && !cmd.contains("$(")
                    && !segments.is_empty()
                {
                    let all_allowed = segments.iter().all(|seg| {
                        let norm = normalize_whitespace(seg);
                        self.command_allowlist.iter().any(|allow| {
                            let a_norm = normalize_whitespace(allow);
                            !a_norm.is_empty() && prefix_word_matches(&norm, &a_norm)
                        })
                    });
                    if all_allowed {
                        return PermissionVerdict::ExplicitAllow;
                    }
                }
            }
        }

        // 2. 网络域名维度（任何含 `url` 参数的工具，如 `web_reach` / `feed_reach`）
        if let Some(url_str) = args.get("url").and_then(|v| v.as_str()) {
            if let Ok(parsed) = url::Url::parse(url_str) {
                if let Some(host) = parsed.host_str() {
                    let host_lower = host.to_ascii_lowercase();
                    if self
                        .network_domain_denylist
                        .iter()
                        .any(|d| domain_matches(&host_lower, d))
                    {
                        return PermissionVerdict::Deny {
                            reason: format!(
                                "domain '{}' is blocked by network_domain_denylist",
                                host_lower
                            ),
                        };
                    }
                    if !self.network_domain_allowlist.is_empty()
                        && !self
                            .network_domain_allowlist
                            .iter()
                            .any(|d| domain_matches(&host_lower, d))
                    {
                        return PermissionVerdict::Ask {
                            scope: format!("domain:{host_lower}"),
                            reason: format!(
                                "domain '{}' is outside network_domain_allowlist",
                                host_lower
                            ),
                        };
                    }
                }
            }
        }

        // 3. 文件工作区边界维度
        if is_file_tool(qualified_tool_name) {
            if let Some(ref ws_root) = self.workspace_root {
                if let Some(raw_path) = args.get("path").and_then(|v| v.as_str()) {
                    let target = self.resolve_candidate_path(raw_path);
                    let in_workspace =
                        target.starts_with(ws_root) || is_extra_allowed_path(&target);
                    let action = if in_workspace {
                        self.workspace_files
                    } else {
                        self.non_workspace_files
                    };
                    match action {
                        BoundaryAction::Allow => return PermissionVerdict::Pass,
                        BoundaryAction::Deny => {
                            return PermissionVerdict::Deny {
                                reason: format!(
                                    "path '{}' denied by workspace boundary policy",
                                    raw_path
                                ),
                            }
                        }
                        BoundaryAction::Ask => {
                            let scope = self.compute_scope_key(qualified_tool_name, args);
                            return PermissionVerdict::Ask {
                                scope,
                                reason: format!(
                                    "path '{}' is outside workspace '{}'",
                                    raw_path,
                                    ws_root.display()
                                ),
                            };
                        }
                    }
                }
            }
        }

        PermissionVerdict::Pass
    }

    fn resolve_candidate_path(&self, raw: &str) -> PathBuf {
        let p = Path::new(raw);
        let abs = if p.is_absolute() {
            p.to_path_buf()
        } else if let Some(ref ws) = self.workspace_root {
            ws.join(p)
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(p)
        };
        if let Ok(canon) = std::fs::canonicalize(&abs) {
            return canon;
        }
        // 新建文件尚不存在时，canonicalize 父目录再拼接文件名并词法消除 `..`
        if let (Some(parent), Some(name)) = (abs.parent(), abs.file_name()) {
            if let Ok(canon_parent) = std::fs::canonicalize(parent) {
                return canon_parent.join(name);
            }
        }
        lexical_clean(&abs)
    }
}

/// 会话级 `"Always Allow"` 作用域授权缓存。
#[derive(Default)]
pub struct SessionPermissionCache {
    granted: RwLock<HashMap<String, HashSet<String>>>,
}

impl SessionPermissionCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_granted(&self, session_key: &str, tool_name: &str, scope_key: &str) -> bool {
        // 安全硬底线：dyn_skill_* 永远不允许命中缓存！
        if tool_name.starts_with(SKILL_TOOL_PREFIX) {
            return false;
        }
        self.granted
            .read()
            .get(session_key)
            .is_some_and(|set| set.contains(scope_key))
    }

    pub fn grant_for_session(&self, session_key: &str, tool_name: &str, scope_key: impl Into<String>) {
        if tool_name.starts_with(SKILL_TOOL_PREFIX) {
            return;
        }
        self.granted
            .write()
            .entry(session_key.to_string())
            .or_default()
            .insert(scope_key.into());
    }

    pub fn clear_session(&self, session_key: &str) {
        self.granted.write().remove(session_key);
    }
}

fn is_file_tool(name: &str) -> bool {
    matches!(
        name,
        "file_read" | "file_write" | "file_edit" | "dir_list" | "grep_search" | "resume_read"
    )
}

fn lexical_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn normalize_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn prefix_word_matches(cmd: &str, prefix: &str) -> bool {
    if cmd == prefix {
        return true;
    }
    cmd.strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with(' '))
}

fn split_shell_subcommands(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let chars: Vec<char> = cmd.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' && !in_double {
            in_single = !in_single;
            cur.push(c);
            i += 1;
            continue;
        }
        if c == '"' && !in_single {
            in_double = !in_double;
            cur.push(c);
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if c == ';' || c == '\n' {
                if !cur.trim().is_empty() {
                    out.push(cur.trim().to_string());
                }
                cur.clear();
                i += 1;
                continue;
            }
            if (c == '&' || c == '|') && i + 1 < chars.len() && chars[i + 1] == c {
                if !cur.trim().is_empty() {
                    out.push(cur.trim().to_string());
                }
                cur.clear();
                i += 2;
                continue;
            }
            if c == '|' {
                if !cur.trim().is_empty() {
                    out.push(cur.trim().to_string());
                }
                cur.clear();
                i += 1;
                continue;
            }
        }
        cur.push(c);
        i += 1;
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

fn extract_command_prefix_scope(cmd: &str) -> String {
    let first_seg = split_shell_subcommands(cmd)
        .into_iter()
        .next()
        .unwrap_or_default();
    let tokens: Vec<&str> = first_seg.split_whitespace().take(2).collect();
    if tokens.is_empty() {
        "*".to_string()
    } else {
        tokens.join(" ")
    }
}

fn domain_matches(host: &str, pattern: &str) -> bool {
    let pat = pattern.trim().trim_start_matches("*.").to_ascii_lowercase();
    if pat.is_empty() {
        return false;
    }
    host == pat || host.ends_with(&format!(".{pat}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_a6_three_dimensional_permission_engine_and_session_cache() {
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let inside_file = ws.path().join("src.rs");
        let outside_file = outside.path().join("etc_hosts");
        std::fs::write(&inside_file, "fn main() {}").unwrap();
        std::fs::write(&outside_file, "127.0.0.1 localhost").unwrap();

        let mut engine = PermissionEngine::with_workspace_boundary(ws.path());
        engine.command_allowlist = vec!["cargo test".to_string()];
        engine.command_denylist = vec!["git push --force".to_string()];
        engine.network_domain_allowlist = vec!["docs.rs".to_string()];

        // 1. 工作区内文件免审，工作区外文件触发 Ask 且携带目录级 scope
        assert_eq!(
            engine.evaluate("file_read", &json!({"path": inside_file.to_string_lossy()})),
            PermissionVerdict::Pass
        );
        match engine.evaluate("file_read", &json!({"path": outside_file.to_string_lossy()})) {
            PermissionVerdict::Ask { scope, .. } => assert!(scope.starts_with("path:")),
            other => panic!("expected Ask for non-workspace file, got {:?}", other),
        }

        // 2. 命令白名单免审 vs 链式注入防护 vs 黑名单拦截
        assert_eq!(
            engine.evaluate("shell_exec", &json!({"command": "cargo test --workspace"})),
            PermissionVerdict::ExplicitAllow
        );
        // 链式夹带未授权命令绝不可被白名单放行!
        assert_eq!(
            engine.evaluate("shell_exec", &json!({"command": "cargo test && rm -rf build"})),
            PermissionVerdict::Pass
        );
        assert!(matches!(
            engine.evaluate("shell_exec", &json!({"command": "git push --force origin main"})),
            PermissionVerdict::Deny { .. }
        ));

        // 3. 网络域名白名单检查
        assert_eq!(
            engine.evaluate("web_reach", &json!({"url": "https://docs.rs/tokio/latest"})),
            PermissionVerdict::Pass
        );
        assert!(matches!(
            engine.evaluate("web_reach", &json!({"url": "https://evil.example.com/payload"})),
            PermissionVerdict::Ask { .. }
        ));

        // 4. 会话授权缓存生效，但 dyn_skill_* 永远强制逐次审批不可被缓存!
        let cache = SessionPermissionCache::new();
        cache.grant_for_session("s1", "shell_exec", "command:cargo build");
        assert!(cache.is_granted("s1", "shell_exec", "command:cargo build"));
        assert!(!cache.is_granted("s2", "shell_exec", "command:cargo build"));

        cache.grant_for_session("s1", "dyn_skill_deploy", "tool:dyn_skill_deploy");
        assert!(
            !cache.is_granted("s1", "dyn_skill_deploy", "tool:dyn_skill_deploy"),
            "dyn_skill_* must never be cached"
        );
        assert!(matches!(
            engine.evaluate("dyn_skill_deploy", &json!({})),
            PermissionVerdict::ForceAsk { .. }
        ));
    }
}
