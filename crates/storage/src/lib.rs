use parking_lot::{Mutex, RwLock};
use rusqlite::{Connection, OptionalExtension};
use rustclaw_protocol::{Content, Message, Role};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

/// A4: 持久化的动态定时任务记录（支持重启后自动恢复 Cron 与延时任务）
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DynamicScheduleRecord {
    pub id: String,
    pub session_key: String,
    pub channel: String,
    pub prompt: String,
    pub cron_expr: Option<String>,
    pub duration_secs: Option<u64>,
    pub timer_condition: String,
    pub exact_timing: bool,
    pub is_daemon: bool,
    pub max_iterations: Option<u32>,
    pub fired_count: u32,
    pub enabled: bool,
    pub created_at: i64,
}

/// 跨会话 FTS5 全文检索命中结果 (含 BM25 相关性得分与上下文片段)
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionSearchHit {
    pub session_key: String,
    pub channel: String,
    pub updated_at: i64,
    pub score: f64,
    pub snippets: Vec<String>,
}

/// 将任意中英文文本转为适合 SQLite FTS5 `unicode61` 倒排索引的文档字符串:
/// 英文/数字词原样保留;每个汉字两侧插入空格,使 FTS5 短语查询 `"佛 山"` 能在 O(log N) 倒排索引中实现精确中文子串匹配与 BM25 多词排序!
fn tokenize_for_fts5_doc(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 2);
    for ch in text.chars() {
        if is_cjk_char(ch) {
            out.push(' ');
            out.push(ch);
            out.push(' ');
        } else if ch.is_control() {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF
            | 0x3400..=0x4DBF
            | 0xF900..=0xFAFF
            | 0x3040..=0x30FF
            | 0xAC00..=0xD7AF
    )
}

/// 从会话消息列表提取用于 FTS5 索引的纯文本 (聚焦用户与助手的真实对话内容及简短工具结论,过滤大段原始 JSON 噪音)。
fn extract_session_searchable_lines(messages: &[Message]) -> Vec<(String, String)> {
    let mut lines = Vec::new();
    for m in messages {
        let role_tag = match m.role {
            Role::User => "User",
            Role::Assistant => "Assistant",
            Role::Tool => "Tool",
            Role::System => continue,
        };
        let raw = match &m.content {
            Content::Text(t) => t.trim().to_string(),
            Content::Structured { text, .. } => text.clone().unwrap_or_default().trim().to_string(),
            Content::ToolUse { text: Some(t), .. } if !t.trim().is_empty() => t.trim().to_string(),
            Content::ToolResult { name, output, .. } => {
                // 工具输出仅索引前 400 字符关键结论,防止网页全文污染历史对话记忆检索
                let brief: String = output.chars().take(400).collect();
                format!("[{}] {}", name, brief.trim())
            }
            _ => String::new(),
        };
        if !raw.is_empty() {
            lines.push((role_tag.to_string(), raw));
        }
    }
    lines
}

fn build_fts_doc_from_messages(messages: &[Message]) -> String {
    let joined = extract_session_searchable_lines(messages)
        .into_iter()
        .map(|(_, text)| text)
        .collect::<Vec<_>>()
        .join("\n");
    tokenize_for_fts5_doc(&joined)
}

/// 将自然语言查询编译为安全的 SQLite FTS5 `MATCH` 表达式:
/// - 英文/数字词编译为前缀查询 `"gpt"*`
/// - 连续中文片段编译为精确相邻短语查询 `"佛 山"`
///
/// 多词之间以 `OR` 组合并交由 FTS5 `bm25()` 将同时命中多词的会话排在最前!
pub fn build_fts5_match_query(raw_query: &str) -> Option<(String, Vec<String>)> {
    let mut fts_clauses: Vec<String> = Vec::new();
    let mut raw_terms: Vec<String> = Vec::new();
    let mut ascii_buf = String::new();
    let mut cjk_buf: Vec<char> = Vec::new();

    let flush_ascii = |buf: &mut String, clauses: &mut Vec<String>, terms: &mut Vec<String>| {
        if !buf.is_empty() {
            let clean = buf.replace('"', "");
            if !clean.is_empty() {
                clauses.push(format!("\"{}\"*", clean));
                terms.push(clean.to_lowercase());
            }
            buf.clear();
        }
    };
    let flush_cjk = |buf: &mut Vec<char>, clauses: &mut Vec<String>, terms: &mut Vec<String>| {
        if !buf.is_empty() {
            let phrase = buf
                .iter()
                .map(|c| c.to_string())
                .collect::<Vec<_>>()
                .join(" ");
            let raw_term: String = buf.iter().collect();
            clauses.push(format!("\"{}\"", phrase));
            terms.push(raw_term);
            buf.clear();
        }
    };

    for ch in raw_query.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            flush_cjk(&mut cjk_buf, &mut fts_clauses, &mut raw_terms);
            ascii_buf.push(ch);
        } else if is_cjk_char(ch) {
            flush_ascii(&mut ascii_buf, &mut fts_clauses, &mut raw_terms);
            cjk_buf.push(ch);
        } else {
            flush_ascii(&mut ascii_buf, &mut fts_clauses, &mut raw_terms);
            flush_cjk(&mut cjk_buf, &mut fts_clauses, &mut raw_terms);
        }
    }
    flush_ascii(&mut ascii_buf, &mut fts_clauses, &mut raw_terms);
    flush_cjk(&mut cjk_buf, &mut fts_clauses, &mut raw_terms);

    if fts_clauses.is_empty() {
        None
    } else {
        Some((fts_clauses.join(" OR "), raw_terms))
    }
}

