use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::SkillError;

pub const MAX_SOP_NAME_LEN: usize = 64;
pub const MAX_SOP_BODY_BYTES: usize = 256 * 1024;
const MAX_FALLBACK_DESC_CHARS: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SopSkill {
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,
    /// Markdown body (excluding YAML frontmatter)
    pub body: String,
    /// Full rendered SKILL.md or source path (None for built-in embedded SOPs)
    pub path: Option<PathBuf>,
    /// Whether this SOP is a built-in default (can be overridden by a disk SKILL.md of the same name)
    pub builtin: bool,
    /// A2: 复合目录型 `SKILL.md` 的根目录（用于二级渐进式披露按需读取 `references/` 与 `scripts/`）
    #[serde(default)]
    pub root_dir: Option<PathBuf>,
    /// A2: 技能目录下发现的 `references/`（及 `examples/`）配套参考文件相对路径列表
    #[serde(default)]
    pub references: Vec<String>,
    /// A2: 技能目录下发现的 `scripts/` 辅助脚本相对路径列表
    #[serde(default)]
    pub scripts: Vec<String>,
}

#[derive(Default)]
struct ParsedFrontmatter {
    name: Option<String>,
    description: Option<String>,
    tags: Vec<String>,
}

pub fn validate_sop_name(name: &str) -> Result<(), SkillError> {
    if name.is_empty() {
        return Err(SkillError::InvalidDefinition(
            "SOP name cannot be empty".to_string(),
        ));
    }
    if name.len() > MAX_SOP_NAME_LEN {
        return Err(SkillError::InvalidDefinition(format!(
            "SOP name cannot exceed {} characters",
            MAX_SOP_NAME_LEN
        )));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(SkillError::InvalidDefinition(
            "SOP name can only contain ASCII alphanumeric, underscore, and hyphen characters"
                .to_string(),
        ));
    }
    Ok(())
}

fn contains_invisible_unicode(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c,
            '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
                | '\u{2060}'
        )
    })
}

fn unquote_scalar(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = &s[1..s.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('\\') => out.push('\\'),
                    Some('"') => out.push('"'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        out
    } else if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        s[1..s.len() - 1].replace("''", "'")
    } else {
        s.to_string()
    }
}

fn parse_inline_tags(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let inner = if trimmed.len() >= 2 && trimmed.starts_with('[') && trimmed.ends_with(']') {
        &trimmed[1..trimmed.len() - 1]
    } else {
        return unquote_scalar(trimmed)
            .split(',')
            .map(unquote_scalar)
            .filter(|t| !t.is_empty())
            .collect();
    };
    inner
        .split(',')
        .map(unquote_scalar)
        .filter(|t| !t.is_empty())
        .collect()
}

fn split_frontmatter(raw: &str) -> Result<(Option<&str>, &str), SkillError> {
    let first_newline = match raw.find('\n') {
        Some(idx) => idx,
        None => return Ok((None, raw)),
    };
    let first_line = raw[..first_newline].trim_end_matches(['\r', ' ', '\t']);
    if first_line != "---" {
        return Ok((None, raw));
    }

    let rest = &raw[first_newline + 1..];
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\n', '\r', ' ', '\t']);
        if trimmed == "---" {
            let fm = &rest[..offset];
            let body = &rest[offset + line.len()..];
            return Ok((Some(fm), body));
        }
        offset += line.len();
    }

    Err(SkillError::InvalidDefinition(
        "Unclosed YAML frontmatter in SKILL.md".to_string(),
    ))
}

fn parse_frontmatter_block(fm: &str) -> ParsedFrontmatter {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ActiveKey {
        None,
        Tags,
        DescriptionBlock,
    }

    let mut parsed = ParsedFrontmatter::default();
    let mut active = ActiveKey::None;

    for raw_line in fm.lines() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let is_indented = line.starts_with(' ') || line.starts_with('\t');
        if is_indented || trimmed.starts_with("- ") {
            match active {
                ActiveKey::Tags => {
                    if let Some(item) = trimmed.strip_prefix('-') {
                        let tag = unquote_scalar(item);
                        if !tag.is_empty() {
                            parsed.tags.push(tag);
                        }
                        continue;
                    }
                }
                ActiveKey::DescriptionBlock if is_indented => {
                    let desc = parsed.description.get_or_insert_with(String::new);
                    if !desc.is_empty() {
                        desc.push(' ');
                    }
                    desc.push_str(trimmed);
                    continue;
                }
                _ => {}
            }
        }

        active = ActiveKey::None;
        let Some((key, val)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();

        match key {
            "name" => {
                parsed.name = Some(unquote_scalar(val));
            }
            "description" => {
                if val == ">" || val == "|" || val == ">-" || val == "|-" {
                    parsed.description = Some(String::new());
                    active = ActiveKey::DescriptionBlock;
                } else {
                    parsed.description = Some(unquote_scalar(val));
                }
            }
            "tags" => {
                if val.is_empty() {
                    active = ActiveKey::Tags;
                } else {
                    parsed.tags = parse_inline_tags(val);
                }
            }
            _ => {}
        }
    }

    parsed
}

