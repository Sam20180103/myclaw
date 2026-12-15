//! 内置高阶工具: 把 MemoryManager / SkillManager / SQLiteSessionStore / Plan / SubAgent 暴露为 Agent 可调用的 Tool。
//!
//! 这些工具构成 Agent 的高阶认知与自进化闭环:
//! - `memory`: 主动增删改查自身的持久记忆 (MEMORY.md, 支持关键词检索)
//! - `session_search`: 基于 SQLite FTS5 + BM25 的跨会话历史对话长时记忆检索
//! - `plan_manage`: 复杂多步任务的结构化步骤规划与进度追踪 (自动注入推理上下文)
//! - `skill_manage`: 创建/查询/修改/删除动态 Skill (创建走审批流程)
//! - `spawn_subagent`: 派生受限预算的子 Agent (支持 `research` 只读上下文隔离模式与 `tasks` 并发扇出)
//!
//! 放在 agent crate 是因为 agent 同时依赖 tool / memory / skill / storage 四者,
//! 避免在底层 crate 之间引入额外依赖。

use std::sync::Arc;

use async_trait::async_trait;
use dashmap::DashMap;
use rustclaw_memory::MemoryProvider;
use rustclaw_skill::{SkillLanguage, SkillManager};
use rustclaw_storage::SQLiteSessionStore;
use rustclaw_tool::{Tool, ToolError, ToolSchema};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// 记忆管理工具 — Agent 自主管理与检索持久记忆。
/// G6: 依赖 MemoryProvider 抽象,与具体记忆后端解耦。
pub struct MemoryTool {
    memory: Arc<dyn MemoryProvider>,
}

impl MemoryTool {
    pub fn new(memory: Arc<dyn MemoryProvider>) -> Self {
        Self { memory }
    }
}

#[async_trait]
impl Tool for MemoryTool {
    fn name(&self) -> &str {
        "memory"
    }

    fn description(&self) -> &str {
        "Manage and search your own long-term memory: add/replace/remove/list/search persistent notes about the user and ongoing work"
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "memory".to_string(),
            description: "Manage long-term memory. Use 'add' to remember a new fact, 'search' to query relevant notes by keywords, 'replace' to update an existing one, 'remove' to forget, 'list' to review all.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["add", "replace", "remove", "list", "search"],
                        "description": "Operation to perform"
                    },
                    "content": {
                        "type": "string",
                        "description": "For 'add': the fact to remember"
                    },
                    "query": {
                        "type": "string",
                        "description": "For 'search': keywords to look up in persistent memory"
                    },
                    "old_text": {
                        "type": "string",
                        "description": "For 'replace': substring of the memory to update"
                    },
                    "new_text": {
                        "type": "string",
                        "description": "For 'replace': the replacement text"
                    },
                    "text": {
                        "type": "string",
                        "description": "For 'remove': substring identifying the memory to delete"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "For 'search': maximum entries to return (default 8)"
                    }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        let action = params
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'action' parameter".to_string()))?;

        let map_err = |e: rustclaw_memory::MemoryError| ToolError::ExecutionFailed(e.to_string());

        match action {
            "add" => {
                let content = params
                    .get("content")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("'add' requires 'content'".to_string()))?;
                self.memory.add_entry(content).map_err(map_err)?;
                Ok(json!({ "success": true, "action": "add" }))
            }
            "replace" => {
                let old_text = params
                    .get("old_text")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("'replace' requires 'old_text'".to_string()))?;
                let new_text = params
                    .get("new_text")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("'replace' requires 'new_text'".to_string()))?;
                self.memory.replace_entry(old_text, new_text).map_err(map_err)?;
                Ok(json!({ "success": true, "action": "replace" }))
            }
            "remove" => {
                let text = params
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("'remove' requires 'text'".to_string()))?;
                self.memory.remove_entry(text).map_err(map_err)?;
                Ok(json!({ "success": true, "action": "remove" }))
            }
            "list" => {
                let entries: Vec<String> =
                    self.memory.get_entries().into_iter().map(|e| e.content).collect();
                let (used, limit) = self.memory.memory_usage();
                Ok(json!({ "entries": entries, "chars_used": used, "chars_limit": limit }))
            }
            "search" => {
                let query = params
                    .get("query")
                    .or_else(|| params.get("text"))
                    .or_else(|| params.get("content"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| ToolError::InvalidParams("'search' requires 'query'".to_string()))?;
                let limit = params
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(8)
                    .clamp(1, 25) as usize;
                let hits: Vec<String> = self
                    .memory
                    .search_entries(query, limit)
                    .into_iter()
                    .map(|e| e.content)
                    .collect();
                Ok(json!({
                    "query": query,
                    "count": hits.len(),
                    "matches": hits,
                }))
            }
            other => Err(ToolError::InvalidParams(format!("Unknown action: {}", other))),
        }
    }
}

