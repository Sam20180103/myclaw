//! A4: `WaitMsBeforeAsync` 前后台平滑晋升、`TaskManager` 后台进程托管与 `manage_task` 交互工具。
//!
//! - 快命令（在 `wait_ms_before_async` 内结束且 `is_daemon == false`）：直接同步返回 `stdout` / `stderr` / `exit_code`。
//! - 慢命令（超时未结束）或常驻进程 (`is_daemon == true`)：立即晋升至 `TaskManager` 后台托管，
//!   输出流式落盘至 `<sessions_root>/<sanitized_sid>/tasks/<task_id>.log`，立即返回 `task_id` 句柄以释放会话锁。
//! - 当后台非守护进程退出或超过 `notification_timeout_secs` 仍在运行时，自动向 Reactive Wakeup 总线投递唤醒事件。

use crate::{register_extra_allowed_dir, SandboxExecutor, Tool, ToolError, ToolSchema};
use async_trait::async_trait;
use parking_lot::{Mutex, RwLock};
use rustclaw_config::Config;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{broadcast, mpsc, oneshot, Mutex as AsyncMutex};

const MAX_RECENT_LOG_BYTES: usize = 32 * 1024;

/// Reactive Session Wakeup 事件帧（由后台任务、动态定时器或异步子代理发往会话唤醒总线）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WakeupNotification {
    pub session_key: String,
    pub sender_id: String,
    pub kind: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskRunState {
    Running,
    Completed,
    Failed,
    Killed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskSnapshot {
    pub task_id: String,
    pub session_key: String,
    pub command: String,
    pub is_daemon: bool,
    pub state: TaskRunState,
    pub exit_code: Option<i32>,
    pub log_path: String,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub recent_output: String,
}

struct ManagedTaskEntry {
    task_id: String,
    session_key: String,
    command: String,
    is_daemon: bool,
    log_path: PathBuf,
    started_at_ms: i64,
    state: Mutex<(TaskRunState, Option<i32>, Option<i64>)>,
    recent_buf: Arc<Mutex<String>>,
    stdin_tx: AsyncMutex<Option<ChildStdin>>,
    kill_tx: Mutex<Option<oneshot::Sender<()>>>,
}

/// 外部调度器取消回调（允许 `manage_task(action="kill", task_id="sched_...")` 统一取消动态定时器）
pub type ExternalCancelHook = Arc<dyn Fn(&str) -> bool + Send + Sync>;

pub struct TaskManager {
    sessions_root: RwLock<PathBuf>,
    tasks: RwLock<HashMap<String, Arc<ManagedTaskEntry>>>,
    wakeup_tx: RwLock<Option<mpsc::UnboundedSender<WakeupNotification>>>,
    /// 供 `timer_condition` 订阅实时事件以便提前自动取消延时器
    activity_bus: broadcast::Sender<WakeupNotification>,
    external_cancel: RwLock<Option<ExternalCancelHook>>,
}

impl Default for TaskManager {
    fn default() -> Self {
        Self::new(Config::sessions_dir())
    }
}

impl TaskManager {
    pub fn new(sessions_root: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&sessions_root);
        register_extra_allowed_dir(&sessions_root);
        let (activity_bus, _) = broadcast::channel(256);
        Self {
            sessions_root: RwLock::new(sessions_root),
            tasks: RwLock::new(HashMap::new()),
            wakeup_tx: RwLock::new(None),
            activity_bus,
            external_cancel: RwLock::new(None),
        }
    }

    pub fn set_sessions_root(&self, root: PathBuf) {
        let _ = std::fs::create_dir_all(&root);
        register_extra_allowed_dir(&root);
        *self.sessions_root.write() = root;
    }

    pub fn set_wakeup_sender(&self, tx: mpsc::UnboundedSender<WakeupNotification>) {
        *self.wakeup_tx.write() = Some(tx);
    }

    pub fn set_external_cancel_hook(&self, hook: ExternalCancelHook) {
        *self.external_cancel.write() = Some(hook);
    }

    pub fn subscribe_activity(&self) -> broadcast::Receiver<WakeupNotification> {
        self.activity_bus.subscribe()
    }

    /// 向 Reactive Wakeup 总线与活动广播通道同时派发一条通知。
    pub fn emit_wakeup(&self, notif: WakeupNotification) {
        let _ = self.activity_bus.send(notif.clone());
        if let Some(ref tx) = *self.wakeup_tx.read() {
            let _ = tx.send(notif);
        }
    }

    /// 仅向 `activity_bus` 广播会话入站活跃信号（例如收到用户新消息，用于提前取消 `timer_condition = "any"` 的定时器）。
    pub fn notify_activity_only(&self, session_key: &str, sender_id: &str) {
        let _ = self.activity_bus.send(WakeupNotification {
            session_key: session_key.to_string(),
            sender_id: sender_id.to_string(),
            kind: "activity".to_string(),
            message: String::new(),
        });
    }

    fn task_log_path(&self, session_key: &str, task_id: &str) -> PathBuf {
        let dir = self
            .sessions_root
            .read()
            .join(Config::sanitize_session_key(session_key))
            .join("tasks");
        let _ = std::fs::create_dir_all(&dir);
        dir.join(format!("{task_id}.log"))
    }

    /// 执行命令：在 `wait_ms_before_async` 内完成则内联返回，否则自动晋升至后台任务并立即返回挂起句柄。
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_with_async_promotion(
        self: &Arc<Self>,
        session_key: &str,
        command: &str,
        sandbox: &SandboxExecutor,
        wait_ms_before_async: Option<u64>,
        is_daemon: bool,
        notification_timeout_secs: Option<u64>,
        cwd: Option<&Path>,
    ) -> Result<Value, ToolError> {
        sandbox.ensure_command_allowed(command)?;

        // 未传 wait_ms_before_async 且非守护进程：走原有同步沙箱执行路径
        if wait_ms_before_async.is_none() && !is_daemon {
            return sandbox.execute_command_in_dir(command, cwd).await;
        }

        let wait_ms = wait_ms_before_async.unwrap_or(500).clamp(100, 10_000);
        let task_id = format!("task_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let log_path = self.task_log_path(session_key, &task_id);
        let started_at_ms = chrono::Utc::now().timestamp_millis();

        let (program, args) = sandbox.build_backend_invocation(command);
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = cwd {
            if dir.is_dir() {
                cmd.current_dir(dir);
            }
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| ToolError::ExecutionFailed(format!("Failed to spawn command: {e}")))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let recent_buf = Arc::new(Mutex::new(String::new()));
        let stdout_full = Arc::new(Mutex::new(String::new()));
        let stderr_full = Arc::new(Mutex::new(String::new()));

        let out_reader = spawn_stream_logger(
            stdout,
            log_path.clone(),
            recent_buf.clone(),
            Some(stdout_full.clone()),
        );
        let err_reader = spawn_stream_logger(
            stderr,
            log_path.clone(),
            recent_buf.clone(),
            Some(stderr_full.clone()),
        );

        let (kill_tx, mut kill_rx) = oneshot::channel::<()>();
        let (done_tx, mut done_rx) = oneshot::channel::<Option<i32>>();

        let entry = Arc::new(ManagedTaskEntry {
            task_id: task_id.clone(),
            session_key: session_key.to_string(),
            command: command.to_string(),
            is_daemon,
            log_path: log_path.clone(),
            started_at_ms,
            state: Mutex::new((TaskRunState::Running, None, None)),
            recent_buf: recent_buf.clone(),
            stdin_tx: AsyncMutex::new(stdin),
            kill_tx: Mutex::new(Some(kill_tx)),
        });

        let entry_wait = entry.clone();
        tokio::spawn(async move {
            let mut killed = false;
            let status_opt = tokio::select! {
                _ = &mut kill_rx => {
                    killed = true;
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    None
                }
                st = child.wait() => st.ok().and_then(|s| s.code()),
            };
            let _ = out_reader.await;
            let _ = err_reader.await;

            // 关闭 stdin
            *entry_wait.stdin_tx.lock().await = None;

            let finished_at = chrono::Utc::now().timestamp_millis();
            let final_state = if killed {
                TaskRunState::Killed
            } else if status_opt == Some(0) {
                TaskRunState::Completed
            } else {
                TaskRunState::Failed
            };
            *entry_wait.state.lock() = (final_state, status_opt, Some(finished_at));
            let _ = done_tx.send(status_opt);
        });

        // 等待 wait_ms：若在窗口内非守护进程已退出，则内联同步返回结果，不留后台状态
        if !is_daemon {
            if let Ok(Ok(code)) =
                tokio::time::timeout(Duration::from_millis(wait_ms), &mut done_rx).await
            {
                let out_str = stdout_full.lock().clone();
                let err_str = stderr_full.lock().clone();
                return Ok(json!({
                    "stdout": out_str,
                    "stderr": err_str,
                    "exit_code": code,
                    "killed": false,
                    "timeout": false,
                    "backgrounded": false,
                }));
            }
        }

        // 超过 wait_ms 仍在运行（或显式 is_daemon）：正式登记进后台任务表并启动免轮询响应式唤醒监听
        self.tasks.write().insert(task_id.clone(), entry.clone());

        if !is_daemon {
            let mgr = self.clone();
            let entry_watch = entry.clone();
            tokio::spawn(async move {
                if let Some(notify_secs) = notification_timeout_secs.filter(|&s| s > 0) {
                    tokio::select! {
                        res = &mut done_rx => {
                            mgr.publish_task_finished(&entry_watch, res.ok().flatten());
                            return;
                        }
                        _ = tokio::time::sleep(Duration::from_secs(notify_secs)) => {
                            let is_running = entry_watch.state.lock().0 == TaskRunState::Running;
                            if is_running {
                                let tail = tail_chars(&entry_watch.recent_buf.lock(), 1200);
                                mgr.emit_wakeup(WakeupNotification {
                                    session_key: entry_watch.session_key.clone(),
                                    sender_id: entry_watch.task_id.clone(),
                                    kind: "task_still_running".to_string(),
                                    message: format!(
                                        "Background task '{}' (`{}`) is still running after {}s.\nLog: {}\nRecent output:\n{}",
                                        entry_watch.task_id,
                                        entry_watch.command,
                                        notify_secs,
                                        entry_watch.log_path.display(),
                                        tail
                                    ),
                                });
                            }
                        }
                    }
                }
                if let Ok(code) = done_rx.await {
                    mgr.publish_task_finished(&entry_watch, code);
                }
            });
        }

        Ok(json!({
            "status": "backgrounded",
            "backgrounded": true,
            "task_id": task_id,
            "is_daemon": is_daemon,
            "log_path": log_path.to_string_lossy(),
            "recent_output": tail_chars(&recent_buf.lock(), 1000),
            "note": "Process promoted to background TaskManager. End your turn to release the session lock; the system will wake you automatically when it finishes (do not sleep-poll)."
        }))
    }

    fn publish_task_finished(&self, entry: &ManagedTaskEntry, exit_code: Option<i32>) {
        let state = entry.state.lock().0.clone();
        if state == TaskRunState::Killed {
            return;
        }
        let tail = tail_chars(&entry.recent_buf.lock(), 2000);
        self.emit_wakeup(WakeupNotification {
            session_key: entry.session_key.clone(),
            sender_id: entry.task_id.clone(),
            kind: "task_completed".to_string(),
            message: format!(
                "Background task '{}' (`{}`) finished with state={:?}, exit_code={:?}.\nFull log: {}\nRecent output:\n{}",
                entry.task_id,
                entry.command,
                state,
                exit_code,
                entry.log_path.display(),
                tail
            ),
        });
    }

    pub fn list_tasks(&self, session_filter: Option<&str>) -> Vec<TaskSnapshot> {
        let mut list: Vec<TaskSnapshot> = self
            .tasks
            .read()
            .values()
            .filter(|e| session_filter.is_none_or(|s| e.session_key == s))
            .map(|e| snapshot_entry(e))
            .collect();
        list.sort_by_key(|s| s.started_at_ms);
        list
    }

    pub fn task_status(&self, task_id: &str) -> Result<TaskSnapshot, ToolError> {
        let entry = self
            .tasks
            .read()
            .get(task_id)
            .cloned()
            .ok_or_else(|| ToolError::NotFound(format!("Background task '{task_id}' not found")))?;
        Ok(snapshot_entry(&entry))
    }

    pub async fn send_input(&self, task_id: &str, input: &str) -> Result<(), ToolError> {
        let entry = self
            .tasks
            .read()
            .get(task_id)
            .cloned()
            .ok_or_else(|| ToolError::NotFound(format!("Background task '{task_id}' not found")))?;
        let mut guard = entry.stdin_tx.lock().await;
        let Some(ref mut stdin) = *guard else {
            return Err(ToolError::ExecutionFailed(format!(
                "Task '{task_id}' stdin is closed (process already exited)"
            )));
        };
        stdin
            .write_all(input.as_bytes())
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("stdin write failed: {e}")))?;
        stdin
            .flush()
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("stdin flush failed: {e}")))?;
        Ok(())
    }

    pub fn kill_task(&self, task_id: &str) -> Result<bool, ToolError> {
        if let Some(entry) = self.tasks.read().get(task_id).cloned() {
            let tx_opt = entry.kill_tx.lock().take();
            if let Some(tx) = tx_opt {
                let _ = tx.send(());
                return Ok(true);
            }
            return Ok(false);
        }
        // 支持通过 manage_task(action="kill", task_id="sched_...") 取消活跃的动态定时器
        if let Some(ref ext) = *self.external_cancel.read() {
            if ext(task_id) {
                return Ok(true);
            }
        }
        Err(ToolError::NotFound(format!(
            "Task or schedule '{task_id}' not found"
        )))
    }

    /// 会话过期或删除时自动终止并清理该会话下的非守护后台进程。
    pub fn cleanup_session_tasks(&self, session_key: &str, include_daemons: bool) {
        let ids: Vec<String> = self
            .tasks
            .read()
            .values()
            .filter(|e| e.session_key == session_key && (include_daemons || !e.is_daemon))
            .map(|e| e.task_id.clone())
            .collect();
        for id in ids {
            let _ = self.kill_task(&id);
            self.tasks.write().remove(&id);
        }
    }
}

