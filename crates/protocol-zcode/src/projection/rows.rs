//! 行的增量（[`Projection`] 的一部分，从 mod.rs 拆出：800 行上限）：流式正文与思考、落定的消息、工具调用行与交互询问
//! （权限 / 提问 / 计划审批）。

use rust_cli_kernel_api::message::{ContentBlock, Message, UserOrigin};
use rust_cli_kernel_api::model::BlockDelta;
use rust_cli_kernel_api::orchestration::InteractionRequest;
use rust_cli_kernel_api::tool_names::{ASK_USER_QUESTION, EXIT_PLAN_MODE};
use rust_cli_kernel_api::user_input::INTERRUPT_TEXTS;
use serde_json::{Value, json};

use super::{Projection, RowKind, ToolStatus, block_key, state, text_of, tool_key};

impl Projection {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn stream(
        &mut self,
        turn: &str,
        response: u32,
        index: usize,
        delta: &BlockDelta,
        now: u64,
        seq: u64,
        out: &mut Vec<Value>,
    ) {
        let (kind, text) = match delta {
            BlockDelta::Text(text) => (RowKind::AssistantText, text),
            BlockDelta::Thinking(text) => (RowKind::Reasoning, text),
            BlockDelta::Signature(_) | BlockDelta::InputJson(_) => return,
        };
        if let Some(current) = &mut self.turn {
            current.response = Some(response);
        }
        let key = block_key(kind, turn, response, index);
        if !self.index.contains_key(&key) {
            let entity = format!("{turn}:{response}:{index}");
            let mut row = self.base(turn, &entity, kind, now, seq);
            row.insert("text".into(), json!(""));
            row.insert("state".into(), json!("streaming"));
            self.append(key.clone(), row, out);
        }
        let Some(&at) = self.index.get(&key) else {
            return;
        };
        let row = &mut self.rows[at];
        let joined = format!("{}{text}", row["text"].as_str().unwrap_or_default());
        row.insert("text".into(), json!(joined));
        let row_id = row["rowId"].clone();
        out.push(json!({"op": "row.delta", "rowId": row_id, "path": "text", "append": text}));
    }