fn slugify_first_heading(body: &str) -> Option<String> {
    for line in body.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('#') {
            continue;
        }
        let title = trimmed.trim_start_matches('#').trim();
        if title.is_empty() {
            continue;
        }
        let mut slug = String::with_capacity(title.len());
        let mut prev_dash = false;
        for c in title.chars() {
            if c.is_ascii_alphanumeric() {
                slug.push(c.to_ascii_lowercase());
                prev_dash = false;
            } else if c == '_' || c == '-' {
                slug.push(c);
                prev_dash = c == '-';
            } else if !prev_dash && !slug.is_empty() {
                slug.push('-');
                prev_dash = true;
            }
        }
        let slug = slug.trim_matches('-').to_string();
        if !slug.is_empty() {
            return Some(slug);
        }
    }
    None
}

fn extract_fallback_description(body: &str, fallback_name: &str) -> String {
    let mut in_code_fence = false;
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_code_fence = !in_code_fence;
            continue;
        }
        if in_code_fence || trimmed.is_empty() || trimmed.starts_with('#') || trimmed == "---" {
            continue;
        }
        return trimmed.chars().take(MAX_FALLBACK_DESC_CHARS).collect();
    }

    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            let heading = trimmed.trim_start_matches('#').trim();
            if !heading.is_empty() {
                return heading.chars().take(MAX_FALLBACK_DESC_CHARS).collect();
            }
        }
    }

    fallback_name
        .chars()
        .take(MAX_FALLBACK_DESC_CHARS)
        .collect()
}

pub fn parse_skill_md(
    raw: &str,
    fallback_name: Option<&str>,
    path: Option<PathBuf>,
) -> Result<SopSkill, SkillError> {
    if contains_invisible_unicode(raw) {
        return Err(SkillError::ValidationFailed(
            "SOP contains disallowed invisible zero-width or bidi override Unicode characters"
                .to_string(),
        ));
    }

    let (fm_opt, body_raw) = split_frontmatter(raw)?;
    let fm = fm_opt.map(parse_frontmatter_block).unwrap_or_default();

    let body = body_raw.trim().to_string();
    if body.is_empty() {
        return Err(SkillError::InvalidDefinition(
            "SOP body cannot be empty".to_string(),
        ));
    }
    if body.len() > MAX_SOP_BODY_BYTES {
        return Err(SkillError::InvalidDefinition(format!(
            "SOP body cannot exceed {} bytes",
            MAX_SOP_BODY_BYTES
        )));
    }
    if contains_invisible_unicode(&body) {
        return Err(SkillError::ValidationFailed(
            "SOP body contains disallowed invisible Unicode characters".to_string(),
        ));
    }

    let name = match fm.name {
        Some(explicit_name) => explicit_name,
        None => fallback_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| slugify_first_heading(&body))
            .unwrap_or_default(),
    };
    validate_sop_name(&name)?;

    let description = match fm.description {
        Some(desc) if !desc.trim().is_empty() => desc.trim().to_string(),
        _ => extract_fallback_description(&body, &name),
    };
    if contains_invisible_unicode(&description) {
        return Err(SkillError::ValidationFailed(
            "SOP description contains disallowed invisible Unicode characters".to_string(),
        ));
    }

    let (root_dir, references, scripts) = path
        .as_deref()
        .map(discover_skill_companion_files)
        .unwrap_or((None, Vec::new(), Vec::new()));

    Ok(SopSkill {
        name,
        description,
        tags: fm.tags,
        body,
        path,
        builtin: false,
        root_dir,
        references,
        scripts,
    })
}