fn snapshot_entry(entry: &ManagedTaskEntry) -> TaskSnapshot {
    let (state, exit_code, finished_at_ms) = entry.state.lock().clone();
    let recent_output = tail_chars(&entry.recent_buf.lock(), 4000);
    TaskSnapshot {
        task_id: entry.task_id.clone(),
        session_key: entry.session_key.clone(),
        command: entry.command.clone(),
        is_daemon: entry.is_daemon,
        state,
        exit_code,
        log_path: entry.log_path.to_string_lossy().to_string(),
        started_at_ms: entry.started_at_ms,
        finished_at_ms,
        recent_output,
    }
}

fn tail_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    s.chars().skip(count - max_chars).collect()
}

fn spawn_stream_logger<R>(
    reader_opt: Option<R>,
    log_path: PathBuf,
    recent_buf: Arc<Mutex<String>>,
    full_capture: Option<Arc<Mutex<String>>>,
) -> tokio::task::JoinHandle<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let Some(reader) = reader_opt else {
            return;
        };
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let mut with_nl = line;
            with_nl.push('\n');
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
            {
                let _ = f.write_all(with_nl.as_bytes());
            }
            {
                let mut recent = recent_buf.lock();
                recent.push_str(&with_nl);
                if recent.len() > MAX_RECENT_LOG_BYTES {
                    let drop_to = recent.len() - MAX_RECENT_LOG_BYTES / 2;
                    let mut idx = drop_to;
                    while idx < recent.len() && !recent.is_char_boundary(idx) {
                        idx += 1;
                    }
                    recent.drain(..idx);
                }
            }
            if let Some(ref full) = full_capture {
                let mut g = full.lock();
                if g.len() < 512 * 1024 {
                    g.push_str(&with_nl);
                }
            }
        }
    })
}

