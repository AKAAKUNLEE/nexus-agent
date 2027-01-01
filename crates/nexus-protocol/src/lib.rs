//! NexusAgent 协议契约（TASK-CARD / RESULT-BLOCK / EVENT / TASK-BUNDLE / 工具契约，v1）。
//!
//! 独立协议，不复用任何既有 MCP / orchestrator 格式。
//! 字段变更须升 [`PROTOCOL_VERSION`]，M2 前 v1 冻结。

pub mod bundle;

pub use bundle::{
    BUNDLE_VERSION, BundleAuditEntry, BundleError, BundleSubTask, TaskBundle, bundle_fingerprint,
    validate_bundle,
};

use std::collections::{HashMap, HashSet, VecDeque};

use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: &str = "v1";

#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(String),
    #[error("empty task code")]
    EmptyCode,
    #[error("empty subtask set")]
    EmptyDag,
    #[error("duplicate subtask id: {0}")]
    DuplicateId(String),
    #[error("unknown dependency '{dep}' in subtask '{sub}'")]
    UnknownDependency { sub: String, dep: String },
    #[error("dependency cycle detected: {0}")]
    Cycle(String),
    #[error("invalid budget in subtask '{0}': {1}")]
    InvalidBudget(String, String),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

/// 专职角色白名单。serde 层面即拒绝未知角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Planner,
    Researcher,
    Executor,
    Reviewer,
}

/// 任务级预算。无符号类型保证非负；`validate` 额外拒绝 0 值上限。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Budget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_micros: Option<u64>,
    #[serde(default)]
    pub max_retries: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubTask {
    pub id: String,
    pub role: Role,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub input: String,
    #[serde(default)]
    pub budget: Budget,
}

/// 模型隐私层级：本地模型 → BYOK → 平台兜底。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Privacy {
    #[default]
    Local,
    Byok,
    Cloud,
}

fn default_max_parallel() -> u8 {
    3
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Constraints {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_secs: Option<u64>,
    #[serde(default = "default_max_parallel")]
    pub max_parallel: u8,
    #[serde(default)]
    pub privacy: Privacy,
}

impl Default for Constraints {
    fn default() -> Self {
        Self {
            deadline_secs: None,
            max_parallel: default_max_parallel(),
            privacy: Privacy::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPolicy {
    #[default]
    OnHighRisk,
    Always,
    Never,
}

/// TASK-CARD/v1：一次多智能体协作任务的完整描述。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskCard {
    pub protocol_version: String,
    pub code: String,
    pub goal: String,
    pub dag: Vec<SubTask>,
    #[serde(default)]
    pub constraints: Constraints,
    #[serde(default)]
    pub approval_policy: ApprovalPolicy,
    #[serde(default)]
    pub context_refs: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResultStatus {
    Done,
    Failed,
    Cancelled,
}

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

/// RESULT-BLOCK/v1：单个子任务的执行回报。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResultBlock {
    pub protocol_version: String,
    pub code: String,
    pub status: ResultStatus,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// EVENT/v1：事件流条目，同时供 SSE UI 与审计账本消费。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub protocol_version: String,
    pub seq: u64,
    pub ts_ms: i64,
    pub task_code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtask_id: Option<String>,
    pub kind: String,
    #[serde(default)]
    pub payload: serde_json::Value,
}

// ---------------------------------------------------------------------------
// 工具契约（T5）：权限模型 + ToolSpec / ToolCall / ToolResult
// ---------------------------------------------------------------------------

/// 工具权限声明位（策划案：工具声明 `read/write/exec/network`）。
///
/// 三级归组：只读（∅/Read）、写入（Write）、执行联网（Exec/Network）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Permission {
    Read,
    Write,
    Exec,
    Network,
}

/// 权限集合（手写位集，不引入外部依赖）。
///
/// 门禁语义：工具声明权限 ⊆ 运行时授权集才放行；拒绝由工具层留痕审计。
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
    /// 空集（纯只读以下的最小权限）。
    pub const EMPTY: PermissionSet = PermissionSet {
        read: false,
        write: false,
        exec: false,
        network: false,
    };

    /// 全部四位（测试与"完全授权"场景用）。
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
///
/// `parameters` 仅供 T6 function calling 归一化与 T7 `tools/list` 消费；
/// 参数合法性由各工具执行时手写校验（不引入 schema 校验依赖）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub parameters: serde_json::Value,
    pub permissions: PermissionSet,
}

/// 单次工具调用请求（wire 形态；进程内调用亦复用此类型）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub tool: String,
    #[serde(default)]
    pub args: serde_json::Value,
    /// 调用方关联 id（可选，用于事件/结果配对）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
}

/// 工具错误信息（wire 形态；进程内错误类型见 nexus-tools）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolErrorInfo {
    pub code: String,
    pub message: String,
}

/// 工具执行结果（wire 形态：RPC 响应 / 审计 / 持久化用）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ToolErrorInfo>,
}

/// 反序列化并校验任务卡；版本不符或 DAG 非法均返回 [`ProtocolError`]。
pub fn parse_task_card(json: &str) -> Result<TaskCard, ProtocolError> {
    let card: TaskCard = serde_json::from_str(json)?;
    validate(&card)?;
    Ok(card)
}

