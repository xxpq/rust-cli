//! 命令的处理（[`crate::inbox`] 的裁决与转交）：P1 的五个命令。

use rust_cli_base::sync::LockUnpoisoned;
use rust_cli_kernel_api::ids::{CommandId, InteractionId, SessionId};
use rust_cli_kernel_api::interaction::{
    Answer, PermissionAnswer, PlanApprovalAnswer, QuestionAnswer,
};
use rust_cli_kernel_api::model::ModelSelection;
use rust_cli_kernel_api::orchestration::InteractionRequest;
use rust_cli_kernel_api::permission::PermissionMode;
use rust_cli_kernel_api::session_api::{
    Ack as KernelAck, Command, CommandEnvelope, CreateSession, Delivery, SessionHandle,
};
use rust_cli_protocol_core::rpc::RpcError;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::inbound::Inbound;
use crate::inbox::{self, Ack, Envelope, Status};
use crate::projection::InputMeta;
use crate::projection::state::{Followup, Phase};
use crate::server::{Server, kernel_error};

/// App 的模型选择（`modelSelectionSchema`）。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppSelection {
    provider_id: String,
    model_id: String,
    #[serde(default)]
    options: AppSelectionOptions,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppSelectionOptions {
    reasoning_level: Option<String>,
}

/// App 的模型选择 → 内核的选择。原样留着 JSON（排队项照原样带回去），用时再解。
fn selection(value: Option<&Value>) -> Option<ModelSelection> {
    let chosen: AppSelection = serde_json::from_value(value?.clone()).ok()?;
    Some(ModelSelection {
        reasoning: chosen.options.reasoning_level,
        ..ModelSelection::new(chosen.provider_id, chosen.model_id)
    })
}

/// App 的模式与 plan 开关 → 内核的权限模式与 plan（README §5 的映射；`plan` 是旧写法，读成 plan 开、build）。
fn mode(name: Option<&str>, plan: Option<bool>) -> Option<(PermissionMode, bool)> {
    let name = name?;
    if name == "plan" {
        return Some((PermissionMode::Default, true));
    }
    Some((PermissionMode::from_node_name(name)?, plan.unwrap_or(false)))
}

/// 一次输入（sendText 的 payload、createSession 的 firstInput；只取用到的字段）。
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Input {
    text: Option<String>,
    model_selection: Option<Value>,
    mode: Option<String>,
    plan_enabled: Option<bool>,
    input_origin: Option<String>,
    requested_delivery: Option<Requested>,
}

/// sendText 要的投递（`requestedDelivery`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Requested {
    StartNow,
    Queue,
    Guide,
}

impl Requested {
    fn as_str(self) -> &'static str {
        match self {
            Self::StartNow => "startNow",
            Self::Queue => "queue",
            Self::Guide => "guide",
        }
    }
}

/// createSession 的 payload。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateSessionPayload {
    session_id: Option<String>,
    workspace_id: Option<String>,
    first_input: Option<Input>,
    #[serde(default)]
    config: SessionConfig,
}

/// createSession 的 `config`。
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionConfig {
    model_selection: Option<Value>,
    mode: Option<String>,
    plan_enabled: Option<bool>,
    followup_mode: Option<Followup>,
}

/// resolveInteraction 的 payload。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolvePayload {
    interaction_id: String,
    answer: AnswerPayload,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AnswerPayload {
    option_id: Option<String>,
    free_text: Option<String>,
    /// 询问级动作（schema 枚举 accept/decline/cancel）：Question 的放弃走 `decline`。
    action: Option<String>,
    /// 自由对象（schema 只约束是对象）：Question 的作答载荷 `{ answers: {问题文字: 答案} }`。
    content: Option<Value>,
}

/// setFollowupMode 的 payload。
#[derive(Deserialize)]
struct FollowupPayload {
    mode: Followup,
}

