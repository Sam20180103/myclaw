//! A6: 协议中立的结构化多通道人机追问 (`ask_question`) 与 `InteractionRegistry`。
//!
//! 统一适配:
//! - **飞书通道**: 渲染为结构化选项消息/交互卡片提示（回复序号或 `/answer` 立即解挂）
//! - **个人微信通道**: 自动格式化为编号选项菜单（`1` / `1,3` / 自定义文本，由网关锁前拦截器直接解挂，绝不死锁 `/stop`）
//! - **WebSocket / REST**: 推送 `{"type": "ask_question", "interactionId": "...", "questions": [...]}`，
//!   支持 `GET /api/interactions`、`POST /api/interactions/:id` 与 WS 锁前指令提交答案。

use async_trait::async_trait;
use parking_lot::Mutex;
use rustclaw_tool::{Tool, ToolError, ToolSchema};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, oneshot};

pub const ASK_QUESTION_TOOL_NAME: &str = "ask_question";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionItem {
    pub question: String,
    pub options: Vec<String>,
    #[serde(default)]
    pub is_multi_select: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingInteraction {
    pub id: String,
    pub session_key: String,
    pub questions: Vec<QuestionItem>,
    pub created_at_ms: i64,
}

impl PendingInteraction {
    /// 渲染适用于飞书/微信/CLI 的编号交互菜单文本。
    pub fn format_chat_menu(&self) -> String {
        let mut out = format!("❓ 需要确认问题 (ID: `{}`)\n", self.id);
        for (qi, q) in self.questions.iter().enumerate() {
            let mode = if q.is_multi_select {
                "可多选，如 1,2"
            } else {
                "单选"
            };
            if self.questions.len() > 1 {
                out.push_str(&format!("\n【问题 {} · {}】{}\n", qi + 1, mode, q.question));
            } else {
                out.push_str(&format!("\n{} ({})\n", q.question, mode));
            }
            for (oi, opt) in q.options.iter().enumerate() {
                out.push_str(&format!("  {}. {}\n", oi + 1, opt));
            }
        }
        if self.questions.len() == 1 {
            out.push_str(
                "\n请直接回复选项序号（如 `1` 或 `1,2`）、自定义文本，或 `/answer <内容>`（回复 `/stop` 可中止当前任务）。",
            );
        } else {
            out.push_str(
                "\n请按问题分号隔开回复各题序号或内容（如 `1; 2`），或 `/answer <内容>`（回复 `/stop` 可中止）。",
            );
        }
        out
    }

    /// 将用户在聊天通道回复的简写文本（如 `"1"`、`"1,3"`、`"1; 2"` 或自定义句子）解析为结构化答案 JSON。
    pub fn parse_text_reply(&self, raw_reply: &str) -> Value {
        let trimmed = raw_reply.trim();
        let parts: Vec<&str> = if self.questions.len() > 1 && trimmed.contains(';') {
            trimmed.split(';').map(str::trim).collect()
        } else {
            vec![trimmed]
        };

        let mut answers = Vec::with_capacity(self.questions.len());
        for (qi, q) in self.questions.iter().enumerate() {
            let seg = parts.get(qi).copied().unwrap_or(trimmed);
            let selected = parse_segment_against_options(seg, &q.options, q.is_multi_select);
            answers.push(json!({
                "question": q.question,
                "answer": selected,
            }));
        }
        json!({
            "interaction_id": self.id,
            "answers": answers,
        })
    }
}

fn parse_segment_against_options(seg: &str, options: &[String], is_multi: bool) -> Value {
    let seg = seg.trim();
    if is_multi && seg.contains(',') {
        let mut chosen = Vec::new();
        let mut all_numeric = true;
        for tok in seg.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if let Ok(idx) = tok.parse::<usize>() {
                if idx >= 1 && idx <= options.len() {
                    chosen.push(options[idx - 1].clone());
                    continue;
                }
            }
            all_numeric = false;
            chosen.push(tok.to_string());
        }
        if !chosen.is_empty() && all_numeric {
            return json!(chosen);
        }
        return json!(chosen);
    }

    if let Ok(idx) = seg.parse::<usize>() {
        if idx >= 1 && idx <= options.len() {
            if is_multi {
                return json!([options[idx - 1].clone()]);
            }
            return json!(options[idx - 1].clone());
        }
    }

    if is_multi {
        json!([seg])
    } else {
        json!(seg)
    }
}

pub struct InteractionRegistry {
    pending_tx: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    meta: Mutex<HashMap<String, PendingInteraction>>,
    broadcaster: broadcast::Sender<PendingInteraction>,
    timeout: Duration,
}

impl Default for InteractionRegistry {
    fn default() -> Self {
        Self::new(Duration::from_secs(180))
    }
}

