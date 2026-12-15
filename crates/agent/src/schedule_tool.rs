//! A4: Agent 自主调用的动态 `schedule` 工具（一次性条件延时器 + 标准 5 段 Cron 持久化调度）。
//!
//! - 一次性定时器 (`duration_seconds`): 支持 `timer_condition = "never" | "any" | "<sender_id>"`；
//!   当条件匹配事件（例如目标后台任务/子代理提前完成，或收到任意新消息）到达时，自动提前取消定时器，彻底消灭 `sleep` 轮询反模式。
//! - 周期性 Cron (`cron_expression`): 标准 5 段表达式 (`分 时 日 月 周`)，支持 `max_iterations`、抖动防尖峰 (`exact_timing = false`)
//!   以及 SQLite `dynamic_schedules` 表持久化（网关重启自动恢复）。

use async_trait::async_trait;
use chrono::{Datelike, Duration as ChronoDuration, Timelike, Utc};
use dashmap::DashMap;
use parking_lot::RwLock;
use rustclaw_storage::{DynamicScheduleRecord, SQLiteSessionStore};
use rustclaw_tool::{TaskManager, Tool, ToolError, ToolSchema, WakeupNotification};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;

pub const SCHEDULE_TOOL_NAME: &str = "schedule";

pub struct DynamicScheduler {
    task_manager: Arc<TaskManager>,
    store: RwLock<Option<Arc<SQLiteSessionStore>>>,
    cancel_handles: DashMap<String, oneshot::Sender<()>>,
    records: DashMap<String, DynamicScheduleRecord>,
}

impl DynamicScheduler {
    pub fn new(task_manager: Arc<TaskManager>) -> Arc<Self> {
        let sched = Arc::new(Self {
            task_manager: task_manager.clone(),
            store: RwLock::new(None),
            cancel_handles: DashMap::new(),
            records: DashMap::new(),
        });
        let weak = Arc::downgrade(&sched);
        task_manager.set_external_cancel_hook(Arc::new(move |id| {
            weak.upgrade().is_some_and(|s| s.cancel(id))
        }));
        sched
    }

    pub fn set_store(&self, store: Arc<SQLiteSessionStore>) {
        *self.store.write() = Some(store);
    }

    /// 网关/运行时启动时从 SQLite 恢复未完成的动态 Cron 与一次性延时任务。
    pub fn restore_from_store(self: &Arc<Self>) -> usize {
        let Some(store) = self.store.read().clone() else {
            return 0;
        };
        let list = store.list_enabled_dynamic_schedules();
        let mut restored = 0usize;
        for rec in list {
            if self.records.contains_key(&rec.id) {
                continue;
            }
            if self.spawn_schedule_worker(rec).is_ok() {
                restored += 1;
            }
        }
        restored
    }

    pub fn cancel(&self, schedule_id: &str) -> bool {
        self.records.remove(schedule_id);
        if let Some(ref store) = *self.store.read() {
            let _ = store.delete_dynamic_schedule(schedule_id);
        }
        if let Some((_, tx)) = self.cancel_handles.remove(schedule_id) {
            let _ = tx.send(());
            true
        } else {
            false
        }
    }

    pub fn cancel_session_non_daemon(&self, session_key: &str, include_daemons: bool) {
        let ids: Vec<String> = self
            .records
            .iter()
            .filter(|r| {
                r.value().session_key == session_key && (include_daemons || !r.value().is_daemon)
            })
            .map(|r| r.key().clone())
            .collect();
        for id in ids {
            self.cancel(&id);
        }
    }

    pub fn list_for_session(&self, session_filter: Option<&str>) -> Vec<DynamicScheduleRecord> {
        let mut out: Vec<DynamicScheduleRecord> = self
            .records
            .iter()
            .filter(|r| session_filter.is_none_or(|s| r.value().session_key == s))
            .map(|r| r.value().clone())
            .collect();
        out.sort_by_key(|r| r.created_at);
        out
    }

