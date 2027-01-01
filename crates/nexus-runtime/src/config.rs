//! 运行时循环配置（阶段一）。

use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    /// 工作区根目录（工具沙箱挂载根；相对路径按进程 cwd 解析）。
    pub workspace_root: PathBuf,
    /// 单次 turn 内的最大模型工具调用轮数（防失控循环）。
    pub max_tool_rounds: usize,
    /// 上下文预算（字符启发式；token≈chars/4，不引入分词器依赖）。
    pub max_context_chars: usize,
    /// 终答摘要长度上限（超出截断）。
    pub max_summary_chars: usize,
    /// 审批等待超时。
    pub approval_timeout: Duration,
    /// 验证命令超时（构建/测试可能较慢）。
    pub verify_timeout: Duration,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            workspace_root: PathBuf::from("."),
            max_tool_rounds: 12,
            max_context_chars: 32_000,
            max_summary_chars: 8_000,
            approval_timeout: Duration::from_secs(300),
            verify_timeout: Duration::from_secs(600),
        }
    }
}