/// 解 payload（已经过 schema，失败只会是 schema 与这里的结构不一致）：解不出时按 payload 不合规拒绝。
fn payload<P: DeserializeOwned>(envelope: &Envelope) -> Result<P, Box<Ack>> {
    serde_json::from_value(envelope.payload.clone()).map_err(|error| {
        Box::new(Ack::refused(
            &envelope.command_id,
            Status::Rejected,
            "proto.invalidPayload",
            format!("Invalid {} payload: {error}", envelope.kind),
            0,
        ))
    })
}

/// 内核的回执 → 命令的 ACK：接受是 `accepted`，重复是同一个标成 duplicate，拒绝按 `refused` 给出。
fn ack_of(kernel: KernelAck, accepted: Ack, refused: impl FnOnce(String) -> Ack) -> Ack {
    match kernel {
        KernelAck::Accepted { .. } => accepted,
        KernelAck::Duplicate { .. } => inbox::duplicate(&accepted),
        // 云端提交结果未确认：不能当作拒绝，客户端保留原 ID 再核对（commands/query）。
        KernelAck::OutcomeUnknown { reason } => {
            unknown(&accepted.command_id, reason, accepted.revision_at_decision)
        }
        KernelAck::Rejected { reason, .. } => refused(reason),
    }
}

async fn send(handle: &dyn SessionHandle, id: &str, command: Command) -> KernelAck {
    handle
        .send(CommandEnvelope {
            id: CommandId::new(id),
            command,
        })
        .await
}

fn unsupported(envelope: &Envelope, revision: u64) -> Ack {
    Ack::refused(
        &envelope.command_id,
        Status::Rejected,
        "proto.unsupportedCommand",
        format!("{} is not supported by this agent yet", envelope.kind),
        revision,
    )
}

pub async fn command(server: &Server, params: Value) -> Result<Value, RpcError> {
    let envelope: Envelope = serde_json::from_value(params.clone())
        .map_err(|error| RpcError::invalid_params(format!("Invalid command envelope: {error}")))?;
    let key = inbox::key(envelope.session_id.as_deref(), &envelope.command_id);
    let identity = json!([envelope.kind, envelope.payload, envelope.input_origin]);
    {
        let remembered = server.remembered.lock_unpoisoned();
        if let Some(known) = remembered.get(&key) {
            return Ok(if remembered.matches(&key, &identity) {
                inbox::duplicate(known)
            } else {
                Ack::refused(
                    &envelope.command_id,
                    Status::Rejected,
                    "store.commandConflict",
                    "command ID was already used with different content",
                    known.revision_at_decision,
                )
            }
            .to_value());
        }
    }
    let ack = match Inbound::get().command(&params) {
        Err(message) => Ack::refused(
            &envelope.command_id,
            Status::Rejected,
            "proto.invalidPayload",
            message,
            0,
        ),
        Ok(()) => decide(server, &envelope).await,
    };
    if ack.reason_code.as_deref() == Some("store.outcomeUnknown") {
        // 不能把未确认的提交缓存为失败；客户端保留原 ID，通过 commands/query 核对。
        return Err(RpcError::internal(ack.message.unwrap_or_default())
            .with_data(json!({"outcome": "unknown", "commandId": envelope.command_id})));
    }
    if ack.status != Status::Duplicate {
        server
            .remembered
            .lock_unpoisoned()
            .put(key, ack.clone(), identity);
    }
    // 命令事实（G2）：会话命令照 Node 的格式落库；写失败只记日志，ACK 照常回。
    if let Some(session) = &envelope.session_id
        && ack.is_fact()
        && let session = SessionId::new(session)
        && let Err(error) = server
            .store()
            .put_record(&session, &inbox::fact(&ack))
            .await
    {
        tracing::warn!(event = "protocol.command_fact.failed", error = %error, "writing the command fact failed");
    }
    Ok(ack.to_value())
}

