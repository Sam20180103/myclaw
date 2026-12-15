//! A5: 有状态多轮 Subagent (`define_subagent` / `invoke_subagent` / `send_message` / `manage_subagents`)、
//! `ModelTier` 模型分级路由 (`inherit` / `lite` / `fast` / `pro`)、
//! `WorkspaceMode` 三级写隔离 (`inherit` / `worktree` / `clone`) 与
//! `run_workflow` Python 本地 IPC 确定性脚本编排。

use crate::{route_lane, AgentError, AgentRuntime};
use async_trait::async_trait;
use dashmap::DashMap;
use parking_lot::RwLock;
use rustclaw_protocol::{Content, Envelope, Message, Role};
use rustclaw_tool::{
    register_extra_allowed_dir, Tool, ToolCall, ToolError, ToolPolicy, ToolSchema,
    WakeupNotification,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::Command;
use uuid::Uuid;

pub const DEFINE_SUBAGENT_TOOL_NAME: &str = "define_subagent";
pub const INVOKE_SUBAGENT_TOOL_NAME: &str = "invoke_subagent";
pub const SEND_MESSAGE_TOOL_NAME: &str = "send_message";
pub const MANAGE_SUBAGENTS_TOOL_NAME: &str = "manage_subagents";
pub const RUN_WORKFLOW_TOOL_NAME: &str = "run_workflow";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceIsolationMode {
    #[default]
    Inherit,
    /// `git worktree add --detach`（对应 Antigravity `share`，秒级共享 `.git` 对象库的独立工作树）
    Worktree,
    /// `git clone --local`（对应 Antigravity `branch`，完全独立克隆副本）
    Clone,
}

impl WorkspaceIsolationMode {
    pub fn from_opt_str(raw: Option<&str>) -> Result<Self, ToolError> {
        match raw
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("inherit")
            .to_ascii_lowercase()
            .as_str()
        {
            "inherit" => Ok(Self::Inherit),
            "worktree" | "share" => Ok(Self::Worktree),
            "clone" | "branch" => Ok(Self::Clone),
            other => Err(ToolError::InvalidParams(format!(
                "Invalid workspace mode '{other}' (expected 'inherit', 'worktree'/'share', or 'clone'/'branch')"
            ))),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomSubagentDef {
    pub name: String,
    pub description: String,
    pub system_prompt: String,
    pub enable_write_tools: bool,
    pub enable_mcp_tools: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentLiveState {
    Idle,
    Working,
    Killed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentInstance {
    pub subagent_id: String,
    pub parent_session_key: String,
    pub type_name: String,
    pub role: String,
    pub model_tier: String,
    pub workspace_mode: WorkspaceIsolationMode,
    pub base_workspace_dir: Option<PathBuf>,
    pub isolated_workspace_dir: Option<PathBuf>,
    pub custom_system_prompt: String,
    pub enable_write_tools: bool,
    pub enable_mcp_tools: bool,
    pub state: SubagentLiveState,
    pub created_at_ms: i64,
}

pub struct SubagentCoordinator {
    definitions: DashMap<String, CustomSubagentDef>,
    instances: DashMap<String, SubagentInstance>,
    /// 供 `worktree` / `clone` 模式派生的基准工作区路径（默认进程当前工作目录，单测可指定临时 Git 仓）
    base_workspace_override: RwLock<Option<PathBuf>>,
}

impl Default for SubagentCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl SubagentCoordinator {
    pub fn new() -> Self {
        Self {
            definitions: DashMap::new(),
            instances: DashMap::new(),
            base_workspace_override: RwLock::new(None),
        }
    }

    pub fn set_base_workspace_dir(&self, dir: PathBuf) {
        *self.base_workspace_override.write() = Some(dir);
    }

    pub fn effective_base_workspace(&self) -> PathBuf {
        self.base_workspace_override
            .read()
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."))
    }

    pub fn define(&self, def: CustomSubagentDef) {
        self.definitions.insert(def.name.clone(), def);
    }

    pub fn get_definition(&self, name: &str) -> Option<CustomSubagentDef> {
        self.definitions.get(name).map(|d| d.clone())
    }

    pub fn get_instance(&self, subagent_id: &str) -> Option<SubagentInstance> {
        self.instances.get(subagent_id).map(|i| i.clone())
    }

    pub fn list_for_parent(&self, parent_session_key: Option<&str>) -> Vec<SubagentInstance> {
        let mut list: Vec<SubagentInstance> = self
            .instances
            .iter()
            .filter(|e| {
                e.value().state != SubagentLiveState::Killed
                    && parent_session_key.is_none_or(|p| e.value().parent_session_key == p)
            })
            .map(|e| e.value().clone())
            .collect();
        list.sort_by_key(|i| i.created_at_ms);
        list
    }

    pub async fn kill_instance(&self, rt: &AgentRuntime, subagent_id: &str) -> bool {
        let Some((_, mut inst)) = self.instances.remove(subagent_id) else {
            return false;
        };
        inst.state = SubagentLiveState::Killed;
        rt.cancel_session(subagent_id);
        rt.clear_session_cwd(subagent_id);
        if let Some(ref iso_dir) = inst.isolated_workspace_dir {
            cleanup_isolated_workspace(
                inst.workspace_mode,
                inst.base_workspace_dir.as_deref(),
                iso_dir,
            )
            .await;
        }
        true
    }

    pub async fn kill_all_for_parent(&self, rt: &AgentRuntime, parent_session_key: &str) -> usize {
        let ids: Vec<String> = self
            .instances
            .iter()
            .filter(|e| e.value().parent_session_key == parent_session_key)
            .map(|e| e.key().clone())
            .collect();
        let mut killed = 0usize;
        for id in ids {
            if self.kill_instance(rt, &id).await {
                killed += 1;
            }
        }
        killed
    }
}

/// 创建 `worktree` 或 `clone` 隔离工作目录。
pub async fn prepare_isolated_workspace(
    mode: WorkspaceIsolationMode,
    base_dir: &Path,
    scratch_root: &Path,
    short_id: &str,
) -> Result<Option<PathBuf>, ToolError> {
    if mode == WorkspaceIsolationMode::Inherit {
        return Ok(None);
    }
    std::fs::create_dir_all(scratch_root)
        .map_err(|e| ToolError::ExecutionFailed(format!("Failed to create scratch dir: {e}")))?;

    let prefix = match mode {
        WorkspaceIsolationMode::Worktree => "wt",
        WorkspaceIsolationMode::Clone => "clone",
        WorkspaceIsolationMode::Inherit => unreachable!(),
    };
    let target = scratch_root.join(format!("{prefix}-{short_id}"));
    if target.exists() {
        let _ = std::fs::remove_dir_all(&target);
    }

    let is_git_repo = Command::new("git")
        .arg("-C")
        .arg(base_dir)
        .args(["rev-parse", "--is-inside-work-tree"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|s| s.success());

    if is_git_repo {
        let git_status = match mode {
            WorkspaceIsolationMode::Worktree => {
                Command::new("git")
                    .arg("-C")
                    .arg(base_dir)
                    .args(["worktree", "add", "--detach"])
                    .arg(&target)
                    .output()
                    .await
            }
            WorkspaceIsolationMode::Clone => {
                Command::new("git")
                    .args(["clone", "--local", "--quiet"])
                    .arg(base_dir)
                    .arg(&target)
                    .output()
                    .await
            }
            WorkspaceIsolationMode::Inherit => unreachable!(),
        };

        if let Ok(out) = git_status {
            if out.status.success() && target.is_dir() {
                register_extra_allowed_dir(&target);
                return Ok(Some(target));
            }
        }
    }

    // 非 Git 目录（或空尚未 commit 的仓库）兜底：快速拷贝工作区文件树（跳过 .git / target / node_modules）
    copy_workspace_tree_fallback(base_dir, &target)
        .map_err(|e| ToolError::ExecutionFailed(format!("Isolated workspace copy failed: {e}")))?;
    register_extra_allowed_dir(&target);
    Ok(Some(target))
}

pub async fn cleanup_isolated_workspace(
    mode: WorkspaceIsolationMode,
    base_dir: Option<&Path>,
    isolated_dir: &Path,
) {
    if mode == WorkspaceIsolationMode::Worktree {
        if let Some(base) = base_dir {
            let _ = Command::new("git")
                .arg("-C")
                .arg(base)
                .args(["worktree", "remove", "--force"])
                .arg(isolated_dir)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
    }
    if isolated_dir.exists() {
        let _ = std::fs::remove_dir_all(isolated_dir);
    }
}

fn copy_workspace_tree_fallback(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(name_str.as_ref(), ".git" | "target" | "node_modules") {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        let meta = std::fs::symlink_metadata(&src_path)?;
        if meta.is_dir() {
            copy_workspace_tree_fallback(&src_path, &dst_path)?;
        } else if meta.is_file() {
            std::fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

/// 根据子代理配置构造有效工具策略与附加系统提示词。
fn build_subagent_policy_and_prompt(
    rt: &AgentRuntime,
    inst: &SubagentInstance,
) -> (ToolPolicy, String) {
    let mut policy = if inst.enable_write_tools {
        rt.tool_policy().clone()
    } else {
        rt.build_research_subagent_policy()
    };

    // 防止子代理无限递归派生自身工作流
    let wf_name = RUN_WORKFLOW_TOOL_NAME.to_string();
    if !policy.denied_tools.contains(&wf_name) {
        policy.denied_tools.push(wf_name);
    }
    if !inst.enable_mcp_tools {
        for mcp_tool in [
            rustclaw_tool::MCP_TOOL_INSPECT_NAME,
            rustclaw_tool::CALL_MCP_TOOL_NAME,
            rustclaw_tool::LIST_MCP_RESOURCES_NAME,
            rustclaw_tool::READ_MCP_RESOURCE_NAME,
        ] {
            let m = mcp_tool.to_string();
            if !policy.denied_tools.contains(&m) {
                policy.denied_tools.push(m);
            }
        }
    }

    let mut prompt = format!(
        "## 有状态子代理角色: {} (type=`{}`)\n{}",
        inst.role, inst.type_name, inst.custom_system_prompt
    );
    if let Some(ref iso_dir) = inst.isolated_workspace_dir {
        prompt.push_str(&format!(
            "\n\n[独立隔离工作区 ({:?})]: `{}`\n你对该工作区的文件读写与终端命令均隔离在此目录中，不会与父会话或其他并行子代理产生文件竞态。",
            inst.workspace_mode,
            iso_dir.display()
        ));
    }
    (policy, prompt)
}

async fn run_subagent_turn(
    rt: &AgentRuntime,
    subagent_id: &str,
    user_message: &str,
    max_iterations: u32,
) -> Result<String, AgentError> {
    let inst = rt
        .subagent_coordinator()
        .get_instance(subagent_id)
        .ok_or_else(|| AgentError::SessionNotFound(subagent_id.to_string()))?;

    if let Some(mut entry) = rt.subagent_coordinator().instances.get_mut(subagent_id) {
        entry.state = SubagentLiveState::Working;
    }

    let (policy, extra_prompt) = build_subagent_policy_and_prompt(rt, &inst);
    let tier_opt = (inst.model_tier != "inherit").then_some(inst.model_tier.as_str());
    let envelope = Envelope::new(
        "subagent",
        subagent_id,
        Message {
            role: Role::User,
            content: Content::text(user_message),
        },
    );

    let res = rt
        .process_with_loop_tiered(
            envelope,
            Some(max_iterations.clamp(1, 25)),
            Some(policy),
            Some(&extra_prompt),
            tier_opt,
        )
        .await;

    if let Some(mut entry) = rt.subagent_coordinator().instances.get_mut(subagent_id) {
        if entry.state != SubagentLiveState::Killed {
            entry.state = SubagentLiveState::Idle;
        }
    }

    let resp = res?;
    Ok(extract_message_text(&resp.message.content))
}

fn extract_message_text(content: &Content) -> String {
    match content {
        Content::Text(t) => t.clone(),
        Content::Structured { text, .. } => text.clone().unwrap_or_default(),
        Content::Image { description, .. } => {
            format!("[Image: {}]", description.clone().unwrap_or_default())
        }
        Content::ToolUse { text, .. } => text.clone().unwrap_or_default(),
        Content::ToolResult { output, .. } => output.clone(),
    }
}

// ---------------------------------------------------------------------------
// 1. define_subagent
// ---------------------------------------------------------------------------

pub struct DefineSubagentTool {
    runtime: Weak<AgentRuntime>,
}

impl DefineSubagentTool {
    pub fn new(runtime: Weak<AgentRuntime>) -> Self {
        Self { runtime }
    }
}

#[async_trait]
impl Tool for DefineSubagentTool {
    fn name(&self) -> &str {
        DEFINE_SUBAGENT_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Define a reusable custom subagent type with its own system prompt and write/MCP tool permissions."
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: DEFINE_SUBAGENT_TOOL_NAME.to_string(),
            description: self.description().to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Unique subagent type name (e.g. 'rust-auditor')" },
                    "description": { "type": "string", "description": "When and why to invoke this subagent" },
                    "system_prompt": { "type": "string", "description": "System instructions for this subagent type" },
                    "enable_write_tools": { "type": "boolean", "default": false, "description": "Grant file edit/write and shell tools" },
                    "enable_mcp_tools": { "type": "boolean", "default": true, "description": "Grant access to configured MCP tools" }
                },
                "required": ["name", "description", "system_prompt"]
            }),
        }
    }

    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        let rt = self
            .runtime
            .upgrade()
            .ok_or_else(|| ToolError::ExecutionFailed("AgentRuntime dropped".into()))?;
        let name = params
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidParams("'name' is required".into()))?
            .to_string();
        if matches!(name.as_str(), "research" | "self" | "general") {
            return Err(ToolError::InvalidParams(format!(
                "Cannot override built-in subagent type '{name}'"
            )));
        }
        let description = params
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let system_prompt = params
            .get("system_prompt")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("'system_prompt' is required".into()))?
            .to_string();
        let enable_write_tools = params
            .get("enable_write_tools")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let enable_mcp_tools = params
            .get("enable_mcp_tools")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        rt.subagent_coordinator().define(CustomSubagentDef {
            name: name.clone(),
            description,
            system_prompt,
            enable_write_tools,
            enable_mcp_tools,
        });
        Ok(json!({
            "success": true,
            "type_name": name,
        }))
    }
}

// ---------------------------------------------------------------------------
// 2. invoke_subagent
// ---------------------------------------------------------------------------

pub struct InvokeSubagentTool {
    runtime: Weak<AgentRuntime>,
}

impl InvokeSubagentTool {
    pub fn new(runtime: Weak<AgentRuntime>) -> Self {
        Self { runtime }
    }
}

#[async_trait]
impl Tool for InvokeSubagentTool {
    fn name(&self) -> &str {
        INVOKE_SUBAGENT_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Invoke a stateful multi-turn subagent ('research', 'self', or a custom defined type) with ModelTier routing ('inherit'|'lite'|'fast'|'pro') and workspace isolation ('inherit'|'worktree'|'clone'). Returns a persistent subagent_id reusable via send_message."
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: INVOKE_SUBAGENT_TOOL_NAME.to_string(),
            description: self.description().to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "type_name": {
                        "type": "string",
                        "description": "Subagent type: 'research' (read-only, auto-routes to 'fast' tier), 'self' (full capabilities), or a name defined via define_subagent"
                    },
                    "role": {
                        "type": "string",
                        "description": "Distinct 2-5 word role title (e.g. 'Codebase Researcher', 'Module Refactorer')"
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Clear task assignment for the subagent"
                    },
                    "model_tier": {
                        "type": "string",
                        "enum": ["inherit", "lite", "fast", "pro", "flash_lite", "flash"],
                        "description": "Model routing tier (default: 'fast' for research if configured, else 'inherit')"
                    },
                    "workspace": {
                        "type": "string",
                        "enum": ["inherit", "worktree", "clone", "share", "branch"],
                        "description": "Workspace isolation mode: 'inherit' (default), 'worktree'/'share' (isolated git worktree for parallel writers), or 'clone'/'branch'"
                    },
                    "run_in_background": {
                        "type": "boolean",
                        "default": false,
                        "description": "If true, launches asynchronously in background and wakes parent session upon completion"
                    },
                    "max_iterations": {
                        "type": "integer",
                        "default": 12
                    }
                },
                "required": ["type_name", "role", "prompt"]
            }),
        }
    }

    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        let rt = self
            .runtime
            .upgrade()
            .ok_or_else(|| ToolError::ExecutionFailed("AgentRuntime dropped".into()))?;
        let type_name = params
            .get("type_name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidParams("'type_name' is required".into()))?
            .to_string();
        let role = params
            .get("role")
            .and_then(|v| v.as_str())
            .unwrap_or(&type_name)
            .to_string();
        let prompt = params
            .get("prompt")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidParams("'prompt' is required".into()))?
            .to_string();
        let parent_session_key = params
            .get("_parent_session_key")
            .or_else(|| params.get("_current_session_key"))
            .and_then(|v| v.as_str())
            .unwrap_or("subagent-root")
            .to_string();
        let workspace_mode =
            WorkspaceIsolationMode::from_opt_str(params.get("workspace").and_then(|v| v.as_str()))?;
        let run_in_background = params
            .get("run_in_background")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let max_iterations = params
            .get("max_iterations")
            .and_then(|v| v.as_u64())
            .unwrap_or(12)
            .clamp(1, 25) as u32;

        let (custom_system_prompt, enable_write_tools, enable_mcp_tools, default_tier) =
            match type_name.as_str() {
                "research" => (
                    "你处于只读研究子代理模式。请搜集一手证据并交叉核实，向父智能体返回结构清晰、附明确文件路径:行号或 URL 的高信噪比结论。".to_string(),
                    false,
                    true,
                    if rt.provider_client().has_tier("fast") {
                        "fast"
                    } else {
                        "inherit"
                    },
                ),
                "self" | "general" => (
                    "你是具备完整执行权限的通用子代理。请独立完成分配的子任务并汇报关键改动与验证结果。".to_string(),
                    true,
                    true,
                    "inherit",
                ),
                custom => {
                    let def = rt
                        .subagent_coordinator()
                        .get_definition(custom)
                        .ok_or_else(|| {
                            ToolError::NotFound(format!(
                                "Unknown subagent type '{custom}' (call define_subagent first or use 'research'/'self')"
                            ))
                        })?;
                    (
                        def.system_prompt,
                        def.enable_write_tools,
                        def.enable_mcp_tools,
                        "inherit",
                    )
                }
            };

        let explicit_tier = params
            .get("model_tier")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let model_tier = match explicit_tier {
            Some("flash_lite" | "flash-lite") => "lite".to_string(),
            Some("flash") => "fast".to_string(),
            Some(t) => t.to_ascii_lowercase(),
            None => default_tier.to_string(),
        };

        let uuid = Uuid::new_v4();
        let short_id = &uuid.simple().to_string()[..10];
        let subagent_id = format!("sub:{uuid}");
        let lane = route_lane(&subagent_id);
        rt.session_manager()
            .get_or_create(&subagent_id, "subagent", &lane);
        rt.session_manager()
            .set_parent(&subagent_id, &parent_session_key);

        let base_ws = rt
            .session_cwd(&parent_session_key)
            .unwrap_or_else(|| rt.subagent_coordinator().effective_base_workspace());
        let parent_dirs = rt.session_sandbox().ensure_dirs(&parent_session_key).ok();
        let scratch_dir = parent_dirs
            .map(|d| d.scratch)
            .unwrap_or_else(|| std::env::temp_dir().join("rustclaw_subagent_scratch"));

        let isolated_ws =
            prepare_isolated_workspace(workspace_mode, &base_ws, &scratch_dir, short_id).await?;
        if let Some(ref iso) = isolated_ws {
            rt.set_session_cwd(&subagent_id, iso.clone());
        } else if let Some(parent_cwd) = rt.session_cwd(&parent_session_key) {
            rt.set_session_cwd(&subagent_id, parent_cwd);
        }

        let instance = SubagentInstance {
            subagent_id: subagent_id.clone(),
            parent_session_key: parent_session_key.clone(),
            type_name: type_name.clone(),
            role: role.clone(),
            model_tier: model_tier.clone(),
            workspace_mode,
            base_workspace_dir: Some(base_ws),
            isolated_workspace_dir: isolated_ws.clone(),
            custom_system_prompt,
            enable_write_tools,
            enable_mcp_tools,
            state: SubagentLiveState::Idle,
            created_at_ms: chrono::Utc::now().timestamp_millis(),
        };
        rt.subagent_coordinator()
            .instances
            .insert(subagent_id.clone(), instance);

        if run_in_background {
            let rt_bg = rt.clone();
            let sub_id_bg = subagent_id.clone();
            let role_bg = role.clone();
            let parent_bg = parent_session_key.clone();
            tokio::spawn(async move {
                let msg = match run_subagent_turn(&rt_bg, &sub_id_bg, &prompt, max_iterations).await
                {
                    Ok(reply) => format!(
                        "Subagent '{}' ({}) completed:\n{}",
                        role_bg, sub_id_bg, reply
                    ),
                    Err(e) => format!(
                        "Subagent '{}' ({}) failed: {}",
                        role_bg, sub_id_bg, e
                    ),
                };
                rt_bg.task_manager().emit_wakeup(WakeupNotification {
                    session_key: parent_bg,
                    sender_id: sub_id_bg,
                    kind: "subagent_completed".to_string(),
                    message: msg,
                });
            });
            return Ok(json!({
                "status": "running",
                "subagent_id": subagent_id,
                "role": role,
                "model_tier": model_tier,
                "workspace_mode": workspace_mode,
                "workspace_path": isolated_ws.map(|p| p.to_string_lossy().to_string()),
                "note": "Subagent launched asynchronously; you will be notified automatically when done."
            }));
        }

        let response = run_subagent_turn(&rt, &subagent_id, &prompt, max_iterations)
            .await
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;

        Ok(json!({
            "status": "completed",
            "subagent_id": subagent_id,
            "role": role,
            "type_name": type_name,
            "model_tier": model_tier,
            "workspace_mode": workspace_mode,
            "workspace_path": isolated_ws.map(|p| p.to_string_lossy().to_string()),
            "response": response,
        }))
    }
}