/// 内存会话存储 — 基于 HashMap 的临时会话存储 (重启丢失)
pub struct SessionStore {
    sessions: Arc<RwLock<HashMap<String, Session>>>,
}

/// 会话数据结构 — 用于内存和 SQLite 存储
#[derive(Clone)]
pub struct Session {
    pub key: String,                       // 会话唯一标识
    pub channel: String,                   // 通道类型
    pub parent_session_id: Option<String>, // 父会话ID (谱系追踪)
    pub messages: Vec<Message>,            // 消息历史
    pub created_at: i64,                   // 创建时间戳 (毫秒)
    pub updated_at: i64,                   // 更新时间戳 (毫秒)
}

impl SessionStore {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn get(&self, key: &str) -> Option<Session> {
        self.sessions.read().get(key).cloned()
    }

    pub fn insert(&self, session: Session) {
        self.sessions.write().insert(session.key.clone(), session);
    }

    pub fn remove(&self, key: &str) {
        self.sessions.write().remove(key);
    }

    pub fn list(&self) -> Vec<Session> {
        self.sessions.read().values().cloned().collect()
    }

    pub fn count(&self) -> usize {
        self.sessions.read().len()
    }

    pub fn contains(&self, key: &str) -> bool {
        self.sessions.read().contains_key(key)
    }
}

impl Default for SessionStore {
    fn default() -> Self {
        Self::new()
    }
}

/// SQLite 会话存储 — 持久化会话到 SQLite 数据库
/// 使用 WAL 模式实现并发安全, 支持会话搜索和谱系追踪
pub struct SQLiteSessionStore {
    #[allow(clippy::arc_with_non_send_sync)]
    conn: Arc<Mutex<Connection>>,
}

impl SQLiteSessionStore {
    /// 创建新的 SQLite 会话存储
    /// 自动创建父目录, 初始化 WAL 模式和数据库表
    pub fn new<P: AsRef<Path>>(db_path: P) -> Result<Self, rusqlite::Error> {
        if let Some(parent) = db_path.as_ref().parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let conn = Connection::open(db_path)?;
        // 初始化数据库: WAL模式 + 正常同步 + 创建表和索引
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS sessions (
                 key TEXT PRIMARY KEY,
                 channel TEXT NOT NULL,
                 parent_session_id TEXT,
                 messages TEXT NOT NULL DEFAULT '[]',
                 created_at INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_sessions_updated ON sessions(updated_at);
             CREATE INDEX IF NOT EXISTS idx_sessions_channel ON sessions(channel);
             CREATE INDEX IF NOT EXISTS idx_sessions_parent ON sessions(parent_session_id);
             CREATE TABLE IF NOT EXISTS processed_events (
                 event_id TEXT PRIMARY KEY,
                 seen_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_events_seen ON processed_events(seen_at);
             CREATE VIRTUAL TABLE IF NOT EXISTS sessions_fts USING fts5(
                 session_key UNINDEXED,
                 channel UNINDEXED,
                 fts_text,
                 tokenize = 'unicode61'
             );
             CREATE TABLE IF NOT EXISTS dynamic_schedules (
                 id TEXT PRIMARY KEY,
                 session_key TEXT NOT NULL,
                 channel TEXT NOT NULL,
                 prompt TEXT NOT NULL,
                 cron_expr TEXT,
                 duration_secs INTEGER,
                 timer_condition TEXT NOT NULL DEFAULT 'never',
                 exact_timing INTEGER NOT NULL DEFAULT 0,
                 is_daemon INTEGER NOT NULL DEFAULT 0,
                 max_iterations INTEGER,
                 fired_count INTEGER NOT NULL DEFAULT 0,
                 enabled INTEGER NOT NULL DEFAULT 1,
                 created_at INTEGER NOT NULL
             );",
        )?;
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        store.backfill_fts_if_needed();
        Ok(store)
    }

    /// 启动时自动将旧库中尚未进入 `sessions_fts` 的历史会话补齐索引 (幂等)。
    fn backfill_fts_if_needed(&self) {
        let conn = self.conn.lock();
        let missing: Vec<(String, String, String)> = {
            let Ok(mut stmt) = conn.prepare(
                "SELECT s.key, s.channel, s.messages
                 FROM sessions s
                 WHERE NOT EXISTS (
                     SELECT 1 FROM sessions_fts f WHERE f.session_key = s.key
                 )",
            ) else {
                return;
            };
            let Ok(rows) = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            }) else {
                return;
            };
            rows.filter_map(|r| r.ok()).collect()
        };

