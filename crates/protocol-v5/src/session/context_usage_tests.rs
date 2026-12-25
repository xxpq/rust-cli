//! `session.contextUsage` 的答案形状：camelCase 字段、分类与明细、空列表不带。

use rust_cli_kernel_api::context_usage::{
    AgentUsage, CategoryKind, ContextUsage, McpToolUsage, MemoryFileUsage, MessageUsage,
    PromptSectionUsage, SkillUsage, ToolResultUsage, ToolUsage, UsageCategory, WindowSource,
};

use super::shape;

fn sample() -> ContextUsage {
    ContextUsage {
        model: "glm-5.3".to_owned(),
        total_tokens: 733_000,
        raw_max_tokens: 1_000_000,
        percentage: 73,
        window_source: WindowSource::ModelDefault,
        auto_compact: true,
        categories: vec![
            UsageCategory {
                name: "System prompt".to_owned(),
                tokens: 1_500,
                kind: CategoryKind::Used,
            },
            UsageCategory {
                name: "Messages".to_owned(),
                tokens: 658_000,
                kind: CategoryKind::Used,
            },
            UsageCategory {
                name: "Free space".to_owned(),
                tokens: 267_000,
                kind: CategoryKind::Free,
            },
        ],
        mcp_tools: vec![
            McpToolUsage {
                name: "mcp__heart__task_create".to_owned(),
                server: "heart".to_owned(),
                tokens: 7_500,
                deferred: false,
            },
            McpToolUsage {
                name: "mcp__heart__task_update".to_owned(),
                server: "heart".to_owned(),
                tokens: 3_200,
                deferred: true,
            },
        ],
        memory_files: vec![MemoryFileUsage {
            path: "AGENTS.md".to_owned(),
            kind: "Project".to_owned(),
            tokens: 900,
        }],
        agents: vec![AgentUsage {
            agent_type: "Explore".to_owned(),
            source: "Built-in".to_owned(),
            tokens: 400,
        }],
        skills: vec![SkillUsage {
            name: "loop".to_owned(),
            source: "Built-in".to_owned(),
            plugin: Some("heart".to_owned()),
            tokens: 300,
        }],
        prompt_sections: vec![PromptSectionUsage {
            name: "Core instructions".to_owned(),
            tokens: 1_200,
        }],
        system_tools: vec![ToolUsage {
            name: "Bash".to_owned(),
            tokens: 2_000,
        }],
        deferred_tools: vec![ToolUsage {
            name: "WebFetch".to_owned(),
            tokens: 500,
        }],
        messages: vec![MessageUsage {
            kind: "Your messages".to_owned(),
            tokens: 40_000,
        }],
        tool_results: vec![ToolResultUsage {
            tool: "Read".to_owned(),
            calls: 12,
            tokens: 30_000,
        }],
    }
}

#[test]
fn the_answer_uses_the_camel_case_wire_shape() {
    let value = shape("ses_1", &sample());
    assert_eq!(value["sessionId"], "ses_1");
    assert_eq!(value["model"], "glm-5.3");
    assert_eq!(value["totalTokens"], 733_000);
    assert_eq!(value["rawMaxTokens"], 1_000_000);
    assert_eq!(value["percentage"], 73);
    assert_eq!(value["windowSource"], "model-default");
    assert_eq!(value["autoCompact"], true);
    assert_eq!(
        value["categories"][1],
        serde_json::json!({"name": "Messages", "tokens": 658_000, "kind": "used"})
    );
    assert_eq!(value["categories"][2]["kind"], serde_json::json!("free"));
    assert_eq!(value["mcpTools"][1]["deferred"], true);
    assert!(value["mcpTools"][0].get("deferred").is_none());
    assert_eq!(value["memoryFiles"][0]["path"], "AGENTS.md");
    assert_eq!(value["agents"][0]["agentType"], "Explore");
    assert_eq!(value["skills"][0]["plugin"], "heart");
    assert_eq!(value["promptSections"][0]["name"], "Core instructions");
    assert_eq!(value["systemTools"][0]["name"], "Bash");
    assert_eq!(value["deferredTools"][0]["name"], "WebFetch");
    assert_eq!(value["messages"][0]["kind"], "Your messages");
    assert_eq!(value["toolResults"][0]["tool"], "Read");
    assert_eq!(value["toolResults"][0]["calls"], 12);
}

#[test]
fn empty_detail_lists_are_omitted() {
    let mut usage = sample();
    usage.mcp_tools.clear();
    usage.memory_files.clear();
    usage.agents.clear();
    usage.skills.clear();
    usage.prompt_sections.clear();
    usage.system_tools.clear();
    usage.deferred_tools.clear();
    usage.messages.clear();
    usage.tool_results.clear();
    let value = shape("ses_1", &usage);
    for key in [
        "mcpTools",
        "memoryFiles",
        "agents",
        "skills",
        "promptSections",
        "systemTools",
        "deferredTools",
        "messages",
        "toolResults",
    ] {
        assert!(
            value.get(key).is_none(),
            "{key} should be omitted when empty"
        );
    }
    assert_eq!(value["totalTokens"], 733_000);
}

#[test]
fn window_sources_use_the_wire_names() {
    for (source, wire) in [
        (WindowSource::Env, "env"),
        (WindowSource::ModelDefault, "model-default"),
        (WindowSource::UnknownModel, "unknown-model"),
        (WindowSource::Auto, "auto"),
    ] {
        let mut usage = sample();
        usage.window_source = source;
        assert_eq!(
            shape("ses_1", &usage)["windowSource"],
            serde_json::json!(wire)
        );
    }
}