/// 跨会话 FTS5 全文记忆检索工具名 (agent 内核注入 `_current_session_key` 时比对用)。
pub const SESSION_SEARCH_TOOL_NAME: &str = "session_search";

/// 跨会话历史检索工具 — 基于 SQLite FTS5 + BM25 检索过往所有历史会话中的关键事实、决策与上下文。
pub struct SessionSearchTool {
    store: Arc<SQLiteSessionStore>,
}

impl SessionSearchTool {
    pub fn new(store: Arc<SQLiteSessionStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for SessionSearchTool {
    fn name(&self) -> &str {
        SESSION_SEARCH_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Search past conversation history across all previous sessions using full-text search (SQLite FTS5 + BM25). Use this when the user refers to prior discussions, preferences, projects, IPs, or past decisions not in current messages."
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: SESSION_SEARCH_TOOL_NAME.to_string(),
            description: "Full-text search across historical sessions (supports Chinese and English keywords)".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Keywords or phrase to search in past conversations (e.g. '顺德 服务器 IP' or 'Tailscale config')"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum matching sessions to return (default 5, max 15)"
                    }
                },
                "required": ["query"]
            }),
        }
    }

    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        let query = params
            .get("query")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidParams("'query' is required".to_string()))?;
        let limit = params
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(5)
            .clamp(1, 15) as usize;
        let current_session = params.get("_current_session_key").and_then(|v| v.as_str());
        let hits = self.store.search_fts(query, current_session, limit);
        Ok(json!({
            "success": true,
            "query": query,
            "count": hits.len(),
            "results": hits,
        }))
    }
}

/// 结构化任务规划工具名 (agent 内核注入 `_current_session_key` 时比对用)。
pub const PLAN_MANAGE_TOOL_NAME: &str = "plan_manage";

/// 单个任务步骤状态
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanStep {
    pub title: String,
    pub status: String,
}

/// 将活跃任务步骤渲染为注入系统上下文的紧凑清单 (当所有步骤均完成/跳过或无步骤时返回 `None`)。
pub fn format_active_plan(steps: &[PlanStep]) -> Option<String> {
    if steps.is_empty() {
        return None;
    }
    let has_active = steps
        .iter()
        .any(|s| !matches!(s.status.as_str(), "done" | "skipped"));
    if !has_active {
        return None;
    }
    let mut lines = Vec::with_capacity(steps.len() + 2);
    lines.push("[当前任务执行计划]".to_string());
    for (idx, step) in steps.iter().enumerate() {
        let marker = match step.status.as_str() {
            "done" => "[x]",
            "in_progress" => "[~]",
            "failed" => "[!]",
            "skipped" => "[-]",
            _ => "[ ]",
        };
        lines.push(format!("{}. {} {} ({})", idx + 1, marker, step.title, step.status));
    }
    Some(lines.join("\n"))
}

/// 任务步骤规划工具 — 让中轻量模型在多步复杂任务中显式维护状态机,避免中途遗忘目标或原地打转。
pub struct PlanManageTool {
    plans: Arc<DashMap<String, Vec<PlanStep>>>,
}

