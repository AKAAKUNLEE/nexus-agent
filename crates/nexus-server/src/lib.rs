//! NexusAgent 终端壳（阶段一）：唯一入口是 [`engine::Engine`] 装配的终端自主循环内核。

pub mod cli;
pub mod engine;

pub use engine::{Engine, EngineOptions, GateChoice};

/// 包版本（`--version` 与诊断输出共用）。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
