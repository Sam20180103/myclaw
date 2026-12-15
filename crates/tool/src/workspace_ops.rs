use super::{ExecutionBackend, SandboxExecutor, ShellExecTool, Tool, ToolError, ToolSchema};
use async_trait::async_trait;
use parking_lot::RwLock;
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tokio::fs;
use ToolError::{ExecutionFailed, InvalidParams, SandboxViolation};

static EXTRA_ALLOWED_DIRS: OnceLock<RwLock<HashSet<PathBuf>>> = OnceLock::new();

/// 注册运行时额外放行的目录（如会话沙盒 `<sessions_root>` 或按需加载的 `skill_root_dir`），
/// 使配置了显式 `allowed_dirs` 白名单时仍可正常读写会话 `artifacts/` / `transcript_full.jsonl` 与技能 `references/`。
pub fn register_extra_allowed_dir(dir: impl Into<PathBuf>) {
    let dir = dir.into();
    let canonical = std::fs::canonicalize(&dir).unwrap_or(dir);
    EXTRA_ALLOWED_DIRS
        .get_or_init(|| RwLock::new(HashSet::new()))
        .write()
        .insert(canonical);
}

pub fn is_extra_allowed_path(canonical: &Path) -> bool {
    let Some(lock) = EXTRA_ALLOWED_DIRS.get() else {
        return false;
    };
    lock.read().iter().any(|root| canonical.starts_with(root))
}

fn parse<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, ToolError> {
    serde_json::from_value(params).map_err(|e| InvalidParams(e.to_string()))
}

fn failed(e: std::io::Error) -> ToolError {
    ExecutionFailed(e.to_string())
}

async fn validate_path(dirs: &[String], path: &str) -> Result<PathBuf, ToolError> {
    if path.contains("..") {
        return Err(SandboxViolation("Path traversal not allowed".into()));
    }
    let canonical = fs::canonicalize(path).await.map_err(failed)?;
    if dirs.is_empty() || is_extra_allowed_path(&canonical) {
        return Ok(canonical);
    }
    for dir in dirs {
        if fs::canonicalize(dir)
            .await
            .is_ok_and(|root| canonical.starts_with(root))
        {
            return Ok(canonical);
        }
    }
    Err(SandboxViolation(format!(
        "Path '{path}' is outside allowed directories"
    )))
}

pub(super) async fn read_file(
    dirs: &[String],
    path: &str,
    params: &Value,
) -> Result<Value, ToolError> {
    let path = validate_path(dirs, path).await?;
    let line = |key: &str| {
        params
            .get(key)
            .filter(|v| !v.is_null())
            .map(|v| {
                v.as_u64()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| InvalidParams(format!("{key} must be a positive integer")))
            })
            .transpose()
    };
    let start = line("start_line")?;
    let end = line("end_line")?;
    let byte_offset = params
        .get("byte_offset")
        .filter(|v| !v.is_null())
        .map(|v| {
            v.as_u64()
                .ok_or_else(|| InvalidParams("byte_offset must be a non-negative integer".into()))
        })
        .transpose()?;
    let max_chars = line("max_chars")?.map(|n| n as usize);

    let mut content = fs::read_to_string(path).await.map_err(failed)?;
    let total = content.lines().count() as u64;
    let first = start.unwrap_or(1);
    if end.is_some_and(|last| last < first) {
        return Err(InvalidParams("end_line precedes start_line".into()));
    }
    if start.is_some() || end.is_some() {
        content = content
            .split_inclusive('\n')
            .take(end.unwrap_or(total).min(total) as usize)
            .skip((first - 1).min(total) as usize)
            .collect();
    }
    let range_line_count = content.lines().count() as u64;
    if let Some(off) = byte_offset {
        let mut idx = (off as usize).min(content.len());
        while idx < content.len() && !content.is_char_boundary(idx) {
            idx += 1;
        }
        content = content[idx..].to_string();
    }
    let char_cap = max_chars.unwrap_or(200_000);
    if let Some((limit, _)) = content.char_indices().nth(char_cap) {
        content.truncate(limit);
    }
    let last = (first - 1 + range_line_count).min(total);
    Ok(json!({"content":content,"total_lines":total,"start_line":first,"end_line":last}))
}

fn schema(tool: &dyn Tool, properties: Value, required: &[&str]) -> ToolSchema {
    ToolSchema {
        name: tool.name().into(),
        description: tool.description().into(),
        parameters: json!({"type":"object","properties":properties,"required":required}),
    }
}