impl PlanManageTool {
    pub fn new(plans: Arc<DashMap<String, Vec<PlanStep>>>) -> Self {
        Self { plans }
    }
}

#[async_trait]
impl Tool for PlanManageTool {
    fn name(&self) -> &str {
        PLAN_MANAGE_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Create, update, inspect, or clear a structured step-by-step execution checklist for complex multi-step tasks (3+ steps). Keeps your execution focused across tool turns."
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: PLAN_MANAGE_TOOL_NAME.to_string(),
            description: "Manage a structured step checklist for the current task ('update', 'get', or 'clear')".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["update", "get", "clear"],
                        "description": "Operation: 'update' replaces the step list, 'get' reads current steps, 'clear' removes the plan (default: 'update')"
                    },
                    "steps": {
                        "type": "array",
                        "description": "Ordered list of 2-10 task steps for 'update'",
                        "items": {
                            "type": "object",
                            "properties": {
                                "title": { "type": "string", "description": "Concise imperative step title" },
                                "status": {
                                    "type": "string",
                                    "enum": ["pending", "in_progress", "done", "failed", "skipped"],
                                    "description": "Current status of this step"
                                }
                            },
                            "required": ["title", "status"]
                        }
                    }
                }
            }),
        }
    }

    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        let session_key = params
            .get("_current_session_key")
            .and_then(|v| v.as_str())
            .unwrap_or("default")
            .to_string();
        let action = params
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("update");

        match action {
            "update" => {
                let raw_steps = params
                    .get("steps")
                    .and_then(|v| v.as_array())
                    .ok_or_else(|| ToolError::InvalidParams("'update' requires 'steps' array".to_string()))?;
                if raw_steps.len() > 12 {
                    return Err(ToolError::InvalidParams(
                        "Plan cannot exceed 12 steps; group small tasks together".to_string(),
                    ));
                }
                let mut parsed = Vec::with_capacity(raw_steps.len());
                for item in raw_steps {
                    let title = item
                        .get("title")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| ToolError::InvalidParams("Each step requires a non-empty 'title'".to_string()))?;
                    let status = item
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("pending");
                    if !matches!(status, "pending" | "in_progress" | "done" | "failed" | "skipped") {
                        return Err(ToolError::InvalidParams(format!(
                            "Invalid step status '{}'; expected pending|in_progress|done|failed|skipped",
                            status
                        )));
                    }
                    parsed.push(PlanStep {
                        title: title.to_string(),
                        status: status.to_string(),
                    });
                }
                if parsed.is_empty() {
                    self.plans.remove(&session_key);
                } else {
                    self.plans.insert(session_key, parsed.clone());
                }
                let done_count = parsed.iter().filter(|s| s.status == "done").count();
                Ok(json!({
                    "success": true,
                    "action": "update",
                    "total_steps": parsed.len(),
                    "done_steps": done_count,
                    "steps": parsed,
                }))
            }
            "get" => {
                let steps = self
                    .plans
                    .get(&session_key)
                    .map(|s| s.clone())
                    .unwrap_or_default();
                Ok(json!({
                    "success": true,
                    "action": "get",
                    "steps": steps,
                }))
            }
            "clear" => {
                self.plans.remove(&session_key);
                Ok(json!({ "success": true, "action": "clear" }))
            }
            other => Err(ToolError::InvalidParams(format!("Unknown action: {}", other))),
        }
    }
}

/// 专家 SOP 按需懒加载工具名 (免审批只读知识工具)。
pub const SKILL_LOAD_TOOL_NAME: &str = "skill_load";

/// `SKILL.md` 专家标准作业程序 (SOP) 懒加载工具 —
/// 系统提示词中只注入一行极简 `(name, description)` 目录,
/// Agent 需要执行对应领域任务时调用 `skill_load` 按需读取完整 Markdown 专家指南,无需人工审批。
pub struct SkillLoadTool {
    skills: Arc<SkillManager>,
}

impl SkillLoadTool {
    pub fn new(skills: Arc<SkillManager>) -> Self {
        Self { skills }
    }
}