impl InteractionRegistry {
    pub fn new(timeout: Duration) -> Self {
        let (broadcaster, _) = broadcast::channel(64);
        Self {
            pending_tx: Mutex::new(HashMap::new()),
            meta: Mutex::new(HashMap::new()),
            broadcaster,
            timeout,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<PendingInteraction> {
        self.broadcaster.subscribe()
    }

    pub fn list(&self) -> Vec<PendingInteraction> {
        let mut list: Vec<PendingInteraction> = self.meta.lock().values().cloned().collect();
        list.sort_by_key(|p| p.created_at_ms);
        list
    }

    /// 查询指定会话当前最早挂起的一条 `ask_question` 交互（供网关锁前拦截器匹配用户聊天回复）。
    pub fn latest_pending_for_session(&self, session_key: &str) -> Option<PendingInteraction> {
        self.meta
            .lock()
            .values()
            .filter(|p| p.session_key == session_key)
            .min_by_key(|p| p.created_at_ms)
            .cloned()
    }

    pub async fn ask(
        &self,
        session_key: String,
        questions: Vec<QuestionItem>,
    ) -> Result<Value, ToolError> {
        let id = format!("ask_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let item = PendingInteraction {
            id: id.clone(),
            session_key,
            questions,
            created_at_ms: chrono::Utc::now().timestamp_millis(),
        };
        let (tx, rx) = oneshot::channel();
        self.pending_tx.lock().insert(id.clone(), tx);
        self.meta.lock().insert(id.clone(), item.clone());
        let _ = self.broadcaster.send(item);

        let outcome = tokio::time::timeout(self.timeout, rx).await;
        self.pending_tx.lock().remove(&id);
        self.meta.lock().remove(&id);

        match outcome {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(_)) => Err(ToolError::ExecutionFailed(
                "Interaction cancelled before user answered".into(),
            )),
            Err(_) => Err(ToolError::Timeout),
        }
    }

    /// 通过 `interaction_id` 提交结构化答案。
    pub fn resolve(&self, id: &str, answer_payload: Value) -> bool {
        let meta_opt = self.meta.lock().remove(id);
        if let Some(tx) = self.pending_tx.lock().remove(id) {
            // 若提交的是纯字符串 `{"answer": "1"}`，自动按选项序号映射为标签
            let normalized = if let (Some(meta), Some(raw_str)) = (
                meta_opt.as_ref(),
                answer_payload
                    .as_str()
                    .or_else(|| answer_payload.get("answer").and_then(|v| v.as_str())),
            ) {
                meta.parse_text_reply(raw_str)
            } else {
                answer_payload
            };
            let _ = tx.send(normalized);
            true
        } else {
            false
        }
    }

    /// 通过会话内聊天纯文本回复直接解挂当前会话挂起的 `ask_question`。
    pub fn resolve_for_session_text(&self, session_key: &str, text: &str) -> Option<String> {
        let pending = self.latest_pending_for_session(session_key)?;
        let parsed = pending.parse_text_reply(text);
        if self.resolve(&pending.id, parsed) {
            Some(pending.id)
        } else {
            None
        }
    }

    pub fn clear_session(&self, session_key: &str) {
        let ids: Vec<String> = self
            .meta
            .lock()
            .values()
            .filter(|p| p.session_key == session_key)
            .map(|p| p.id.clone())
            .collect();
        for id in ids {
            self.meta.lock().remove(&id);
            self.pending_tx.lock().remove(&id);
        }
    }
}

pub struct AskQuestionTool {
    registry: Arc<InteractionRegistry>,
}

impl AskQuestionTool {
    pub fn new(registry: Arc<InteractionRegistry>) -> Self {
        Self { registry }
    }
}

#[async_trait]
impl Tool for AskQuestionTool {
    fn name(&self) -> &str {
        ASK_QUESTION_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Ask the user one or more structured single-select or multi-select multiple-choice questions across Feishu, WeChat, WebSocket, or REST and wait for their answer."
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: ASK_QUESTION_TOOL_NAME.to_string(),
            description: self.description().to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "questions": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "question": { "type": "string", "description": "Clear question prompt" },
                                "options": {
                                    "type": "array",
                                    "items": { "type": "string" },
                                    "description": "Choices to select from (put recommended option first prefixed with '(Recommended)')"
                                },
                                "is_multi_select": { "type": "boolean", "default": false }
                            },
                            "required": ["question", "options"]
                        }
                    }
                },
                "required": ["questions"]
            }),
        }
    }

    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        let raw_q = params
            .get("questions")
            .ok_or_else(|| ToolError::InvalidParams("Missing 'questions'".into()))?;
        let questions: Vec<QuestionItem> = serde_json::from_value(raw_q.clone())
            .map_err(|e| ToolError::InvalidParams(format!("Invalid 'questions' array: {e}")))?;
        if questions.is_empty() {
            return Err(ToolError::InvalidParams(
                "'questions' cannot be empty".into(),
            ));
        }
        let session_key = params
            .get("_current_session_key")
            .and_then(|v| v.as_str())
            .unwrap_or("default")
            .to_string();
        if session_key.starts_with("badge-") {
            return Err(ToolError::ExecutionFailed(
                "ask_question is not supported on non-interactive badge sessions".into(),
            ));
        }
        self.registry.ask(session_key, questions).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_a6_ask_question_menu_parsing_and_nonblocking_resolution() {
        let reg = Arc::new(InteractionRegistry::new(Duration::from_secs(5)));
        let tool = AskQuestionTool::new(reg.clone());
        let mut sub = reg.subscribe();

        let reg_clone = reg.clone();
        let responder = tokio::spawn(async move {
            let prompt = sub.recv().await.unwrap();
            assert_eq!(prompt.session_key, "wechat:user_1");
            let menu = prompt.format_chat_menu();
            assert!(menu.contains("1. (Recommended) Rolling restart"));
            // 模拟微信用户直接回复序号 "1"
            let resolved_id = reg_clone
                .resolve_for_session_text("wechat:user_1", "1")
                .expect("should resolve active interaction");
            assert_eq!(resolved_id, prompt.id);
        });

        let ans = tool
            .execute(json!({
                "_current_session_key": "wechat:user_1",
                "questions": [{
                    "question": "Choose deployment mode",
                    "options": ["(Recommended) Rolling restart", "Blue-green"],
                    "is_multi_select": false
                }]
            }))
            .await
            .unwrap();
        responder.await.unwrap();
        assert_eq!(
            ans["answers"][0]["answer"],
            "(Recommended) Rolling restart"
        );
    }
}
