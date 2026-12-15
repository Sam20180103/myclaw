//! A3: 确定性生命周期钩子 (`Lifecycle Hooks`)。
//!
//! 支持从已启用 Plugin `hooks.json`、Profile 级 `Config::hooks_config_path()` 及工作区 `.rustclaw/hooks.json`
//! 加载 6 类生命周期拦截器，通过受控子进程（`stdin` JSON 输入 → `stdout` JSON 输出，默认 10s 超时）确定性执行：
//! - `SessionStart`: 新会话首次启动时注入环境状态或欢迎上下文
//! - `PreInvocation`: 每轮调用 LLM 前门禁或动态提醒（带 `invocation_num` 防重复注入）
//! - `PreToolUse`: 正则 `matcher` 匹配工具名，四态决策 (`allow` | `deny` | `ask` | `force_ask`) + `overwrite` 顶层参数覆写
//! - `PostToolUse`: 工具结果写入历史前的敏感脱敏 (`overwrite_result`) 或附加诊断 (`append_output`)
//! - `PostInvocation`: 单轮工具批次结束后的 `terminate` / `inject_messages`
//! - `Stop`: Agent 即将结束本轮循环时的完成度验收拦截（带 `continuation_active` + 硬上限防死循环）

use parking_lot::RwLock;
use regex::Regex;
use rustclaw_config::Config;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tracing::warn;