#[async_trait]
impl Tool for SkillLoadTool {
    fn name(&self) -> &str {
        SKILL_LOAD_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Load the full Markdown instructions of a SKILL.md expert Standard Operating Procedure (SOP) playbook by name (or pass name='list' to view the SOP catalog). Approval-free."
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: SKILL_LOAD_TOOL_NAME.to_string(),
            description: "Lazy-load full expert SOP instructions by SOP name (e.g. 'deep-web-research', 'codebase-investigation', 'daily-briefing', or 'list')".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "SOP name from the system prompt catalog, or 'list' to list all available SOP playbooks"
                    }
                },
                "required": ["name"]
            }),
        }
    }

    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        let name = params
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidParams("'name' is required".to_string()))?;

        if name.eq_ignore_ascii_case("list") {
            let sops: Vec<Value> = self
                .skills
                .list_sops()
                .into_iter()
                .map(|s| {
                    json!({
                        "name": s.name,
                        "description": s.description,
                        "tags": s.tags,
                        "builtin": s.builtin,
                    })
                })
                .collect();
            return Ok(json!({
                "success": true,
                "count": sops.len(),
                "sops": sops,
            }));
        }

        if let Some(sop) = self.skills.get_sop(name) {
            // A2: 复合目录型 SKILL.md 加载时自动将其根目录加入会话只读白名单，并返回 references/ 与 scripts/ 清单实现二级渐进式披露
            if let Some(ref root) = sop.root_dir {
                rustclaw_tool::register_extra_allowed_dir(root);
            }
            let mut resp = json!({
                "success": true,
                "kind": "skill",
                "name": sop.name,
                "description": sop.description,
                "tags": sop.tags,
                "builtin": sop.builtin,
                "instructions": sop.body,
            });
            if let Some(obj) = resp.as_object_mut() {
                if let Some(ref root) = sop.root_dir {
                    obj.insert(
                        "skill_root_dir".to_string(),
                        json!(root.to_string_lossy().to_string()),
                    );
                }
                if !sop.references.is_empty() {
                    obj.insert("references".to_string(), json!(sop.references));
                }
                if !sop.scripts.is_empty() {
                    obj.insert("scripts".to_string(), json!(sop.scripts));
                }
            }
            Ok(resp)
        } else if let Some(rule) = self.skills.get_model_decision_rule(name) {
            Ok(json!({
                "success": true,
                "kind": "rule",
                "name": rule.name,
                "description": rule.description,
                "layer": rule.layer,
                "source_path": rule.canonical_path.to_string_lossy(),
                "instructions": rule.body,
            }))
        } else {
            let available: Vec<String> = self
                .skills
                .get_sop_catalog()
                .into_iter()
                .map(|(n, _)| n)
                .collect();
            Err(ToolError::NotFound(format!(
                "SOP '{}' not found. Available SOPs: {}",
                name,
                available.join(", ")
            )))
        }
    }
}

/// Skill 管理工具 — Agent 自主创建/查询/修改/删除动态 Skill 与声明式 `SKILL.md` 专家 SOP。
///
/// `create` 会经过 SkillManager 的审批流程 (require_approval=true 时进入 pending,
/// 需用户审批后才激活)。审批本身仍由用户掌控,不暴露给 Agent。
pub struct SkillManageTool {
    skills: Arc<SkillManager>,
}

impl SkillManageTool {
    pub fn new(skills: Arc<SkillManager>) -> Self {
        Self { skills }
    }
}

fn parse_language(s: &str) -> Result<SkillLanguage, ToolError> {
    match s.to_lowercase().as_str() {
        "rust" => Ok(SkillLanguage::Rust),
        "python" | "py" => Ok(SkillLanguage::Python),
        "shell" | "bash" | "sh" => Ok(SkillLanguage::Shell),
        "javascript" | "js" => Ok(SkillLanguage::JavaScript),
        other => Err(ToolError::InvalidParams(format!("Unsupported language: {}", other))),
    }
}

#[async_trait]
impl Tool for SkillManageTool {
    fn name(&self) -> &str {
        "skill_manage"
    }