    pub fn create_schedule(
        self: &Arc<Self>,
        rec: DynamicScheduleRecord,
    ) -> Result<DynamicScheduleRecord, ToolError> {
        if let Some(ref expr) = rec.cron_expr {
            ParsedCron::parse(expr)?;
        }
        if let Some(ref store) = *self.store.read() {
            let _ = store.upsert_dynamic_schedule(&rec);
        }
        self.spawn_schedule_worker(rec.clone())?;
        Ok(rec)
    }

    fn spawn_schedule_worker(
        self: &Arc<Self>,
        rec: DynamicScheduleRecord,
    ) -> Result<(), ToolError> {
        let id = rec.id.clone();
        let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
        self.records.insert(id.clone(), rec.clone());
        self.cancel_handles.insert(id.clone(), cancel_tx);

        if let Some(duration_secs) = rec.duration_secs {
            let sched = self.clone();
            let mut activity_rx = self.task_manager.subscribe_activity();
            tokio::spawn(async move {
                let sleep_fut = tokio::time::sleep(Duration::from_secs(duration_secs));
                tokio::pin!(sleep_fut);
                loop {
                    tokio::select! {
                        biased;
                        _ = &mut cancel_rx => {
                            sched.cleanup_entry(&id, true);
                            return;
                        }
                        evt = activity_rx.recv() => {
                            if let Ok(notif) = evt {
                                if notif.session_key == rec.session_key
                                    && notif.sender_id != id
                                    && condition_matches(&rec.timer_condition, &notif.sender_id)
                                {
                                    // 命中提前取消条件：目标消息/事件已直接唤醒会话，定时器静默自动取消
                                    sched.cleanup_entry(&id, true);
                                    return;
                                }
                            }
                        }
                        _ = &mut sleep_fut => {
                            sched.cleanup_entry(&id, true);
                            sched.task_manager.emit_wakeup(WakeupNotification {
                                session_key: rec.session_key.clone(),
                                sender_id: id.clone(),
                                kind: "schedule_fired".to_string(),
                                message: rec.prompt.clone(),
                            });
                            return;
                        }
                    }
                }
            });
            return Ok(());
        }

        if let Some(ref cron_str) = rec.cron_expr {
            let parsed_cron = ParsedCron::parse(cron_str)?;
            let sched = self.clone();
            tokio::spawn(async move {
                let mut fired = rec.fired_count;
                loop {
                    if let Some(max_iter) = rec.max_iterations {
                        if fired >= max_iter {
                            sched.cleanup_entry(&id, true);
                            return;
                        }
                    }
                    let now = Utc::now();
                    let Some(next_dt) = parsed_cron.next_after(now) else {
                        sched.cleanup_entry(&id, true);
                        return;
                    };
                    let mut wait_ms = (next_dt - now).num_milliseconds().max(500) as u64;
                    if !rec.exact_timing {
                        // 确定性轻量抖动 (0..=2000ms)，避免整点并发尖峰
                        let jitter = (id.bytes().fold(0u64, |a, b| a.wrapping_add(b as u64))
                            .wrapping_add(fired as u64 * 397))
                            % 2000;
                        wait_ms += jitter;
                    }

                    tokio::select! {
                        biased;
                        _ = &mut cancel_rx => {
                            sched.cleanup_entry(&id, true);
                            return;
                        }
                        _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {
                            fired += 1;
                            if let Some(mut entry) = sched.records.get_mut(&id) {
                                entry.fired_count = fired;
                            }
                            if let Some(ref store) = *sched.store.read() {
                                let _ = store.record_dynamic_schedule_fired(&id);
                            }
                            sched.task_manager.emit_wakeup(WakeupNotification {
                                session_key: rec.session_key.clone(),
                                sender_id: id.clone(),
                                kind: "cron_fired".to_string(),
                                message: rec.prompt.clone(),
                            });
                            if rec.max_iterations.is_some_and(|m| fired >= m) {
                                sched.cleanup_entry(&id, true);
                                return;
                            }
                        }
                    }
                }
            });
            return Ok(());
        }

        Err(ToolError::InvalidParams(
            "Schedule requires either 'duration_seconds' or 'cron_expression'".into(),
        ))
    }

    fn cleanup_entry(&self, id: &str, delete_from_db: bool) {
        self.cancel_handles.remove(id);
        self.records.remove(id);
        if delete_from_db {
            if let Some(ref store) = *self.store.read() {
                let _ = store.delete_dynamic_schedule(id);
            }
        }
    }
}