    pub(super) fn message(&mut self, message: &Message, now: u64, seq: u64, out: &mut Vec<Value>) {
        match message {
            // 用户中断后补的那条消息只给模型看（Node 不显示）。
            Message::User(user)
                if user.origin == UserOrigin::Human
                    && !INTERRUPT_TEXTS.contains(&text_of(&user.content).as_str()) =>
            {
                let Some(turn) = self.turn.clone() else {
                    return;
                };
                let key = format!("user:{}", user.id.as_str());
                if self.index.contains_key(&key) {
                    return;
                }
                let mut row = self.base(&turn.id, user.id.as_str(), RowKind::UserInput, now, seq);
                row.insert("text".into(), json!(text_of(&user.content)));
                row.insert("origin".into(), json!("realUser"));
                if let Some(command) = &turn.command {
                    row.insert("sourceCommandId".into(), json!(command));
                    row.insert("rootSourceCommandId".into(), json!(command));
                    if let Some(meta) = self.inputs.get(command) {
                        if let Some(origin) = &meta.origin {
                            row.insert("inputOrigin".into(), json!(origin));
                        }
                        row.insert("clientId".into(), json!(meta.client));
                    }
                }
                self.append(key, row, out);
            }
            Message::Assistant(assistant) => {
                let Some(turn) = self.turn.clone() else {
                    return;
                };
                let response = turn.response.unwrap_or(u32::MAX);
                for (index, block) in assistant.content.iter().enumerate() {
                    match block {
                        ContentBlock::Text { text } => {
                            self.settle_block(
                                RowKind::AssistantText,
                                &turn.id,
                                response,
                                index,
                                text,
                                assistant,
                                now,
                                seq,
                                out,
                            );
                        }
                        ContentBlock::Thinking { thinking, .. } => {
                            self.settle_block(
                                RowKind::Reasoning,
                                &turn.id,
                                response,
                                index,
                                thinking,
                                assistant,
                                now,
                                seq,
                                out,
                            );
                        }
                        ContentBlock::ToolUse { id, name, input } => {
                            if !self.index.contains_key(&tool_key(id.as_str())) {
                                self.tool_row(id.as_str(), name, input, now, seq, out);
                            }
                            let message_id = assistant.id.as_str().to_owned();
                            self.upsert(
                                &tool_key(id.as_str()),
                                |row| {
                                    row.insert("assistantResponseId".into(), json!(message_id));
                                },
                                out,
                            );
                        }
                        // 不投成行的块（P1）。
                        ContentBlock::Image { .. }
                        | ContentBlock::Document { .. }
                        | ContentBlock::RedactedThinking { .. }
                        | ContentBlock::ToolResult { .. }
                        | ContentBlock::ServerToolUse { .. }
                        | ContentBlock::WebSearchToolResult { .. } => {}
                    }
                }
                if let Some(current) = &mut self.turn {
                    current.response = None;
                }
            }
            // 工具结果、meta 输入与中断标记（user）、附件与 system 消息不投成行（P1）。
            Message::User(_) | Message::Attachment(_) | Message::System(_) => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn settle_block(
        &mut self,
        kind: RowKind,
        turn: &str,
        response: u32,
        index: usize,
        text: &str,
        assistant: &rust_cli_kernel_api::message::AssistantMessage,
        now: u64,
        seq: u64,
        out: &mut Vec<Value>,
    ) {
        if text.is_empty() {
            return;
        }
        let key = block_key(kind, turn, response, index);
        if !self.index.contains_key(&key) {
            let mut row = self.base(
                turn,
                &format!("{}:{index}", assistant.id.as_str()),
                kind,
                now,
                seq,
            );
            row.insert("text".into(), json!(text));
            row.insert("state".into(), json!("streaming"));
            self.append(key.clone(), row, out);
        }
        let (message_id, model) = (assistant.id.as_str().to_owned(), assistant.model.clone());
        let assistant_text = kind == RowKind::AssistantText;
        self.upsert(
            &key,
            |row| {
                row.insert("text".into(), json!(text));
                row.insert("state".into(), json!("complete"));
                row.insert("assistantResponseId".into(), json!(message_id));
                if assistant_text {
                    row.insert("model".into(), json!(model));
                }
            },
            out,
        );
    }

    pub(super) fn tool_row(
        &mut self,
        tool_use: &str,
        name: &str,
        input: &Value,
        now: u64,
        seq: u64,
        out: &mut Vec<Value>,
    ) {
        let turn = self
            .turn
            .as_ref()
            .map_or_else(|| self.session.clone(), |turn| turn.id.clone());
        let mut row = self.base(&turn, tool_use, RowKind::ToolCall, now, seq);
        row.insert("toolCallId".into(), json!(tool_use));
        row.insert("toolName".into(), json!(name));
        row.insert("status".into(), json!(ToolStatus::Running.as_str()));
        row.insert("inputText".into(), json!(input.to_string()));
        row.insert("input".into(), input.clone());
        self.append(tool_key(tool_use), row, out);
    }

    /// 登记一个询问（Permission / Question / PlanApproval 进 `pendingInteractions`；MCP 的两类不进）。返回它所属的工具调用。
    ///
    /// 契约 v1（宿主 Heart / x-studio 双端依赖，改形状前先与宿主方对齐）：
    /// - 外层 `kind` 与 `payload.kind` 一致，`anchorRowId` 指向发起询问的工具行；
    /// - Question：`toolName:"AskUserQuestion"`，`questions` 原样透传，`summary` 是第一道题文字
    ///   （`questions[0].question`，缺则回退工具名）；
    /// - PlanApproval：`toolName:"ExitPlanMode"`，`plan` 全文不截断，`summary` 是首个非空行
    ///   （去尾空白，超过 200 字符截断加「…」，空计划回退工具名）；
    /// - Permission：`summary/detail/options/fullAccessOption` 照旧；
    /// - `schema/inbound.json` 的 answer 已容纳三类载荷（`optionId/freeText/action/content`），schema 不动。
    pub(super) fn ask(
        &mut self,
        interaction: &str,
        request: &InteractionRequest,
        now: u64,
    ) -> Option<String> {
        let (tool_use, kind, payload) = match request {
            InteractionRequest::Permission {
                tool_use,
                tool,
                input,
                message,
                ..
            } => (
                tool_use,
                "permission",
                json!({
                    "kind": "permission",
                    "toolCallId": tool_use.as_str(),
                    "toolName": tool,
                    "summary": message,
                    "detail": input,
                    "freeText": true,
                    "fullAccessOption": state::full_access_option(),
                    "options": state::permission_options(),
                }),
            ),
            InteractionRequest::Question {
                tool_use,
                questions,
                ..
            } => (
                tool_use,
                "question",
                json!({
                    "kind": "question",
                    "toolCallId": tool_use.as_str(),
                    "toolName": ASK_USER_QUESTION,
                    "questions": questions,
                    "summary": question_summary(questions),
                }),
            ),
            InteractionRequest::PlanApproval { tool_use, plan, .. } => (
                tool_use,
                "plan_approval",
                json!({
                    "kind": "plan_approval",
                    "toolCallId": tool_use.as_str(),
                    "toolName": EXIT_PLAN_MODE,
                    "plan": plan,
                    "summary": plan_summary(plan),
                }),
            ),
            // MCP 的 Elicitation / Sampling 走 v5 专线，不进宿主的 pendingInteractions。
            InteractionRequest::McpElicitation { .. } | InteractionRequest::McpSampling { .. } => {
                return None;
            }
        };
        let anchor = self.row_id(&tool_key(tool_use.as_str()));
        self.pending.push(json!({
            "interactionId": interaction,
            "kind": kind,
            "anchorRowId": anchor,
            "createdAt": now,
            "payload": payload,
        }));
        Some(tool_use.as_str().to_owned())
    }
}

/// Question 的 `summary`：第一道题的文字（宿主列表的标题行）；形状不合时回退工具名。
fn question_summary(questions: &Value) -> String {
    questions
        .as_array()
        .and_then(|items| items.first())
        .and_then(|first| first.get("question"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map_or_else(|| ASK_USER_QUESTION.to_owned(), str::to_owned)
}

/// PlanApproval 的 `summary`：计划首个非空行（去尾空白），过长截断加「…」；空计划回退工具名。`plan` 本身全文不截断。
fn plan_summary(plan: &str) -> String {
    let first = plan
        .lines()
        .map(str::trim_end)
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default();
    if first.is_empty() {
        return EXIT_PLAN_MODE.to_owned();
    }
    if first.chars().count() > 200 {
        let mut truncated: String = first.chars().take(200).collect();
        truncated.push('…');
        truncated
    } else {
        first.to_owned()
    }
}
