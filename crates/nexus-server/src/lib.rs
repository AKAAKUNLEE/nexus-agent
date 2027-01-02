//! NexusAgent 终端壳 + 多形态工作台 + IDE 原生桥 + 企业级治理（阶段三）：
//! 唯一入口是 [`engine::Engine`] 装配的终端自主循环内核。

pub mod cli;
pub mod editor;
pub mod engine;
pub mod ide;
pub mod mcp;
pub mod terminal;
pub mod web;
pub mod workbench;

pub use editor::{EditorService, FileContent, FileEntry};
pub use engine::{Engine, EngineOptions, GateChoice};
pub use terminal::{SHELLS as TERMINAL_SHELLS, TerminalManager};
pub use workbench::{AssistantMode, StartRequest, Workbench};

/// 包版本（`--version` 与诊断输出共用）。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