fn condition_matches(condition: &str, sender_id: &str) -> bool {
    let cond = condition.trim();
    if cond.is_empty() || cond.eq_ignore_ascii_case("never") {
        return false;
    }
    if cond.eq_ignore_ascii_case("any") {
        return true;
    }
    cond == sender_id
}

/// 标准 5 段 Cron 解析器 (`分(0-59) 时(0-23) 日(1-31) 月(1-12) 周(0-7,0与7均为周日)`)
#[derive(Debug, Clone)]
pub struct ParsedCron {
    minutes: [bool; 60],
    hours: [bool; 24],
    days: [bool; 32],
    months: [bool; 13],
    weekdays: [bool; 7],
}

impl ParsedCron {
    pub fn parse(expr: &str) -> Result<Self, ToolError> {
        let parts: Vec<&str> = expr.split_whitespace().collect();
        if parts.len() != 5 {
            return Err(ToolError::InvalidParams(format!(
                "Invalid 5-field cron expression '{expr}' (expected 'min hour dom month dow')"
            )));
        }
        let mut minutes = [false; 60];
        let mut hours = [false; 24];
        let mut days = [false; 32];
        let mut months = [false; 13];
        let mut weekdays = [false; 7];

        parse_cron_field(parts[0], 0, 59, &mut minutes, false)?;
        parse_cron_field(parts[1], 0, 23, &mut hours, false)?;
        parse_cron_field(parts[2], 1, 31, &mut days, false)?;
        parse_cron_field(parts[3], 1, 12, &mut months, false)?;
        parse_cron_field(parts[4], 0, 7, &mut weekdays, true)?;

        Ok(Self {
            minutes,
            hours,
            days,
            months,
            weekdays,
        })
    }

    pub fn next_after(
        &self,
        after: chrono::DateTime<Utc>,
    ) -> Option<chrono::DateTime<Utc>> {
        // 从下一整分钟开始向后扫描最多 366 天 (527,040 分钟)
        let mut candidate = (after + ChronoDuration::minutes(1))
            .with_second(0)?
            .with_nanosecond(0)?;
        for _ in 0..(366 * 24 * 60) {
            let m = candidate.month() as usize;
            let d = candidate.day() as usize;
            let wd = candidate.weekday().num_days_from_sunday() as usize;
            let h = candidate.hour() as usize;
            let min = candidate.minute() as usize;

            if self.months[m]
                && self.days[d]
                && self.weekdays[wd]
                && self.hours[h]
                && self.minutes[min]
            {
                return Some(candidate);
            }
            candidate += ChronoDuration::minutes(1);
        }
        None
    }
}

fn parse_cron_field(
    field: &str,
    min_val: usize,
    max_val: usize,
    slots: &mut [bool],
    wrap_sunday_7: bool,
) -> Result<(), ToolError> {
    for segment in field.split(',') {
        let seg = segment.trim();
        if seg.is_empty() {
            return Err(ToolError::InvalidParams(format!(
                "Empty segment in cron field '{field}'"
            )));
        }
        let (range_part, step) = match seg.split_once('/') {
            Some((r, s)) => {
                let st: usize = s.parse().map_err(|_| {
                    ToolError::InvalidParams(format!("Invalid cron step '{s}' in '{field}'"))
                })?;
                if st == 0 {
                    return Err(ToolError::InvalidParams(
                        "Cron step cannot be 0".to_string(),
                    ));
                }
                (r, st)
            }
            None => (seg, 1usize),
        };

        let (start, end) = if range_part == "*" {
            (min_val, max_val)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let s: usize = a.parse().map_err(|_| {
                ToolError::InvalidParams(format!("Invalid cron value '{a}' in '{field}'"))
            })?;
            let e: usize = b.parse().map_err(|_| {
                ToolError::InvalidParams(format!("Invalid cron value '{b}' in '{field}'"))
            })?;
            if s < min_val || e > max_val || s > e {
                return Err(ToolError::InvalidParams(format!(
                    "Cron range '{s}-{e}' out of bounds ({min_val}..={max_val})"
                )));
            }
            (s, e)
        } else {
            let v: usize = range_part.parse().map_err(|_| {
                ToolError::InvalidParams(format!("Invalid cron value '{range_part}' in '{field}'"))
            })?;
            if v < min_val || v > max_val {
                return Err(ToolError::InvalidParams(format!(
                    "Cron value '{v}' out of bounds ({min_val}..={max_val})"
                )));
            }
            (v, v)
        };

        let mut cur = start;
        while cur <= end {
            let idx = if wrap_sunday_7 && cur == 7 { 0 } else { cur };
            slots[idx] = true;
            cur += step;
        }
    }
    Ok(())
}