// ---------- 查询路径（经 Actor 与会话读的任务） ----------

mod link {
    use std::sync::Arc;

    use async_trait::async_trait;
    use rust_cli_kernel_api::context_usage::{
        CategoryKind, ContextUsage, ContextUsageQuery, UsageCategory,
    };
    use rust_cli_kernel_api::env::{EnvPath, WorkspaceRef};
    use rust_cli_kernel_api::ids::{EnvironmentId, SessionId};
    use rust_cli_kernel_api::permission::PermissionMode;
    use rust_cli_kernel_api::session_api::{CreateSession, Kernel, KernelError, SessionHandle};
    use rust_cli_kernel_api::store::{SessionFilter, SessionSummary, StoreQueries};
    use rust_cli_kernel_api::testing::{MemoryArtifacts, MemoryStore, selection};
    use serde_json::{Value, json};

    use crate::mcp_trust::{McpDecision, McpPending, McpTrustRefusal, McpTrusted};
    use crate::server::{WorkspaceKernel, Workspaces};
    use crate::test_link::{Harness, initialize};

    #[cfg(not(windows))]
    const KEY: &str = "/Users/dev/a";
    #[cfg(windows)]
    const KEY: &str = r"C:\Users\dev\a";

    fn workspace() -> WorkspaceRef {
        WorkspaceRef {
            environment: EnvironmentId::new("local"),
            root: EnvPath::new(KEY),
        }
    }

    /// 只答 `context_usage` 的内核。
    struct Usage;

    #[async_trait]
    impl Kernel for Usage {
        async fn create_session(&self, _request: CreateSession) -> Result<SessionId, KernelError> {
            Err(KernelError::Unsupported {
                what: "sessions".to_owned(),
            })
        }

        async fn open_session(
            &self,
            session: &SessionId,
        ) -> Result<Arc<dyn SessionHandle>, KernelError> {
            Err(KernelError::NotFound {
                session: session.clone(),
            })
        }

        async fn list_sessions(
            &self,
            _filter: SessionFilter,
        ) -> Result<Vec<SessionSummary>, KernelError> {
            Ok(Vec::new())
        }

        fn queries(&self) -> Arc<dyn StoreQueries> {
            Arc::new(MemoryStore::default())
        }

        async fn context_usage(
            &self,
            query: ContextUsageQuery,
        ) -> Result<ContextUsage, KernelError> {
            assert_eq!(query.session.as_ref().map(SessionId::as_str), Some("ses_1"));
            Ok(ContextUsage {
                model: "glm-5.3".to_owned(),
                total_tokens: 733_000,
                raw_max_tokens: 1_000_000,
                percentage: 73,
                window_source: rust_cli_kernel_api::context_usage::WindowSource::ModelDefault,
                auto_compact: true,
                categories: vec![UsageCategory {
                    name: "Messages".to_owned(),
                    tokens: 658_000,
                    kind: CategoryKind::Used,
                }],
                mcp_tools: Vec::new(),
                memory_files: Vec::new(),
                agents: Vec::new(),
                skills: Vec::new(),
                prompt_sections: Vec::new(),
                system_tools: Vec::new(),
                deferred_tools: Vec::new(),
                messages: Vec::new(),
                tool_results: Vec::new(),
            })
        }
    }

    struct Local;

    #[async_trait]
    impl Workspaces for Local {
        async fn open(&self, _key: &str) -> Result<WorkspaceKernel, String> {
            Ok(WorkspaceKernel {
                kernel: Arc::new(Usage),
                selection: selection(),
                mode: PermissionMode::Default,
            })
        }

        fn release(&self, _key: &str) -> bool {
            false
        }

        fn workspace(&self, _key: &str) -> WorkspaceRef {
            workspace()
        }

        async fn mcp_pending(&self, _key: &str) -> Vec<McpPending> {
            Vec::new()
        }

        async fn trust_mcp(
            &self,
            _key: &str,
            _decision: McpDecision,
        ) -> Result<McpTrusted, McpTrustRefusal> {
            Err(McpTrustRefusal::Unavailable(
                "this test has no trust record".to_owned(),
            ))
        }
    }

    #[tokio::test]
    async fn the_query_answers_the_camel_case_context_usage() {
        let mut h = Harness::new();
        h.handle.ready(
            Arc::new(Local),
            Arc::new(MemoryStore::default()),
            Arc::new(MemoryArtifacts::default()),
        );
        h.send(initialize()).await;
        h.next().await;
        h.send(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "query",
            "params": {
                "type": "session.contextUsage",
                "target": {"hostId": "local", "workspaceKey": KEY, "sessionId": "ses_1"},
                "params": {},
            },
        }))
        .await;
        let mut frames: Vec<Value> = Vec::new();
        let reply = h.reply(2, &mut frames).await;
        assert_eq!(reply["result"]["kind"], json!("ok"), "{reply}");
        let data = &reply["result"]["data"];
        assert_eq!(data["sessionId"], json!("ses_1"));
        assert_eq!(data["totalTokens"], json!(733_000));
        assert_eq!(data["rawMaxTokens"], json!(1_000_000));
        assert_eq!(data["windowSource"], json!("model-default"));
        assert_eq!(data["categories"][0]["name"], json!("Messages"));
    }
}
