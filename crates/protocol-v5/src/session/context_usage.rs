//! 会话的上下文用量明细 `session.contextUsage`（`/context`，docs/specs/rust-cli/context-usage.md）：
//! 打开这个工作区的内核，按会话的当前视图算出 [`ContextUsage`]，按契约的 camelCase 形状给界面
//! （上下文环的总量/窗口与分类明细）。只读、不改会话；不算 cursor（答案按内核的「现在」）。
//!
//! ```text
//! 任务：workspaces.open(key) ─► kernel.context_usage(session) ─► ContextUsage ─► camelCase JSON ─► Event::SessionRead
//! ```

use rust_cli_kernel_api::context_usage::{
    CategoryKind, ContextUsage, ContextUsageQuery, WindowSource,
};
use rust_cli_kernel_api::ids::SessionId;
use serde_json::{Value, json};

use super::lane::not_found;
use super::queries::fault;
use crate::errors::Fault;
use crate::generated::contract::codes;
use crate::generated::core_v1::{QueryResult, QueryResultOk};
use crate::server::Actor;

/// 查询的类型（`session` 核心）。
pub(crate) const SESSION_CONTEXT_USAGE: &str = "session.contextUsage";

fn kind(kind: CategoryKind) -> &'static str {
    match kind {
        CategoryKind::Used => "used",
        CategoryKind::Free => "free",
        CategoryKind::Buffer => "buffer",
        CategoryKind::Deferred => "deferred",
    }
}

fn window_source(source: WindowSource) -> &'static str {
    match source {
        WindowSource::Env => "env",
        WindowSource::ModelDefault => "model-default",
        WindowSource::UnknownModel => "unknown-model",
        WindowSource::Auto => "auto",
    }
}

/// 内核的 [`ContextUsage`] → 线上形状（camelCase 字段；空的可选列表不带）。
fn shape(session: &str, usage: &ContextUsage) -> Value {
    let mut out = json!({
        "sessionId": session,
        "model": usage.model,
        "totalTokens": usage.total_tokens,
        "rawMaxTokens": usage.raw_max_tokens,
        "percentage": usage.percentage,
        "windowSource": window_source(usage.window_source),
        "autoCompact": usage.auto_compact,
        "categories": usage.categories.iter().map(|category| json!({
            "name": category.name,
            "tokens": category.tokens,
            "kind": kind(category.kind),
        })).collect::<Vec<_>>(),
    });
    let map = out.as_object_mut().expect("the shape is an object");
    if !usage.mcp_tools.is_empty() {
        map.insert(
            "mcpTools".to_owned(),
            json!(
                usage
                    .mcp_tools
                    .iter()
                    .map(|tool| {
                        let mut item = json!({
                            "name": tool.name,
                            "server": tool.server,
                            "tokens": tool.tokens,
                        });
                        if tool.deferred {
                            item["deferred"] = json!(true);
                        }
                        item
                    })
                    .collect::<Vec<_>>()
            ),
        );
    }
    if !usage.memory_files.is_empty() {
        map.insert(
            "memoryFiles".to_owned(),
            json!(
                usage
                    .memory_files
                    .iter()
                    .map(|file| json!({
                        "path": file.path,
                        "kind": file.kind,
                        "tokens": file.tokens,
                    }))
                    .collect::<Vec<_>>()
            ),
        );
    }
    if !usage.agents.is_empty() {
        map.insert(
            "agents".to_owned(),
            json!(
                usage
                    .agents
                    .iter()
                    .map(|agent| json!({
                        "agentType": agent.agent_type,
                        "source": agent.source,
                        "tokens": agent.tokens,
                    }))
                    .collect::<Vec<_>>()
            ),
        );
    }
    if !usage.skills.is_empty() {
        map.insert(
            "skills".to_owned(),
            json!(
                usage
                    .skills
                    .iter()
                    .map(|skill| {
                        let mut item = json!({
                            "name": skill.name,
                            "source": skill.source,
                            "tokens": skill.tokens,
                        });
                        if let Some(plugin) = &skill.plugin {
                            item["plugin"] = json!(plugin);
                        }
                        item
                    })
                    .collect::<Vec<_>>()
            ),
        );
    }
    if !usage.prompt_sections.is_empty() {
        map.insert(
            "promptSections".to_owned(),
            json!(
                usage
                    .prompt_sections
                    .iter()
                    .map(|section| json!({"name": section.name, "tokens": section.tokens}))
                    .collect::<Vec<_>>()
            ),
        );
    }
    if !usage.system_tools.is_empty() {
        map.insert(
            "systemTools".to_owned(),
            json!(
                usage
                    .system_tools
                    .iter()
                    .map(|tool| json!({"name": tool.name, "tokens": tool.tokens}))
                    .collect::<Vec<_>>()
            ),
        );
    }
    if !usage.deferred_tools.is_empty() {
        map.insert(
            "deferredTools".to_owned(),
            json!(
                usage
                    .deferred_tools
                    .iter()
                    .map(|tool| json!({"name": tool.name, "tokens": tool.tokens}))
                    .collect::<Vec<_>>()
            ),
        );
    }
    if !usage.messages.is_empty() {
        map.insert(
            "messages".to_owned(),
            json!(
                usage
                    .messages
                    .iter()
                    .map(|message| json!({"kind": message.kind, "tokens": message.tokens}))
                    .collect::<Vec<_>>()
            ),
        );
    }
    if !usage.tool_results.is_empty() {
        map.insert(
            "toolResults".to_owned(),
            json!(
                usage
                    .tool_results
                    .iter()
                    .map(|result| json!({
                        "tool": result.tool,
                        "calls": result.calls,
                        "tokens": result.tokens,
                    }))
                    .collect::<Vec<_>>()
            ),
        );
    }
    out
}

impl Actor {
    /// `session.contextUsage`：交给任务经工作区内核读（§4.1：内核不在这里调），结果经 [`Event::SessionRead`] 回来
    /// （与读视图的任务同一个在途计数，`shutdown` 等它）。
    pub(super) fn read_context_usage(
        &mut self,
        reply: &Value,
        key: String,
        sid: String,
    ) -> Result<Option<Value>, Fault> {
        let Some((workspaces, _)) = self.sources() else {
            return Err(fault(
                codes::PRECONDITION_STORE_UNAVAILABLE,
                "the session store is not ready yet",
            ));
        };
        self.sessions.reads += 1;
        let (events, reply) = (self.events.clone(), reply.clone());
        drop(self.spawner.spawn("protocol-v5-context-usage", async move {
            let result = match workspaces.open(&key).await {
                Ok(kernel) => {
                    let query = ContextUsageQuery {
                        session: Some(SessionId::new(&sid)),
                        workspace: workspaces.workspace(&key),
                        selection: kernel.selection.clone(),
                        mode: kernel.mode,
                    };
                    match kernel.kernel.context_usage(query).await {
                        Ok(usage) => Ok(json!(QueryResult::Ok(QueryResultOk {
                            data: shape(&sid, &usage),
                            cursor: None,
                        }))),
                        Err(error) => {
                            let rejection = not_found(error);
                            Err(fault(rejection.code, rejection.message))
                        }
                    }
                }
                Err(message) => Err(fault(codes::INTERNAL_FAILED, message)),
            };
            let _ = events.send(crate::server::Event::SessionRead { reply, result });
        }));
        Ok(None)
    }
}

#[cfg(test)]
#[path = "context_usage_tests.rs"]
mod tests;