    fn description(&self) -> &str {
        "Create/list/patch/delete reusable Skills. New skills go through the user approval workflow before becoming active."
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "skill_manage".to_string(),
            description: "Manage dynamic executable Skills and declarative SKILL.md SOP playbooks. Use 'create_sop'/'delete_sop' for approval-free Markdown SOP playbooks, or 'create'/'patch'/'delete' for executable code skills (submitted for user approval), and 'list' to inspect all.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["create", "list", "patch", "delete", "create_sop", "delete_sop"],
                        "description": "Operation to perform"
                    },
                    "name": { "type": "string", "description": "Skill or SOP name (ASCII alphanumeric, '-', '_')" },
                    "description": { "type": "string", "description": "Concise one-line description of when/how to use it" },
                    "body": { "type": "string", "description": "For 'create_sop': Markdown SOP playbook body" },
                    "tags": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "For 'create_sop': optional topic tags"
                    },
                    "language": {
                        "type": "string",
                        "enum": ["python", "shell", "javascript", "rust"],
                        "description": "For 'create': implementation language"
                    },
                    "source_code": { "type": "string", "description": "For 'create': the skill source code" },
                    "parameters": { "type": "object", "description": "For 'create': JSON-schema of the skill's parameters" },
                    "id": { "type": "string", "description": "For 'patch'/'delete': the skill id" },
                    "patch": { "type": "object", "description": "For 'patch': fields to update" }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        let action = params
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'action' parameter".to_string()))?;

        let map_err = |e: rustclaw_skill::SkillError| ToolError::ExecutionFailed(e.to_string());

        match action {
            "create" => {
                let name = params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("'create' requires 'name'".to_string()))?;
                let description = params
                    .get("description")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("'create' requires 'description'".to_string()))?;
                let language = parse_language(
                    params
                        .get("language")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| ToolError::InvalidParams("'create' requires 'language'".to_string()))?,
                )?;
                let source_code = params
                    .get("source_code")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("'create' requires 'source_code'".to_string()))?;
                let parameters = params.get("parameters").cloned().unwrap_or_else(|| json!({}));

                let definition = self
                    .skills
                    .create_skill(name, description, language, source_code, parameters)
                    .map_err(map_err)?;
                let id = self.skills.submit_skill(definition).await.map_err(map_err)?;
                Ok(json!({
                    "success": true,
                    "action": "create",
                    "skill_id": id,
                    "note": "Skill submitted; awaits user approval before activation."
                }))
            }
            "list" => {
                let active: Vec<Value> = self
                    .skills
                    .get_active_skills()
                    .into_iter()
                    .map(|r| json!({ "id": r.definition.id, "name": r.definition.name, "status": "active" }))
                    .collect();
                let pending: Vec<Value> = self
                    .skills
                    .get_pending_skills()
                    .into_iter()
                    .map(|r| json!({ "id": r.definition.id, "name": r.definition.name, "status": "pending" }))
                    .collect();
                let sops: Vec<Value> = self
                    .skills
                    .list_sops()
                    .into_iter()
                    .map(|s| json!({ "name": s.name, "description": s.description, "builtin": s.builtin }))
                    .collect();
                Ok(json!({ "active": active, "pending": pending, "sops": sops }))
            }
            "create_sop" => {
                let name = params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("'create_sop' requires 'name'".to_string()))?;
                let description = params
                    .get("description")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("'create_sop' requires 'description'".to_string()))?;
                let body = params
                    .get("body")
                    .or_else(|| params.get("source_code"))
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("'create_sop' requires 'body'".to_string()))?;
                let tags: Vec<String> = params
                    .get("tags")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::trim))
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let sop = self
                    .skills
                    .upsert_sop(name, description, tags, body)
                    .await
                    .map_err(map_err)?;
                Ok(json!({
                    "success": true,
                    "action": "create_sop",
                    "name": sop.name,
                    "description": sop.description,
                    "note": "Declarative SKILL.md SOP saved and immediately available via skill_load."
                }))
            }
            "delete_sop" => {
                let name = params
                    .get("name")
                    .or_else(|| params.get("id"))
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("'delete_sop' requires 'name'".to_string()))?;
                self.skills.delete_sop(name).await.map_err(map_err)?;
                Ok(json!({ "success": true, "action": "delete_sop", "name": name }))
            }
            "patch" => {
                let id = params
                    .get("id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("'patch' requires 'id'".to_string()))?;
                let patch = params
                    .get("patch")
                    .ok_or_else(|| ToolError::InvalidParams("'patch' requires 'patch' object".to_string()))?;
                self.skills.patch_skill(id, patch).await.map_err(map_err)?;
                Ok(json!({ "success": true, "action": "patch", "skill_id": id }))
            }
            "delete" => {
                let id = params
                    .get("id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("'delete' requires 'id'".to_string()))?;
                self.skills.delete_skill(id).await.map_err(map_err)?;
                Ok(json!({ "success": true, "action": "delete", "skill_id": id }))
            }
            other => Err(ToolError::InvalidParams(format!("Unknown action: {}", other))),
        }
    }
}