pub struct FileEditTool {
    allowed_dirs: Vec<String>,
}

impl FileEditTool {
    pub fn new(allowed_dirs: Vec<String>) -> Self {
        Self { allowed_dirs }
    }
}

#[derive(Deserialize)]
struct Edit {
    target: String,
    replacement: String,
}

#[async_trait]
impl Tool for FileEditTool {
    fn name(&self) -> &str {
        "file_edit"
    }
    fn description(&self) -> &str {
        "Replace exact, unique text in an existing file. Supply target and replacement or sequential edits."
    }
    fn schema(&self) -> ToolSchema {
        schema(
            self,
            json!({
                "path":{"type":"string"}, "target":{"type":"string"}, "replacement":{"type":"string"},
                "replace_all":{"type":"boolean","default":false},
                "edits":{"type":"array","minItems":1,"items":{"type":"object","required":["target","replacement"],
                    "properties":{"target":{"type":"string"},"replacement":{"type":"string"}}}}
            }),
            &["path"],
        )
    }
    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        #[derive(Deserialize)]
        struct Request {
            path: String,
            target: Option<String>,
            replacement: Option<String>,
            edits: Option<Vec<Edit>>,
            #[serde(default)]
            replace_all: bool,
        }
        let req: Request = parse(params)?;
        let path = validate_path(&self.allowed_dirs, &req.path).await?;
        let edits = match (req.target, req.replacement, req.edits) {
            (Some(target), Some(replacement), None) => vec![Edit {
                target,
                replacement,
            }],
            (None, None, Some(edits)) if !edits.is_empty() => edits,
            _ => {
                return Err(InvalidParams(
                    "Provide target and replacement or a non-empty edits array".into(),
                ))
            }
        };
        let mut text = fs::read_to_string(&path).await.map_err(failed)?;
        let mut replacements = 0;
        for (i, edit) in edits.iter().enumerate() {
            if edit.target.is_empty() {
                return Err(ExecutionFailed(format!("Edit {}: empty target", i + 1)));
            }
            let Some(pos) = text.find(&edit.target) else {
                return Err(ExecutionFailed(format!("Edit {}: target not found", i + 1)));
            };
            if req.replace_all {
                replacements += text.matches(&edit.target).count();
                text = text.replace(&edit.target, &edit.replacement);
            } else {
                if text.rfind(&edit.target) != Some(pos) {
                    return Err(InvalidParams(format!("Edit {}: multiple matches. Include more surrounding lines or set replace_all: true",i+1)));
                }
                text.replace_range(pos..pos + edit.target.len(), &edit.replacement);
                replacements += 1;
            }
        }
        fs::write(path, text).await.map_err(failed)?;
        Ok(json!({"success":true,"path":req.path,"replacements":replacements}))
    }
}

// Depth-first, sorted siblings. Never follow descendant symlinks outside the checked root.
async fn children(dir: &Path, hidden: bool) -> Result<Vec<PathBuf>, ToolError> {
    let mut reader = fs::read_dir(dir).await.map_err(failed)?;
    let mut paths = Vec::new();
    while let Some(entry) = reader.next_entry().await.map_err(failed)? {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if matches!(&*name, ".git" | "target" | "node_modules")
            || (!hidden && name.starts_with('.'))
        {
            continue;
        }
        paths.push(entry.path());
    }
    paths.sort_unstable_by(|a, b| b.cmp(a));
    Ok(paths)
}

pub struct DirListTool {
    allowed_dirs: Vec<String>,
}
impl DirListTool {
    pub fn new(allowed_dirs: Vec<String>) -> Self {
        Self { allowed_dirs }
    }
}

#[async_trait]
impl Tool for DirListTool {
    fn name(&self) -> &str {
        "dir_list"
    }
    fn description(&self) -> &str {
        "List up to 500 files and directories by relative path."
    }
    fn schema(&self) -> ToolSchema {
        schema(
            self,
            json!({"path":{"type":"string"},"max_depth":{"type":"integer","default":2,"minimum":1,"maximum":5},
            "include_hidden":{"type":"boolean","default":false}}),
            &["path"],
        )
    }
    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        #[derive(Deserialize)]
        struct Request {
            path: String,
            max_depth: Option<i64>,
            #[serde(default)]
            include_hidden: bool,
        }
        let req: Request = parse(params)?;
        let depth = req.max_depth.unwrap_or(2).clamp(1, 5) as usize;
        let root = validate_path(&self.allowed_dirs, &req.path).await?;
        let mut pending = children(&root, req.include_hidden).await?;
        let mut entries = Vec::new();
        let mut truncated = false;
        while let Some(path) = pending.pop() {
            let meta = fs::symlink_metadata(&path).await.map_err(failed)?;
            if !meta.is_file() && !meta.is_dir() {
                continue;
            }
            if entries.len() == 500 {
                truncated = true;
                break;
            }
            let relative = path.strip_prefix(&root).expect("child of root");
            let kind = if meta.is_dir() { "directory" } else { "file" };
            entries.push(
                json!({"path":relative.to_string_lossy(),"type":kind,"size_bytes":meta.len()}),
            );
            if meta.is_dir() && relative.components().count() < depth {
                pending.extend(children(&path, req.include_hidden).await?);
            }
        }
        entries.sort_unstable_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
        Ok(json!({"path":req.path,"entries":entries,"count":entries.len(),"truncated":truncated}))
    }
}

