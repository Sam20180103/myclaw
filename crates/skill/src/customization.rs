//! A2: 五级分层定制引擎 —— Rules (`always_on` / `glob` / `model_decision`) · 复合目录型 `SKILL.md` · `Plugin` 组合包。
//!
//! 发现优先级（高优先级同名覆盖低优先级，全部经 `canonicalize` 规范化路径严格去重）：
//! 1. 工作区向上递归发现（从当前工作目录向上至 Git 仓库根）：`.rustclaw/`、兼容 `.agents/` 与 `AGENTS.md`
//! 2. 工作区显式插件声明：`.rustclaw/plugins.toml`
//! 3. Profile 级全局目录：`Config::rules_dir()` / `Config::skills_dir()` / `Config::plugins_dir()`
//! 4. 已启用 Plugin 组合包：`plugins/<name>/plugin.json`（封装 `rules/` + `skills/` + `mcp_config.json` + `hooks.json`）
//! 5. 内置默认 SOP（`builtin_sops()`）

use crate::{parse_skill_md, SopSkill};
use regex::Regex;
use rustclaw_config::{Config, PluginToggleConfig};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomizationLayer {
    Builtin,
    ProfilePlugin,
    Profile,
    WorkspacePlugin,
    Workspace,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RuleTrigger {
    AlwaysOn,
    Glob { globs: Vec<String> },
    ModelDecision,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleSpec {
    pub name: String,
    pub description: String,
    pub trigger: RuleTrigger,
    pub body: String,
    pub canonical_path: PathBuf,
    pub layer: CustomizationLayer,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginManifestFile {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default = "default_plugin_version")]
    pub version: String,
    #[serde(default)]
    pub description: String,
}

fn default_plugin_version() -> String {
    "1.0.0".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadedPlugin {
    pub name: String,
    pub version: String,
    pub description: String,
    pub root_dir: PathBuf,
    pub layer: CustomizationLayer,
    pub mcp_config_path: Option<PathBuf>,
    pub hooks_config_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct WorkspacePluginsToml {
    #[serde(default)]
    plugins: HashMap<String, PluginToggleConfig>,
}

#[derive(Debug, Clone)]
pub struct CustomizationDiscoveryOptions {
    pub workspace_dir: Option<PathBuf>,
    pub profile_rules_dir: PathBuf,
    pub profile_skills_dir: PathBuf,
    pub profile_plugins_dir: PathBuf,
    pub user_plugin_toggles: HashMap<String, PluginToggleConfig>,
}

impl Default for CustomizationDiscoveryOptions {
    fn default() -> Self {
        Self {
            workspace_dir: std::env::current_dir().ok(),
            profile_rules_dir: Config::rules_dir(),
            profile_skills_dir: Config::skills_dir(),
            profile_plugins_dir: Config::plugins_dir(),
            user_plugin_toggles: HashMap::new(),
        }
    }
}

/// 分层定制快照：汇总去重后的 Rules、复合目录型 Skills 与已启用 Plugins。
#[derive(Debug, Clone, Default)]
pub struct CustomizationSnapshot {
    pub always_on_rules: Vec<RuleSpec>,
    pub glob_rules: Vec<RuleSpec>,
    pub model_decision_rules: BTreeMap<String, RuleSpec>,
    pub skills: BTreeMap<String, SopSkill>,
    pub plugins: BTreeMap<String, LoadedPlugin>,
}

impl CustomizationSnapshot {
    /// 执行完整五层发现与规范化路径去重。
    pub fn discover(opts: &CustomizationDiscoveryOptions) -> Self {
        let mut seen_rule_paths: HashSet<PathBuf> = HashSet::new();
        let mut seen_skill_paths: HashSet<PathBuf> = HashSet::new();
        let mut seen_plugin_roots: HashSet<PathBuf> = HashSet::new();

        // 1. 收集工作区祖先链: [git_root, ..., workspace_dir] (父在前，当前子目录在最后覆盖同名项)
        let workspace_ancestors = opts
            .workspace_dir
            .as_deref()
            .map(collect_workspace_ancestors)
            .unwrap_or_default();

        // 2. 合并插件开关: 用户 config.toml `[plugins.<name>]` < 工作区 `.rustclaw/plugins.toml`
        let mut plugin_toggles: HashMap<String, bool> = opts
            .user_plugin_toggles
            .iter()
            .map(|(k, v)| (k.clone(), v.enabled))
            .collect();
        for anc in &workspace_ancestors {
            let ws_toml = anc.join(".rustclaw").join("plugins.toml");
            if ws_toml.is_file() {
                if let Ok(raw) = std::fs::read_to_string(&ws_toml) {
                    if let Ok(parsed) = toml::from_str::<WorkspacePluginsToml>(&raw) {
                        for (k, v) in parsed.plugins {
                            plugin_toggles.insert(k, v.enabled);
                        }
                    }
                }
            }
        }

        // 3. 按低优先级 → 高优先级初始化技能映射: Builtin SOPs 打底
        let mut skills: BTreeMap<String, SopSkill> = BTreeMap::new();
        for sop in crate::builtin_sops() {
            skills.insert(sop.name.clone(), sop);
        }

        let mut named_always_on: BTreeMap<String, RuleSpec> = BTreeMap::new();
        let mut ordered_agents_md: Vec<RuleSpec> = Vec::new();
        let mut glob_rules_map: BTreeMap<String, RuleSpec> = BTreeMap::new();
        let mut model_decision_rules: BTreeMap<String, RuleSpec> = BTreeMap::new();
        let mut plugins: BTreeMap<String, LoadedPlugin> = BTreeMap::new();

        // 辅助闭包：注册单个规则（同名高优先级覆盖低优先级；未显式命名的 AGENTS.md 按层级叠加但路径严格去重）
        let mut ingest_rule = |rule: RuleSpec, is_unnamed_agents_md: bool| {
            match rule.trigger {
                RuleTrigger::AlwaysOn => {
                    if is_unnamed_agents_md {
                        ordered_agents_md.push(rule);
                    } else {
                        named_always_on.insert(rule.name.clone(), rule);
                    }
                }
                RuleTrigger::Glob { .. } => {
                    glob_rules_map.insert(rule.name.clone(), rule);
                }
                RuleTrigger::ModelDecision => {
                    model_decision_rules.insert(rule.name.clone(), rule);
                }
            }
        };

        // --- Layer 4 (from bottom): Profile Plugins (`Config::plugins_dir()/*/plugin.json`) ---
        for plugin in discover_plugins_in_dir(
            &opts.profile_plugins_dir,
            CustomizationLayer::ProfilePlugin,
            &plugin_toggles,
            &mut seen_plugin_roots,
        ) {
            scan_rules_from_plugin(&plugin, &mut seen_rule_paths, &mut ingest_rule);
            scan_skills_from_dir(
                &plugin.root_dir.join("skills"),
                &mut seen_skill_paths,
                &mut skills,
            );
            plugins.insert(plugin.name.clone(), plugin);
        }

        // --- Layer 3: Profile Global Rules & Skills ---
        scan_rules_in_dir(
            &opts.profile_rules_dir,
            CustomizationLayer::Profile,
            &mut seen_rule_paths,
            &mut ingest_rule,
        );
        scan_skills_from_dir(&opts.profile_skills_dir, &mut seen_skill_paths, &mut skills);
        scan_skills_from_dir(
            &opts.profile_skills_dir.join("sop"),
            &mut seen_skill_paths,
            &mut skills,
        );

        // --- Layer 2: Workspace Plugins (`.agents/plugins/*` & `.rustclaw/plugins/*`, root -> child) ---
        for anc in &workspace_ancestors {
            for marker in [".agents", ".rustclaw"] {
                let pdir = anc.join(marker).join("plugins");
                for plugin in discover_plugins_in_dir(
                    &pdir,
                    CustomizationLayer::WorkspacePlugin,
                    &plugin_toggles,
                    &mut seen_plugin_roots,
                ) {
                    scan_rules_from_plugin(&plugin, &mut seen_rule_paths, &mut ingest_rule);
                    scan_skills_from_dir(
                        &plugin.root_dir.join("skills"),
                        &mut seen_skill_paths,
                        &mut skills,
                    );
                    plugins.insert(plugin.name.clone(), plugin);
                }
            }
        }

        // --- Layer 1 (Highest): Workspace Rules (`AGENTS.md`, `.agents/rules`, `.rustclaw/rules`) & Workspace Skills ---
        for anc in &workspace_ancestors {
            for agents_candidate in [
                anc.join("AGENTS.md"),
                anc.join(".agents").join("AGENTS.md"),
                anc.join(".rustclaw").join("AGENTS.md"),
            ] {
                if agents_candidate.is_file() {
                    if let Some((rule, unnamed)) = parse_rule_file(
                        &agents_candidate,
                        CustomizationLayer::Workspace,
                        &mut seen_rule_paths,
                    ) {
                        ingest_rule(rule, unnamed);
                    }
                }
            }
            for marker in [".agents", ".rustclaw"] {
                let rdir = anc.join(marker).join("rules");
                scan_rules_in_dir(
                    &rdir,
                    CustomizationLayer::Workspace,
                    &mut seen_rule_paths,
                    &mut ingest_rule,
                );
                let sdir = anc.join(marker).join("skills");
                scan_skills_from_dir(&sdir, &mut seen_skill_paths, &mut skills);
            }
        }

        let mut always_on_rules: Vec<RuleSpec> = named_always_on.into_values().collect();
        always_on_rules.extend(ordered_agents_md);

        let glob_rules: Vec<RuleSpec> = glob_rules_map.into_values().collect();

        Self {
            always_on_rules,
            glob_rules,
            model_decision_rules,
            skills,
            plugins,
        }
    }

    /// 获取所有已启用插件内置的 `mcp_config.json` 路径列表（供 `McpHost` 合并加载）。
    pub fn plugin_mcp_configs(&self) -> Vec<PathBuf> {
        self.plugins
            .values()
            .filter_map(|p| p.mcp_config_path.clone())
            .collect()
    }

    /// 获取所有已启用插件内置的 `hooks.json` 路径列表（供 `HookRegistry` 合并加载）。
    pub fn plugin_hook_configs(&self) -> Vec<PathBuf> {
        self.plugins
            .values()
            .filter_map(|p| p.hooks_config_path.clone())
            .collect()
    }

    /// 渲染 `always_on` 规则块（拼入稳定系统提示词前缀，保持 Prompt Cache 命中）。
    pub fn format_always_on_rules_prompt(&self) -> Option<String> {
        if self.always_on_rules.is_empty() {
            return None;
        }
        let mut out = String::from("## 项目与环境定制规则 (Rules - Always On)\n");
        for rule in &self.always_on_rules {
            out.push_str(&format!(
                "<rule name=\"{}\">\n{}\n</rule>\n",
                rule.name,
                rule.body.trim()
            ));
        }
        if out.ends_with('\n') {
            out.pop();
        }
        Some(out)
    }

    /// 根据本轮会话消息与工具参数中出现的路径上下文，动态匹配并渲染 `trigger: glob` 规则块。
    pub fn format_matching_glob_rules_prompt(&self, context_texts: &[&str]) -> Option<String> {
        if self.glob_rules.is_empty() || context_texts.is_empty() {
            return None;
        }
        let candidates = extract_path_candidates(context_texts);
        if candidates.is_empty() {
            return None;
        }
        let mut matched_rules = Vec::new();
        for rule in &self.glob_rules {
            if let RuleTrigger::Glob { ref globs } = rule.trigger {
                let hit = globs
                    .iter()
                    .any(|g| candidates.iter().any(|cand| glob_matches(g, cand)));
                if hit {
                    matched_rules.push(rule);
                }
            }
        }
        if matched_rules.is_empty() {
            return None;
        }
        let mut out = String::from("## 路径上下文触发规则 (Rules - Glob Matched)\n");
        for rule in matched_rules {
            out.push_str(&format!(
                "<rule name=\"{}\">\n{}\n</rule>\n",
                rule.name,
                rule.body.trim()
            ));
        }
        if out.ends_with('\n') {
            out.pop();
        }
        Some(out)
    }

    /// 返回 `model_decision` 规则的 1 行目录摘要（供系统提示词目录展示，可由 `skill_load` 按需加载）。
    pub fn model_decision_catalog(&self) -> Vec<(String, String)> {
        self.model_decision_rules
            .values()
            .map(|r| (r.name.clone(), r.description.clone()))
            .collect()
    }
}

/// 从 `workspace_dir` 向上遍历至 Git 仓库根（含 `.git` 的目录）。
/// 若不在 Git 仓库内，则收集 `workspace_dir` 及包含 `.rustclaw` 或 `.agents` 的祖先目录（最多向上 12 层）。
pub fn collect_workspace_ancestors(workspace_dir: &Path) -> Vec<PathBuf> {
    let start = std::fs::canonicalize(workspace_dir).unwrap_or_else(|_| workspace_dir.to_path_buf());
    let mut chain = Vec::new();
    let mut cur: Option<&Path> = Some(start.as_path());
    let mut found_git_root = false;
    let mut depth = 0usize;

    while let Some(dir) = cur {
        chain.push(dir.to_path_buf());
        if dir.join(".git").exists() {
            found_git_root = true;
            break;
        }
        depth += 1;
        if depth >= 16 {
            break;
        }
        cur = dir.parent();
    }

    if !found_git_root {
        // 非 Git 仓库：保留起始目录自身，以及显式放置了 `.rustclaw` 或 `.agents` 的祖先目录
        let first = chain.first().cloned();
        chain.retain(|d| {
            Some(d) == first.as_ref()
                || d.join(".rustclaw").is_dir()
                || d.join(".agents").is_dir()
        });
    }

    // 反转为 [git_root, ..., child_workspace_dir]
    chain.reverse();
    chain
}

fn discover_plugins_in_dir(
    plugins_dir: &Path,
    layer: CustomizationLayer,
    toggles: &HashMap<String, bool>,
    seen_roots: &mut HashSet<PathBuf>,
) -> Vec<LoadedPlugin> {
    if !plugins_dir.is_dir() {
        return Vec::new();
    }
    let Ok(rd) = std::fs::read_dir(plugins_dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();

    let mut out = Vec::new();
    for dir in dirs {
        let manifest_path = dir.join("plugin.json");
        if !manifest_path.is_file() {
            continue;
        }
        let canonical_root = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        if !seen_roots.insert(canonical_root.clone()) {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_str::<PluginManifestFile>(&raw) else {
            continue;
        };
        let fallback_name = canonical_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("plugin")
            .to_string();
        let name = manifest
            .name
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(fallback_name);

        // 检查用户/工作区启停开关（默认启用 true）
        if !toggles.get(&name).copied().unwrap_or(true) {
            continue;
        }

        let mcp_cfg = canonical_root.join("mcp_config.json");
        let hooks_cfg = canonical_root.join("hooks.json");

        out.push(LoadedPlugin {
            name,
            version: manifest.version,
            description: manifest.description,
            mcp_config_path: mcp_cfg.is_file().then_some(mcp_cfg),
            hooks_config_path: hooks_cfg.is_file().then_some(hooks_cfg),
            root_dir: canonical_root,
            layer,
        });
    }
    out
}

fn scan_rules_from_plugin(
    plugin: &LoadedPlugin,
    seen_paths: &mut HashSet<PathBuf>,
    ingest: &mut dyn FnMut(RuleSpec, bool),
) {
    let root_agents = plugin.root_dir.join("AGENTS.md");
    if root_agents.is_file() {
        if let Some((mut rule, _)) = parse_rule_file(&root_agents, plugin.layer, seen_paths) {
            rule.name = format!("plugin:{}:{}", plugin.name, rule.name);
            ingest(rule, false);
        }
    }
    scan_rules_in_dir(&plugin.root_dir.join("rules"), plugin.layer, seen_paths, ingest);
}

fn scan_rules_in_dir(
    dir: &Path,
    layer: CustomizationLayer,
    seen_paths: &mut HashSet<PathBuf>,
    ingest: &mut dyn FnMut(RuleSpec, bool),
) {
    if !dir.is_dir() {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("md"))
        })
        .collect();
    files.sort();

    for path in files {
        if let Some((rule, unnamed)) = parse_rule_file(&path, layer, seen_paths) {
            ingest(rule, unnamed);
        }
    }
}

/// 解析单个规则 `.md` 文件（自动按 `canonicalize` 路径去重）。
/// 返回 `Some((RuleSpec, is_unnamed_agents_md))`。
fn parse_rule_file(
    path: &Path,
    layer: CustomizationLayer,
    seen_paths: &mut HashSet<PathBuf>,
) -> Option<(RuleSpec, bool)> {
    let canonical = std::fs::canonicalize(path).ok()?;
    if !seen_paths.insert(canonical.clone()) {
        return None;
    }
    let raw = std::fs::read_to_string(&canonical).ok()?;
    let (fm_opt, body_raw) = split_rule_frontmatter(&raw);
    let body = body_raw.trim().to_string();
    if body.is_empty() {
        return None;
    }

    let file_stem = canonical
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("rule");
    let is_agents_file = canonical
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("AGENTS.md"));

    let fm = fm_opt.map(parse_rule_frontmatter_map).unwrap_or_default();
    let explicit_name = fm.name.filter(|s| !s.trim().is_empty());
    let is_unnamed_agents_md = is_agents_file && explicit_name.is_none();

    let name = explicit_name.unwrap_or_else(|| {
        if is_agents_file {
            let parent_label = canonical
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("workspace");
            format!("agents-md:{}", parent_label)
        } else {
            sanitize_rule_slug(file_stem)
        }
    });

    let description = fm.description.unwrap_or_else(|| {
        body.lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))
            .unwrap_or(&name)
            .chars()
            .take(160)
            .collect()
    });

    let trigger = match fm.trigger.as_deref().unwrap_or("always_on") {
        "glob" => {
            if fm.globs.is_empty() {
                RuleTrigger::AlwaysOn
            } else {
                RuleTrigger::Glob { globs: fm.globs }
            }
        }
        "model_decision" => RuleTrigger::ModelDecision,
        _ => RuleTrigger::AlwaysOn,
    };

    Some((
        RuleSpec {
            name,
            description,
            trigger,
            body,
            canonical_path: canonical,
            layer,
        },
        is_unnamed_agents_md,
    ))
}