pub struct ScheduleTool {
    scheduler: Arc<DynamicScheduler>,
}

impl ScheduleTool {
    pub fn new(scheduler: Arc<DynamicScheduler>) -> Self {
        Self { scheduler }
    }
}

#[async_trait]
impl Tool for ScheduleTool {
    fn name(&self) -> &str {
        SCHEDULE_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Schedule a one-shot delayed timer (duration_seconds with optional timer_condition early cancel) or a recurring 5-field cron job (cron_expression persisted to SQLite). Never use shell sleep as a timer."
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: SCHEDULE_TOOL_NAME.to_string(),
            description: self.description().to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "description": "High-priority wakeup prompt delivered to you when the timer or cron fires"
                    },
                    "duration_seconds": {
                        "type": "integer",
                        "description": "Seconds to wait for a one-shot timer (mutually exclusive with cron_expression)"
                    },
                    "cron_expression": {
                        "type": "string",
                        "description": "Standard 5-field cron expression (e.g. '*/5 * * * *' or '0 9 * * 1-5'), mutually exclusive with duration_seconds"
                    },
                    "timer_condition": {
                        "type": "string",
                        "description": "One-shot timer early-cancel condition: 'never' (default), 'any' (cancel on any message/wakeup), or a task_id/subagent_id"
                    },
                    "max_iterations": {
                        "type": "integer",
                        "description": "Cron only: maximum trigger count before stopping"
                    },
                    "exact_timing": {
                        "type": "boolean",
                        "description": "Cron only: fire without random load-smoothing jitter"
                    },
                    "is_daemon": {
                        "type": "boolean",
                        "description": "Cron only: keep firing independently after session cleanup"
                    }
                },
                "required": ["prompt"]
            }),
        }
    }

    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        let prompt = params
            .get("prompt")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidParams("'prompt' is required".into()))?
            .to_string();
        let duration_secs = params.get("duration_seconds").and_then(|v| v.as_u64());
        let cron_expr = params
            .get("cron_expression")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        match (duration_secs, &cron_expr) {
            (Some(_), Some(_)) => {
                return Err(ToolError::InvalidParams(
                    "'duration_seconds' and 'cron_expression' are mutually exclusive".into(),
                ))
            }
            (None, None) => {
                return Err(ToolError::InvalidParams(
                    "Provide either 'duration_seconds' or 'cron_expression'".into(),
                ))
            }
            _ => {}
        }
        if let Some(d) = duration_secs {
            if d == 0 {
                return Err(ToolError::InvalidParams(
                    "'duration_seconds' must be >= 1".into(),
                ));
            }
        }

        let session_key = params
            .get("_current_session_key")
            .and_then(|v| v.as_str())
            .unwrap_or("default")
            .to_string();
        let channel = params
            .get("_current_channel")
            .and_then(|v| v.as_str())
            .unwrap_or("system_wakeup")
            .to_string();
        let timer_condition = params
            .get("timer_condition")
            .and_then(|v| v.as_str())
            .unwrap_or("never")
            .to_string();
        let exact_timing = params
            .get("exact_timing")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let is_daemon = params
            .get("is_daemon")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let max_iterations = params
            .get("max_iterations")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32);

        let id = format!("sched_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let rec = DynamicScheduleRecord {
            id: id.clone(),
            session_key,
            channel,
            prompt,
            cron_expr,
            duration_secs,
            timer_condition,
            exact_timing,
            is_daemon,
            max_iterations,
            fired_count: 0,
            enabled: true,
            created_at: Utc::now().timestamp_millis(),
        };

        let created = self.scheduler.create_schedule(rec)?;
        Ok(json!({
            "success": true,
            "schedule_id": created.id,
            "cron_expression": created.cron_expr,
            "duration_seconds": created.duration_secs,
            "timer_condition": created.timer_condition,
            "note": "Schedule active in background (use manage_task with action='kill' and task_id=schedule_id to cancel). End your turn to wait for wakeup notifications."
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    #[test]
    fn test_a4_five_field_cron_parser_and_next_fire() {
        let cron = ParsedCron::parse("*/15 9-17 * * 1-5").unwrap();
        // 2026-12-15 是星期二 (UTC 09:02 -> 下一次应为 09:15)
        let base = chrono::DateTime::parse_from_rfc3339("2026-12-15T09:02:10Z")
            .unwrap()
            .with_timezone(&Utc);
        let next = cron.next_after(base).unwrap();
        assert_eq!(next.to_rfc3339(), "2026-12-15T09:15:00+00:00");
        assert!(ParsedCron::parse("bad cron").is_err());
    }

    #[tokio::test]
    async fn test_a4_timer_condition_early_cancel_and_sqlite_persistence() {
        let tmp = tempfile::tempdir().unwrap();
        let store =
            Arc::new(SQLiteSessionStore::new(tmp.path().join("state.db")).unwrap());
        let tm = Arc::new(TaskManager::new(tmp.path().join("sessions")));
        let (tx, mut rx) = mpsc::unbounded_channel();
        tm.set_wakeup_sender(tx);

        let scheduler = DynamicScheduler::new(tm.clone());
        scheduler.set_store(store.clone());

        // 1. 创建一个带 timer_condition = "task_xyz" 的 2s 定时器
        let rec_cond = DynamicScheduleRecord {
            id: "sched_cond_1".to_string(),
            session_key: "sess_1".to_string(),
            channel: "feishu".to_string(),
            prompt: "Fallback timeout check".to_string(),
            cron_expr: None,
            duration_secs: Some(1),
            timer_condition: "task_xyz".to_string(),
            exact_timing: true,
            is_daemon: false,
            max_iterations: None,
            fired_count: 0,
            enabled: true,
            created_at: 1,
        };
        scheduler.create_schedule(rec_cond).unwrap();

        // 目标 task_xyz 提前在 100ms 完成 -> 应自动提前取消 sched_cond_1!
        tokio::time::sleep(Duration::from_millis(100)).await;
        tm.emit_wakeup(WakeupNotification {
            session_key: "sess_1".to_string(),
            sender_id: "task_xyz".to_string(),
            kind: "task_completed".to_string(),
            message: "done early".to_string(),
        });
        let first = rx.recv().await.unwrap();
        assert_eq!(first.sender_id, "task_xyz");

        // 等过 1.2s，确认被提前取消的定时器绝不会再触发!
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(rx.try_recv().is_err(), "early-cancelled timer must not fire");
        assert!(store.list_enabled_dynamic_schedules().is_empty());

        // 2. 创建持久化 Cron 任务，验证重启后从 SQLite 自动恢复
        let cron_rec = DynamicScheduleRecord {
            id: "sched_cron_persist".to_string(),
            session_key: "sess_1".to_string(),
            channel: "feishu".to_string(),
            prompt: "Daily summary".to_string(),
            cron_expr: Some("0 9 * * *".to_string()),
            duration_secs: None,
            timer_condition: "never".to_string(),
            exact_timing: false,
            is_daemon: true,
            max_iterations: Some(5),
            fired_count: 0,
            enabled: true,
            created_at: 2,
        };
        scheduler.create_schedule(cron_rec).unwrap();
        assert_eq!(store.list_enabled_dynamic_schedules().len(), 1);

        // 模拟新实例从同一个 SQLite 恢复
        let tm2 = Arc::new(TaskManager::new(tmp.path().join("sessions")));
        let scheduler2 = DynamicScheduler::new(tm2);
        scheduler2.set_store(store);
        assert_eq!(scheduler2.restore_from_store(), 1);
        assert_eq!(scheduler2.list_for_session(Some("sess_1")).len(), 1);
    }
}