// ---------------------------------------------------------------------------
// 3. send_message (multi-turn reuse of stateful subagent)
// ---------------------------------------------------------------------------

pub struct SendMessageTool {
    runtime: Weak<AgentRuntime>,
}

impl SendMessageTool {
    pub fn new(runtime: Weak<AgentRuntime>) -> Self {
        Self { runtime }
    }
}

#[async_trait]
impl Tool for SendMessageTool {
    fn name(&self) -> &str {
        SEND_MESSAGE_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Send a follow-up message to an existing stateful subagent by its subagent_id, reusing its warm conversation history and isolated workspace."
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: SEND_MESSAGE_TOOL_NAME.to_string(),
            description: self.description().to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "recipient": {
                        "type": "string",
                        "description": "subagent_id returned by invoke_subagent (e.g. 'sub:...')"
                    },
                    "message": {
                        "type": "string",
                        "description": "Follow-up instructions or question for that subagent"
                    },
                    "max_iterations": {
                        "type": "integer",
                        "default": 10
                    }
                },
                "required": ["recipient", "message"]
            }),
        }
    }

    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        let rt = self
            .runtime
            .upgrade()
            .ok_or_else(|| ToolError::ExecutionFailed("AgentRuntime dropped".into()))?;
        let recipient = params
            .get("recipient")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidParams("'recipient' is required".into()))?;
        let message = params
            .get("message")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidParams("'message' is required".into()))?;
        let max_iterations = params
            .get("max_iterations")
            .and_then(|v| v.as_u64())
            .unwrap_or(10)
            .clamp(1, 25) as u32;

        let response = run_subagent_turn(&rt, recipient, message, max_iterations)
            .await
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;

        let msg_count = rt
            .get_session(recipient)
            .map(|s| s.messages.len())
            .unwrap_or(0);

        Ok(json!({
            "success": true,
            "subagent_id": recipient,
            "message_count": msg_count,
            "response": response,
        }))
    }
}