async fn decide(server: &Server, envelope: &Envelope) -> Ack {
    if envelope.kind == "createSession" {
        return create_session(server, envelope).await;
    }
    let Some(session) = envelope.session_id.as_deref() else {
        return Ack::refused(
            &envelope.command_id,
            Status::Rejected,
            "proto.sessionRequired",
            "this command needs a sessionId",
            0,
        );
    };
    let session = SessionId::new(session);
    let live = match server.live(&session).await {
        Ok(live) => live,
        Err(error) => {
            return Ack::refused(
                &envelope.command_id,
                Status::Rejected,
                "proto.sessionNotFound",
                error.message(&session),
                0,
            );
        }
    };
    let (phase, revision) = live.sink.status();
    let handle = live.handle.as_ref();
    match envelope.kind.as_str() {
        "sendText" => send_text(handle, &live.sink, envelope, phase, revision).await,
        "stop" => ack_of(
            send(
                handle,
                &envelope.command_id,
                Command::Interrupt { target: None },
            )
            .await,
            Ack::accepted(&envelope.command_id, revision, None),
            |reason| {
                Ack::refused(
                    &envelope.command_id,
                    Status::Noop,
                    "proto.nothingToStop",
                    reason,
                    revision,
                )
            },
        ),
        "resolveInteraction" => resolve(handle, &live.sink, envelope, revision).await,
        "setFollowupMode" => set_followup(server, handle, &live, envelope).await,
        _ => unsupported(envelope, revision),
    }
}

async fn create_session(server: &Server, envelope: &Envelope) -> Ack {
    let payload: CreateSessionPayload = match payload(envelope) {
        Ok(payload) => payload,
        Err(ack) => return *ack,
    };
    let refused = |message: String| {
        Ack::refused(
            &envelope.command_id,
            Status::Failed,
            "fault.command.createSessionFailed",
            message,
            0,
        )
    };
    let config = &payload.config;
    let first = payload.first_input.unwrap_or_default();
    let id = payload
        .session_id
        .as_deref()
        .map_or_else(inbox::new_session_id, SessionId::new);
    // 会话归哪个工作区（app-protocol.md §15.1，F145）：先登记再建，内核按这个工作区的配置。
    let workspace = payload.workspace_id.as_deref().unwrap_or_default();
    if workspace.is_empty() {
        return refused("createSession needs a workspaceId".to_owned());
    }
    if server.context.route(id.as_str(), workspace).is_err() {
        return refused(format!(
            "Session {} belongs to another workspace",
            id.as_str()
        ));
    }
    let hosted = match server.hosted(workspace).await {
        Ok(hosted) => hosted,
        Err(error) => return refused(error.to_string()),
    };
    let chosen = selection(config.model_selection.as_ref())
        .or_else(|| selection(first.model_selection.as_ref()))
        .unwrap_or_else(|| server.defaults.selection.clone());
    let (permission, plan) =
        mode(config.mode.as_deref(), config.plan_enabled).unwrap_or((hosted.mode, false));
    if let Some(followup) = config.followup_mode {
        server
            .followups
            .lock_unpoisoned()
            .insert(id.clone(), followup);
    }
    let created = hosted
        .kernel
        .create_session(CreateSession {
            id: Some(id.clone()),
            workspace: server.workspace(workspace),
            selection: chosen,
            mode: permission,
            plan,
            persistence: rust_cli_kernel_api::session_api::Persistence::Immediate,
            additional_directories: Vec::new(),
            preferences: Default::default(),
        })
        .await;
    let id = match created {
        Ok(id) => id,
        Err(error) => return refused(error.to_string()),
    };
    let live = match server.live(&id).await {
        Ok(live) => live,
        Err(error) => return refused(error.message(&id)),
    };
    crate::subscribe::announce(&live);
    let mut result = json!({"type": "createSession", "sessionId": id.as_str()});
    if let Some(text) = first.text.clone() {
        live.sink.remember_input(
            &envelope.command_id,
            input_meta(envelope, &first, "startNow", "startNow"),
        );
        let submit = Command::Submit {
            text,
            extras: Default::default(),
            delivery: Delivery::Queue,
            target: None,
        };
        if let KernelAck::Accepted { .. } =
            send(live.handle.as_ref(), &envelope.command_id, submit).await
        {
            result["input"] = json!({"delivery": "startNow", "inputId": envelope.command_id});
        }
    }
    Ack::accepted(&envelope.command_id, 0, Some(result))
}

