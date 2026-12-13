#[cfg(test)]
#[allow(clippy::module_inception)]
mod tests {
    use crate::*;
    use std::sync::Arc;

    #[test]
    fn test_tool_registry_new() {
        let registry = ToolRegistry::new();
        assert_eq!(registry.len(), 0);
    }

    #[test]
    fn test_tool_registry_register() {
        let registry = ToolRegistry::new();
        registry.register(Arc::new(FileReadTool::new(vec![])));
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn test_tool_registry_get() {
        let registry = ToolRegistry::new();
        registry.register(Arc::new(FileReadTool::new(vec![])));

        let tool = registry.get("file_read");
        assert!(tool.is_some());

        let not_found = registry.get("nonexistent");
        assert!(not_found.is_none());
    }

    #[test]
    fn test_tool_registry_list() {
        let registry = ToolRegistry::new();
        registry.register(Arc::new(FileReadTool::new(vec![])));
        registry.register(Arc::new(FileWriteTool::new(vec![])));

        let schemas = registry.list();
        assert_eq!(schemas.len(), 2);
    }

    #[test]
    fn test_tool_registry_unregister() {
        let registry = ToolRegistry::new();
        registry.register(Arc::new(FileReadTool::new(vec![])));
        assert_eq!(registry.len(), 1);

        registry.unregister("file_read");
        assert_eq!(registry.len(), 0);
    }

    #[test]
    fn test_file_read_tool_schema() {
        let tool = FileReadTool::new(vec![]);
        assert_eq!(tool.name(), "file_read");
        assert!(tool.description().contains("Read content"));

        let schema = tool.schema();
        assert_eq!(schema.name, "file_read");
        assert!(schema.parameters.is_object());
    }

    #[test]
    fn test_file_write_tool_schema() {
        let tool = FileWriteTool::new(vec![]);
        assert_eq!(tool.name(), "file_write");
        assert!(tool.description().contains("Write content"));
    }

    #[test]
    fn test_shell_exec_tool_schema() {
        let tool = ShellExecTool::default();
        assert_eq!(tool.name(), "shell_exec");
        assert_eq!(
            tool.description(),
            "Execute a shell command with sandbox protection"
        );
    }

    #[test]
    fn test_tool_call_structure() {
        let call = ToolCall {
            id: "call-123".to_string(),
            name: "file_read".to_string(),
            arguments: serde_json::json!({"path": "/tmp/test.txt"}),
        };

        assert_eq!(call.id, "call-123");
        assert_eq!(call.name, "file_read");
    }

    #[test]
    fn test_tool_result_success() {
        let result = ToolResult {
            id: "call-123".to_string(),
            result: Some(serde_json::json!({"content": "test"})),
            error: None,
        };

        assert!(result.result.is_some());
        assert!(result.error.is_none());
    }

    #[test]
    fn test_tool_result_error() {
        let result = ToolResult {
            id: "call-123".to_string(),
            result: None,
            error: Some("File not found".to_string()),
        };

        assert!(result.result.is_none());
        assert!(result.error.is_some());
    }

    #[test]
    fn test_tool_policy_default() {
        let policy = ToolPolicy::default();
        assert!(policy.allowed_tools.is_empty());
        assert!(policy.denied_tools.is_empty());
        assert!(policy.is_allowed("file_read"));
        assert!(policy.is_allowed("shell_exec"));
        assert!(policy.requires_approval("shell_exec"));
    }

    #[test]
    fn test_tool_policy_denied_tools() {
        let policy = ToolPolicy::default().with_denied_tools(vec!["rm_rf".to_string()]);
        assert!(!policy.is_allowed("rm_rf"));
        assert!(policy.is_allowed("file_read"));
    }

    #[test]
    fn test_tool_policy_requires_approval() {
        let policy = ToolPolicy::default();
        assert!(policy.requires_approval("shell_exec"));
        assert!(!policy.requires_approval("file_read"));
    }

    #[test]
    fn test_tool_policy_denied() {
        let policy = ToolPolicy {
            allowed_tools: vec!["file_read".to_string()],
            denied_tools: vec!["shell_exec".to_string()],
            require_approval: vec![],
            principals: Default::default(),
        };

        assert!(policy.is_allowed("file_read"));
        assert!(!policy.is_allowed("shell_exec"));
    }

    #[test]
    fn test_resume_read_tool_schema() {
        let tool = ResumeReadTool::new(vec![]);
        assert_eq!(tool.name(), "resume_read");
        let schema = tool.schema();
        assert_eq!(schema.name, "resume_read");
        assert!(schema.parameters.get("properties").unwrap().get("path").is_some());
    }

    #[test]
    fn test_boss_zhipin_reach_tool_extended_schema() {
        let config = ReachConfig::default();
        let tool = BossZhipinReachTool::new(config);
        assert_eq!(tool.name(), "boss_zhipin_reach");
        let schema = tool.schema();
        let actions = schema.parameters
            .get("properties").unwrap()
            .get("action").unwrap()
            .get("enum").unwrap()
            .as_array().unwrap();
        
        let actions_str: Vec<&str> = actions.iter().map(|v| v.as_str().unwrap()).collect();
        assert!(actions_str.contains(&"apply"));
        assert!(actions_str.contains(&"check_auth"));
    }

    // --- G5: 执行后端抽象 ---

    #[test]
    fn test_g5_backend_from_spec() {
        assert!(matches!(ExecutionBackend::from_spec("local"), ExecutionBackend::Local));
        match ExecutionBackend::from_spec("docker:alpine:3.20") {
            ExecutionBackend::Docker { image, network } => {
                assert_eq!(image, "alpine:3.20");
                assert!(!network);
            }
            _ => panic!("expected docker backend"),
        }
        match ExecutionBackend::from_spec("docker+net:python:3.12") {
            ExecutionBackend::Docker { image, network } => {
                assert_eq!(image, "python:3.12");
                assert!(network);
            }
            _ => panic!("expected docker backend with net"),
        }
        // 缺 image → 退回 Local
        assert!(matches!(ExecutionBackend::from_spec("docker:"), ExecutionBackend::Local));
    }

    #[test]
    fn test_g5_local_invocation() {
        let (prog, args) = ExecutionBackend::Local.build_invocation("echo hi", 512);
        assert_eq!(prog, "sh");
        assert_eq!(args, vec!["-c".to_string(), "echo hi".to_string()]);
    }

    #[test]
    fn test_g5_docker_invocation_builds_isolated_run() {
        let backend = ExecutionBackend::Docker { image: "alpine".to_string(), network: false };
        let (prog, args) = backend.build_invocation("echo hi", 256);
        assert_eq!(prog, "docker");
        let joined = args.join(" ");
        assert!(joined.contains("run --rm"));
        assert!(joined.contains("--network none"), "no-net by default: {}", joined);
        assert!(joined.contains("--memory 256m"));
        assert!(joined.contains("no-new-privileges"));
        assert_eq!(args.last().unwrap(), "echo hi");
        assert!(joined.contains("alpine sh -c"));
    }

    #[test]
    fn test_g5_docker_with_network_omits_none() {
        let backend = ExecutionBackend::Docker { image: "alpine".to_string(), network: true };
        let (_p, args) = backend.build_invocation("ls", 0);
        let joined = args.join(" ");
        assert!(!joined.contains("--network none"));
        assert!(!joined.contains("--memory"), "mem 0 omits limit: {}", joined);
    }

    #[test]
    fn test_g5_sandbox_default_backend_is_local() {
        let sandbox = SandboxExecutor::new(SandboxConfig::default());
        assert!(matches!(sandbox.backend(), ExecutionBackend::Local));
    }
    #[test]
    fn test_policy_principal_override() {
        // P2-17: 工具权限必须能按调用者收紧,而不是全局一份
        let base = ToolPolicy::permissive()
            .with_denied_tools(vec!["dangerous".to_string()])
            .with_principal(
                "ou_guest",
                PrincipalPolicy {
                    allowed_tools: Some(vec!["file_read".to_string()]),
                    denied_tools: None,
                    require_approval: Some(vec!["file_read".to_string()]),
                },
            );

        // 未配置覆盖的调用者沿用全局策略
        let admin = base.for_principal(Some("ou_admin"));
        assert!(admin.is_allowed("shell_exec"));
        assert!(!admin.is_allowed("dangerous"));
        assert!(!admin.requires_approval("file_read"));

        // 受限调用者: 白名单外一律拒绝, 白名单内也要审批
        let guest = base.for_principal(Some("ou_guest"));
        assert!(guest.is_allowed("file_read"));
        assert!(!guest.is_allowed("shell_exec"));
        assert!(guest.requires_approval("file_read"));
        // 覆盖未指定 denied_tools -> 继承全局
        assert!(!guest.is_allowed("dangerous"));

        // 无 principal 时等价于全局策略
        assert!(base.for_principal(None).is_allowed("shell_exec"));
    }


    #[test]
    fn test_skill_tools_always_require_approval() {
        // X-3: 技能是 LLM 生成的不可信代码,即便策略全放行也必须人工批准
        let permissive = ToolPolicy::permissive();
        assert!(!permissive.requires_approval("shell_exec"));
        assert!(permissive.requires_approval("dyn_skill_anything"));
        assert!(permissive.requires_approval(&format!("{}x", SKILL_TOOL_PREFIX)));
        // 内置的技能管理工具不得被前缀规则误伤 (它叫 skill_manage)
        assert!(!permissive.requires_approval("skill_manage"));

        // per-principal 覆盖也不能把技能的审批要求摘掉
        let per_principal = ToolPolicy::permissive().with_principal(
            "trusted",
            PrincipalPolicy {
                allowed_tools: None,
                denied_tools: None,
                require_approval: Some(vec![]),
            },
        );
        assert!(per_principal
            .for_principal(Some("trusted"))
            .requires_approval("dyn_skill_anything"));

        // 但仍可整体禁用某个技能工具
        let denied = ToolPolicy::permissive().with_denied_tools(vec!["dyn_skill_bad".to_string()]);
        assert!(!denied.is_allowed("dyn_skill_bad"));
    }
}

#[cfg(test)]
mod workspace_tests {
    use crate::*;
    use serde_json::json;
    use tokio::fs;