// ---------------------------------------------------------------------------
// 4. manage_subagents
// ---------------------------------------------------------------------------

pub struct ManageSubagentsTool {
    runtime: Weak<AgentRuntime>,
}

impl ManageSubagentsTool {
    pub fn new(runtime: Weak<AgentRuntime>) -> Self {
        Self { runtime }
    }
}

#[async_trait]
impl Tool for ManageSubagentsTool {
    fn name(&self) -> &str {
        MANAGE_SUBAGENTS_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Manage active stateful subagents: 'list' active subagents and their workspaces, 'kill' specified subagents (cleaning up git worktrees), or 'kill_all'."
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: MANAGE_SUBAGENTS_TOOL_NAME.to_string(),
            description: self.description().to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "kill", "kill_all"]
                    },
                    "subagent_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Required for 'kill': list of subagent_ids to terminate"
                    }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        let rt = self
            .runtime
            .upgrade()
            .ok_or_else(|| ToolError::ExecutionFailed("AgentRuntime dropped".into()))?;
        let action = params
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'action'".into()))?;
        let parent_key = params
            .get("_parent_session_key")
            .or_else(|| params.get("_current_session_key"))
            .and_then(|v| v.as_str());

        match action {
            "list" => {
                let items: Vec<Value> = rt
                    .subagent_coordinator()
                    .list_for_parent(parent_key)
                    .into_iter()
                    .map(|inst| {
                        let msg_count = rt
                            .get_session(&inst.subagent_id)
                            .map(|s| s.messages.len())
                            .unwrap_or(0);
                        json!({
                            "subagent_id": inst.subagent_id,
                            "role": inst.role,
                            "type_name": inst.type_name,
                            "model_tier": inst.model_tier,
                            "workspace_mode": inst.workspace_mode,
                            "workspace_path": inst.isolated_workspace_dir.map(|p| p.to_string_lossy().to_string()),
                            "state": inst.state,
                            "message_count": msg_count,
                        })
                    })
                    .collect();
                Ok(json!({
                    "count": items.len(),
                    "subagents": items,
                }))
            }
            "kill" => {
                let ids: Vec<String> = params
                    .get("subagent_ids")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                if ids.is_empty() {
                    return Err(ToolError::InvalidParams(
                        "'kill' requires non-empty 'subagent_ids'".into(),
                    ));
                }
                let mut killed = Vec::new();
                for id in ids {
                    if rt.subagent_coordinator().kill_instance(&rt, &id).await {
                        killed.push(id);
                    }
                }
                Ok(json!({
                    "success": true,
                    "killed": killed,
                }))
            }
            "kill_all" => {
                let count = match parent_key {
                    Some(pk) => rt.subagent_coordinator().kill_all_for_parent(&rt, pk).await,
                    None => 0,
                };
                Ok(json!({
                    "success": true,
                    "killed_count": count,
                }))
            }
            other => Err(ToolError::InvalidParams(format!(
                "Unknown manage_subagents action: {other}"
            ))),
        }
    }
}

