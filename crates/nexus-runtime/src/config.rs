//! Runtime 配置。

use std::path::PathBuf;
use std::time::Duration;

/// runtime 装配配置（T7/T8 壳层构造时注入）。
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    /// 工作区根目录（工具沙箱挂载根；相对路径按进程 cwd 解析）。
    pub workspace_root: PathBuf,
    /// 单子任务 agent 循环的最大工具轮数（防失控循环）。
    pub max_tool_rounds: usize,
    /// 上下文预算（字符启发式；token≈chars/4，不引入分词器依赖）。
    pub max_context_chars: usize,
    /// 子任务终答摘要长度上限（超出截断）。
    pub max_summary_chars: usize,
    /// [`ChannelGate`](crate::approval::ChannelGate) 默认等待超时。
    pub approval_timeout: Duration,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            workspace_root: PathBuf::from("."),
            max_tool_rounds: 8,
            max_context_chars: 24_000,
            max_summary_chars: 4_000,
            approval_timeout: Duration::from_secs(300),
        }
    }
}