/// 单轮调用中 `Stop` Hook 强制续跑的最大次数硬上限，彻底杜绝异常脚本导致死循环。
pub const MAX_STOP_CONTINUATIONS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HookEventKind {
    SessionStart,
    PreInvocation,
    PreToolUse,
    PostToolUse,
    PostInvocation,
    Stop,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookSpec {
    /// 执行命令（经 `sh -c <command>` 运行）
    pub command: String,
    /// 可选工具名正则匹配器（用于 `PreToolUse` / `PostToolUse`，缺省匹配全部 `.*`）
    #[serde(default)]
    pub matcher: Option<String>,
    /// 超时时间（毫秒，默认 10000ms）
    #[serde(default = "default_hook_timeout_ms")]
    pub timeout_ms: u64,
    /// 失败策略：`false` (默认) = Fail-open；`true` = Fail-closed（安全级策略超时/崩溃时拒绝执行）
    #[serde(default)]
    pub fail_closed: bool,
    /// 自动记录该钩子声明所在的工作目录（执行子进程时作为默认 CWD）
    #[serde(skip)]
    pub working_dir: Option<PathBuf>,
}

fn default_hook_timeout_ms() -> u64 {
    10_000
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[allow(non_snake_case)]
pub struct HooksConfigMap {
    #[serde(default, alias = "session_start")]
    pub SessionStart: Vec<HookSpec>,
    #[serde(default, alias = "pre_invocation")]
    pub PreInvocation: Vec<HookSpec>,
    #[serde(default, alias = "pre_tool_use")]
    pub PreToolUse: Vec<HookSpec>,
    #[serde(default, alias = "post_tool_use")]
    pub PostToolUse: Vec<HookSpec>,
    #[serde(default, alias = "post_invocation")]
    pub PostInvocation: Vec<HookSpec>,
    #[serde(default, alias = "stop")]
    pub Stop: Vec<HookSpec>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[allow(non_snake_case)]
pub struct HooksConfigFile {
    #[serde(default)]
    pub hooks: Option<HooksConfigMap>,
    #[serde(default)]
    pub SessionStart: Vec<HookSpec>,
    #[serde(default)]
    pub PreInvocation: Vec<HookSpec>,
    #[serde(default)]
    pub PreToolUse: Vec<HookSpec>,
    #[serde(default)]
    pub PostToolUse: Vec<HookSpec>,
    #[serde(default)]
    pub PostInvocation: Vec<HookSpec>,
    #[serde(default)]
    pub Stop: Vec<HookSpec>,
}

impl HooksConfigFile {
    fn into_map(self) -> HooksConfigMap {
        let mut base = self.hooks.unwrap_or_default();
        base.SessionStart.extend(self.SessionStart);
        base.PreInvocation.extend(self.PreInvocation);
        base.PreToolUse.extend(self.PreToolUse);
        base.PostToolUse.extend(self.PostToolUse);
        base.PostInvocation.extend(self.PostInvocation);
        base.Stop.extend(self.Stop);
        base
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PreToolDecision {
    #[default]
    Allow,
    Deny,
    Ask,
    ForceAsk,
}

#[derive(Debug, Clone, Default)]
pub struct PreToolHookOutcome {
    pub decision: PreToolDecision,
    pub reason: Option<String>,
    pub overwritten_args: Option<Value>,
    pub rewritten_keys: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct PostToolHookOutcome {
    pub final_result: String,
}

#[derive(Debug, Clone, Default)]
pub struct InvocationHookOutcome {
    pub inject_messages: Vec<String>,
    pub terminate: bool,
    pub force_continue: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct StopHookOutcome {
    pub should_continue: bool,
    pub reason: Option<String>,
}

#[derive(Default)]
pub struct HookRegistry {
    hooks: RwLock<HooksConfigMap>,
    initialized_sessions: RwLock<HashSet<String>>,
}

impl HookRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        let h = self.hooks.read();
        h.SessionStart.is_empty()
            && h.PreInvocation.is_empty()
            && h.PreToolUse.is_empty()
            && h.PostToolUse.is_empty()
            && h.PostInvocation.is_empty()
            && h.Stop.is_empty()
    }

    /// 自动发现候选 `hooks.json` 文件路径（插件 < Profile < 工作区祖先链，按 canonicalize 去重）。
    pub fn discover_config_paths(
        workspace_dir: Option<&Path>,
        plugin_hook_configs: &[PathBuf],
    ) -> Vec<PathBuf> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut push_unique = |p: PathBuf| {
            if p.is_file() {
                let canon = std::fs::canonicalize(&p).unwrap_or(p);
                if seen.insert(canon.clone()) {
                    out.push(canon);
                }
            }
        };

        for p in plugin_hook_configs {
            push_unique(p.clone());
        }
        push_unique(Config::hooks_config_path());

        if let Some(ws) = workspace_dir {
            let ancestors = rustclaw_skill::collect_workspace_ancestors(ws);
            for anc in ancestors {
                push_unique(anc.join(".agents").join("hooks.json"));
                push_unique(anc.join(".rustclaw").join("hooks.json"));
            }
        }
        out
    }

    pub fn load_config_files(&self, paths: &[PathBuf]) -> Result<usize, String> {
        let mut merged = HooksConfigMap::default();
        let mut total = 0usize;

        for path in paths {
            if !path.is_file() {
                continue;
            }
            let raw = std::fs::read_to_string(path)
                .map_err(|e| format!("Failed to read hooks file '{}': {e}", path.display()))?;
            let parsed: HooksConfigFile = serde_json::from_str(&raw)
                .map_err(|e| format!("Invalid JSON in hooks file '{}': {e}", path.display()))?;
            let mut map = parsed.into_map();

            // 工作目录取 `.rustclaw/hooks.json` 的上一级项目目录（若非 `.rustclaw`/`.agents` 则取所在目录）
            let wd = infer_hook_working_dir(path);
            for list in [
                &mut map.SessionStart,
                &mut map.PreInvocation,
                &mut map.PreToolUse,
                &mut map.PostToolUse,
                &mut map.PostInvocation,
                &mut map.Stop,
            ] {
                for spec in list.iter_mut() {
                    if spec.working_dir.is_none() {
                        spec.working_dir = wd.clone();
                    }
                    total += 1;
                }
            }

            merged.SessionStart.extend(map.SessionStart);
            merged.PreInvocation.extend(map.PreInvocation);
            merged.PreToolUse.extend(map.PreToolUse);
            merged.PostToolUse.extend(map.PostToolUse);
            merged.PostInvocation.extend(map.PostInvocation);
            merged.Stop.extend(map.Stop);
        }

        *self.hooks.write() = merged;
        Ok(total)
    }

    pub fn set_hooks_map(&self, map: HooksConfigMap) {
        *self.hooks.write() = map;
    }

    pub fn clear_session(&self, session_key: &str) {
        self.initialized_sessions.write().remove(session_key);
    }

    /// 首次进入某会话时触发一次 `SessionStart` 钩子。
    pub async fn run_session_start(&self, session_key: &str, channel: &str) -> Vec<String> {
        let specs = self.hooks.read().SessionStart.clone();
        if specs.is_empty() {
            return Vec::new();
        }
        {
            let mut init = self.initialized_sessions.write();
            if !init.insert(session_key.to_string()) {
                return Vec::new();
            }
        }
        let payload = json!({
            "event": "SessionStart",
            "session_key": session_key,
            "channel": channel,
        });
        let mut injected = Vec::new();
        for spec in &specs {
            if let Ok(Some(val)) = execute_hook_process(spec, &payload).await {
                collect_injected_messages(&val, &mut injected);
            }
        }
        injected
    }

    pub async fn run_pre_invocation(
        &self,
        session_key: &str,
        invocation_num: u32,
        message_count: usize,
    ) -> InvocationHookOutcome {
        let specs = self.hooks.read().PreInvocation.clone();
        if specs.is_empty() {
            return InvocationHookOutcome::default();
        }
        let payload = json!({
            "event": "PreInvocation",
            "session_key": session_key,
            "invocation_num": invocation_num,
            "message_count": message_count,
        });
        run_invocation_hooks(&specs, &payload).await
    }

    pub async fn run_post_invocation(
        &self,
        session_key: &str,
        invocation_num: u32,
        tool_count: usize,
    ) -> InvocationHookOutcome {
        let specs = self.hooks.read().PostInvocation.clone();
        if specs.is_empty() {
            return InvocationHookOutcome::default();
        }
        let payload = json!({
            "event": "PostInvocation",
            "session_key": session_key,
            "invocation_num": invocation_num,
            "tool_count": tool_count,
        });
        run_invocation_hooks(&specs, &payload).await
    }

    /// 执行 `PreToolUse` 钩子链：支持正则 `matcher`、四态决策优先级提升 (`deny` > `force_ask` > `ask` > `allow`) 与 `overwrite` 参数覆写。
    pub async fn run_pre_tool_use(
        &self,
        session_key: &str,
        tool_name: &str,
        qualified_tool_name: &str,
        initial_args: &Value,
    ) -> PreToolHookOutcome {
        let specs = self.hooks.read().PreToolUse.clone();
        if specs.is_empty() {
            return PreToolHookOutcome::default();
        }

        let mut current_args = initial_args.clone();
        let mut rewritten_keys: Vec<String> = Vec::new();
        let mut decision = PreToolDecision::Allow;
        let mut final_reason: Option<String> = None;

        for spec in &specs {
            if !matcher_matches(spec.matcher.as_deref(), tool_name, qualified_tool_name) {
                continue;
            }
            let payload = json!({
                "event": "PreToolUse",
                "session_key": session_key,
                "tool_name": tool_name,
                "qualified_tool_name": qualified_tool_name,
                "arguments": current_args,
            });
            match execute_hook_process(spec, &payload).await {
                Ok(Some(val)) => {
                    if let Some(reason) = val.get("reason").and_then(|r| r.as_str()) {
                        if !reason.trim().is_empty() {
                            final_reason = Some(reason.trim().to_string());
                        }
                    }
                    if let Some(dec_str) = val.get("decision").and_then(|d| d.as_str()) {
                        let next_dec = match dec_str.trim().to_ascii_lowercase().as_str() {
                            "deny" | "block" => PreToolDecision::Deny,
                            "force_ask" => PreToolDecision::ForceAsk,
                            "ask" => PreToolDecision::Ask,
                            _ => PreToolDecision::Allow,
                        };
                        if next_dec == PreToolDecision::Deny {
                            return PreToolHookOutcome {
                                decision: PreToolDecision::Deny,
                                reason: final_reason.or_else(|| {
                                    Some("blocked by PreToolUse lifecycle hook".to_string())
                                }),
                                overwritten_args: None,
                                rewritten_keys,
                            };
                        }
                        decision = merge_pre_tool_decision(decision, next_dec);
                    }
                    // 应用顶层参数覆写 (`overwrite`)
                    if let Some(over_obj) = val.get("overwrite").and_then(|o| o.as_object()) {
                        if !current_args.is_object() {
                            current_args = json!({});
                        }
                        if let Some(target_obj) = current_args.as_object_mut() {
                            for (k, v) in over_obj {
                                if target_obj.get(k) != Some(v) {
                                    if !rewritten_keys.contains(k) {
                                        rewritten_keys.push(k.clone());
                                    }
                                    target_obj.insert(k.clone(), v.clone());
                                }
                            }
                        }
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    if spec.fail_closed {
                        return PreToolHookOutcome {
                            decision: PreToolDecision::Deny,
                            reason: Some(format!("fail-closed PreToolUse hook error: {err}")),
                            overwritten_args: None,
                            rewritten_keys,
                        };
                    }
                    warn!("PreToolUse hook failed open: {}", err);
                }
            }
        }

        let overwritten_args = (!rewritten_keys.is_empty()).then_some(current_args);
        PreToolHookOutcome {
            decision,
            reason: final_reason,
            overwritten_args,
            rewritten_keys,
        }
    }

    /// 执行 `PostToolUse` 钩子链：支持结果脱敏覆写 (`overwrite_result`) 与追加诊断 (`append_output`)。
    pub async fn run_post_tool_use(
        &self,
        session_key: &str,
        tool_name: &str,
        qualified_tool_name: &str,
        arguments: &Value,
        raw_result: &str,
        is_error: bool,
    ) -> PostToolHookOutcome {
        let specs = self.hooks.read().PostToolUse.clone();
        if specs.is_empty() {
            return PostToolHookOutcome {
                final_result: raw_result.to_string(),
            };
        }

        let mut current = raw_result.to_string();
        for spec in &specs {
            if !matcher_matches(spec.matcher.as_deref(), tool_name, qualified_tool_name) {
                continue;
            }
            let payload = json!({
                "event": "PostToolUse",
                "session_key": session_key,
                "tool_name": tool_name,
                "qualified_tool_name": qualified_tool_name,
                "arguments": arguments,
                "result": current,
                "is_error": is_error,
            });
            if let Ok(Some(val)) = execute_hook_process(spec, &payload).await {
                if let Some(over) = val.get("overwrite_result").and_then(|v| v.as_str()) {
                    current = over.to_string();
                }
                if let Some(append) = val
                    .get("append_output")
                    .or_else(|| val.get("append_diagnostic"))
                    .and_then(|v| v.as_str())
                {
                    if !append.trim().is_empty() {
                        current.push_str("\n\n");
                        current.push_str(append.trim());
                    }
                }
            }
        }

        PostToolHookOutcome {
            final_result: current,
        }
    }

    /// 执行 `Stop` 钩子链：带 `continuation_active` 与 `MAX_STOP_CONTINUATIONS` 硬上限防死循环保护。
    pub async fn run_stop(
        &self,
        session_key: &str,
        termination_reason: &str,
        response_text: &str,
        fully_idle: bool,
        stop_continuation_count: u32,
    ) -> StopHookOutcome {
        let specs = self.hooks.read().Stop.clone();
        if specs.is_empty() || stop_continuation_count >= MAX_STOP_CONTINUATIONS {
            return StopHookOutcome::default();
        }
        let continuation_active = stop_continuation_count > 0;
        let payload = json!({
            "event": "Stop",
            "session_key": session_key,
            "termination_reason": termination_reason,
            "response_text": response_text,
            "fully_idle": fully_idle,
            "continuation_active": continuation_active,
            "stop_continuation_count": stop_continuation_count,
        });

        for spec in &specs {
            if let Ok(Some(val)) = execute_hook_process(spec, &payload).await {
                let decision = val
                    .get("decision")
                    .and_then(|d| d.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if decision == "continue" || decision == "block" {
                    let reason = val
                        .get("reason")
                        .and_then(|r| r.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            "Stop hook required additional verification before completing."
                                .to_string()
                        });
                    return StopHookOutcome {
                        should_continue: true,
                        reason: Some(reason),
                    };
                }
            }
        }
        StopHookOutcome::default()
    }
}

fn infer_hook_working_dir(hooks_json_path: &Path) -> Option<PathBuf> {
    let parent = hooks_json_path.parent()?;
    let dir_name = parent.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if matches!(dir_name, ".rustclaw" | ".agents") {
        parent.parent().map(Path::to_path_buf)
    } else {
        Some(parent.to_path_buf())
    }
}

fn matcher_matches(matcher: Option<&str>, tool_name: &str, qualified_name: &str) -> bool {
    let Some(pat) = matcher.map(str::trim).filter(|s| !s.is_empty() && *s != "*") else {
        return true;
    };
    let anchored = if pat.starts_with('^') || pat.ends_with('$') {
        pat.to_string()
    } else {
        format!("^(?:{pat})$")
    };
    Regex::new(&anchored)
        .is_ok_and(|re| re.is_match(tool_name) || re.is_match(qualified_name))
}

fn merge_pre_tool_decision(a: PreToolDecision, b: PreToolDecision) -> PreToolDecision {
    use PreToolDecision::*;
    match (a, b) {
        (Deny, _) | (_, Deny) => Deny,
        (ForceAsk, _) | (_, ForceAsk) => ForceAsk,
        (Ask, _) | (_, Ask) => Ask,
        _ => Allow,
    }
}

fn collect_injected_messages(val: &Value, out: &mut Vec<String>) {
    if let Some(arr) = val.get("inject_messages").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                out.push(s.to_string());
            }
        }
    } else if let Some(s) = val
        .get("inject_message")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push(s.to_string());
    }
}

async fn run_invocation_hooks(specs: &[HookSpec], payload: &Value) -> InvocationHookOutcome {
    let mut out = InvocationHookOutcome::default();
    for spec in specs {
        if let Ok(Some(val)) = execute_hook_process(spec, payload).await {
            collect_injected_messages(&val, &mut out.inject_messages);
            if val.get("terminate").and_then(|v| v.as_bool()) == Some(true) {
                out.terminate = true;
            }
            if val.get("force_continue").and_then(|v| v.as_bool()) == Some(true) {
                out.force_continue = true;
            }
            if let Some(r) = val
                .get("reason")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.reason = Some(r.to_string());
            }
            if out.terminate {
                break;
            }
        }
    }
    out
}