pub struct GrepSearchTool {
    allowed_dirs: Vec<String>,
}
impl GrepSearchTool {
    pub fn new(allowed_dirs: Vec<String>) -> Self {
        Self { allowed_dirs }
    }
}

#[async_trait]
impl Tool for GrepSearchTool {
    fn name(&self) -> &str {
        "grep_search"
    }
    fn description(&self) -> &str {
        "Find matching lines in a file or directory. Filter filenames by wildcard (*.rs) or suffix (.toml)."
    }
    fn schema(&self) -> ToolSchema {
        schema(
            self,
            json!({"path":{"type":"string"},"pattern":{"type":"string"},"is_regex":{"type":"boolean","default":true},
            "case_insensitive":{"type":"boolean","default":false},"file_pattern":{"type":"string"},
            "max_results":{"type":"integer","default":50,"minimum":1,"maximum":200}}),
            &["path", "pattern"],
        )
    }
    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        #[derive(Deserialize)]
        struct Request {
            path: String,
            pattern: String,
            is_regex: Option<bool>,
            #[serde(default)]
            case_insensitive: bool,
            file_pattern: Option<String>,
            max_results: Option<i64>,
        }
        let req: Request = parse(params)?;
        let root = validate_path(&self.allowed_dirs, &req.path).await?;
        let limit = req.max_results.unwrap_or(50).clamp(1, 200) as usize;
        let pattern = if req.is_regex.unwrap_or(true) {
            req.pattern
        } else {
            regex::escape(&req.pattern)
        };
        let invalid = |e: regex::Error| InvalidParams(e.to_string());
        let re = RegexBuilder::new(&pattern)
            .case_insensitive(req.case_insensitive)
            .build()
            .map_err(invalid)?;
        let filter = req
            .file_pattern
            .map(|name| {
                let prefix = if name.starts_with('.') { "" } else { "^" };
                let glob = regex::escape(&name)
                    .replace(r"\*", ".*")
                    .replace(r"\?", ".");
                Regex::new(&format!("{prefix}{glob}$"))
            })
            .transpose()
            .map_err(invalid)?;
        let mut pending = vec![root];
        let mut matches = Vec::new();
        let mut truncated = false;
        'search: while let Some(path) = pending.pop() {
            let meta = fs::symlink_metadata(&path).await.map_err(failed)?;
            if meta.is_dir() {
                pending.extend(children(&path, true).await?);
                continue;
            }
            if !meta.is_file()
                || meta.len() > 2 * 1024 * 1024
                || filter.as_ref().is_some_and(|f| {
                    !f.is_match(&path.file_name().unwrap_or_default().to_string_lossy())
                })
            {
                continue;
            }
            let bytes = fs::read(&path).await.map_err(failed)?;
            if bytes[..bytes.len().min(8192)].contains(&0) {
                continue;
            }
            for (i, line) in String::from_utf8_lossy(&bytes).lines().enumerate() {
                if let Some(m) = re.find(line) {
                    if matches.len() == limit {
                        truncated = true;
                        break 'search;
                    }
                    let text = if line.len() > 1000 {
                        let mut s = m.start().saturating_sub(240);
                        while s > 0 && !line.is_char_boundary(s) {
                            s -= 1;
                        }
                        let mut e = (m.end() + 240).min(line.len());
                        while e < line.len() && !line.is_char_boundary(e) {
                            e += 1;
                        }
                        let prefix = if s > 0 { "..." } else { "" };
                        let suffix = if e < line.len() { "..." } else { "" };
                        format!("{prefix}{}{suffix}", &line[s..e])
                    } else {
                        line.to_string()
                    };
                    matches.push(json!({"file":path.to_string_lossy(),"line":i+1,"text":text,"byte_offset":m.start()}));
                }
            }
        }
        Ok(json!({"matches":matches,"count":matches.len(),"truncated":truncated}))
    }
}

