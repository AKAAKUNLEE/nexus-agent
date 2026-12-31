//! NexusAgent 编排内核（T3）：DAG 调度器。
//!
//! 设计要点：
//! - std scoped threads + mpsc，无 tokio 依赖（T4 引入异步时 executor trait 是天然边界）；
//! - 认领走数据库 CAS（`Store::claim_subtask`），双调度器/重启续跑均不重复执行；
//! - 永久失败级联取消 pending 后代；可重试失败按指数退避回队。

mod error;
mod executor;
mod graph;
mod scheduler;

pub use error::{CoreError, Result};
pub use executor::{ExecError, SubTaskExecutor, SubTaskOutcome, SubTaskRequest};
pub use scheduler::{CancelRegistry, RunReport, Scheduler, SchedulerConfig};