fn input_meta(
    envelope: &Envelope,
    input: &Input,
    requested: &'static str,
    admitted: &'static str,
) -> InputMeta {
    InputMeta {
        client: envelope.client_id.clone(),
        origin: envelope
            .input_origin
            .clone()
            .or_else(|| input.input_origin.clone()),
        text: input.text.clone().unwrap_or_default(),
        selection: input.model_selection.clone(),
        mode: input.mode.clone(),
        plan: input.plan_enabled,
        admitted_at: 0,
        requested,
        admitted,
    }
}

async fn send_text(
    handle: &dyn SessionHandle,
    live: &crate::live::Live,
    envelope: &Envelope,
    phase: Phase,
    revision: u64,
) -> Ack {
    let input: Input = match payload(envelope) {
        Ok(input) => input,
        Err(ack) => return *ack,
    };
    let command = envelope.command_id.as_str();
    // 这次提交带的模型与模式先作用到会话（同 Node：Submission 带完整的选择）。
    let view = handle.view().await.ok();
    if let Some(chosen) = selection(input.model_selection.as_ref())
        && view.as_ref().is_none_or(|view| view.selection != chosen)
    {
        send(
            handle,
            &format!("{command}:model"),
            Command::SetModel { selection: chosen },
        )
        .await;
    }
    if let Some((permission, plan)) = mode(input.mode.as_deref(), input.plan_enabled) {
        if view.as_ref().is_none_or(|view| view.mode != permission) {
            send(
                handle,
                &format!("{command}:mode"),
                Command::SetMode { mode: permission },
            )
            .await;
        }
        if view.as_ref().is_none_or(|view| view.plan != plan) {
            send(
                handle,
                &format!("{command}:plan"),
                Command::SetPlan { enabled: plan },
            )
            .await;
        }
    }
    let running = phase == Phase::Running;
    let requested = input.requested_delivery;
    let followup = live.followup();
    let (delivery, admitted) = match (requested, running) {
        (Some(Requested::Guide), true) => (Delivery::Steer, "guide"),
        (None, true) if followup == Followup::Guide => (Delivery::Steer, "guide"),
        (_, true) => (Delivery::Queue, "queue"),
        (_, false) => (Delivery::Queue, "startNow"),
    };
    let requested = requested.unwrap_or(Requested::StartNow).as_str();
    live.remember_input(command, input_meta(envelope, &input, requested, admitted));
    let submit = Command::Submit {
        text: input.text.unwrap_or_default(),
        extras: Default::default(),
        delivery,
        target: None,
    };
    let result = json!({"type": "inputAccepted", "delivery": admitted, "inputId": command});
    ack_of(
        send(handle, command, submit).await,
        Ack::accepted(command, revision, Some(result)),
        |reason| {
            Ack::refused(
                command,
                Status::Rejected,
                "guard.inputRejected",
                reason,
                revision,
            )
        },
    )
}