fn scan_skills_from_dir(
    dir: &Path,
    seen_paths: &mut HashSet<PathBuf>,
    skills: &mut BTreeMap<String, SopSkill>,
) {
    if !dir.is_dir() {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();

    for path in entries {
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if matches!(fname, "pending" | "active" | "sop") {
            continue;
        }
        if path.is_dir() {
            let skill_md = path.join("SKILL.md");
            if skill_md.is_file() {
                let Ok(canonical) = std::fs::canonicalize(&skill_md) else {
                    continue;
                };
                if !seen_paths.insert(canonical.clone()) {
                    continue;
                }
                if let Ok(raw) = std::fs::read_to_string(&canonical) {
                    if let Ok(sop) = parse_skill_md(&raw, Some(fname), Some(canonical)) {
                        skills.insert(sop.name.clone(), sop);
                    }
                }
            }
        } else if path.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("md"))
        {
            let Ok(canonical) = std::fs::canonicalize(&path) else {
                continue;
            };
            if !seen_paths.insert(canonical.clone()) {
                continue;
            }
            let stem = path.file_stem().and_then(|s| s.to_str());
            if let Ok(raw) = std::fs::read_to_string(&canonical) {
                if let Ok(sop) = parse_skill_md(&raw, stem, Some(canonical)) {
                    skills.insert(sop.name.clone(), sop);
                }
            }
        }
    }
}