/// G10: spawn_subagent 工具名 (agent 内核注入 `_parent_session_key` 时比对用)。
pub const SUBAGENT_TOOL_NAME: &str = "spawn_subagent";

/// 子 Agent 运行模式:
/// - `Research` (默认): 只读工具策略 + 独立上下文调研提示词,防止大段原始网页/代码噪音污染父会话上下文
/// - `General`: 沿用父会话工具策略执行通用独立子任务
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubAgentMode {
    Research,
    General,
}

impl SubAgentMode {
    pub fn from_param(s: Option<&str>) -> Result<Self, ToolError> {
        match s.unwrap_or("research") {
            "research" => Ok(Self::Research),
            "general" => Ok(Self::General),
            other => Err(ToolError::InvalidParams(format!(
                "Invalid sub-agent mode '{}'; expected 'research' or 'general'",
                other
            ))),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Research => "research",
            Self::General => "general",
        }
    }
}

/// G10: 子 Agent 派生工具 — 把独立调研或可并行拆分的子任务交给受限预算的子会话执行。
///
/// - 持 `Weak<AgentRuntime>` 防循环引用 (runtime 拥有注册表,注册表拥有工具)。
/// - 并发上限 (含嵌套派生与批量扇出) 由 `active` 计数 + RAII 守卫约束,防递归爆炸与计数泄漏。
/// - 默认 `mode = "research"` 自动隔离在只读工具沙箱中运行,仅向父会话回传高信噪比结论。
pub struct SubAgentTool {
    runtime: std::sync::Weak<crate::AgentRuntime>,
    active: Arc<std::sync::atomic::AtomicUsize>,
}

/// 同时在跑的子 Agent 上限 (含嵌套与并发扇出)。
const MAX_ACTIVE_SUBAGENTS: usize = 4;
/// 单个子 Agent 迭代预算上限。
const MAX_SUBAGENT_BUDGET: u32 = 10;

struct SubAgentSlotGuard {
    counter: Arc<std::sync::atomic::AtomicUsize>,
    slots: usize,
}

impl Drop for SubAgentSlotGuard {
    fn drop(&mut self) {
        self.counter
            .fetch_sub(self.slots, std::sync::atomic::Ordering::SeqCst);
    }
}