        for (key, channel, messages_str) in missing {
            let messages: Vec<Message> = serde_json::from_str(&messages_str).unwrap_or_default();
            let fts_doc = build_fts_doc_from_messages(&messages);
            let _ = conn.execute(
                "INSERT INTO sessions_fts (session_key, channel, fts_text) VALUES (?1, ?2, ?3)",
                rusqlite::params![key, channel, fts_doc],
            );
        }
    }

    fn sync_fts_locked(conn: &Connection, key: &str, channel: &str, messages: &[Message]) {
        let _ = conn.execute("DELETE FROM sessions_fts WHERE session_key = ?1", [key]);
        let fts_doc = build_fts_doc_from_messages(messages);
        if !fts_doc.trim().is_empty() {
            let _ = conn.execute(
                "INSERT INTO sessions_fts (session_key, channel, fts_text) VALUES (?1, ?2, ?3)",
                rusqlite::params![key, channel, fts_doc],
            );
        }
    }

    /// 获取会话 — 从 SQLite 查询并反序列化消息
    pub fn get(&self, key: &str) -> Option<Session> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT key, channel, parent_session_id, messages, created_at, updated_at FROM sessions WHERE key = ?",
            [key],
            |row| {
                let messages_str: String = row.get(3)?;
                let parent_id: Option<String> = row.get(2).ok();
                let messages: Vec<Message> =
                    serde_json::from_str(&messages_str).unwrap_or_default();
                Ok(Session {
                    key: row.get(0)?,
                    channel: row.get(1)?,
                    parent_session_id: parent_id,
                    messages,
                    created_at: row.get(4)?,
                    updated_at: row.get(5)?,
                })
            },
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn insert(&self, session: &Session) -> Result<(), rusqlite::Error> {
        let messages_json = serde_json::to_string(&session.messages).unwrap_or_default();
        let conn = self.conn.lock();
        conn.execute(
            "INSERT OR REPLACE INTO sessions (key, channel, parent_session_id, messages, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                session.key,
                session.channel,
                session.parent_session_id.clone().unwrap_or_default(),
                messages_json,
                session.created_at,
                session.updated_at,
            ],
        )?;
        Self::sync_fts_locked(&conn, &session.key, &session.channel, &session.messages);
        Ok(())
    }

    pub fn add_message(&self, key: &str, message: &Message) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock();
        let existing: Option<(String, String)> = conn
            .query_row(
                "SELECT channel, messages FROM sessions WHERE key = ?",
                [key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        let (channel, messages_str) = match existing {
            Some((ch, m)) => (ch, Some(m)),
            None => ("unknown".to_string(), None),
        };
        let mut messages: Vec<Message> = messages_str
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        messages.push(message.clone());
        let messages_json = serde_json::to_string(&messages).unwrap_or_default();
        let now = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "UPDATE sessions SET messages = ?, updated_at = ? WHERE key = ?",
            rusqlite::params![messages_json, now, key],
        )?;
        Self::sync_fts_locked(&conn, key, &channel, &messages);
        Ok(())
    }

    pub fn remove(&self, key: &str) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock();
        let _ = conn.execute("DELETE FROM sessions_fts WHERE session_key = ?", [key]);
        conn.execute("DELETE FROM sessions WHERE key = ?", [key])?;
        Ok(())
    }

    pub fn list(&self) -> Vec<Session> {
        let conn = self.conn.lock();
        let mut stmt = match conn
            .prepare("SELECT key, channel, parent_session_id, messages, created_at, updated_at FROM sessions")
        {
            Ok(s) => s,
            Err(_) => return vec![],
        };
        let sessions = match stmt.query_map([], |row| {
            let messages_str: String = row.get(3)?;
            let parent_id: Option<String> = row.get(2).ok();
            let messages: Vec<Message> = serde_json::from_str(&messages_str).unwrap_or_default();
            Ok(Session {
                key: row.get(0)?,
                channel: row.get(1)?,
                parent_session_id: parent_id,
                messages,
                created_at: row.get(4)?,
                updated_at: row.get(5)?,
            })
        }) {
            Ok(s) => s,
            Err(_) => return vec![],
        };
        sessions.filter_map(|r| r.ok()).collect()
    }

    pub fn count(&self) -> usize {
        let conn = self.conn.lock();
        conn.query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .unwrap_or(0)
    }

    pub fn cleanup_expired(&self, ttl_seconds: i64) -> Result<usize, rusqlite::Error> {
        let now = chrono::Utc::now().timestamp_millis();
        let cutoff = now - (ttl_seconds * 1000);
        let conn = self.conn.lock();
        let deleted = conn.execute(
            "DELETE FROM sessions WHERE updated_at < ?",
            [cutoff.to_string()],
        )?;
        if deleted > 0 {
            let _ = conn.execute(
                "DELETE FROM sessions_fts WHERE session_key NOT IN (SELECT key FROM sessions)",
                [],
            );
        }
        Ok(deleted)
    }

    /// P0-4: 入站事件判重。返回 `true` 表示这是**首次**见到该 event_id (应当处理),
    /// `false` 表示重复投递 (飞书事件重推 / Webhook 重试),必须跳过。
    ///
    /// 依赖 SQLite 主键的原子性,并发调用下也只有一个调用方拿到 `true`。
    /// 写库失败时返回 `true` (放行) — 宁可重复一次,也不因存储故障丢消息。
    pub fn mark_event_seen(&self, event_id: &str) -> bool {
        if event_id.is_empty() {
            return true;
        }
        let now = chrono::Utc::now().timestamp_millis();
        let conn = self.conn.lock();
        match conn.execute(
            "INSERT OR IGNORE INTO processed_events (event_id, seen_at) VALUES (?, ?)",
            rusqlite::params![event_id, now],
        ) {
            Ok(rows) => rows > 0,
            Err(e) => {
                tracing::warn!("mark_event_seen failed for {}: {}", event_id, e);
                true
            }
        }
    }

    /// P0-4: 清理过期的判重记录 (默认保留 7 天足以覆盖任何平台的重推窗口)。
    pub fn cleanup_events(&self, ttl_seconds: i64) -> Result<usize, rusqlite::Error> {
        let cutoff = chrono::Utc::now().timestamp_millis() - (ttl_seconds * 1000);
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM processed_events WHERE seen_at < ?",
            [cutoff.to_string()],
        )
    }

    /// 基于 SQLite FTS5 + BM25 的跨会话长时记忆全文检索:
    /// 自动排除当前正在进行的会话 (`exclude_session`) 与临时子代理草稿会话 (`sub:*`),
    /// 并提取命中关键词的真实对话片段。
    pub fn search_fts(
        &self,
        query: &str,
        exclude_session: Option<&str>,
        limit: usize,
    ) -> Vec<SessionSearchHit> {
        let limit = limit.clamp(1, 25);
        let Some((fts_expr, raw_terms)) = build_fts5_match_query(query) else {
            return Vec::new();
        };
        let excluded = exclude_session.unwrap_or("");
        let conn = self.conn.lock();
        let sql = "SELECT s.key, s.channel, s.messages, s.updated_at, (-bm25(sessions_fts)) AS score
                   FROM sessions_fts
                   JOIN sessions s ON s.key = sessions_fts.session_key
                   WHERE sessions_fts MATCH ?1
                     AND s.key != ?2
                     AND s.key NOT LIKE 'sub:%'
                   ORDER BY score DESC, s.updated_at DESC
                   LIMIT ?3";
        let Ok(mut stmt) = conn.prepare(sql) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(
            rusqlite::params![fts_expr, excluded, limit as i64],
            |row| {
                let key: String = row.get(0)?;
                let channel: String = row.get(1)?;
                let messages_str: String = row.get(2)?;
                let updated_at: i64 = row.get(3)?;
                let score: f64 = row.get(4)?;
                Ok((key, channel, messages_str, updated_at, score))
            },
        ) else {
            return Vec::new();
        };

        let mut hits = Vec::new();
        for (session_key, channel, messages_str, updated_at, score) in rows.filter_map(|r| r.ok())
        {
            let messages: Vec<Message> = serde_json::from_str(&messages_str).unwrap_or_default();
            let lines = extract_session_searchable_lines(&messages);
            let mut snippets: Vec<String> = lines
                .iter()
                .filter(|(_, txt)| {
                    let lower = txt.to_lowercase();
                    raw_terms.iter().any(|term| lower.contains(term))
                })
                .rev()
                .take(3)
                .map(|(role, txt)| {
                    let clipped: String = txt.chars().take(280).collect();
                    format!("[{}] {}", role, clipped)
                })
                .collect();
            snippets.reverse();
            if snippets.is_empty() {
                snippets = lines
                    .iter()
                    .rev()
                    .take(2)
                    .map(|(role, txt)| {
                        let clipped: String = txt.chars().take(200).collect();
                        format!("[{}] {}", role, clipped)
                    })
                    .collect();
                snippets.reverse();
            }
            hits.push(SessionSearchHit {
                session_key,
                channel,
                updated_at,
                score,
                snippets,
            });
        }
        hits
    }

    pub fn search(&self, query: &str, limit: usize) -> Vec<Session> {
        if let Some((fts_expr, _)) = build_fts5_match_query(query) {
            let conn = self.conn.lock();
            let fts_sql = "SELECT s.key, s.channel, s.parent_session_id, s.messages, s.created_at, s.updated_at
                           FROM sessions_fts
                           JOIN sessions s ON s.key = sessions_fts.session_key
                           WHERE sessions_fts MATCH ?1
                           ORDER BY (-bm25(sessions_fts)) DESC, s.updated_at DESC
                           LIMIT ?2";
            if let Ok(mut stmt) = conn.prepare(fts_sql) {
                if let Ok(rows) =
                    stmt.query_map(rusqlite::params![fts_expr, limit as i64], |row| {
                        let messages_str: String = row.get(3)?;
                        let parent_id: Option<String> = row.get(2).ok();
                        let messages: Vec<Message> =
                            serde_json::from_str(&messages_str).unwrap_or_default();
                        Ok(Session {
                            key: row.get(0)?,
                            channel: row.get(1)?,
                            parent_session_id: parent_id,
                            messages,
                            created_at: row.get(4)?,
                            updated_at: row.get(5)?,
                        })
                    })
                {
                    let found: Vec<Session> = rows.filter_map(|r| r.ok()).collect();
                    if !found.is_empty() {
                        return found;
                    }
                }
            };
        }
        let conn = self.conn.lock();
        let sql = "SELECT key, channel, parent_session_id, messages, created_at, updated_at
             FROM sessions
             WHERE messages LIKE ?
             ORDER BY updated_at DESC
             LIMIT ?";
        let pattern = format!("%{}%", query);
        let mut stmt = match conn.prepare(sql) {
            Ok(s) => s,
            Err(_) => return vec![],
        };
        let sessions = match stmt.query_map([&pattern, &limit.to_string()], |row| {
            let messages_str: String = row.get(3)?;
            let parent_id: Option<String> = row.get(2).ok();
            let messages: Vec<Message> = serde_json::from_str(&messages_str).unwrap_or_default();
            Ok(Session {
                key: row.get(0)?,
                channel: row.get(1)?,
                parent_session_id: parent_id,
                messages,
                created_at: row.get(4)?,
                updated_at: row.get(5)?,
            })
        }) {
            Ok(s) => s,
            Err(_) => return vec![],
        };
        sessions.filter_map(|r| r.ok()).collect()
    }

    pub fn get_lineage(&self, session_key: &str) -> Vec<Session> {
        let mut lineage = Vec::new();
        let mut current_key = Some(session_key.to_string());
        while let Some(key) = current_key {
            if let Some(session) = self.get(&key) {
                lineage.push(session.clone());
                current_key = session.parent_session_id.clone();
            } else {
                break;
            }
        }
        lineage
    }

    /// A4: 插入或更新一条动态调度任务
    pub fn upsert_dynamic_schedule(&self, rec: &DynamicScheduleRecord) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO dynamic_schedules (
                id, session_key, channel, prompt, cron_expr, duration_secs,
                timer_condition, exact_timing, is_daemon, max_iterations,
                fired_count, enabled, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(id) DO UPDATE SET
                prompt = excluded.prompt,
                cron_expr = excluded.cron_expr,
                duration_secs = excluded.duration_secs,
                timer_condition = excluded.timer_condition,
                exact_timing = excluded.exact_timing,
                is_daemon = excluded.is_daemon,
                max_iterations = excluded.max_iterations,
                fired_count = excluded.fired_count,
                enabled = excluded.enabled",
            rusqlite::params![
                rec.id,
                rec.session_key,
                rec.channel,
                rec.prompt,
                rec.cron_expr,
                rec.duration_secs.map(|d| d as i64),
                rec.timer_condition,
                i32::from(rec.exact_timing),
                i32::from(rec.is_daemon),
                rec.max_iterations.map(|m| m as i64),
                rec.fired_count as i64,
                i32::from(rec.enabled),
                rec.created_at,
            ],
        )?;
        Ok(())
    }

    /// A4: 递增动态调度触发计数（若达到 max_iterations 则同步禁用）
    pub fn record_dynamic_schedule_fired(&self, id: &str) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE dynamic_schedules
             SET fired_count = fired_count + 1,
                 enabled = CASE
                     WHEN max_iterations IS NOT NULL AND fired_count + 1 >= max_iterations THEN 0
                     ELSE enabled
                 END
             WHERE id = ?1",
            [id],
        )?;
        Ok(())
    }

    /// A4: 删除动态调度任务
    pub fn delete_dynamic_schedule(&self, id: &str) -> Result<bool, rusqlite::Error> {
        let conn = self.conn.lock();
        let n = conn.execute("DELETE FROM dynamic_schedules WHERE id = ?1", [id])?;
        Ok(n > 0)
    }

    /// A4: 列出全部启用的动态调度任务（供网关重启恢复）
    pub fn list_enabled_dynamic_schedules(&self) -> Vec<DynamicScheduleRecord> {
        let conn = self.conn.lock();
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, session_key, channel, prompt, cron_expr, duration_secs,
                    timer_condition, exact_timing, is_daemon, max_iterations,
                    fired_count, enabled, created_at
             FROM dynamic_schedules
             WHERE enabled = 1
             ORDER BY created_at ASC",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([], |row| {
            Ok(DynamicScheduleRecord {
                id: row.get(0)?,
                session_key: row.get(1)?,
                channel: row.get(2)?,
                prompt: row.get(3)?,
                cron_expr: row.get(4)?,
                duration_secs: row.get::<_, Option<i64>>(5)?.map(|v| v.max(0) as u64),
                timer_condition: row.get(6)?,
                exact_timing: row.get::<_, i32>(7)? != 0,
                is_daemon: row.get::<_, i32>(8)? != 0,
                max_iterations: row.get::<_, Option<i64>>(9)?.map(|v| v.max(0) as u32),
                fired_count: row.get::<_, i64>(10)?.max(0) as u32,
                enabled: row.get::<_, i32>(11)? != 0,
                created_at: row.get(12)?,
            })
        }) else {
            return Vec::new();
        };
        rows.flatten().collect()
    }
}