#[derive(Default)]
struct RuleFrontmatter {
    name: Option<String>,
    description: Option<String>,
    trigger: Option<String>,
    globs: Vec<String>,
}

fn split_rule_frontmatter(raw: &str) -> (Option<&str>, &str) {
    let Some(first_nl) = raw.find('\n') else {
        return (None, raw);
    };
    if raw[..first_nl].trim_end_matches(['\r', ' ', '\t']) != "---" {
        return (None, raw);
    }
    let rest = &raw[first_nl + 1..];
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        if line.trim_end_matches(['\n', '\r', ' ', '\t']) == "---" {
            return (Some(&rest[..offset]), &rest[offset + line.len()..]);
        }
        offset += line.len();
    }
    (None, raw)
}

fn parse_rule_frontmatter_map(fm: &str) -> RuleFrontmatter {
    let mut out = RuleFrontmatter::default();
    let mut in_globs_list = false;
    for raw_line in fm.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if in_globs_list && trimmed.starts_with('-') {
            let item = unquote(trimmed.trim_start_matches('-').trim());
            if !item.is_empty() {
                out.globs.push(item);
            }
            continue;
        }
        in_globs_list = false;
        let Some((k, v)) = trimmed.split_once(':') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim();
        match k {
            "name" => out.name = Some(unquote(v)),
            "description" => out.description = Some(unquote(v)),
            "trigger" => out.trigger = Some(unquote(v).to_ascii_lowercase()),
            "glob" => {
                let g = unquote(v);
                if !g.is_empty() {
                    out.globs.push(g);
                }
            }
            "globs" => {
                if v.is_empty() {
                    in_globs_list = true;
                } else {
                    let inner = v.trim_start_matches('[').trim_end_matches(']');
                    for part in inner.split(',') {
                        let g = unquote(part.trim());
                        if !g.is_empty() {
                            out.globs.push(g);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"'))
            || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

fn sanitize_rule_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
            out.push(c.to_ascii_lowercase());
        } else {
            out.push('-');
        }
    }
    let clean = out.trim_matches('-').to_string();
    if clean.is_empty() {
        "rule".to_string()
    } else {
        clean
    }
}

fn extract_path_candidates(texts: &[&str]) -> Vec<String> {
    let mut set = HashSet::new();
    for text in texts {
        for token in text.split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '<' | '>'
                )
        }) {
            let trimmed = token.trim_matches(|c: char| c == ':' || c == '.');
            if trimmed.len() >= 2 && (trimmed.contains('/') || trimmed.contains('.')) {
                set.insert(trimmed.trim_start_matches("./").to_string());
            }
        }
    }
    set.into_iter().collect()
}