pub struct ShellInspectTool {
    sandbox: SandboxExecutor,
}

impl Default for ShellInspectTool {
    fn default() -> Self {
        let mut sandbox = ShellExecTool::default().sandbox;
        sandbox.config.timeout_ms = 15_000;
        Self { sandbox }
    }
}

fn git_readonly(args: &[String]) -> bool {
    let Some((sub, args)) = args.split_first() else {
        return false;
    };
    let flags: &[&str] = match sub.as_str() {
        "remote" => &["-v", "--verbose"],
        "branch" => &[
            "-a",
            "-r",
            "-v",
            "-vv",
            "-av",
            "-avv",
            "--all",
            "--remotes",
            "--list",
            "-l",
            "--show-current",
        ],
        "tag" => &["-l", "--list"],
        "status" => &[
            "-s",
            "-sb",
            "-b",
            "--short",
            "--branch",
            "--porcelain",
            "--porcelain=v1",
            "--porcelain=v2",
            "--ignored",
        ],
        "log" | "diff" | "show" => &[
            "--oneline",
            "--stat",
            "--shortstat",
            "--name-only",
            "--name-status",
            "--summary",
            "--graph",
            "--all",
            "--cached",
            "--staged",
            "--decorate",
            "--no-color",
            "--no-patch",
            "-p",
            "-s",
            "-n",
            "--check",
            "--compact-summary",
        ],
        "rev-parse" => &[
            "--short",
            "--verify",
            "--abbrev-ref",
            "--show-toplevel",
            "--show-prefix",
            "--is-inside-work-tree",
            "--git-dir",
        ],
        _ => return false,
    };
    args.iter().all(|arg| {
        if flags.contains(&arg.as_str()) {
            return true;
        }
        // Even a plain positional operand can create a branch or tag.
        if matches!(sub.as_str(), "branch" | "tag" | "remote") {
            return false;
        }
        !arg.starts_with('-')
            || arg == "--"
            || (sub == "log"
                && ["--max-count=", "-n", "-"].iter().any(|p| {
                    arg.strip_prefix(p)
                        .is_some_and(|n| n.parse::<u32>().is_ok())
                }))
    })
}

fn readonly(program: &str, args: &[String]) -> bool {
    // Only known options. In particular, date/hostname can set system state,
    // rg can launch preprocessors, and file -C creates magic databases.
    let short = match program {
        "git" => return git_readonly(args),
        "hostname" => {
            return args
                .iter()
                .all(|s| matches!(s.as_str(), "-s" | "-f" | "-i" | "-I" | "-d" | "--fqdn"))
        }
        "date" => {
            return args
                .iter()
                .all(|s| s.starts_with('+') || matches!(s.as_str(), "-u" | "--utc" | "-R" | "-I"))
        }
        "pwd" => "LP",
        "whoami" | "uptime" => "",
        "id" => "ugGnrz",
        "uname" => "asnrvmopi",
        "ls" => "aAlhRtSrdiF1XnLU",
        "df" => "ahHTikPm",
        "du" => "ahskmxc",
        "free" => "hbkmgwt",
        "ps" => "aAefuxwo",
        "wc" => "clwmL",
        "head" | "tail" => "ncqv",
        "stat" => "cfLt",
        "file" => "biLk",
        "which" => "a",
        "rg" | "grep" => "inHhlevFwrocsxRAIBC",
        "cat" => "AbensTuv",
        _ => return false,
    };
    args.iter().all(|arg| {
        if !arg.starts_with('-') || arg == "--" {
            return true;
        }
        match program {
            "ps" if arg == "--forest" => true,
            "rg" if matches!(
                arg.as_str(),
                "--files" | "--hidden" | "--no-ignore" | "--glob" | "-g" | "-t" | "--type"
            ) =>
            {
                true
            }
            "rg" | "grep"
                if matches!(
                    arg.as_str(),
                    "--line-number" | "--ignore-case" | "--fixed-strings" | "--files-with-matches"
                ) =>
            {
                true
            }
            "head" | "tail" | "rg" | "grep"
                if arg[1..]
                    .trim_start_matches(['n', 'c', 'A', 'B', 'C'])
                    .parse::<u32>()
                    .is_ok() =>
            {
                true
            }
            _ => arg[1..].chars().all(|ch| short.contains(ch)),
        }
    })
}

