//! A7: 双轨无损轨迹 (`Dual-Track Transcript`) 与会话隔离产物目录 (`artifacts/` & `scratch/`)。
//!
//! 每个会话拥有独立沙盒目录 `<sessions_root>/<sanitized_session_key>/`:
//! - `artifacts/`: 面向用户的结构化交付物（长篇调研报告、设计方案 Markdown、导出数据/图表）
//! - `scratch/`: 一次性临时脚本、中间状态文件（会话淘汰或删除时自动清理，保持工作区零污染）
//! - `logs/transcript.jsonl`: 紧凑轨（与发往 LLM 的上下文一致，超长工具结果带回查指针）
//! - `logs/transcript_full.jsonl`: 全量轨（append-only 无损记录原始 `ToolResult`，单条硬上限 2MB）

use dashmap::DashMap;
use parking_lot::Mutex;
use rustclaw_config::Config;
use rustclaw_protocol::{Content, Message, Role};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// 单条全量 `ToolResult` 落盘硬上限 (2 MiB)，防止异常无限输出撑爆磁盘。
pub const MAX_FULL_TRANSCRIPT_ENTRY_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionDirs {
    pub root: PathBuf,
    pub artifacts: PathBuf,
    pub scratch: PathBuf,
    pub logs: PathBuf,
    pub compact_transcript: PathBuf,
    pub full_transcript: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionArtifactInfo {
    pub name: String,
    pub relative_path: String,
    pub path: String,
    pub size_bytes: u64,
    pub modified_at_ms: i64,
}

pub struct SessionSandbox {
    sessions_root: PathBuf,
    /// 每会话文件追加锁，保证 `join_all` 并发工具批次写入 `transcript_full.jsonl` 行号严格原子递增。
    write_locks: DashMap<String, Arc<Mutex<()>>>,
}

impl Default for SessionSandbox {
    fn default() -> Self {
        Self::new(Config::sessions_dir())
    }
}

impl SessionSandbox {
    pub fn new(sessions_root: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&sessions_root);
        rustclaw_tool::register_extra_allowed_dir(&sessions_root);
        Self {
            sessions_root,
            write_locks: DashMap::new(),
        }
    }

    pub fn sessions_root(&self) -> &Path {
        &self.sessions_root
    }

    pub fn dirs_for(&self, session_key: &str) -> SessionDirs {
        let root = self
            .sessions_root
            .join(Config::sanitize_session_key(session_key));
        let artifacts = root.join("artifacts");
        let scratch = root.join("scratch");
        let logs = root.join("logs");
        let compact_transcript = logs.join("transcript.jsonl");
        let full_transcript = logs.join("transcript_full.jsonl");
        SessionDirs {
            root,
            artifacts,
            scratch,
            logs,
            compact_transcript,
            full_transcript,
        }
    }

    pub fn ensure_dirs(&self, session_key: &str) -> std::io::Result<SessionDirs> {
        let dirs = self.dirs_for(session_key);
        std::fs::create_dir_all(&dirs.artifacts)?;
        std::fs::create_dir_all(&dirs.scratch)?;
        std::fs::create_dir_all(&dirs.logs)?;
        rustclaw_tool::register_extra_allowed_dir(&self.sessions_root);
        Ok(dirs)
    }

    fn session_lock(&self, session_key: &str) -> Arc<Mutex<()>> {
        self.write_locks
            .entry(session_key.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .value()
            .clone()
    }

    /// 记录普通消息（User / Assistant / ToolUse）到紧凑轨 `logs/transcript.jsonl`。
    pub fn record_message(&self, session_key: &str, message: &Message) {
        let Ok(dirs) = self.ensure_dirs(session_key) else {
            return;
        };
        let lock = self.session_lock(session_key);
        let _guard = lock.lock();
        let ts_ms = chrono::Utc::now().timestamp_millis();
        let role_str = match message.role {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        };
        let entry = match &message.content {
            Content::Text(t) => json!({
                "ts_ms": ts_ms,
                "role": role_str,
                "type": "text",
                "text": t,
            }),
            Content::ToolUse { tool_calls, text } => json!({
                "ts_ms": ts_ms,
                "role": role_str,
                "type": "tool_use",
                "text": text,
                "tool_calls": tool_calls,
            }),
            Content::ToolResult {
                tool_call_id,
                name,
                output,
            } => json!({
                "ts_ms": ts_ms,
                "role": role_str,
                "type": "tool_result",
                "tool_call_id": tool_call_id,
                "name": name,
                "output": output,
            }),
            Content::Image {
                image_type,
                description,
                ..
            } => json!({
                "ts_ms": ts_ms,
                "role": role_str,
                "type": "image",
                "image_type": image_type,
                "description": description,
            }),
            Content::Structured {
                content_type,
                parts,
                text,
            } => json!({
                "ts_ms": ts_ms,
                "role": role_str,
                "type": "structured",
                "content_type": content_type,
                "text": text,
                "parts": parts,
            }),
        };
        let _ = append_jsonl_line(&dirs.compact_transcript, &entry);
    }

    /// 将工具执行原始结果无损追加至 `transcript_full.jsonl`（获取精确 1-based 行号），
    /// 若超过 `max_chars` 则生成带精确文件与行号回查指针的紧凑截断输出，并同步写入 `transcript.jsonl`。
    pub fn record_and_truncate_tool_result(
        &self,
        session_key: &str,
        tool_call_id: &str,
        tool_name: &str,
        raw_result: &str,
        max_chars: usize,
    ) -> String {
        let Ok(dirs) = self.ensure_dirs(session_key) else {
            return fallback_truncate(raw_result, max_chars, None);
        };

        let lock = self.session_lock(session_key);
        let _guard = lock.lock();
        let ts_ms = chrono::Utc::now().timestamp_millis();
        let total_chars = raw_result.chars().count();

        // 单条上限 2 MiB (按 UTF-8 字符边界安全截断)
        let (capped_raw, byte_capped) = cap_utf8_bytes(raw_result, MAX_FULL_TRANSCRIPT_ENTRY_BYTES);
        let full_entry = json!({
            "ts_ms": ts_ms,
            "session_key": session_key,
            "tool_call_id": tool_call_id,
            "tool_name": tool_name,
            "total_chars": total_chars,
            "byte_capped": byte_capped,
            "output": capped_raw,
        });

        let full_line_no = append_jsonl_line_counted(&dirs.full_transcript, &full_entry).ok();
        let pointer = full_line_no.map(|line_no| {
            (
                dirs.full_transcript.to_string_lossy().to_string(),
                line_no,
            )
        });

        let is_truncated = max_chars > 0 && total_chars > max_chars;
        let compact_output = fallback_truncate(raw_result, max_chars, pointer.as_ref());

        let mut compact_entry = json!({
            "ts_ms": ts_ms,
            "role": "tool",
            "type": "tool_result",
            "tool_call_id": tool_call_id,
            "name": tool_name,
            "total_chars": total_chars,
            "output": compact_output,
        });
        if let Some(obj) = compact_entry.as_object_mut() {
            if let Some((ref full_path, line_no)) = pointer {
                obj.insert("full_transcript_line".to_string(), json!(line_no));
                obj.insert("full_transcript_path".to_string(), json!(full_path));
            }
            if is_truncated {
                obj.insert("truncated_fields".to_string(), json!(["output"]));
            }
        }
        let _ = append_jsonl_line(&dirs.compact_transcript, &compact_entry);

        compact_output
    }

    /// 列出指定会话 `artifacts/` 下的所有交付文件（按相对路径字典序）。
    pub fn list_artifacts(&self, session_key: &str) -> Vec<SessionArtifactInfo> {
        let dirs = self.dirs_for(session_key);
        if !dirs.artifacts.is_dir() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut stack = vec![dirs.artifacts.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in rd.flatten() {
                let path = entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.is_dir() {
                    stack.push(path);
                } else if meta.is_file() {
                    let rel = path
                        .strip_prefix(&dirs.artifacts)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .to_string();
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| rel.clone());
                    let modified_at_ms = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0);
                    out.push(SessionArtifactInfo {
                        name,
                        relative_path: rel,
                        path: path.to_string_lossy().to_string(),
                        size_bytes: meta.len(),
                        modified_at_ms,
                    });
                }
            }
        }
        out.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
        out
    }

    /// 安全读取指定会话 `artifacts/` 下的单个文本产物（拒绝路径穿越与目录逃逸）。
    pub fn read_artifact(&self, session_key: &str, relative_path: &str) -> Result<String, String> {
        if relative_path.trim().is_empty() || relative_path.contains("..") {
            return Err("invalid artifact path".to_string());
        }
        let dirs = self.dirs_for(session_key);
        let root = std::fs::canonicalize(&dirs.artifacts)
            .map_err(|_| "artifacts directory does not exist".to_string())?;
        let target = std::fs::canonicalize(dirs.artifacts.join(relative_path))
            .map_err(|_| "artifact not found".to_string())?;
        if !target.starts_with(&root) || !target.is_file() {
            return Err("artifact path outside session artifacts boundary".to_string());
        }
        std::fs::read_to_string(&target).map_err(|e| format!("failed to read artifact: {}", e))
    }

    /// 渲染注入每轮会话上下文的沙盒目录提示。
    pub fn format_workspace_hint(&self, session_key: &str) -> String {
        let dirs = self.dirs_for(session_key);
        format!(
            "## 会话专属产物与临时目录\n\
             - 结构化交付产物目录 (`artifacts/`): `{}`（长篇调研报告、架构方案、导出数据请写至此目录，避免散落在代码仓根目录）\n\
             - 一次性临时工作目录 (`scratch/`): `{}`（中间脚本与临时数据存放处，会话回收时自动清理）",
            dirs.artifacts.display(),
            dirs.scratch.display()
        )
    }

    /// 会话从内存 LRU/TTL 驱逐时回收临时 `scratch/` 目录（保留 `artifacts/` 与 `logs/`）。
    pub fn cleanup_scratch(&self, session_key: &str) {
        let dirs = self.dirs_for(session_key);
        if dirs.scratch.exists() {
            let _ = std::fs::remove_dir_all(&dirs.scratch);
        }
        self.write_locks.remove(session_key);
    }

    /// 显式删除会话时彻底清理该会话沙盒目录。
    pub fn remove_session_dir(&self, session_key: &str) {
        let dirs = self.dirs_for(session_key);
        if dirs.root.exists() {
            let _ = std::fs::remove_dir_all(&dirs.root);
        }
        self.write_locks.remove(session_key);
    }
}