/// 支持 `**`、`*`、`?` 的轻量路径 Glob 匹配器。
pub fn glob_matches(pattern: &str, candidate: &str) -> bool {
    let pat = pattern.trim().trim_start_matches("./");
    let cand = candidate.trim().trim_start_matches("./");
    if pat.is_empty() || cand.is_empty() {
        return false;
    }
    let mut regex_str = String::from("(?:^|/)");
    let chars: Vec<char> = pat.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '*' {
            if i + 2 < chars.len() && chars[i + 2] == '/' {
                regex_str.push_str("(?:.+/)?");
                i += 3;
            } else {
                regex_str.push_str(".*");
                i += 2;
            }
        } else if chars[i] == '*' {
            regex_str.push_str("[^/]*");
            i += 1;
        } else if chars[i] == '?' {
            regex_str.push_str("[^/]");
            i += 1;
        } else {
            regex_str.push_str(&regex::escape(&chars[i].to_string()));
            i += 1;
        }
    }
    regex_str.push('$');
    Regex::new(&regex_str).is_ok_and(|re| re.is_match(cand))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_a2_five_layer_discovery_dedup_rules_composite_skill_and_plugin() {
        let tmp = tempfile::tempdir().unwrap();
        let profile_root = tmp.path().join("profile");
        let profile_rules = profile_root.join("rules");
        let profile_skills = profile_root.join("skills");
        let profile_plugins = profile_root.join("plugins");
        std::fs::create_dir_all(&profile_rules).unwrap();
        std::fs::create_dir_all(&profile_skills).unwrap();
        std::fs::create_dir_all(&profile_plugins).unwrap();

        // Profile 级规则 + 同名将被工作区覆盖的 SOP
        std::fs::write(
            profile_rules.join("rust-style.md"),
            "---\nname: rust-style\ntrigger: glob\nglobs: [\"crates/**/*.rs\"]\n---\nAvoid unwrap() in library crates.",
        )
        .unwrap();
        std::fs::write(
            profile_skills.join("deploy-sop.md"),
            "---\nname: deploy-sop\ndescription: Profile deploy SOP\n---\nProfile version.",
        )
        .unwrap();

        // Profile Plugin (带 rules + skills + mcp_config.json + hooks.json)
        let p1 = profile_plugins.join("sec-audit");
        std::fs::create_dir_all(p1.join("rules")).unwrap();
        std::fs::create_dir_all(p1.join("skills").join("audit-check").join("references")).unwrap();
        std::fs::create_dir_all(p1.join("skills").join("audit-check").join("scripts")).unwrap();
        std::fs::write(
            p1.join("plugin.json"),
            r#"{"name":"sec-audit","version":"1.2.0","description":"Security bundle"}"#,
        )
        .unwrap();
        std::fs::write(
            p1.join("rules").join("no-secrets.md"),
            "---\nname: no-secrets\ntrigger: always_on\n---\nNever commit plaintext API keys.",
        )
        .unwrap();
        std::fs::write(
            p1.join("skills").join("audit-check").join("SKILL.md"),
            "---\nname: audit-check\ndescription: Security audit playbook\n---\nRead references/owasp.md for details.",
        )
        .unwrap();
        std::fs::write(
            p1.join("skills")
                .join("audit-check")
                .join("references")
                .join("owasp.md"),
            "# OWASP Checklist",
        )
        .unwrap();
        std::fs::write(
            p1.join("skills")
                .join("audit-check")
                .join("scripts")
                .join("scan.sh"),
            "#!/bin/sh\necho ok",
        )
        .unwrap();
        std::fs::write(p1.join("mcp_config.json"), r#"{"mcpServers":{}}"#).unwrap();
        std::fs::write(p1.join("hooks.json"), r#"{"hooks":{}}"#).unwrap();

        // 构造模拟 Git 仓库根目录 + 子目录 CWD (验证向上递归发现 + 软链去重)
        let repo_root = tmp.path().join("repo");
        let sub_cwd = repo_root.join("crates").join("gateway");
        std::fs::create_dir_all(repo_root.join(".git")).unwrap();
        std::fs::create_dir_all(repo_root.join(".rustclaw").join("skills")).unwrap();
        std::fs::create_dir_all(repo_root.join(".agents").join("rules")).unwrap();
        std::fs::create_dir_all(&sub_cwd).unwrap();

        std::fs::write(repo_root.join("AGENTS.md"), "# Repo Root Rule\nUse axum 0.7 :id syntax.").unwrap();
        // 在 .rustclaw/AGENTS.md 创建指向根 AGENTS.md 的符号链接，验证 canonicalize 去重绝不重复注入!
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            repo_root.join("AGENTS.md"),
            repo_root.join(".rustclaw").join("AGENTS.md"),
        )
        .unwrap();

        // .agents/rules 下的 model_decision 规则
        std::fs::write(
            repo_root.join(".agents").join("rules").join("db-policy.md"),
            "---\nname: db-policy\ntrigger: model_decision\ndescription: When touching SQLite schema or FTS5\n---\nAlways run migration in WAL mode.",
        )
        .unwrap();

        // 工作区同名覆盖 Profile 的 `deploy-sop`
        std::fs::write(
            repo_root
                .join(".rustclaw")
                .join("skills")
                .join("deploy-sop.md"),
            "---\nname: deploy-sop\ndescription: Workspace overridden deploy SOP\n---\nWorkspace version wins!",
        )
        .unwrap();

        let snap = CustomizationSnapshot::discover(&CustomizationDiscoveryOptions {
            workspace_dir: Some(sub_cwd),
            profile_rules_dir: profile_rules,
            profile_skills_dir: profile_skills,
            profile_plugins_dir: profile_plugins,
            user_plugin_toggles: HashMap::new(),
        });

        // 1. Always-on 规则包含插件规则 + 根 AGENTS.md（且软链已被 canonicalize 去重，仅出现 1 次!）
        let always_prompt = snap.format_always_on_rules_prompt().unwrap();
        assert!(always_prompt.contains("Never commit plaintext API keys."));
        assert_eq!(
            always_prompt.matches("Use axum 0.7 :id syntax.").count(),
            1,
            "symlinked AGENTS.md must be deduplicated via canonicalize"
        );

        // 2. Glob 规则仅在上下文触及 crates/**/*.rs 时触发
        assert!(snap
            .format_matching_glob_rules_prompt(&["编辑 docs/README.md"])
            .is_none());
        let glob_hit = snap
            .format_matching_glob_rules_prompt(&["正在检查 crates/agent/src/lib.rs 的错误处理"])
            .unwrap();
        assert!(glob_hit.contains("Avoid unwrap() in library crates."));

        // 3. Model-decision 规则进入按需目录
        assert_eq!(
            snap.model_decision_rules
                .get("db-policy")
                .unwrap()
                .description,
            "When touching SQLite schema or FTS5"
        );

        // 4. 工作区 SOP 覆盖 Profile 同名 SOP
        let deploy = snap.skills.get("deploy-sop").unwrap();
        assert_eq!(deploy.description, "Workspace overridden deploy SOP");
        assert_eq!(deploy.body, "Workspace version wins!");

        // 5. 复合目录型 SKILL.md 携带 root_dir + references/ + scripts/ + 插件钩子/MCP 路径
        let audit = snap.skills.get("audit-check").unwrap();
        assert!(audit.root_dir.is_some());
        assert_eq!(audit.references, vec!["references/owasp.md".to_string()]);
        assert_eq!(audit.scripts, vec!["scripts/scan.sh".to_string()]);
        assert_eq!(snap.plugin_mcp_configs().len(), 1);
        assert_eq!(snap.plugin_hook_configs().len(), 1);
    }
}