/// A2: 当 SOP 来自目录型 `<skill_dir>/SKILL.md` 时，自动扫描配套 `references/`、`examples/` 与 `scripts/` 子目录。
pub fn discover_skill_companion_files(
    skill_md_path: &std::path::Path,
) -> (Option<PathBuf>, Vec<String>, Vec<String>) {
    let is_dir_skill = skill_md_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("SKILL.md"));
    if !is_dir_skill {
        return (None, Vec::new(), Vec::new());
    }
    let Some(parent) = skill_md_path.parent() else {
        return (None, Vec::new(), Vec::new());
    };
    let root = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    let mut references = collect_relative_files(&root, "references");
    references.extend(collect_relative_files(&root, "examples"));
    references.sort();
    let mut scripts = collect_relative_files(&root, "scripts");
    scripts.sort();
    (Some(root), references, scripts)
}

fn collect_relative_files(root: &std::path::Path, subdir: &str) -> Vec<String> {
    let target = root.join(subdir);
    if !target.is_dir() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut stack = vec![target];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(p);
            } else if meta.is_file() {
                if let Ok(rel) = p.strip_prefix(root) {
                    out.push(rel.to_string_lossy().to_string());
                }
            }
        }
    }
    out
}

fn format_yaml_scalar(value: &str) -> String {
    let trimmed = value.trim();
    let needs_quotes = trimmed != value
        || value.is_empty()
        || value.contains('\n')
        || value.contains('\r')
        || value.contains('"')
        || value.contains('\\')
        || value.starts_with(['\'', '"', '[', '{', '>', '|', '-', '#'])
        || value.contains(" #");

    if !needs_quotes {
        return value.to_string();
    }

    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for c in value.chars() {
        match c {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            other => escaped.push(other),
        }
    }
    escaped.push('"');
    escaped
}

fn format_yaml_tag(tag: &str) -> String {
    let trimmed = tag.trim();
    if trimmed.contains([',', '[', ']', '"', '\'', '\\', '\n', '\r']) || trimmed != tag {
        format_yaml_scalar(trimmed)
    } else {
        trimmed.to_string()
    }
}

pub fn render_skill_md(name: &str, description: &str, tags: &[String], body: &str) -> String {
    let formatted_tags = tags
        .iter()
        .map(|t| format_yaml_tag(t))
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let clean_body = body.trim();

    format!(
        "---\nname: {}\ndescription: {}\ntags: [{}]\n---\n\n{}\n",
        name.trim(),
        format_yaml_scalar(description),
        formatted_tags,
        clean_body
    )
}