    async fn fixture() -> std::path::PathBuf {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&root).await.unwrap();
        root
    }

    #[tokio::test]
    async fn read_ranges_and_restrict_paths() {
        let root = fixture().await;
        let dir = root.join("src");
        fs::create_dir(&dir).await.unwrap();
        let path = dir.join("lines");
        let text = "one\r\n二\r\nthree\nlast";
        fs::write(&path, text).await.unwrap();
        let dirs = vec![dir.to_string_lossy().into_owned()];
        let read = FileReadTool::new(dirs.clone());
        let full = read.execute(json!({"path":path})).await.unwrap();
        assert_eq!(
            full,
            json!({"content":text,"total_lines":4,"start_line":1,"end_line":4})
        );
        let part = read
            .execute(json!({"path":path,"start_line":2,"end_line":3}))
            .await
            .unwrap();
        assert_eq!(
            part,
            json!({"content":"二\r\nthree\n","total_lines":4,"start_line":2,"end_line":3})
        );
        assert!(read
            .execute(json!({"path":path,"start_line":0}))
            .await
            .is_err());
        let outside = root.join("src2");
        fs::write(&outside, "private").await.unwrap();
        for target in [outside, dir.join("../src2")] {
            assert!(matches!(
                read.execute(json!({"path":target})).await,
                Err(ToolError::SandboxViolation(_))
            ));
            assert!(matches!(
                FileEditTool::new(dirs.clone())
                    .execute(json!({"path":target,"target":"private","replacement":""}))
                    .await,
                Err(ToolError::SandboxViolation(_))
            ));
        }
        fs::write(&path, "字".repeat(200_001)).await.unwrap();
        assert_eq!(
            read.execute(json!({"path":path})).await.unwrap()["content"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            200_000
        );
        fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn edit_checks_entire_batch_before_writing() {
        let root = fixture().await;
        let path = root.join("file");
        fs::write(&path, "one two two\n").await.unwrap();
        let edit = FileEditTool::new(vec![]);
        let mut duplicate = json!({"path":path,"target":"two","replacement":"2"});
        assert!(matches!(
            edit.execute(duplicate.clone()).await,
            Err(ToolError::InvalidParams(_))
        ));
        for missing in ["", "missing"] {
            assert!(matches!(edit.execute(json!({"path":path,"edits":[{"target":"one","replacement":"wrong"},{"target":missing,"replacement":""}]})).await, Err(ToolError::ExecutionFailed(_))));
        }
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "one two two\n");
        duplicate["replace_all"] = json!(true);
        assert_eq!(edit.execute(duplicate).await.unwrap()["replacements"], 2);
        edit.execute(json!({"path":path,"target":"one","replacement":"1"}))
            .await
            .unwrap();
        let batch = json!({"path":path,"edits":[{"target":"1","replacement":"first"},{"target":"2 2","replacement":"second"}]});
        assert_eq!(edit.execute(batch).await.unwrap()["replacements"], 2);
        assert_eq!(fs::read_to_string(path).await.unwrap(), "first second\n");
        fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn list_and_search_limits() {
        let root = fixture().await;
        for dir in ["src/deep", ".git", "target", "node_modules"] {
            fs::create_dir_all(root.join(dir)).await.unwrap();
            fs::write(root.join(dir).join("x.rs"), "fn hidden")
                .await
                .unwrap();
        }
        fs::write(root.join("src/lib.rs"), "use foo;\nfn test()\nfn more()")
            .await
            .unwrap();
        fs::write(root.join("binary.rs"), b"fn skip\0")
            .await
            .unwrap();
        fs::write(root.join(".hidden"), "fn hidden").await.unwrap();
        fs::write(
            root.join("large.rs"),
            format!("fn big{}", " ".repeat(2 * 1024 * 1024)),
        )
        .await
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&root, root.join("loop")).unwrap();
        let list = DirListTool::new(vec![]);
        let result = list.execute(json!({"path":root})).await.unwrap();
        assert_eq!(result["count"], 5);
        assert_eq!(result["entries"][4]["path"], "src/lib.rs");
        let shallow = list
            .execute(json!({"path":root,"max_depth":0,"include_hidden":true}))
            .await
            .unwrap();
        assert_eq!(shallow["count"], 4);
        let search = GrepSearchTool::new(vec![]);
        let mut query = json!({"path":root,"pattern":"^fn [a-z]+","file_pattern":"*.rs"});
        let found = search.execute(query.clone()).await.unwrap();
        assert_eq!(found["count"], 3);
        assert_eq!(found["truncated"], false);
        query["max_results"] = json!(1);
        assert_eq!(search.execute(query).await.unwrap()["truncated"], true);
        let result = search.execute(json!({"path":root.join("src/lib.rs"),"pattern":"TEST(","case_insensitive":true,"is_regex":false})).await.unwrap();
        assert_eq!(result["matches"][0]["line"], 2);
        fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn listing_reports_overflow_only_for_an_extra_entry() {
        let root = fixture().await;
        for i in 0..500 {
            fs::write(root.join(i.to_string()), "").await.unwrap();
        }
        let list = DirListTool::new(vec![]);
        let query = json!({"path":root});
        assert_eq!(
            list.execute(query.clone()).await.unwrap()["truncated"],
            false
        );
        fs::write(root.join("extra"), "").await.unwrap();
        let result = list.execute(query).await.unwrap();
        assert_eq!(result["count"], 500);
        assert_eq!(result["truncated"], true);
        fs::remove_dir_all(root).await.unwrap();
    }

    #[test]
    fn inspect_policy_and_arguments() {
        let registry = ToolRegistry::new();
        registry.register_builtin_tools();
        for tool in ["file_edit", "dir_list", "grep_search", "shell_inspect"] {
            assert!(registry.get(tool).is_some());
        }
        let policy = ToolPolicy::default();
        assert!(!policy.requires_approval("shell_inspect"));
        assert!(policy.requires_approval("shell_exec"));
        assert!(ToolPolicy::permissive().requires_approval("dyn_skill_demo"));
        for cmd in [
            "ls -la",
            "git status",
            "uname -a",
            "git log a..b",
            "git diff HEAD~1",
            "grep 'hello world' notes",
            "git branch -a",
            "git remote -v",
        ] {
            assert!(validate_readonly_shell_command(cmd).is_ok(), "{cmd}");
        }
        for cmd in [
            "",
            "rm -rf",
            "ls; id",
            "ls | cat",
            "git branch -D foo",
            "git -c core.pager=sh log",
            "/bin/ls",
            "$(whoami)",
            "git branch new",
            "git tag new",
            "git remote add x y",
            "git log --output=x",
            "git diff --ext-diff",
            "git status --config-env=a",
            "git log --exec-path",
            "ls\nid",
            "ls > file",
            "ls -exec",
            "ls 'oops",
            "date -s now",
            "hostname changed",
            "file -C",
            "rg --pre=sh x",
            "rg --pre sh",
            "ls && id",
            "cat 'x;y'",
        ] {
            assert!(validate_readonly_shell_command(cmd).is_err(), "{cmd}");
        }
    }

    #[tokio::test]
    async fn inspect_executes_validated_argv() {
        let inspect = ShellInspectTool::default();
        assert!(matches!(
            inspect.execute(json!({"command":"ls; id"})).await,
            Err(ToolError::SandboxViolation(_))
        ));
        if std::env::var("RUSTCLAW_SANDBOX_BACKEND").is_ok() {
            return;
        }
        let root = fixture().await;
        let status = inspect
            .execute(json!({"command":"uname -a"}))
            .await
            .unwrap();
        assert_eq!(status["exit_code"], 0, "{status}");
        fs::write(root.join("two words"), "ok").await.unwrap();
        let output = inspect
            .execute(json!({"command":format!("cat '{}/two words'",root.display())}))
            .await
            .unwrap();
        assert_eq!(output["stdout"], "ok");
        fs::remove_dir_all(root).await.unwrap();
    }
}