impl SubAgentTool {
    pub fn new(runtime: std::sync::Weak<crate::AgentRuntime>) -> Self {
        Self {
            runtime,
            active: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    fn try_acquire_slots(&self, count: usize) -> Result<SubAgentSlotGuard, ToolError> {
        use std::sync::atomic::Ordering;
        loop {
            let current = self.active.load(Ordering::SeqCst);
            if current + count > MAX_ACTIVE_SUBAGENTS {
                return Err(ToolError::ExecutionFailed(format!(
                    "too many active sub-agents (requested {}, active {}, max {})",
                    count, current, MAX_ACTIVE_SUBAGENTS
                )));
            }
            if self
                .active
                .compare_exchange(current, current + count, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return Ok(SubAgentSlotGuard {
                    counter: self.active.clone(),
                    slots: count,
                });
            }
        }
    }
}

#[async_trait]
impl Tool for SubAgentTool {
    fn name(&self) -> &str {
        SUBAGENT_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Delegate one or multiple independent subtasks (e.g., deep multi-source web research or large codebase exploration) to isolated, budget-limited sub-agents. Defaults to 'research' mode (read-only tools, keeps noisy raw outputs out of your main context) and supports parallel fan-out via 'tasks'."
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: SUBAGENT_TOOL_NAME.to_string(),
            description: "Spawn one ('task') or parallel ('tasks', up to 4) isolated sub-agents. Use mode='research' (default, read-only) for web/code investigation or mode='general' for general subtasks.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "task": {
                        "type": "string",
                        "description": "Single self-contained task description for one sub-agent"
                    },
                    "tasks": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of 1-4 independent subtasks to execute concurrently in parallel"
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["research", "general"],
                        "description": "Sub-agent isolation mode: 'research' (default, read-only search/inspection tools) or 'general'"
                    },
                    "max_iterations": {
                        "type": "integer",
                        "description": "Iteration budget per sub-agent (default 5, max 10)"
                    }
                }
            }),
        }
    }

    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        let single_task = params
            .get("task")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let batch_tasks: Option<Vec<String>> = params
            .get("tasks")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| item.as_str().map(str::trim))
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty());

        if single_task.is_none() && batch_tasks.is_none() {
            return Err(ToolError::InvalidParams(
                "Either 'task' (non-empty string) or 'tasks' (non-empty array of strings) is required".to_string(),
            ));
        }

        let mode = SubAgentMode::from_param(params.get("mode").and_then(|v| v.as_str()))?;
        let budget = params
            .get("max_iterations")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32)
            .unwrap_or(5)
            .clamp(1, MAX_SUBAGENT_BUDGET);
        // 由 agent 内核注入,不来自模型
        let parent = params
            .get("_parent_session_key")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();

        let runtime = self
            .runtime
            .upgrade()
            .ok_or_else(|| ToolError::ExecutionFailed("agent runtime dropped".to_string()))?;

        if let Some(tasks) = batch_tasks {
            if tasks.len() > MAX_ACTIVE_SUBAGENTS {
                return Err(ToolError::InvalidParams(format!(
                    "'tasks' cannot exceed {} parallel sub-agents per call",
                    MAX_ACTIVE_SUBAGENTS
                )));
            }
            let _guard = self.try_acquire_slots(tasks.len())?;
            let futs = tasks.iter().map(|t| {
                let rt = runtime.clone();
                let parent_ref = parent.clone();
                let task_str = t.clone();
                async move {
                    let res = rt
                        .process_subtask_with_mode(&task_str, &parent_ref, budget, mode)
                        .await;
                    (task_str, res)
                }
            });
            let joined = futures_util::future::join_all(futs).await;
            let mut items = Vec::with_capacity(joined.len());
            for (t, res) in joined {
                match res {
                    Ok((child_key, text)) => items.push(json!({
                        "task": t,
                        "success": true,
                        "session_key": child_key,
                        "result": text,
                    })),
                    Err(e) => items.push(json!({
                        "task": t,
                        "success": false,
                        "error": e.to_string(),
                    })),
                }
            }
            return Ok(json!({
                "success": true,
                "mode": mode.as_str(),
                "count": items.len(),
                "results": items,
            }));
        }

        let task = single_task.unwrap_or_default();
        let _guard = self.try_acquire_slots(1)?;
        match runtime
            .process_subtask_with_mode(&task, &parent, budget, mode)
            .await
        {
            Ok((child_key, text)) => Ok(json!({
                "success": true,
                "mode": mode.as_str(),
                "session_key": child_key,
                "result": text,
            })),
            Err(e) => Err(ToolError::ExecutionFailed(format!("sub-agent failed: {}", e))),
        }
    }
}