pub fn builtin_sops() -> Vec<SopSkill> {
    vec![
        SopSkill {
            name: "deep-web-research".to_string(),
            description: "多源事实核查与时效新闻/模型发布调研 SOP（双语关键词拆解、search_reach 交叉检索、web_reach 原文核验、区分官方发布与传闻、附日期与来源）".to_string(),
            tags: vec![
                "research".to_string(),
                "web".to_string(),
                "fact-check".to_string(),
            ],
            body: r#"# 多源事实核查与时效调研 SOP (deep-web-research)

适用场景：查询最新模型/产品发布、时效科技新闻、版本变更、价格参数及任何可能存在传闻误导的事实类问题。

## 标准执行步骤

1. **锚定时间与双语关键词拆解**
   - 先确认当前系统日期，避免将旧闻误判为近期动态。
   - 将问题拆解为**英文一手关键词**（官方产品名、版本号、官方博客域名，如 `OpenAI GPT release official blog`）与**中文资讯关键词**，至少准备 2 组互补查询。

2. **多源交叉检索 (`search_reach`)**
   - 使用 `search_reach` 并发或分步检索中英文关键词。
   - 对比多个独立搜索结果的时间戳与消息源，绝不凭单条摘要或自媒体标题直接下结论。

3. **一手原文精读核验 (`web_reach`)**
   - 对排名前列的官方公告、GitHub Release、权威技术媒体链接调用 `web_reach` 读取正文。
   - 核实关键事实细节：确切发布日期（`YYYY-MM-DD`）、正式版本号、核心特性指标、API 定价与可用范围。

4. **区分官方正式发布与社区传闻**
   - 若官方已正式官宣：明确给出发布日期、核心提升点与一手依据。
   - 若仅有代码库泄露、内部测试或社区猜测：必须明确标注“**官方尚未正式发布**”，并将“现有正式版状态”与“近期泄露/传闻线索”分开陈述。

5. **结构化结论输出**
   - 结论先行（第一句直接回答“已发布/未发布”或核心事实）。
   - 附带明确日期与可追溯的信息来源名称或链接。"#
                .to_string(),
            path: None,
            builtin: true,
            root_dir: None,
            references: Vec::new(),
            scripts: Vec::new(),
        },
        SopSkill {
            name: "codebase-investigation".to_string(),
            description: "代码库定位与安全精准修改 SOP（dir_list/grep_search 定位符号、file_read 按行精读、file_edit 手术式修改、shell_inspect 校验 diff）".to_string(),
            tags: vec![
                "codebase".to_string(),
                "investigation".to_string(),
                "editing".to_string(),
            ],
            body: r#"# 代码库定位与安全精准修改 SOP (codebase-investigation)

适用场景：排查代码库 Bug、理清模块调用链、新增特性或对现有文件做最小化安全修改。

## 标准执行步骤

1. **目录与符号快速定位 (`dir_list` / `grep_search`)**
   - 先用 `dir_list` 了解工作区顶层与目标模块目录结构，不盲目遍历无关大目录。
   - 用 `grep_search` 搜索目标函数名、结构体、错误字符串或路由路径，定位定义处与全部调用方（blast radius）。

2. **按行号范围精读上下文 (`file_read`)**
   - 根据检索到的行号，使用 `file_read` 按行范围精读目标实现及其周边类型定义、锁边界与错误处理逻辑。
   - 修改前必须先读懂上下游契约，禁止靠猜测直接写补丁。

3. **最小化手术式修改 (`file_edit`)**
   - 使用 `file_edit` 仅替换与任务直接相关的最小代码块，严格保持项目既有命名、缩进与错误处理风格。
   - 不顺手格式化无关代码，不引入未被要求的多余抽象；若改动产生孤儿引用则一并清理。

4. **免审批只读终端校验 (`shell_inspect`)**
   - 修改完成后调用 `shell_inspect` 执行 `git status`、`git diff` 等只读检查命令，核对实际改动范围干净准确、无意外文件污染。"#
                .to_string(),
            path: None,
            builtin: true,
            root_dir: None,
            references: Vec::new(),
            scripts: Vec::new(),
        },
        SopSkill {
            name: "daily-briefing".to_string(),
            description: "城市天气与热点资讯简报 SOP（并发调用 weather_reach 与 search_reach/weibo_reach，提炼结构化结论与出行建议，适配飞书长文与语音工牌双模式）".to_string(),
            tags: vec![
                "briefing".to_string(),
                "weather".to_string(),
                "news".to_string(),
            ],
            body: r#"# 城市天气与热点资讯简报 SOP (daily-briefing)

适用场景：每日晨报/晚报、城市出行天气查询、热点资讯速览，以及面向飞书会话或智能语音工牌的播报任务。

## 标准执行步骤

1. **多路并发采集 (`weather_reach` + `search_reach` / `weibo_reach`)**
   - 涉及天气时调用 `weather_reach` 获取目标城市当日及未来数日温度区间、天气现象与降水情况。
   - 涉及热点或行业动态时，并发调用 `weibo_reach`（实时社会热搜）与 `search_reach`（重点新闻核实），减少串行等待。

2. **去噪提炼与行动建议**
   - 天气部分提取：**日期/星期、天气变化、最低~最高气温、温差与降水提示**，并转化为具体出行/穿衣/备伞建议。
   - 资讯部分过滤营销水贴与未经证实的标题党，合并同类事件，保留 3~5 条高价值要点。

3. **按终端通道自适应输出格式**
   - **飞书 / 桌面长文模式**：采用清晰分块结构（`天气与出行`、`今日重点资讯`、`行动建议`），关键数字与结论突出展示。
   - **语音工牌 / 简短播报模式**（如请求含 `[工牌:...]` 或要求简短口语回复）：输出纯文本单段精炼摘要（控制在 80~160 字），去除复杂 Markdown 表格与链接噪音，确保 TTS 朗读自然流畅。"#
                .to_string(),
            path: None,
            builtin: true,
            root_dir: None,
            references: Vec::new(),
            scripts: Vec::new(),
        },
    ]
}