/// G11: 把会话导出为 ShareGPT 训练样本。
///
/// 映射: System→system, User→human, Assistant→gpt (ToolUse 附带 tool_calls JSON),
/// Tool→tool (含 tool_call_id 配对), Image→占位文本。空会话返回 None。
pub fn session_to_sharegpt(session: &Session) -> Option<serde_json::Value> {
    use rustclaw_protocol::{Content, Role};
    if session.messages.is_empty() {
        return None;
    }
    let conversations: Vec<serde_json::Value> = session
        .messages
        .iter()
        .map(|m| {
            let from = match m.role {
                Role::System => "system",
                Role::User => "human",
                Role::Assistant => "gpt",
                Role::Tool => "tool",
            };
            let value = match &m.content {
                Content::Text(t) => t.clone(),
                Content::Structured { text, .. } => text.clone().unwrap_or_default(),
                Content::Image { description, .. } => format!(
                    "[Image: {}]",
                    description.as_deref().filter(|d| !d.is_empty()).unwrap_or("image")
                ),
                Content::ToolUse { tool_calls, text } => {
                    let calls = serde_json::to_string(tool_calls).unwrap_or_default();
                    match text.as_deref().filter(|t| !t.is_empty()) {
                        Some(t) => format!("{}\n<tool_calls>{}</tool_calls>", t, calls),
                        None => format!("<tool_calls>{}</tool_calls>", calls),
                    }
                }
                Content::ToolResult { tool_call_id, name, output } => {
                    format!("<tool_result id=\"{}\" name=\"{}\">{}</tool_result>", tool_call_id, name, output)
                }
            };
            serde_json::json!({ "from": from, "value": value })
        })
        .collect();
    Some(serde_json::json!({
        "id": session.key,
        "channel": session.channel,
        "parent_session_id": session.parent_session_id,
        "conversations": conversations,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustclaw_protocol::{Content, Role};

    // G11: ShareGPT 导出
    #[test]
    fn test_g11_session_to_sharegpt() {
        use rustclaw_protocol::ToolCallSpec;
        let session = Session {
            key: "s1".to_string(),
            channel: "http".to_string(),
            parent_session_id: None,
            messages: vec![
                Message { role: Role::User, content: Content::text("查热门") },
                Message {
                    role: Role::Assistant,
                    content: Content::tool_use(
                        vec![ToolCallSpec { thought_signature: None, id: "c1".into(), name: "xhs_reach".into(), arguments: serde_json::json!({"action":"hot"}) }],
                        Some("let me check".into()),
                    ),
                },
                Message { role: Role::Tool, content: Content::tool_result("c1", "xhs_reach", "{\"ok\":true}") },
                Message { role: Role::Assistant, content: Content::text("done") },
            ],
            created_at: 0,
            updated_at: 0,
        };
        let v = session_to_sharegpt(&session).unwrap();
        let conv = v["conversations"].as_array().unwrap();
        assert_eq!(conv.len(), 4);
        assert_eq!(conv[0]["from"], "human");
        assert_eq!(conv[1]["from"], "gpt");
        assert!(conv[1]["value"].as_str().unwrap().contains("<tool_calls>"));
        assert!(conv[1]["value"].as_str().unwrap().contains("xhs_reach"));
        assert_eq!(conv[2]["from"], "tool");
        assert!(conv[2]["value"].as_str().unwrap().contains("id=\"c1\""));
        assert_eq!(conv[3]["value"], "done");
        assert_eq!(v["id"], "s1");
    }

    #[test]
    fn test_g11_empty_session_skipped() {
        let session = Session {
            key: "empty".to_string(),
            channel: "http".to_string(),
            parent_session_id: None,
            messages: vec![],
            created_at: 0,
            updated_at: 0,
        };
        assert!(session_to_sharegpt(&session).is_none());
    }

    #[test]
    fn test_session_store_new() {
        let store = SessionStore::new();
        assert_eq!(store.count(), 0);
    }

    #[test]
    fn test_session_store_insert_and_get() {
        let store = SessionStore::new();
        let session = Session {
            key: "test-1".to_string(),
            channel: "http".to_string(),
            parent_session_id: None,
            messages: vec![],
            created_at: 1000,
            updated_at: 1000,
        };
        store.insert(session);
        let retrieved = store.get("test-1");
        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap().channel, "http");
    }

    #[test]
    fn test_session_store_remove() {
        let store = SessionStore::new();
        let session = Session {
            key: "test-2".to_string(),
            channel: "ws".to_string(),
            parent_session_id: None,
            messages: vec![],
            created_at: 1000,
            updated_at: 1000,
        };
        store.insert(session);
        assert!(store.contains("test-2"));
        store.remove("test-2");
        assert!(!store.contains("test-2"));
    }

    #[test]
    fn test_session_store_list() {
        let store = SessionStore::new();
        for i in 0..3 {
            store.insert(Session {
                key: format!("session-{}", i),
                channel: "http".to_string(),
                parent_session_id: None,
                messages: vec![],
                created_at: 1000,
                updated_at: 1000,
            });
        }
        let sessions = store.list();
        assert_eq!(sessions.len(), 3);
    }

    #[test]
    fn test_session_store_count() {
        let store = SessionStore::new();
        assert_eq!(store.count(), 0);
        store.insert(Session {
            key: "s1".to_string(),
            channel: "http".to_string(),
            parent_session_id: None,
            messages: vec![],
            created_at: 1000,
            updated_at: 1000,
        });
        assert_eq!(store.count(), 1);
    }

    #[test]
    fn test_session_with_messages() {
        let store = SessionStore::new();
        let msg = rustclaw_protocol::Message {
            role: Role::User,
            content: Content::text("hello"),
        };
        store.insert(Session {
            key: "msg-session".to_string(),
            channel: "http".to_string(),
            parent_session_id: None,
            messages: vec![msg],
            created_at: 1000,
            updated_at: 1000,
        });
        let session = store.get("msg-session").unwrap();
        assert_eq!(session.messages.len(), 1);
    }

    #[test]
    fn test_sqlite_session_store_create() {
        let temp_dir = std::env::temp_dir().join(format!("rustclaw_test_{}", uuid::Uuid::new_v4()));
        let db_path = temp_dir.join("test.db");
        let store = SQLiteSessionStore::new(&db_path).unwrap();
        assert_eq!(store.count(), 0);
        std::fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_sqlite_session_store_insert_and_get() {
        let temp_dir = std::env::temp_dir().join(format!("rustclaw_test_{}", uuid::Uuid::new_v4()));
        let db_path = temp_dir.join("test.db");
        let store = SQLiteSessionStore::new(&db_path).unwrap();
        let session = Session {
            key: "sqlite-1".to_string(),
            channel: "http".to_string(),
            parent_session_id: None,
            messages: vec![],
            created_at: 1000,
            updated_at: 1000,
        };
        store.insert(&session).unwrap();
        let retrieved = store.get("sqlite-1");
        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap().channel, "http");
        std::fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_sqlite_session_store_add_message() {
        let temp_dir = std::env::temp_dir().join(format!("rustclaw_test_{}", uuid::Uuid::new_v4()));
        let db_path = temp_dir.join("test.db");
        let store = SQLiteSessionStore::new(&db_path).unwrap();
        let session = Session {
            key: "sqlite-msg".to_string(),
            channel: "ws".to_string(),
            parent_session_id: None,
            messages: vec![],
            created_at: 1000,
            updated_at: 1000,
        };
        store.insert(&session).unwrap();
        store
            .add_message(
                "sqlite-msg",
                &Message {
                    role: Role::User,
                    content: Content::text("hello sqlite"),
                },
            )
            .unwrap();
        let retrieved = store.get("sqlite-msg").unwrap();
        assert_eq!(retrieved.messages.len(), 1);
        std::fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_sqlite_session_store_remove() {
        let temp_dir = std::env::temp_dir().join(format!("rustclaw_test_{}", uuid::Uuid::new_v4()));
        let db_path = temp_dir.join("test.db");
        let store = SQLiteSessionStore::new(&db_path).unwrap();
        let session = Session {
            key: "sqlite-del".to_string(),
            channel: "http".to_string(),
            parent_session_id: None,
            messages: vec![],
            created_at: 1000,
            updated_at: 1000,
        };
        store.insert(&session).unwrap();
        assert_eq!(store.count(), 1);
        store.remove("sqlite-del").unwrap();
        assert_eq!(store.count(), 0);
        std::fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_sqlite_session_store_list() {
        let temp_dir = std::env::temp_dir().join(format!("rustclaw_test_{}", uuid::Uuid::new_v4()));
        let db_path = temp_dir.join("test.db");
        let store = SQLiteSessionStore::new(&db_path).unwrap();
        for i in 0..3 {
            store
                .insert(&Session {
                    key: format!("list-{}", i),
                    channel: "http".to_string(),
                    parent_session_id: None,
                    messages: vec![],
                    created_at: 1000,
                    updated_at: 1000,
                })
                .unwrap();
        }
        assert_eq!(store.list().len(), 3);
        std::fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_sqlite_session_store_search() {
        let temp_dir = std::env::temp_dir().join(format!("rustclaw_test_{}", uuid::Uuid::new_v4()));
        let db_path = temp_dir.join("test.db");
        let store = SQLiteSessionStore::new(&db_path).unwrap();
        let msg = Message {
            role: Role::User,
            content: Content::text("hello world"),
        };
        store
            .insert(&Session {
                key: "search-1".to_string(),
                channel: "http".to_string(),
                parent_session_id: None,
                messages: vec![msg],
                created_at: 1000,
                updated_at: 1000,
            })
            .unwrap();
        store
            .insert(&Session {
                key: "search-2".to_string(),
                channel: "http".to_string(),
                parent_session_id: None,
                messages: vec![],
                created_at: 1000,
                updated_at: 1000,
            })
            .unwrap();
        let results = store.search("hello", 10);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].key, "search-1");
        std::fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_sqlite_session_store_lineage() {
        let temp_dir = std::env::temp_dir().join(format!("rustclaw_test_{}", uuid::Uuid::new_v4()));
        let db_path = temp_dir.join("test.db");
        let store = SQLiteSessionStore::new(&db_path).unwrap();
        let parent_id = "parent-session".to_string();
        store
            .insert(&Session {
                key: parent_id.clone(),
                channel: "http".to_string(),
                parent_session_id: None,
                messages: vec![],
                created_at: 1000,
                updated_at: 1000,
            })
            .unwrap();
        store
            .insert(&Session {
                key: "child-session".to_string(),
                channel: "http".to_string(),
                parent_session_id: Some(parent_id.clone()),
                messages: vec![],
                created_at: 2000,
                updated_at: 2000,
            })
            .unwrap();
        let lineage = store.get_lineage("child-session");
        assert_eq!(lineage.len(), 2);
        assert_eq!(lineage[0].key, "child-session");
        assert_eq!(lineage[1].key, "parent-session");
        std::fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_mark_event_seen_is_idempotent() {
        // P0-4: 同一 event_id 只允许处理一次 (飞书重推 / Webhook 重试)
        let temp_dir = std::env::temp_dir().join(format!("rustclaw_events_{}", uuid::Uuid::new_v4()));
        let store = SQLiteSessionStore::new(temp_dir.join("state.db")).unwrap();

        assert!(store.mark_event_seen("om_msg_1"), "首次必须放行");
        assert!(!store.mark_event_seen("om_msg_1"), "重复投递必须拦截");
        assert!(store.mark_event_seen("om_msg_2"), "不同事件互不影响");
        assert!(store.mark_event_seen(""), "空 id 不判重, 直接放行");

        assert_eq!(store.cleanup_events(-1).unwrap(), 2, "清理应删掉两条记录");
        assert!(store.mark_event_seen("om_msg_1"), "清理后可再次处理");

        std::fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_sqlite_session_store_fts5_cjk_and_bm25_and_exclusion() {
        let temp_dir = std::env::temp_dir().join(format!("rustclaw_fts5_{}", uuid::Uuid::new_v4()));
        let db_path = temp_dir.join("fts.db");
        let store = SQLiteSessionStore::new(&db_path).unwrap();

        store
            .insert(&Session {
                key: "sess-foshan-ops".to_string(),
                channel: "feishu".to_string(),
                parent_session_id: None,
                messages: vec![
                    Message {
                        role: Role::User,
                        content: Content::text("顺德机房的 Tailscale 网关部署在 100.64.0.10"),
                    },
                    Message {
                        role: Role::Assistant,
                        content: Content::text("已记录：佛山顺德节点 100.64.0.10 负责运行 myclaw 网关。"),
                    },
                ],
                created_at: 1000,
                updated_at: 2000,
            })
            .unwrap();

        store
            .insert(&Session {
                key: "sess-weather".to_string(),
                channel: "feishu".to_string(),
                parent_session_id: None,
                messages: vec![Message {
                    role: Role::User,
                    content: Content::text("佛山今天多少度"),
                }],
                created_at: 1500,
                updated_at: 2500,
            })
            .unwrap();

        // 临时子代理会话 sub:* 应默认从跨会话用户记忆检索中过滤
        store
            .insert(&Session {
                key: "sub:temp-research".to_string(),
                channel: "subagent".to_string(),
                parent_session_id: Some("sess-foshan-ops".to_string()),
                messages: vec![Message {
                    role: Role::Assistant,
                    content: Content::text("顺德机房 Tailscale 网关临时草稿"),
                }],
                created_at: 1800,
                updated_at: 2800,
            })
            .unwrap();

        store
            .insert(&Session {
                key: "sess-current".to_string(),
                channel: "feishu".to_string(),
                parent_session_id: None,
                messages: vec![Message {
                    role: Role::User,
                    content: Content::text("我之前说的顺德机房网关 IP 是多少"),
                }],
                created_at: 3000,
                updated_at: 3000,
            })
            .unwrap();

        let hits = store.search_fts("顺德 网关 Tailscale", Some("sess-current"), 5);
        assert_eq!(hits.len(), 1, "应排除当前会话与 sub:* 草稿会话: {:?}", hits);
        assert_eq!(hits[0].session_key, "sess-foshan-ops");
        assert!(hits[0].snippets.iter().any(|s| s.contains("100.64.0.10")));

        // 同时命中多词 ("佛山 顺德") 的会话 BM25 排名高于仅命中单词 ("佛山") 的会话
        let ranked = store.search_fts("佛山 顺德", Some("sess-current"), 5);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].session_key, "sess-foshan-ops");
        assert_eq!(ranked[1].session_key, "sess-weather");

        std::fs::remove_dir_all(&temp_dir).ok();
    }
}