pub const MANAGE_TASK_TOOL_NAME: &str = "manage_task";

/// `manage_task` 工具：列出、查询日志状态、向 stdin 发送输入或终止后台任务（及动态定时器）。
pub struct ManageTaskTool {
    manager: Arc<TaskManager>,
}

impl ManageTaskTool {
    pub fn new(manager: Arc<TaskManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for ManageTaskTool {
    fn name(&self) -> &str {
        MANAGE_TASK_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Manage background tasks and active schedules: 'list', 'status' (with recent log output), 'send_input' (to stdin), or 'kill'."
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: MANAGE_TASK_TOOL_NAME.to_string(),
            description: self.description().to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "status", "send_input", "kill"],
                        "description": "Operation to perform on background tasks"
                    },
                    "task_id": {
                        "type": "string",
                        "description": "Target task_id (or schedule_id for 'kill'). Required for 'status', 'send_input', and 'kill'."
                    },
                    "input": {
                        "type": "string",
                        "description": "Text to write to the running task's stdin (include trailing '\\n' if needed). Required for 'send_input'."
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
            .ok_or_else(|| ToolError::InvalidParams("Missing 'action'".into()))?;
        let current_session = params.get("_current_session_key").and_then(|v| v.as_str());

        match action {
            "list" => {
                let tasks = self.manager.list_tasks(current_session);
                Ok(json!({
                    "count": tasks.len(),
                    "tasks": tasks,
                }))
            }
            "status" => {
                let id = params
                    .get("task_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("'status' requires 'task_id'".into()))?;
                let snap = self.manager.task_status(id)?;
                Ok(serde_json::to_value(snap).unwrap_or_else(|_| json!({})))
            }
            "send_input" => {
                let id = params
                    .get("task_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        ToolError::InvalidParams("'send_input' requires 'task_id'".into())
                    })?;
                let input = params
                    .get("input")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        ToolError::InvalidParams("'send_input' requires 'input'".into())
                    })?;
                self.manager.send_input(id, input).await?;
                Ok(json!({ "success": true, "task_id": id }))
            }
            "kill" => {
                let id = params
                    .get("task_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ToolError::InvalidParams("'kill' requires 'task_id'".into()))?;
                let killed = self.manager.kill_task(id)?;
                Ok(json!({ "success": true, "task_id": id, "killed": killed }))
            }
            other => Err(ToolError::InvalidParams(format!(
                "Unknown manage_task action: {other}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SandboxConfig;

    #[tokio::test]
    async fn test_a4_wait_ms_before_async_promotes_slow_command_and_emits_wakeup() {
        let tmp = tempfile::tempdir().unwrap();
        let tm = Arc::new(TaskManager::new(tmp.path().to_path_buf()));
        let (tx, mut rx) = mpsc::unbounded_channel();
        tm.set_wakeup_sender(tx);
        let sandbox = SandboxExecutor::new(SandboxConfig::default());

        // 1. 快命令在 wait_ms (500ms) 内完成 -> 直接内联同步返回，不产生后台挂起任务
        let fast = tm
            .execute_with_async_promotion(
                "sess_async",
                "echo fast_done",
                &sandbox,
                Some(500),
                false,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(fast["backgrounded"], false);
        assert_eq!(fast["stdout"].as_str().unwrap().trim(), "fast_done");

        // 2. 慢命令 (>500ms) -> 500ms 后立即平滑转入后台返回 task_id（耗时远小于命令总长 1.2s），完成后自动投递 Wakeup!
        let started = std::time::Instant::now();
        let slow = tm
            .execute_with_async_promotion(
                "sess_async",
                "sleep 1 && echo async_finished_payload",
                &sandbox,
                Some(200),
                false,
                None,
                None,
            )
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(800),
            "must return handle immediately without waiting full command duration"
        );
        assert_eq!(slow["backgrounded"], true);
        let task_id = slow["task_id"].as_str().unwrap().to_string();

        // manage_task status 可实时查询运行中任务
        let status = tm.task_status(&task_id).unwrap();
        assert_eq!(status.state, TaskRunState::Running);

        // 等待后台进程自然结束，Reactive Wakeup 自动收到完成通知!
        let wakeup = tokio::time::timeout(Duration::from_secs(4), rx.recv())
            .await
            .expect("wakeup timed out")
            .expect("wakeup channel closed");
        assert_eq!(wakeup.session_key, "sess_async");
        assert_eq!(wakeup.sender_id, task_id);
        assert_eq!(wakeup.kind, "task_completed");
        assert!(wakeup.message.contains("async_finished_payload"));
    }
}
