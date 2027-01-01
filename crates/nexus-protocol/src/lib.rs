//! NexusAgent 协议契约 v2（阶段一：终端自主循环内核）。
//!
//! 仅定义工具契约、会话用量/状态与循环事件流；**不包含任何任务卡、
//! 子任务、依赖图或调度协议**——DAG 类型已随旧底座一并移除。

use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: &str = "v2";

/// 模型隐私层级：本地模型 → BYOK → 平台兜底。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Privacy {
    #[default]
    Local,
    Byok,
    Cloud,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPolicy {
    #[default]
    OnHighRisk,
    Always,
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResultStatus {
    Done,
    Failed,
    Cancelled,
}

impl ResultStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// 会话级预算上限（无符号类型保证非负）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Budget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_micros: Option<u64>,
}

/// 累计用量。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub tokens_in: u64,
    #[serde(default)]
    pub tokens_out: u64,
    #[serde(default)]
    pub cost_micros: u64,
    #[serde(default)]
    pub elapsed_ms: u64,
}

impl Usage {
    /// 累加另一条用量记录（饱和加法，不溢出）。
    pub fn merge(&mut self, other: &Usage) {
        self.tokens_in = self.tokens_in.saturating_add(other.tokens_in);
        self.tokens_out = self.tokens_out.saturating_add(other.tokens_out);
        self.cost_micros = self.cost_micros.saturating_add(other.cost_micros);
        self.elapsed_ms = self.elapsed_ms.saturating_add(other.elapsed_ms);
    }
}

/// 循环事件：终端流式渲染与只追加审计账本共用。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoopEvent {
    pub protocol_version: String,
    pub seq: u64,
    pub ts_ms: i64,
    pub session_id: String,
    pub kind: String,
    #[serde(default)]
    pub payload: serde_json::Value,
}

/// 工具权限声明位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Permission {
    Read,
    Write,
    Exec,
    Network,
}

/// 权限集合（手写位集，不引入外部依赖）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionSet {
    #[serde(default)]
    read: bool,
    #[serde(default)]
    write: bool,
    #[serde(default)]
    exec: bool,
    #[serde(default)]
    network: bool,
}

impl PermissionSet {
    pub const EMPTY: PermissionSet = PermissionSet {
        read: false,
        write: false,
        exec: false,
        network: false,
    };

    pub const ALL: PermissionSet = PermissionSet {
        read: true,
        write: true,
        exec: true,
        network: true,
    };

    pub fn insert(&mut self, permission: Permission) {
        match permission {
            Permission::Read => self.read = true,
            Permission::Write => self.write = true,
            Permission::Exec => self.exec = true,
            Permission::Network => self.network = true,
        }
    }

    pub fn contains(&self, permission: Permission) -> bool {
        match permission {
            Permission::Read => self.read,
            Permission::Write => self.write,
            Permission::Exec => self.exec,
            Permission::Network => self.network,
        }
    }

    pub fn is_empty(&self) -> bool {
        !(self.read || self.write || self.exec || self.network)
    }

    /// `self` 是否被 `other` 包含（门禁判定方向：工具声明 ⊆ 授权集）。
    pub fn subset_of(&self, other: &PermissionSet) -> bool {
        (!self.read || other.read)
            && (!self.write || other.write)
            && (!self.exec || other.exec)
            && (!self.network || other.network)
    }

    pub fn from_permissions(perms: &[Permission]) -> Self {
        let mut set = PermissionSet::EMPTY;
        for p in perms {
            set.insert(*p);
        }
        set
    }
}

/// 工具描述：名称、说明、参数 JSON Schema（描述性子集）、权限声明。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub parameters: serde_json::Value,
    pub permissions: PermissionSet,
}

/// 单次工具调用请求。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub tool: String,
    #[serde(default)]
    pub args: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
}

/// 工具错误信息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolErrorInfo {
    pub code: String,
    pub message: String,
}

/// 工具执行结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ToolErrorInfo>,
}

#[cfg(test)]
mod tool_tests {
    use super::*;

    #[test]
    fn permission_set_semantics() {
        let mut set = PermissionSet::EMPTY;
        assert!(set.is_empty());
        set.insert(Permission::Read);
        assert!(set.contains(Permission::Read));
        assert!(!set.contains(Permission::Write));
        assert!(!set.is_empty());

        let read_write = PermissionSet::from_permissions(&[Permission::Read, Permission::Write]);
        assert!(set.subset_of(&read_write));
        assert!(!read_write.subset_of(&set));
        assert!(PermissionSet::ALL.subset_of(&PermissionSet::ALL));
        assert!(!PermissionSet::ALL.subset_of(&read_write));
    }

    #[test]
    fn permission_set_serde_roundtrip() {
        let set = PermissionSet::from_permissions(&[Permission::Read, Permission::Network]);
        let json = serde_json::to_string(&set).expect("serialize");
        let back: PermissionSet = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(set, back);

        let empty: PermissionSet = serde_json::from_str("{}").expect("empty object");
        assert!(empty.is_empty());
    }

    #[test]
    fn tool_types_roundtrip() {
        let spec = ToolSpec {
            name: "fs_read".into(),
            description: "读取工作区文件".into(),
            parameters: serde_json::json!({"type": "object"}),
            permissions: PermissionSet::from_permissions(&[Permission::Read]),
        };
        assert_eq!(
            spec,
            serde_json::from_str::<ToolSpec>(&serde_json::to_string(&spec).unwrap()).unwrap()
        );

        let call = ToolCall {
            tool: "fs_read".into(),
            args: serde_json::json!({"path": "README.md"}),
            call_id: Some("c1".into()),
        };
        assert_eq!(
            call,
            serde_json::from_str::<ToolCall>(&serde_json::to_string(&call).unwrap()).unwrap()
        );

        let err = ToolResult {
            ok: false,
            output: None,
            error: Some(ToolErrorInfo {
                code: "denied".into(),
                message: "permission 'write' not authorized".into(),
            }),
        };
        assert_eq!(
            err,
            serde_json::from_str::<ToolResult>(&serde_json::to_string(&err).unwrap()).unwrap()
        );
    }
}