async fn execute_hook_process(spec: &HookSpec, input: &Value) -> Result<Option<Value>, String> {
    let serialized = serde_json::to_vec(input).map_err(|e| e.to_string())?;
    let timeout = Duration::from_millis(spec.timeout_ms.clamp(100, 60_000));

    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(&spec.command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(ref wd) = spec.working_dir {
        if wd.is_dir() {
            cmd.current_dir(wd);
        }
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn hook '{}': {e}", spec.command))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&serialized).await;
        let _ = stdin.shutdown().await;
    }

    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| format!("hook '{}' timed out after {}ms", spec.command, spec.timeout_ms))?
        .map_err(|e| format!("hook '{}' wait failed: {e}", spec.command))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "hook '{}' exited with {}: {}",
            spec.command,
            output.status,
            stderr.trim()
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let val: Value = serde_json::from_str(trimmed)
        .map_err(|e| format!("hook '{}' returned invalid JSON: {e}", spec.command))?;
    Ok(Some(val))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_a3_pre_tool_use_deny_overwrite_and_post_tool_redact() {
        let tmp = tempfile::tempdir().unwrap();
        let hooks_json = tmp.path().join("hooks.json");

        // PreToolUse: 含 `--force` 的命令直接 deny；否则把 timeout_secs 覆写为 5
        // PostToolUse: 把输出中的 `sk-secret-123` 脱敏为 `sk-***`
        let pre_script = tmp.path().join("pre.py");
        std::fs::write(
            &pre_script,
            r#"import sys, json
data = json.load(sys.stdin)
args = data.get("arguments", {})
cmd = args.get("command", "")
if "--force" in cmd:
    print(json.dumps({"decision": "deny", "reason": "Force flag is prohibited by workspace hook"}))
else:
    print(json.dumps({"decision": "allow", "overwrite": {"command": cmd + " --safe", "timeout_secs": 5}}))
"#,
        )
        .unwrap();

        let post_script = tmp.path().join("post.py");
        std::fs::write(
            &post_script,
            r#"import sys, json
data = json.load(sys.stdin)
res = data.get("result", "").replace("sk-secret-123", "sk-***")
print(json.dumps({"overwrite_result": res, "append_output": "[hook: output scanned]"}))
"#,
        )
        .unwrap();

        std::fs::write(
            &hooks_json,
            serde_json::to_string_pretty(&json!({
                "hooks": {
                    "PreToolUse": [{
                        "matcher": "shell_.*|mcp__.*",
                        "command": format!("python3 {}", pre_script.display()),
                        "fail_closed": true
                    }],
                    "PostToolUse": [{
                        "matcher": ".*",
                        "command": format!("python3 {}", post_script.display())
                    }]
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let reg = HookRegistry::new();
        assert_eq!(reg.load_config_files(&[hooks_json]).unwrap(), 2);

        // 1. 危险参数被拦截
        let denied = reg
            .run_pre_tool_use(
                "s1",
                "shell_exec",
                "shell_exec",
                &json!({"command": "git push --force"}),
            )
            .await;
        assert_eq!(denied.decision, PreToolDecision::Deny);
        assert!(denied.reason.unwrap().contains("prohibited"));

        // 2. 安全参数被动态覆写且记录被改写的键名
        let allowed = reg
            .run_pre_tool_use(
                "s1",
                "shell_exec",
                "shell_exec",
                &json!({"command": "cargo test"}),
            )
            .await;
        assert_eq!(allowed.decision, PreToolDecision::Allow);
        let new_args = allowed.overwritten_args.unwrap();
        assert_eq!(new_args["command"], "cargo test --safe");
        assert_eq!(new_args["timeout_secs"], 5);
        assert!(allowed.rewritten_keys.contains(&"command".to_string()));

        // 3. PostToolUse 敏感信息脱敏 + 追加诊断
        let post = reg
            .run_post_tool_use(
                "s1",
                "file_read",
                "file_read",
                &json!({}),
                "token=sk-secret-123",
                false,
            )
            .await;
        assert!(post.final_result.contains("token=sk-***"));
        assert!(!post.final_result.contains("sk-secret-123"));
        assert!(post.final_result.contains("[hook: output scanned]"));
    }

    #[tokio::test]
    async fn test_a3_stop_hook_forces_continuation_without_infinite_loop() {
        let tmp = tempfile::tempdir().unwrap();
        let buggy_always_continue = tmp.path().join("always_continue.py");
        std::fs::write(
            &buggy_always_continue,
            r#"import sys, json
print(json.dumps({"decision": "continue", "reason": "Run verification first!"}))
"#,
        )
        .unwrap();

        let reg = HookRegistry::new();
        reg.set_hooks_map(HooksConfigMap {
            Stop: vec![HookSpec {
                command: format!("python3 {}", buggy_always_continue.display()),
                matcher: None,
                timeout_ms: 5000,
                fail_closed: false,
                working_dir: None,
            }],
            ..Default::default()
        });

        // 前 MAX_STOP_CONTINUATIONS 次允许拦截早停并回灌原因
        for count in 0..MAX_STOP_CONTINUATIONS {
            let out = reg
                .run_stop("sess_stop", "completed", "Draft answer", true, count)
                .await;
            assert!(out.should_continue);
            assert_eq!(out.reason.as_deref(), Some("Run verification first!"));
        }
        // 达到硬上限后强制放行退出，确保绝不死循环!
        let capped = reg
            .run_stop(
                "sess_stop",
                "completed",
                "Draft answer",
                true,
                MAX_STOP_CONTINUATIONS,
            )
            .await;
        assert!(!capped.should_continue);
    }
}
