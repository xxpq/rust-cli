//! 子代理的总闸（agents.md §8.3）：没显式启用时 Agent 工具不进注册表，模型派生不出任何子会话
//! （`subagentType: "Explore"` 这类调用只会得到「无此工具」）。

// 集成测试里的辅助函数也按测试代码处理（clippy 的 allow-unwrap-in-tests 只认 cfg(test)）。
#[cfg(test)]
mod subagents_off {
    use std::sync::Arc;
    use std::time::Duration;

    use futures_util::StreamExt;
    use rust_cli_kernel_api::env::{EnvPath, WorkspaceRef};
    use rust_cli_kernel_api::ids::{CommandId, EnvironmentId};
    use rust_cli_kernel_api::model::{ModelRequest, QuerySource};
    use rust_cli_kernel_api::permission::PermissionMode;
    use rust_cli_kernel_api::session_api::{
        Command, CommandEnvelope, CreateSession, Delivery, Kernel, KernelEvent, TurnOutcome,
    };
    use rust_cli_kernel_api::testing::{
        FixedClock, MemoryStore, ScriptedModel, SequentialIds, UnusedEnvironment, environments,
        selection, text_response, tool_use_response,
    };
    use rust_cli_runtime::{Defaults, Limits, LocalKernel, Ports};
    use serde_json::json;

    fn names(request: &ModelRequest) -> Vec<String> {
        request.tools.iter().map(|tool| tool.name.clone()).collect()
    }

    /// 一套内核：子代理总闸按 `subagents` 给。
    fn kernel(
        model: Arc<ScriptedModel>,
        subagents: Option<bool>,
    ) -> (LocalKernel, Arc<MemoryStore>) {
        let store = Arc::new(MemoryStore::default());
        let kernel = LocalKernel::new(
            Ports {
                model,
                environments: environments(Arc::new(UnusedEnvironment)),
                store: store.clone(),
                artifacts: store.clone(),
                clock: Arc::new(FixedClock(1_000)),
                ids: Arc::new(SequentialIds::default()),
            },
            Defaults {
                selection: selection().into(),
                mode: PermissionMode::DontAsk,
                max_turns: None,
                search_tools: false,
                task_tools: None,
                limits: Limits {
                    subagents,
                    ..Default::default()
                },
                additional_directories: Vec::new(),
            },
        );
        (kernel, store)
    }

    /// 跑一轮：模型按剧本答，拿到回合结束。
    async fn run(kernel: &LocalKernel) {
        let id = kernel
            .create_session(CreateSession {
                id: None,
                workspace: WorkspaceRef {
                    environment: EnvironmentId::new("local"),
                    root: EnvPath::new("/Users/dev/work"),
                },
                selection: selection(),
                mode: PermissionMode::DontAsk,
                plan: false,
                persistence: rust_cli_kernel_api::session_api::Persistence::Immediate,
                additional_directories: Vec::new(),
                preferences: Default::default(),
            })
            .await
            .unwrap();
        let session = kernel.open_session(&id).await.unwrap();
        let mut events = session.subscribe(Some(0));
        session
            .send(CommandEnvelope {
                id: CommandId::new("c1"),
                command: Command::Submit {
                    text: "Run the scripted agent checks.".to_owned(),
                    extras: Default::default(),
                    delivery: Delivery::Queue,
                    target: None,
                },
            })
            .await;
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), events.next())
                .await
                .unwrap()
                .unwrap();
            if let KernelEvent::TurnFinished { outcome, .. } = event.event {
                assert_eq!(outcome, TurnOutcome::Success);
                break;
            }
        }
    }

    /// 子代理关着时（`ZCODE_ENABLE_SUBAGENT` 没给、也没给 `--enable-subagent` 的入口缺省）：主线程的工具表里
    /// 没有 Agent；模型硬要调它，只得到「无此工具」，一个子会话都没派生。
    #[tokio::test]
    async fn the_agent_tool_is_gone_when_the_subagents_are_off() {
        let subagent = Arc::new(ScriptedModel::new(vec![text_response(&[
            "Hello from the subagent.",
        ])]));
        let model = Arc::new(
            ScriptedModel::new(vec![
                tool_use_response(
                    "toolu_1",
                    "Agent",
                    &json!({
                        "description": "Look around",
                        "prompt": "Explore the repository.",
                        "subagent_type": "Explore",
                    }),
                ),
                text_response(&["Agent checks done."]),
            ])
            .by_source(
                |source| matches!(source, QuerySource::Subagent(_)),
                subagent.clone(),
            ),
        );
        let (kernel, _store) = kernel(model.clone(), Some(false));
        run(&kernel).await;

        let requests = model.requests();
        let tools = names(&requests[0]);
        assert!(!tools.iter().any(|name| name == "Agent"), "{tools:?}");
        // 别的工具照旧在（总闸只管子代理）。
        assert!(tools.iter().any(|name| name == "Read"), "{tools:?}");

        // 模型调不到 Agent：一个子会话都没派生（子代理的模型一次都没被问）。
        assert!(subagent.requests().is_empty());
        assert!(
            requests
                .iter()
                .all(|request| !matches!(request.source, QuerySource::Subagent(_))),
            "{requests:?}"
        );
        // 模型看到的是「无此工具」。
        let transcript = requests
            .iter()
            .map(|request| serde_json::to_string(&request.messages).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            transcript.contains("No such tool available: Agent"),
            "{transcript}"
        );
    }

    /// 子代理开着时（显式启用）：Agent 工具在主线程的工具表里。
    #[tokio::test]
    async fn the_agent_tool_is_there_when_the_subagents_are_on() {
        let model = Arc::new(ScriptedModel::new(vec![text_response(&["Done."])]));
        let (kernel, _store) = kernel(model.clone(), Some(true));
        run(&kernel).await;

        let requests = model.requests();
        let tools = names(&requests[0]);
        assert!(tools.iter().any(|name| name == "Agent"), "{tools:?}");
    }

    /// 内核缺省（`Limits::default()`，也就是没有表态）：照旧有子代理 —— 入口才决定缺省关。
    #[tokio::test]
    async fn the_kernel_default_still_has_the_agent_tool() {
        let model = Arc::new(ScriptedModel::new(vec![text_response(&["Done."])]));
        let (kernel, _store) = kernel(model.clone(), None);
        run(&kernel).await;

        let requests = model.requests();
        let tools = names(&requests[0]);
        assert!(tools.iter().any(|name| name == "Agent"), "{tools:?}");
    }
}