fn inspect_args(cmd: &str) -> Result<Vec<String>, String> {
    let denied = "Only read-only inspection is allowed. Use shell_exec or file_edit for changes.";
    if cmd.contains([';', '|', '&', '>', '<', '`', '$', '\n', '\r', '\0', '\\']) {
        return Err(denied.into());
    }
    let mut args = Vec::new();
    let mut quote = None;
    let mut word = None;
    for ch in cmd.chars() {
        if quote == Some(ch) {
            quote = None;
        } else if quote.is_none() && matches!(ch, '\'' | '"') {
            quote = Some(ch);
            word.get_or_insert_with(String::new);
        } else if quote.is_none() && ch.is_whitespace() {
            if let Some(token) = word.take() {
                args.push(token);
            }
        } else {
            word.get_or_insert_with(String::new).push(ch);
        }
    }
    if let Some(token) = word {
        args.push(token);
    }
    if quote.is_some()
        || args
            .iter()
            .any(|a| matches!(a.as_str(), "-exec" | "-execdir" | "-delete" | "-ok"))
        || !args
            .split_first()
            .is_some_and(|(program, rest)| readonly(program, rest))
    {
        return Err(denied.into());
    }
    Ok(args)
}

pub fn validate_readonly_shell_command(cmd: &str) -> Result<(), String> {
    inspect_args(cmd).map(drop)
}

// Even git status can run repository-defined clean filters. Restrict Git and
// its children to read-only filesystem access and the Git executable itself.
fn local_inspect(program: &str) -> Result<tokio::process::Command, ToolError> {
    if program != "git" {
        return Ok(tokio::process::Command::new(program));
    }
    let loader = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "/lib64/ld-linux-x86-64.so.2",
        ("linux", "aarch64") => "/lib/ld-linux-aarch64.so.1",
        _ => {
            return Err(SandboxViolation(
                "Local Git inspection requires Linux Landlock. Use shell_exec.".into(),
            ))
        }
    };
    let mut command = tokio::process::Command::new("/usr/bin/setpriv");
    command.args([
        "--no-new-privs",
        "--landlock-access",
        "fs:execute,write-file,remove-dir,remove-file,make-char,make-dir,make-reg,make-sock,make-fifo,make-block,make-sym,truncate",
        "--landlock-rule","path-beneath:execute:/usr/bin/git",
        "--landlock-rule",&format!("path-beneath:execute:{loader}"),
        "--landlock-rule","path-beneath:write-file:/dev/null",
        "/usr/bin/git",
    ]);
    Ok(command)
}

#[async_trait]
impl Tool for ShellInspectTool {
    fn name(&self) -> &str {
        "shell_inspect"
    }
    fn description(&self) -> &str {
        "Run one read-only command without shell expansion, pipes or redirection (15s). Local git requires Linux Landlock and setpriv."
    }
    fn schema(&self) -> ToolSchema {
        schema(self, json!({"command":{"type":"string"}}), &["command"])
    }
    async fn execute(&self, params: Value) -> Result<Value, ToolError> {
        let command = params["command"]
            .as_str()
            .ok_or_else(|| InvalidParams("Missing command".into()))?;
        let mut argv = inspect_args(command).map_err(SandboxViolation)?;
        if argv[0] == "git" {
            let options = [
                "--no-pager",
                "--no-optional-locks",
                "--no-lazy-fetch",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "protocol.allow=never",
            ];
            if matches!(argv[1].as_str(), "diff" | "log" | "show") {
                argv.insert(2, "--no-ext-diff".into());
                argv.insert(3, "--no-textconv".into());
            }
            argv.splice(1..1, options.into_iter().map(String::from));
        }
        let mut process = match self.sandbox.backend() {
            ExecutionBackend::Local => {
                let mut process = local_inspect(&argv[0])?;
                process
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin")
                    .env("LC_ALL", "C.UTF-8")
                    .args(&argv[1..]);
                if let Some(dir) = params.get("_cwd_override").and_then(|v| v.as_str()) {
                    if Path::new(dir).is_dir() {
                        process.current_dir(dir);
                    }
                }
                process
            }
            ExecutionBackend::Docker { .. } => {
                // Quote each validated token, including whitespace and literal apostrophes.
                let quoted = argv
                    .iter()
                    .map(|s| format!("'{}'", s.replace('\'', "'\\''")))
                    .collect::<Vec<_>>()
                    .join(" ");
                return self.sandbox.execute_command(&quoted).await;
            }
        };
        self.sandbox.run(process.kill_on_drop(true)).await
    }
}