fn cap_utf8_bytes(s: &str, max_bytes: usize) -> (&str, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (&s[..end], true)
}

fn append_jsonl_line(path: &Path, value: &serde_json::Value) -> std::io::Result<()> {
    let serialized = serde_json::to_string(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(serialized.as_bytes())?;
    file.write_all(b"\n")?;
    Ok(())
}

/// 追加单行 JSONL 并返回该记录在文件中的精确 1-based 行号。
fn append_jsonl_line_counted(path: &Path, value: &serde_json::Value) -> std::io::Result<usize> {
    let existing_lines = if path.exists() {
        let bytes = std::fs::read(path)?;
        bytes.iter().filter(|&&b| b == b'\n').count()
    } else {
        0
    };
    append_jsonl_line(path, value)?;
    Ok(existing_lines + 1)
}

pub fn fallback_truncate(
    result: &str,
    max_chars: usize,
    full_pointer: Option<&(String, usize)>,
) -> String {
    if max_chars == 0 {
        return result.to_string();
    }
    let total = result.chars().count();
    if total <= max_chars {
        return result.to_string();
    }
    let head_len = max_chars * 2 / 3;
    let tail_len = max_chars - head_len;
    let head: String = result.chars().take(head_len).collect();
    let tail: String = result
        .chars()
        .skip(total.saturating_sub(tail_len))
        .collect();
    let omitted = total - max_chars;
    match full_pointer {
        Some((full_path, line_no)) => format!(
            "{}\n\n[... 已省略中间 {} 字符（已截断）；完整原始输出见 {} 第 {} 行，可用 file_read / grep_search 按需检索 ...]\n\n{}",
            head, omitted, full_path, line_no, tail
        ),
        None => format!(
            "{}\n\n... [工具结果过长,已截断 {} 个字符;如需完整内容请缩小查询范围或分页] ...\n\n{}",
            head, omitted, tail
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustclaw_tool::{FileReadTool, GrepSearchTool, Tool};

    #[tokio::test]
    async fn test_a7_dual_track_transcript_lossless_recovery_over_16k() {
        let tmp = tempfile::tempdir().unwrap();
        let sandbox = SessionSandbox::new(tmp.path().to_path_buf());
        let session_key = "feishu:p2p:oc_test_123";

        // 第 1 条短输出 -> 第 1 行
        let r1 = sandbox.record_and_truncate_tool_result(
            session_key,
            "call_1",
            "shell_inspect",
            "short_ok",
            16_000,
        );
        assert_eq!(r1, "short_ok");

        // 第 2 条 >16k 超长输出，中间埋入唯一检索信标 -> 第 2 行
        let mut big = String::new();
        for i in 0..800 {
            if i == 400 {
                big.push_str("MIDDLE_SECRET_BEACON_400: exact_token=AGY_A7_VERIFIED\n");
            } else {
                big.push_str(&format!("line {:04}: {}\n", i, "x".repeat(32)));
            }
        }
        assert!(big.chars().count() > 30_000);

        let compact = sandbox.record_and_truncate_tool_result(
            session_key,
            "call_2",
            "web_reach",
            &big,
            16_000,
        );
        let dirs = sandbox.dirs_for(session_key);
        let full_path_str = dirs.full_transcript.to_string_lossy().to_string();

        // 紧凑轨不含中间第 400 行的信标，但明确给出 transcript_full.jsonl 第 2 行指针
        assert!(!compact.contains("MIDDLE_SECRET_BEACON_400"));
        assert!(compact.contains(&format!("{} 第 2 行", full_path_str)));

        // 验证 1: grep_search 能在超长 JSONL 单行中精准定位并返回上下文窗口（且带 byte_offset）
        let grep = GrepSearchTool::new(vec!["/nonexistent_strict_sandbox".to_string()]);
        let grep_res = grep
            .execute(json!({
                "path": full_path_str,
                "pattern": "MIDDLE_SECRET_BEACON_400",
                "is_regex": false
            }))
            .await
            .unwrap();
        assert_eq!(grep_res["count"], 1);
        assert_eq!(grep_res["matches"][0]["line"], 2);
        assert!(grep_res["matches"][0]["text"]
            .as_str()
            .unwrap()
            .contains("exact_token=AGY_A7_VERIFIED"));
        let hit_offset = grep_res["matches"][0]["byte_offset"].as_u64().unwrap();

        // 验证 2: file_read 按行号 + byte_offset + max_chars 无损回读中间切片
        let reader = FileReadTool::new(vec!["/nonexistent_strict_sandbox".to_string()]);
        let read_res = reader
            .execute(json!({
                "path": dirs.full_transcript.to_string_lossy(),
                "start_line": 2,
                "end_line": 2,
                "byte_offset": hit_offset.saturating_sub(20),
                "max_chars": 200
            }))
            .await
            .unwrap();
        assert!(read_res["content"]
            .as_str()
            .unwrap()
            .contains("MIDDLE_SECRET_BEACON_400: exact_token=AGY_A7_VERIFIED"));
    }

    #[test]
    fn test_a7_artifacts_and_scratch_lifecycle() {
        let tmp = tempfile::tempdir().unwrap();
        let sandbox = SessionSandbox::new(tmp.path().to_path_buf());
        let sid = "sess_artifacts_demo";
        let dirs = sandbox.ensure_dirs(sid).unwrap();

        std::fs::write(dirs.artifacts.join("report.md"), "# Deep Research\nOK").unwrap();
        std::fs::write(dirs.scratch.join("tmp.py"), "print(1)").unwrap();

        let items = sandbox.list_artifacts(sid);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].relative_path, "report.md");
        assert_eq!(
            sandbox.read_artifact(sid, "report.md").unwrap(),
            "# Deep Research\nOK"
        );
        assert!(sandbox.read_artifact(sid, "../logs/transcript.jsonl").is_err());

        // TTL 驱逐仅删 scratch，保留 artifacts
        sandbox.cleanup_scratch(sid);
        assert!(!dirs.scratch.exists());
        assert!(dirs.artifacts.join("report.md").exists());

        // 显式删除会话则清理整个沙盒目录
        sandbox.remove_session_dir(sid);
        assert!(!dirs.root.exists());
    }
}