/// `resolveInteraction` 的拒绝原因（两种错误码分开：已解决 vs 应答形状）。
#[derive(Debug, PartialEq)]
enum Refused {
    /// 交互已不在 pending（或视图不可用）：`proto.alreadyResolved`。
    AlreadyResolved,
    /// 应答与待交互的种类对不上（宿主实现错误）：`proto.badAnswer`。
    BadAnswer(&'static str),
}

/// 宿主的应答 → 内核的 [`Answer`]（纯函数：零 I/O，便于单测三类映射与拒绝路径）。
/// 契约 v1（宿主 Heart / x-studio 双端依赖）：
/// - Permission：optionId allowOnce/fullAccess → Allow（不记规则）、allowAlways → Allow（记 suggestions）、
///   其它 → Deny（freeText 当反馈）；
/// - Question：`content.answers`（问题文字 → 答案）→ Answered（annotations/response/followUp/afk 留空）；
///   `action:"decline"` → Declined；两者都没有 → 拒绝（宿主实现错误不伪装成用户拒答）；
/// - PlanApproval：`optionId:"approve"` → Approve{mode: 会话当前权限模式}，其余（含未知 optionId）一律
///   KeepPlanning{feedback: freeText}（宽进，宿主新增枚举不炸会话）；
/// - MCP 的两类不进 pendingInteractions，这条命令回答不了它们。
fn answer_for(
    pending: Option<&InteractionRequest>,
    answer: &AnswerPayload,
    mode: PermissionMode,
) -> Result<Answer, Refused> {
    let Some(request) = pending else {
        return Err(Refused::AlreadyResolved);
    };
    match request {
        InteractionRequest::Permission { suggestions, .. } => {
            let permission = match answer.option_id.as_deref() {
                Some("allowOnce" | "fullAccess") => PermissionAnswer::Allow {
                    remember: Vec::new(),
                },
                Some("allowAlways") => PermissionAnswer::Allow {
                    remember:
                        rust_cli_kernel_api::permission_updates::PermissionUpdate::always_allow(
                            suggestions.clone(),
                        ),
                },
                _ => PermissionAnswer::Deny {
                    feedback: feedback(answer.free_text.as_deref()),
                },
            };
            Ok(Answer::Permission(permission))
        }
        InteractionRequest::Question { .. } => {
            if let Some(answers) = answer
                .content
                .as_ref()
                .and_then(|content| content.get("answers"))
            {
                return Ok(Answer::Question(QuestionAnswer::Answered {
                    answers: question_answers(answers)?,
                    annotations: std::collections::BTreeMap::new(),
                    response: None,
                    follow_up: false,
                    afk_timeout_ms: None,
                }));
            }
            if answer.action.as_deref() == Some("decline") {
                return Ok(Answer::Question(QuestionAnswer::Declined));
            }
            Err(Refused::BadAnswer(
                "question answer needs content.answers or action=decline",
            ))
        }
        InteractionRequest::PlanApproval { .. } => {
            // 宽进：keepPlanning 与未知 optionId 一律退回，宿主新增枚举不炸会话。
            let approval = if answer.option_id.as_deref() == Some("approve") {
                PlanApprovalAnswer::Approve { mode }
            } else {
                PlanApprovalAnswer::KeepPlanning {
                    feedback: feedback(answer.free_text.as_deref()),
                }
            };
            Ok(Answer::PlanApproval(approval))
        }
        InteractionRequest::McpElicitation { .. } | InteractionRequest::McpSampling { .. } => {
            // MCP 的询问不进 pendingInteractions（走 v5 专线），这条命令回答不了它们。
            Err(Refused::BadAnswer(
                "MCP interactions are not answered over resolveInteraction",
            ))
        }
    }
}

/// `content.answers`（问题文字 → 答案字符串）读成 map；形状不对按宿主实现错误拒绝。
fn question_answers(
    answers: &Value,
) -> Result<std::collections::BTreeMap<String, String>, Refused> {
    let Some(entries) = answers.as_object() else {
        return Err(Refused::BadAnswer("content.answers must be an object"));
    };
    entries
        .iter()
        .map(|(question, value)| {
            value
                .as_str()
                .map(|value| (question.clone(), value.to_owned()))
                .ok_or(Refused::BadAnswer("content.answers values must be strings"))
        })
        .collect()
}

/// 用户附带的说明（Permission 的 Deny 与 PlanApproval 的 KeepPlanning 共用）：去空白、空串当没给。
fn feedback(text: Option<&str>) -> Option<String> {
    text.map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// resolveInteraction：把宿主的应答翻成内核 [`Answer`]，三类交互各走一套载荷（契约 v1，见
/// [`answer_for`]）。`schema/inbound.json` 的 answer 是 `{optionId?, freeText?, action?, content?}`
/// 四字段并集，三种载荷都放得下，schema 不动。Permission 的副作用留在这里：fullAccess 先切
/// BypassPermissions 再放行这一次，Deny 走 `live.deny` 投 cancelled。
async fn resolve(
    handle: &dyn SessionHandle,
    live: &crate::live::Live,
    envelope: &Envelope,
    revision: u64,
) -> Ack {
    let resolved: ResolvePayload = match payload(envelope) {
        Ok(resolved) => resolved,
        Err(ack) => return *ack,
    };
    let interaction = resolved.interaction_id.as_str();
    let view = handle.view().await.ok();
    // Approve{mode} 记录当前权限模式（与 SetMode 同源字段）；视图不可用时 pending 也是 None，
    // 会走 alreadyResolved，这里的缺省值用不到。
    let mode = view
        .as_ref()
        .map_or(PermissionMode::Default, |view| view.mode);
    let pending = view.and_then(|view| {
        view.pending
            .into_iter()
            .find(|(id, _)| id.as_str() == interaction)
            .map(|(_, request)| request)
    });
    let answer = match answer_for(pending.as_ref(), &resolved.answer, mode) {
        Ok(answer) => answer,
        Err(Refused::AlreadyResolved) => {
            return Ack::refused(
                &envelope.command_id,
                Status::Noop,
                "proto.alreadyResolved",
                "the interaction is no longer pending",
                revision,
            );
        }
        Err(Refused::BadAnswer(reason)) => {
            return Ack::refused(
                &envelope.command_id,
                Status::Rejected,
                "proto.badAnswer",
                format!("Invalid answer: {reason}"),
                revision,
            );
        }
    };
    // “完全访问”：先把会话切到 yolo（之后不再询问），再放行这一次（只对权限询问）。
    if resolved.answer.option_id.as_deref() == Some("fullAccess")
        && matches!(
            pending.as_ref(),
            Some(InteractionRequest::Permission { .. })
        )
    {
        send(
            handle,
            &format!("{}:mode", envelope.command_id),
            Command::SetMode {
                mode: PermissionMode::BypassPermissions,
            },
        )
        .await;
    }
    // 用户拒绝了这个工具调用：裁决在内核事件之前，结果投成 cancelled（与 Node 相同）。
    if let (
        Some(InteractionRequest::Permission { tool_use, .. }),
        Answer::Permission(PermissionAnswer::Deny { .. }),
    ) = (pending.as_ref(), &answer)
    {
        live.deny(tool_use);
    }
    let command = Command::ResolveInteraction {
        interaction: InteractionId::new(interaction),
        answer,
    };
    // 与 Node 相同：ACK 不带 result（答案已经进了会话，投影随事件更新）。
    ack_of(
        send(handle, &envelope.command_id, command).await,
        Ack::accepted(&envelope.command_id, revision, None),
        |reason| {
            Ack::refused(
                &envelope.command_id,
                Status::Noop,
                "proto.alreadyResolved",
                reason,
                revision,
            )
        },
    )
}

/// setFollowupMode（CAS）：跟进方式是协议保存的配置；裁决用会话 actor 的当前 revision（G1）。
async fn set_followup(
    server: &Server,
    handle: &dyn SessionHandle,
    live: &std::sync::Arc<rust_cli_protocol_core::sessions::Bridged<crate::live::Live>>,
    envelope: &Envelope,
) -> Ack {
    let command = envelope.command_id.as_str();
    let revision = match handle.view().await {
        Ok(view) => view.revision,
        Err(error) => {
            return Ack::refused(
                command,
                Status::Failed,
                "fault.command.sessionUnavailable",
                error.to_string(),
                0,
            );
        }
    };
    let wanted = match payload::<FollowupPayload>(envelope) {
        Ok(chosen) => chosen.mode,
        Err(_) => {
            return Ack::refused(
                command,
                Status::Rejected,
                "proto.invalidPayload",
                "unknown followup mode",
                revision,
            );
        }
    };
    if live.sink.followup() == wanted {
        return Ack::refused(
            command,
            Status::Noop,
            "proto.unchanged",
            "the followup mode is already set",
            revision,
        );
    }
    if envelope.base_revision != Some(revision) {
        return Ack::refused(
            command,
            Status::Stale,
            "proto.staleRevision",
            "the session changed",
            revision,
        );
    }
    if let Some(session) = &envelope.session_id {
        server
            .followups
            .lock_unpoisoned()
            .insert(SessionId::new(session), wanted);
    }
    // 增量在会话的泵任务里发（与内核事件的帧同一个顺序）。
    let sink = live.sink.clone();
    live.run(Box::pin(async move { sink.set_followup(wanted).await }));
    Ack::accepted(command, revision, None)
}

/// `v4/commands/query`：内存表，然后命令事实（G2）；都没有时 unknown。时钟探测带 `clock`。
pub async fn query(server: &Server, params: &Value) -> Result<Value, RpcError> {
    let received = server.context.now();
    let mut results = Vec::new();
    for key in params["commands"].as_array().into_iter().flatten() {
        let session = key["sessionId"].as_str();
        let command = key["commandId"].as_str().unwrap_or_default();
        let known = server
            .remembered
            .lock_unpoisoned()
            .get(&inbox::key(session, command))
            .cloned();
        let known = match (known, session) {
            (Some(ack), _) => Some(ack),
            (None, Some(session)) => server
                .store()
                .records(&SessionId::new(session), inbox::COMMAND_FACT)
                .await
                .ok()
                .and_then(|records| inbox::find_fact(&records, command)),
            (None, None) => None,
        };
        let durable = match session {
            // F145：只读路径用这个会话所在工作区的那一套内核，没有登记时用进程 cwd 那一套（`Server::reader`）。
            Some(session) => match server
                .reader(&SessionId::new(session))
                .input_receipt(&SessionId::new(session), &CommandId::new(command))
                .await
                .map_err(|error| kernel_error(&error))?
            {
                // 输入账本的接纳回执不带结果（`CommandResult::Done`）。
                Some(KernelAck::Accepted { .. }) => Some(Ack::accepted(command, 0, None)),
                Some(KernelAck::Rejected { reason, .. }) => Some(Ack::refused(
                    command,
                    Status::Rejected,
                    "kernel.rejected",
                    reason,
                    0,
                )),
                Some(KernelAck::OutcomeUnknown { reason }) => {
                    return Err(RpcError::internal(reason)
                        .with_data(json!({"outcome": "unknown", "commandId": command})));
                }
                Some(KernelAck::Duplicate { .. }) | None => None,
            },
            None => None,
        };
        let known = durable.or(known);
        results.push(json!({
            "key": {"sessionId": session, "commandId": command},
            "result": known.map_or(json!("unknown"), |ack| ack.to_value()),
        }));
    }
    let mut reply = json!({"results": results});
    if params["clock"] == true {
        reply["clock"] = json!({
            "instanceId": server.instance,
            "receivedAt": received,
            "sentAt": server.context.now(),
        });
    }
    Ok(reply)
}

fn unknown(command: &str, reason: String, revision: u64) -> Ack {
    Ack::refused(
        command,
        Status::Failed,
        "store.outcomeUnknown",
        reason,
        revision,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_cli_kernel_api::ids::ToolUseId;
    use rust_cli_kernel_api::permission::PermissionRule;

    fn answer(
        option_id: Option<&str>,
        free_text: Option<&str>,
        action: Option<&str>,
        content: Option<Value>,
    ) -> AnswerPayload {
        AnswerPayload {
            option_id: option_id.map(str::to_owned),
            free_text: free_text.map(str::to_owned),
            action: action.map(str::to_owned),
            content,
        }
    }

    fn permission() -> InteractionRequest {
        InteractionRequest::Permission {
            tool_use: ToolUseId::new("toolu_1"),
            tool: "Bash".into(),
            input: json!({"command": "ls"}),
            message: "Run `ls`?".into(),
            suggestions: Vec::new(),
            rule_seed: None,
            asked_by: None,
            machine: Default::default(),
            once: false,
        }
    }

    fn question() -> InteractionRequest {
        InteractionRequest::Question {
            tool_use: ToolUseId::new("toolu_2"),
            questions: json!([{"question": "用哪个方案？"}]),
            asked_by: None,
        }
    }

    fn plan_approval() -> InteractionRequest {
        InteractionRequest::PlanApproval {
            tool_use: ToolUseId::new("toolu_3"),
            plan: "# 计划\n1. 落码".into(),
            asked_by: None,
        }
    }

    #[test]
    fn a_missing_pending_interaction_is_already_resolved() {
        let payload = answer(Some("approve"), None, None, None);
        assert_eq!(
            answer_for(None, &payload, PermissionMode::Default),
            Err(Refused::AlreadyResolved),
        );
    }

    #[test]
    fn permission_answers_keep_the_existing_mapping() {
        let request = permission();
        assert_eq!(
            answer_for(
                Some(&request),
                &answer(Some("allowOnce"), None, None, None),
                PermissionMode::Default,
            ),
            Ok(Answer::Permission(PermissionAnswer::Allow {
                remember: Vec::new(),
            })),
        );
        let with_rule = InteractionRequest::Permission {
            tool_use: ToolUseId::new("toolu_1"),
            tool: "Bash".into(),
            input: json!({"command": "ls"}),
            message: "Run `ls`?".into(),
            suggestions: vec![PermissionRule {
                tool: "Bash".into(),
                content: Some("ls".into()),
            }],
            rule_seed: None,
            asked_by: None,
            machine: Default::default(),
            once: false,
        };
        assert!(matches!(
            answer_for(
                Some(&with_rule),
                &answer(Some("allowAlways"), None, None, None),
                PermissionMode::Default,
            ),
            Ok(Answer::Permission(PermissionAnswer::Allow { remember }))
                if remember.len() == 1
        ));
        assert_eq!(
            answer_for(
                Some(&request),
                &answer(None, Some("  不行  "), None, None),
                PermissionMode::Default,
            ),
            Ok(Answer::Permission(PermissionAnswer::Deny {
                feedback: Some("不行".into()),
            })),
        );
    }

    #[test]
    fn a_question_answer_reads_content_answers() {
        let request = question();
        let payload = answer(
            None,
            None,
            None,
            Some(json!({"answers": {"用哪个方案？": "A 方案"}})),
        );
        assert_eq!(
            answer_for(Some(&request), &payload, PermissionMode::Default),
            Ok(Answer::Question(QuestionAnswer::Answered {
                answers: std::iter::once(("用哪个方案？".to_owned(), "A 方案".to_owned()))
                    .collect(),
                annotations: std::collections::BTreeMap::new(),
                response: None,
                follow_up: false,
                afk_timeout_ms: None,
            })),
        );
        assert_eq!(
            answer_for(
                Some(&request),
                &answer(None, None, Some("decline"), None),
                PermissionMode::Default,
            ),
            Ok(Answer::Question(QuestionAnswer::Declined)),
        );
        // 既无 content.answers 也非 decline：拒绝，不伪造 Declined（宿主实现错误要暴露出来）。
        assert_eq!(
            answer_for(
                Some(&request),
                &answer(Some("allowOnce"), None, None, None),
                PermissionMode::Default,
            ),
            Err(Refused::BadAnswer(
                "question answer needs content.answers or action=decline",
            )),
        );
        // content 有但 answers 值不是字符串：按形状错误拒绝。
        assert_eq!(
            answer_for(
                Some(&request),
                &answer(None, None, None, Some(json!({"answers": {"题": 1}}))),
                PermissionMode::Default,
            ),
            Err(Refused::BadAnswer("content.answers values must be strings")),
        );
    }

    #[test]
    fn a_plan_approval_approves_or_falls_back_to_keep_planning() {
        let request = plan_approval();
        assert_eq!(
            answer_for(
                Some(&request),
                &answer(Some("approve"), None, None, None),
                PermissionMode::AcceptEdits,
            ),
            Ok(Answer::PlanApproval(PlanApprovalAnswer::Approve {
                mode: PermissionMode::AcceptEdits,
            })),
        );
        // 未知 optionId 宽进为退回（宿主新增枚举不炸会话）。
        assert_eq!(
            answer_for(
                Some(&request),
                &answer(Some("somethingNew"), Some(" 补一点 "), None, None),
                PermissionMode::Default,
            ),
            Ok(Answer::PlanApproval(PlanApprovalAnswer::KeepPlanning {
                feedback: Some("补一点".into()),
            })),
        );
    }
}
