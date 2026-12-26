//! 会话级环境变量（x-studio 池化经 `session.create.config.env` 注入）：只对当前会话的工具视图可见。
//! shell 工具（Bash / Monitor）从 `SessionOps::view()` 读它并加进子进程环境。

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use rust_cli_kernel_api::message::Message;
use rust_cli_kernel_api::session_api::SessionHandle;
use rust_cli_kernel_api::testing::{ScriptedModel, text_response, tool_use_response};
use rust_cli_kernel_api::tool::{
    PromptContext, Tool, ToolError, ToolOutput, ToolProgress, ToolUseContext,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::test_support::{Setup, finished, submit, until};

/// 报告自己的工具上下文里看到的会话级环境变量（排序后的 `KEY=VALUE`）。
struct Env;

#[async_trait]
impl Tool for Env {
    fn classifier_input(
        &self,
        _input: &serde_json::Value,
    ) -> rust_cli_kernel_api::classifier::ClassifierInput {
        rust_cli_kernel_api::classifier::ClassifierInput::Skip
    }

    fn name(&self) -> &str {
        "Env"
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    fn description(&self, _context: &PromptContext) -> String {
        String::new()
    }

    async fn call(
        &self,
        _input: Value,
        context: ToolUseContext,
        _progress: mpsc::Sender<ToolProgress>,
    ) -> Result<ToolOutput, ToolError> {
        let view = context.session_ops.view().await;
        let env = view.map(|view| view.session_env).unwrap_or_default();
        let text = env
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join(",");
        Ok(ToolOutput {
            content: vec![rust_cli_kernel_api::message::ToolResultContent::Text { text }],
            is_error: false,
            display: Value::Null,
        })
    }
}

#[tokio::test]
async fn session_env_reaches_tool_views() {
    let model = Arc::new(ScriptedModel::new(vec![
        tool_use_response("toolu_1", "Env", &json!({})),
        text_response(&["done"]),
    ]));
    let mut setup = Setup::new(model);
    setup.tools = vec![Arc::new(Env)];
    setup.session_env = BTreeMap::from([(
        "HEART_CHAT_ID".to_owned(),
        "chat_1".to_owned(),
    )]);
    let built = setup.build().await;
    let mut events = built.session.subscribe(Some(0));
    built.session.send(submit("c1", "go")).await;
    until(&mut events, finished).await;
    let view = built.session.view().await.unwrap();
    let results: Vec<String> = view
        .messages
        .iter()
        .flat_map(|message| match message {
            Message::User(user) => user.content.clone(),
            _ => Vec::new(),
        })
        .filter_map(|block| match block {
            rust_cli_kernel_api::message::ContentBlock::ToolResult { content, .. } => {
                match content.as_slice() {
                    [rust_cli_kernel_api::message::ToolResultContent::Text { text }] => {
                        Some(text.clone())
                    }
                    _ => None,
                }
            }
            _ => None,
        })
        .collect();
    assert_eq!(results, ["HEART_CHAT_ID=chat_1"]);
}