/// 校验任务卡：版本、编码、DAG 非空、id 唯一、依赖存在、无环、预算合法。
///
/// 环检测采用 Kahn 拓扑排序；角色白名单由 [`Role`] 的 serde 派生保证。
pub fn validate(card: &TaskCard) -> Result<(), ProtocolError> {
    if card.protocol_version != PROTOCOL_VERSION {
        return Err(ProtocolError::UnsupportedVersion(
            card.protocol_version.clone(),
        ));
    }
    if card.code.trim().is_empty() {
        return Err(ProtocolError::EmptyCode);
    }
    if card.dag.is_empty() {
        return Err(ProtocolError::EmptyDag);
    }

    let mut ids: HashSet<&str> = HashSet::with_capacity(card.dag.len());
    for st in &card.dag {
        if st.id.trim().is_empty() {
            return Err(ProtocolError::DuplicateId(String::new()));
        }
        if !ids.insert(st.id.as_str()) {
            return Err(ProtocolError::DuplicateId(st.id.clone()));
        }
    }

    for st in &card.dag {
        for dep in &st.depends_on {
            if dep == &st.id {
                return Err(ProtocolError::Cycle(format!(
                    "self-dependency on {}",
                    st.id
                )));
            }
            if !ids.contains(dep.as_str()) {
                return Err(ProtocolError::UnknownDependency {
                    sub: st.id.clone(),
                    dep: dep.clone(),
                });
            }
        }
        if st.budget.max_tokens == Some(0) {
            return Err(ProtocolError::InvalidBudget(
                st.id.clone(),
                "max_tokens must be greater than 0".into(),
            ));
        }
        if st.budget.max_cost_micros == Some(0) {
            return Err(ProtocolError::InvalidBudget(
                st.id.clone(),
                "max_cost_micros must be greater than 0".into(),
            ));
        }
    }

    // Kahn 拓扑排序检测环
    let mut indegree: HashMap<&str, usize> = HashMap::with_capacity(card.dag.len());
    let mut adjacency: HashMap<&str, Vec<&str>> = HashMap::with_capacity(card.dag.len());
    for st in &card.dag {
        indegree.entry(st.id.as_str()).or_insert(0);
        for dep in &st.depends_on {
            *indegree.entry(st.id.as_str()).or_insert(0) += 1;
            adjacency
                .entry(dep.as_str())
                .or_default()
                .push(st.id.as_str());
        }
    }
    let mut queue: VecDeque<&str> = indegree
        .iter()
        .filter(|(_, deg)| **deg == 0)
        .map(|(id, _)| *id)
        .collect();
    let mut processed = 0usize;
    while let Some(node) = queue.pop_front() {
        processed += 1;
        if let Some(children) = adjacency.get(node) {
            for child in children {
                let deg = indegree.get_mut(child).expect("indegree map is complete");
                *deg -= 1;
                if *deg == 0 {
                    queue.push_back(child);
                }
            }
        }
    }
    if processed != card.dag.len() {
        return Err(ProtocolError::Cycle(
            "subtask dependency cycle detected".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tool_tests {
    use super::*;

    /// ⑳a PermissionSet 语义：插入/包含/空集/子集判定（门禁方向）。
    #[test]
    fn test20a_permission_set_semantics() {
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
        assert!(PermissionSet::EMPTY.subset_of(&set));
    }

    /// ⑳b PermissionSet serde：roundtrip + 缺省字段容忍（旧配置兼容）。
    #[test]
    fn test20b_permission_set_serde_roundtrip() {
        let set = PermissionSet::from_permissions(&[Permission::Read, Permission::Network]);
        let json = serde_json::to_string(&set).expect("serialize");
        let back: PermissionSet = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(set, back);

        let empty: PermissionSet = serde_json::from_str("{}").expect("empty object");
        assert!(empty.is_empty());
        assert_eq!(empty, PermissionSet::default());
    }

    /// ⑳c 工具契约类型 JSON roundtrip（与 tests/protocol.rs 预埋的
    /// `tool_call` 事件 payload 形态 `{"tool":..., "ok":...}` 一致）。
    #[test]
    fn test20c_tool_types_roundtrip() {
        let spec = ToolSpec {
            name: "fs_read".into(),
            description: "读取工作区文件或目录列表".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"path": {"type": "string"}}
            }),
            permissions: PermissionSet::from_permissions(&[Permission::Read]),
        };
        let round: ToolSpec =
            serde_json::from_str(&serde_json::to_string(&spec).expect("ser")).expect("de");
        assert_eq!(spec, round);

        let call = ToolCall {
            tool: "http_fetch".into(),
            args: serde_json::json!({"url": "http://127.0.0.1:8080/x"}),
            call_id: Some("c1".into()),
        };
        let round: ToolCall =
            serde_json::from_str(&serde_json::to_string(&call).expect("ser")).expect("de");
        assert_eq!(call, round);

        let ok = ToolResult {
            ok: true,
            output: Some(serde_json::json!({"status": 200, "body": "hi"})),
            error: None,
        };
        let round: ToolResult =
            serde_json::from_str(&serde_json::to_string(&ok).expect("ser")).expect("de");
        assert_eq!(ok, round);

        let err = ToolResult {
            ok: false,
            output: None,
            error: Some(ToolErrorInfo {
                code: "denied".into(),
                message: "permission 'write' not authorized".into(),
            }),
        };
        let round: ToolResult =
            serde_json::from_str(&serde_json::to_string(&err).expect("ser")).expect("de");
        assert_eq!(err, round);
    }
}