// ---------------------------------------------------------------------------
// 5. run_workflow (Python deterministic orchestration over local IPC)
// ---------------------------------------------------------------------------

pub struct RunWorkflowTool {
    runtime: Weak<AgentRuntime>,
}

impl RunWorkflowTool {
    pub fn new(runtime: Weak<AgentRuntime>) -> Self {
        Self { runtime }
    }
}

const PYTHON_WORKFLOW_PREAMBLE: &str = r#"import asyncio, json, os, sys, urllib.request

_IPC_URL = os.environ["RUSTCLAW_WF_IPC_URL"]
_IPC_TOKEN = os.environ["RUSTCLAW_WF_IPC_TOKEN"]
args = json.loads(os.environ.get("RUSTCLAW_WF_ARGS", "{}"))
_FINISHED = {"called": False, "value": None}

def finish(result):
    _FINISHED["called"] = True
    _FINISHED["value"] = result
    return result

def _rpc_sync(method, payload):
    body = json.dumps({"method": method, "params": payload}).encode("utf-8")
    req = urllib.request.Request(
        _IPC_URL,
        data=body,
        headers={"Content-Type": "application/json", "Authorization": f"Bearer {_IPC_TOKEN}"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=300) as resp:
        data = json.loads(resp.read().decode("utf-8"))
    if not data.get("ok"):
        raise RuntimeError(data.get("error", "workflow RPC failed"))
    return data.get("result")

async def agent(prompt, schema=None, role="Workflow Worker", workspace="inherit", model_tier="inherit"):
    return await asyncio.to_thread(_rpc_sync, "agent", {
        "prompt": prompt,
        "schema": schema,
        "role": role,
        "workspace": workspace,
        "model_tier": model_tier,
    })

async def call_tool(name, **kwargs):
    return await asyncio.to_thread(_rpc_sync, "call_tool", {
        "name": name,
        "arguments": kwargs,
    })

async def parallel(items, fn):
    return list(await asyncio.gather(*(fn(item) for item in items)))

async def pipeline(items, fn):
    out = []
    for item in items:
        out.append(await fn(item))
    return out
"#;

#[async_trait]
impl Tool for RunWorkflowTool {
    fn name(&self) -> &str {
        RUN_WORKFLOW_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Run a Python deterministic workflow script that orchestrates subagents and tools in code using `await agent(...)`, `await parallel(items, fn)`, `await pipeline(items, fn)`, `await call_tool(name, **args)`, and `finish(result)`."
    }

    fn is_available(&self) -> bool {
        rustclaw_tool::binary_in_path("python3")
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: RUN_WORKFLOW_TOOL_NAME.to_string(),
            description: self.description().to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "script": { "type": "string", "description": "Inline async Python workflow body (top-level `await` supported)" },
                    "script_path": { "type": "string", "description": "Path to a Python workflow script file (mutually exclusive with script)" },
                    "args": { "type": "object", "description": "Optional JSON object exposed as `args` dict in Python" },
                    "description": { "type": "string", "description": "Brief summary of the workflow goal" }
                }
            }),
        }
    }

    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        let rt = self
            .runtime
            .upgrade()
            .ok_or_else(|| ToolError::ExecutionFailed("AgentRuntime dropped".into()))?;
        let inline_script = params
            .get("script")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty());
        let script_path = params
            .get("script_path")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty());

        let user_code = match (inline_script, script_path) {
            (Some(code), None) => code.to_string(),
            (None, Some(path)) => tokio::fs::read_to_string(path)
                .await
                .map_err(|e| ToolError::ExecutionFailed(format!("Failed reading '{path}': {e}")))?,
            _ => {
                return Err(ToolError::InvalidParams(
                    "Set exactly one of 'script' or 'script_path'".into(),
                ))
            }
        };

        let wf_args = params.get("args").cloned().unwrap_or_else(|| json!({}));
        let parent_session_key = params
            .get("_parent_session_key")
            .or_else(|| params.get("_current_session_key"))
            .and_then(|v| v.as_str())
            .unwrap_or("workflow-root")
            .to_string();

        // 1. 启动仅监听 127.0.0.1 随机端口的临时 IPC 服务端，配一次性随机 Bearer Token
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("IPC bind failed: {e}")))?;
        let local_addr = listener
            .local_addr()
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());

        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
        let rt_srv = rt.clone();
        let token_srv = token.clone();
        let parent_srv = parent_session_key.clone();

        let ipc_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    acc = listener.accept() => {
                        let Ok((mut stream, _)) = acc else { break; };
                        let rt_conn = rt_srv.clone();
                        let tok = token_srv.clone();
                        let p_key = parent_srv.clone();
                        tokio::spawn(async move {
                            handle_workflow_ipc_conn(&mut stream, &rt_conn, &tok, &p_key).await;
                        });
                    }
                }
            }
        });

        // 2. 组装支持顶层 `await` 的包装脚本，写入会话 `scratch/` 目录执行并在退出后清理
        let indented_body: String = user_code
            .lines()
            .map(|l| format!("    {l}\n"))
            .collect();
        let wrapped = format!(
            "{preamble}\nasync def __rustclaw_wf_main__():\n{body}\n    return None\n\n\
             __ret = asyncio.run(__rustclaw_wf_main__())\n\
             __final = _FINISHED['value'] if _FINISHED['called'] else __ret\n\
             sys.stdout.write('\\n__RUSTCLAW_WF_RESULT__:' + json.dumps(__final, ensure_ascii=False) + '\\n')\n",
            preamble = PYTHON_WORKFLOW_PREAMBLE,
            body = if indented_body.trim().is_empty() {
                "    pass\n".to_string()
            } else {
                indented_body
            }
        );

        let scratch_dir = rt
            .session_sandbox()
            .ensure_dirs(&parent_session_key)
            .map(|d| d.scratch)
            .unwrap_or_else(|_| std::env::temp_dir());
        let wf_file = scratch_dir.join(format!("wf_{}.py", Uuid::new_v4().simple()));
        tokio::fs::write(&wf_file, &wrapped)
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("Failed writing workflow file: {e}")))?;

        let mut cmd = Command::new("python3");
        cmd.arg("-u")
            .arg(&wf_file)
            .env("RUSTCLAW_WF_IPC_URL", format!("http://{local_addr}/rpc"))
            .env("RUSTCLAW_WF_IPC_TOKEN", &token)
            .env(
                "RUSTCLAW_WF_ARGS",
                serde_json::to_string(&wf_args).unwrap_or_else(|_| "{}".to_string()),
            )
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = rt.session_cwd(&parent_session_key) {
            cmd.current_dir(cwd);
        }

        let exec_res = tokio::time::timeout(Duration::from_secs(300), cmd.output()).await;
        let _ = stop_tx.send(());
        let _ = ipc_task.await;
        let _ = tokio::fs::remove_file(&wf_file).await;

        let output = exec_res
            .map_err(|_| ToolError::Timeout)?
            .map_err(|e| ToolError::ExecutionFailed(format!("Failed running python3: {e}")))?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        if !output.status.success() {
            return Err(ToolError::ExecutionFailed(format!(
                "Workflow script exited with {}: {}",
                output.status,
                stderr.trim()
            )));
        }

        let mut extracted_result = Value::Null;
        let mut logs = Vec::new();
        for line in stdout.lines() {
            if let Some(json_str) = line.strip_prefix("__RUSTCLAW_WF_RESULT__:") {
                extracted_result = serde_json::from_str(json_str).unwrap_or(Value::Null);
            } else if !line.trim().is_empty() {
                logs.push(line.to_string());
            }
        }

        Ok(json!({
            "success": true,
            "result": extracted_result,
            "stdout_logs": logs,
        }))
    }
}

