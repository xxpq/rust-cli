//! 会话级运行上下文（x-studio 池化）：协议 v5 的 `session.create` 可以带会话级的 MCP 服务器与
//! 环境变量，它们不落库、只对当前进程里的这个会话生效。
//!
//! 一个共享的 app-server 进程会服务多个会话（多 chat），而 `~/.zcode/v2/provider_config.json`、
//! 进程环境等是进程级的。会话级的 MCP 服务器（例如 Heart 的网关 `?chatId=` 地址）与会话级的
//! 环境变量（例如 `HEART_TOOLS_*`）因此随 `session.create` 注入；冷打开（会话还在库里、进程
//! 刚重建）时由同一次 `session.create` 重新提供。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 会话级运行上下文。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRuntimeContext {
    /// 会话级 MCP 服务器（node 配置形状的 JSON，每项带 `name`）：只连在当前会话自己的一份里，
    /// 不进内核级的共享连接表。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<Value>,
    /// 会话级环境变量：注入到这个会话执行的 shell 命令（Bash / Monitor）的环境，不写进进程环境。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

impl SessionRuntimeContext {
    pub fn is_empty(&self) -> bool {
        self.mcp_servers.is_empty() && self.env.is_empty()
    }
}
