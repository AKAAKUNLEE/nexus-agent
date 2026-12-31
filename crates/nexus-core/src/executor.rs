//! 子任务执行器契约：T3 调度器只依赖此 trait，
//! T4（模型调用）/T5（工具执行）/T6（Agent 运行时）各自提供实现注入。

use nexus_protocol::{Role, Usage};
use serde_json::Value;

/// 派发给孩子执行器的一次执行请求。
#[derive(Debug, Clone)]
pub struct SubTaskRequest {
    pub task_code: String,
    pub subtask_id: String,
    pub role: Role,
    pub input: String,
    pub depends_on: Vec<String>,
    /// 本次认领后的尝试序号（1 起）。
    pub attempt: i64,
    /// 上次成功执行留下的检查点快照（断点续跑携带）。
    pub checkpoint: Option<Value>,
    pub now_ms: i64,
}

/// 执行成功产物。`snapshot` 非空时由调度器写为检查点（seq = attempt）。
#[derive(Debug, Clone)]
pub struct SubTaskOutcome {
    pub summary: String,
    pub artifacts: Vec<String>,
    pub usage: Usage,
    pub snapshot: Option<Value>,
}

/// 执行失败。`retryable=true` 且未超 `Budget.max_retries` 时调度器退避重试。
#[derive(Debug, Clone)]
pub struct ExecError {
    pub message: String,
    pub retryable: bool,
}

impl std::fmt::Display for ExecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (retryable={})", self.message, self.retryable)
    }
}

pub trait SubTaskExecutor: Send + Sync {
    fn execute(&self, req: &SubTaskRequest) -> Result<SubTaskOutcome, ExecError>;
}