async fn handle_workflow_ipc_conn(
    stream: &mut tokio::net::TcpStream,
    rt: &Arc<AgentRuntime>,
    expected_token: &str,
    parent_session_key: &str,
) {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let Ok(n) = stream.read(&mut tmp).await else {
            return;
        };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 1024 * 1024 {
            return;
        }
    };

    let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut authed = false;
    let mut content_len = 0usize;
    for line in header_str.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let k_low = k.trim().to_ascii_lowercase();
            let v_trim = v.trim();
            if k_low == "authorization" && v_trim == format!("Bearer {expected_token}") {
                authed = true;
            } else if k_low == "content-length" {
                content_len = v_trim.parse().unwrap_or(0);
            }
        }
    }
    if !authed {
        let _ = write_http_json(
            stream,
            401,
            &json!({"ok": false, "error": "unauthorized workflow IPC request"}),
        )
        .await;
        return;
    }

    let body_start = header_end + 4;
    while buf.len() < body_start + content_len {
        let Ok(n) = stream.read(&mut tmp).await else {
            return;
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body_bytes = &buf[body_start..buf.len().min(body_start + content_len)];
    let Ok(req_json) = serde_json::from_slice::<Value>(body_bytes) else {
        let _ = write_http_json(stream, 400, &json!({"ok": false, "error": "invalid JSON"})).await;
        return;
    };

    let method = req_json.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let params = req_json.get("params").cloned().unwrap_or_else(|| json!({}));

    let rpc_res: Result<Value, String> = match method {
        "agent" => execute_workflow_agent_rpc(rt, parent_session_key, &params).await,
        "call_tool" => {
            let name = params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let tc = ToolCall {
                id: format!("wf_tc_{}", Uuid::new_v4().simple()),
                name,
                arguments: args,
            };
            rt.execute_tool_for_session(&tc, parent_session_key)
                .await
                .map(|s| serde_json::from_str::<Value>(&s).unwrap_or(Value::String(s)))
                .map_err(|e| e.to_string())
        }
        other => Err(format!("unknown workflow RPC method: {other}")),
    };

    match rpc_res {
        Ok(val) => {
            let _ = write_http_json(stream, 200, &json!({"ok": true, "result": val})).await;
        }
        Err(err) => {
            let _ = write_http_json(stream, 200, &json!({"ok": false, "error": err})).await;
        }
    }
}

async fn execute_workflow_agent_rpc(
    rt: &Arc<AgentRuntime>,
    parent_session_key: &str,
    params: &Value,
) -> Result<Value, String> {
    let prompt = params
        .get("prompt")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing 'prompt'".to_string())?;
    let role = params
        .get("role")
        .and_then(|v| v.as_str())
        .unwrap_or("Workflow Worker");
    let workspace = params
        .get("workspace")
        .and_then(|v| v.as_str())
        .unwrap_or("inherit");
    let model_tier = params
        .get("model_tier")
        .and_then(|v| v.as_str())
        .unwrap_or("inherit");
    let schema_opt = params.get("schema").filter(|v| !v.is_null());

    let final_prompt = if let Some(schema) = schema_opt {
        format!(
            "{prompt}\n\n[结构化输出硬约束]: 请仅输出合法的 JSON 对象（不要包裹无关自然语言），严格符合以下 JSON Schema:\n{}",
            schema
        )
    } else {
        prompt.to_string()
    };

    let invoker = InvokeSubagentTool::new(Arc::downgrade(rt));
    let invoked = invoker
        .execute(json!({
            "type_name": if workspace == "inherit" { "research" } else { "self" },
            "role": role,
            "prompt": final_prompt,
            "workspace": workspace,
            "model_tier": model_tier,
            "_parent_session_key": parent_session_key,
        }))
        .await
        .map_err(|e| e.to_string())?;

    let sub_id = invoked["subagent_id"].as_str().unwrap_or("").to_string();
    let raw_text = invoked["response"].as_str().unwrap_or("").to_string();
    // 工作流一次性节点执行完毕后回收其临时 worktree
    if !sub_id.is_empty() {
        let _ = rt.subagent_coordinator().kill_instance(rt, &sub_id).await;
    }

    if let Some(schema) = schema_opt {
        let parsed = extract_json_from_text(&raw_text)
            .ok_or_else(|| format!("Worker did not produce valid JSON: {raw_text}"))?;
        if let Some(req) = schema.get("required").and_then(|r| r.as_array()) {
            let obj = parsed
                .as_object()
                .ok_or_else(|| "Worker output must be a JSON object".to_string())?;
            for key in req.iter().filter_map(|v| v.as_str()) {
                if !obj.contains_key(key) {
                    return Err(format!("Worker JSON missing required field '{key}'"));
                }
            }
        }
        Ok(parsed)
    } else {
        Ok(Value::String(raw_text))
    }
}

fn extract_json_from_text(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return Some(v);
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end >= start {
        serde_json::from_str::<Value>(&trimmed[start..=end]).ok()
    } else {
        None
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|w| w == needle)
}

async fn write_http_json(
    stream: &mut tokio::net::TcpStream,
    status: u16,
    body: &Value,
) -> std::io::Result<()> {
    let payload = serde_json::to_vec(body).unwrap_or_default();
    let status_text = if status == 200 { "OK" } else { "ERROR" };
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        status,
        status_text,
        payload.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(&payload).await?;
    stream.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AgentConfig;
    use rustclaw_provider::{LlmProvider, ProviderClient, ProviderError, TokenStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    struct TaggedEchoProvider {
        tag: &'static str,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl LlmProvider for TaggedEchoProvider {
        async fn complete(&self, _m: Vec<Message>) -> Result<String, ProviderError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(format!("[{}] ok", self.tag))
        }

        async fn complete_with_tools(
            &self,
            messages: Vec<Message>,
            _tools: Vec<Value>,
        ) -> Result<(String, Vec<Value>), ProviderError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let all_user_msgs: Vec<String> = messages
                .iter()
                .filter(|m| m.role == Role::User)
                .filter_map(|m| match &m.content {
                    Content::Text(t) => Some(t.clone()),
                    _ => None,
                })
                .collect();
            let last_user = all_user_msgs.last().cloned().unwrap_or_default();

            // 若用于测试 worktree 并发写同一文件 `shared.txt`:
            if let Some(content) = last_user.strip_prefix("WRITE_SHARED:") {
                let has_result = messages
                    .iter()
                    .any(|m| matches!(m.content, Content::ToolResult { .. }));
                if !has_result {
                    return Ok((
                        String::new(),
                        vec![json!({
                            "id": "wt_write_1",
                            "name": "file_write",
                            "arguments": {
                                "path": "shared.txt",
                                "content": content.trim()
                            }
                        })],
                    ));
                }
                return Ok((format!("[{}] wrote {}", self.tag, content.trim()), vec![]));
            }

            // 若用于测试 run_workflow JSON Schema 输出:
            if last_user.contains("[结构化输出硬约束]") {
                return Ok((
                    r#"{"module":"gateway","issues":0,"verdict":"clean"}"#.to_string(),
                    vec![],
                ));
            }

            Ok((
                format!(
                    "[{}] turns={} history=[{}]",
                    self.tag,
                    all_user_msgs.len(),
                    all_user_msgs.join(" | ")
                ),
                vec![],
            ))
        }

        async fn stream_complete(&self, _m: Vec<Message>) -> TokenStream {
            Box::pin(futures_util::stream::iter(vec![]))
        }

        async fn list_models(&self) -> Result<Vec<String>, ProviderError> {
            Ok(vec![self.tag.to_string()])
        }
    }

    #[tokio::test]
    async fn test_a5_stateful_subagent_send_message_and_fast_model_tier_routing() {
        let tmp = tempfile::tempdir().unwrap();
        let pro_calls = Arc::new(AtomicUsize::new(0));
        let fast_calls = Arc::new(AtomicUsize::new(0));

        let client = ProviderClient::new(Some(Arc::new(TaggedEchoProvider {
            tag: "PRO_PRIMARY",
            calls: pro_calls.clone(),
        })))
        .with_tier_provider(
            "fast",
            Arc::new(TaggedEchoProvider {
                tag: "FAST_TIER",
                calls: fast_calls.clone(),
            }),
        );

        let rt = Arc::new(
            AgentRuntime::new(AgentConfig::default())
                .with_sessions_root(tmp.path().join("sessions"))
                .with_provider(client),
        );
        rt.enable_subagent();

        // 1. Goal-Driven Verification #2: `research` 子代理未显式指定 tier 时自动路由至 `fast` 模型!
        let invoke_tool = rt.tool_registry().get(INVOKE_SUBAGENT_TOOL_NAME).unwrap();
        let r1 = invoke_tool
            .execute(json!({
                "type_name": "research",
                "role": "Arch Researcher",
                "prompt": "Step1: inspect gateway routes",
                "_parent_session_key": "parent_sess_1"
            }))
            .await
            .unwrap();
        assert_eq!(r1["model_tier"], "fast");
        assert!(r1["response"].as_str().unwrap().contains("[FAST_TIER]"));
        assert_eq!(fast_calls.load(Ordering::SeqCst), 1);
        assert_eq!(pro_calls.load(Ordering::SeqCst), 0);

        let sub_id = r1["subagent_id"].as_str().unwrap().to_string();

        // 2. Goal-Driven Verification #1: `send_message` 多轮复用同一子代理暖上下文（历史包含第 1 轮 + 第 2 轮）!
        let send_tool = rt.tool_registry().get(SEND_MESSAGE_TOOL_NAME).unwrap();
        let r2 = send_tool
            .execute(json!({
                "recipient": sub_id,
                "message": "Step2: verify auth middleware too",
                "_current_session_key": "parent_sess_1"
            }))
            .await
            .unwrap();
        let reply2 = r2["response"].as_str().unwrap();
        assert!(reply2.contains("[FAST_TIER]"));
        assert!(reply2.contains("turns=2"));
        assert!(reply2.contains("Step1: inspect gateway routes"));
        assert!(reply2.contains("Step2: verify auth middleware too"));

        // 3. define_subagent 自定义类型 + manage_subagents list & kill_all
        rt.tool_registry()
            .get(DEFINE_SUBAGENT_TOOL_NAME)
            .unwrap()
            .execute(json!({
                "name": "security-reviewer",
                "description": "Reviews Rust unsafe blocks",
                "system_prompt": "Audit security boundaries.",
                "enable_write_tools": false
            }))
            .await
            .unwrap();
        let r_custom = invoke_tool
            .execute(json!({
                "type_name": "security-reviewer",
                "role": "Security Auditor",
                "prompt": "Audit sandbox",
                "model_tier": "inherit",
                "_parent_session_key": "parent_sess_1"
            }))
            .await
            .unwrap();
        assert!(r_custom["response"].as_str().unwrap().contains("[PRO_PRIMARY]"));
        assert_eq!(pro_calls.load(Ordering::SeqCst), 1);

        let mgr_tool = rt.tool_registry().get(MANAGE_SUBAGENTS_TOOL_NAME).unwrap();
        let listed = mgr_tool
            .execute(json!({"action": "list", "_parent_session_key": "parent_sess_1"}))
            .await
            .unwrap();
        assert_eq!(listed["count"], 2);

        let killed = mgr_tool
            .execute(json!({"action": "kill_all", "_parent_session_key": "parent_sess_1"}))
            .await
            .unwrap();
        assert_eq!(killed["killed_count"], 2);
    }

    #[tokio::test]
    async fn test_a5_parallel_git_worktree_subagents_no_race_and_workflow_ipc() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_dir = tmp.path().join("git_repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::write(repo_dir.join("shared.txt"), "ORIGINAL_MAIN\n").unwrap();

        // 初始化真实临时 Git 仓库并提交一次，使 `git worktree add --detach` 完整生效
        for args in [
            vec!["init"],
            vec!["config", "user.email", "test@rustclaw.local"],
            vec!["config", "user.name", "RustClaw Test"],
            vec!["add", "shared.txt"],
            vec!["commit", "-m", "init"],
        ] {
            let st = Command::new("git")
                .arg("-C")
                .arg(&repo_dir)
                .args(&args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await
                .unwrap();
            assert!(st.success(), "git {:?} failed", args);
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let client = ProviderClient::new(Some(Arc::new(TaggedEchoProvider {
            tag: "WORKER",
            calls,
        })));
        let rt = Arc::new(
            AgentRuntime::new(AgentConfig::default())
                .with_sessions_root(tmp.path().join("sessions"))
                .with_provider(client),
        );
        rt.subagent_coordinator()
            .set_base_workspace_dir(repo_dir.clone());
        rt.enable_subagent();

        let invoke = rt.tool_registry().get(INVOKE_SUBAGENT_TOOL_NAME).unwrap();
        // Goal-Driven Verification #3: 两个 `worktree` 模式子代理同时并发改写同一个相对路径 `shared.txt`!
        let (res_a, res_b) = tokio::join!(
            invoke.execute(json!({
                "type_name": "self",
                "role": "Writer Alpha",
                "prompt": "WRITE_SHARED:ALPHA_PATCH_CONTENT",
                "workspace": "worktree",
                "_parent_session_key": "parent_wt"
            })),
            invoke.execute(json!({
                "type_name": "self",
                "role": "Writer Beta",
                "prompt": "WRITE_SHARED:BETA_PATCH_CONTENT",
                "workspace": "worktree",
                "_parent_session_key": "parent_wt"
            }))
        );
        let a = res_a.unwrap();
        let b = res_b.unwrap();
        let wt_a = PathBuf::from(a["workspace_path"].as_str().unwrap());
        let wt_b = PathBuf::from(b["workspace_path"].as_str().unwrap());
        assert_ne!(wt_a, wt_b);

        // 各自 worktree 拥有互不覆盖的独立修改，且主工作区仍保持干净 ORIGINAL_MAIN!
        assert_eq!(
            std::fs::read_to_string(wt_a.join("shared.txt")).unwrap(),
            "ALPHA_PATCH_CONTENT"
        );
        assert_eq!(
            std::fs::read_to_string(wt_b.join("shared.txt")).unwrap(),
            "BETA_PATCH_CONTENT"
        );
        assert_eq!(
            std::fs::read_to_string(repo_dir.join("shared.txt")).unwrap(),
            "ORIGINAL_MAIN\n"
        );

        // kill_all 自动移除两个 git worktrees!
        rt.tool_registry()
            .get(MANAGE_SUBAGENTS_TOOL_NAME)
            .unwrap()
            .execute(json!({"action": "kill_all", "_parent_session_key": "parent_wt"}))
            .await
            .unwrap();
        assert!(!wt_a.exists());
        assert!(!wt_b.exists());

        // 验证 run_workflow Python IPC: parallel + call_tool + schema-validated agent + finish()
        let wf_tool = rt.tool_registry().get(RUN_WORKFLOW_TOOL_NAME).unwrap();
        let wf_out = wf_tool
            .execute(json!({
                "_parent_session_key": "parent_wf",
                "args": { "target_file": repo_dir.join("shared.txt").to_string_lossy() },
                "script": r#"
file_res = await call_tool("file_read", path=args["target_file"])
schema = {"type": "object", "required": ["module", "issues", "verdict"]}
reviews = await parallel(["m1", "m2"], lambda m: agent(f"Review {m}", schema=schema, role="Reviewer"))
finish({"file_header": file_res["content"].strip(), "review_count": len(reviews), "first_verdict": reviews[0]["verdict"]})
"#
            }))
            .await
            .unwrap();
        assert_eq!(wf_out["success"], true);
        assert_eq!(wf_out["result"]["file_header"], "ORIGINAL_MAIN");
        assert_eq!(wf_out["result"]["review_count"], 2);
        assert_eq!(wf_out["result"]["first_verdict"], "clean");
        let _ = Mutex::new(());
    }
}
