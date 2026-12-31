//! NexusAgent 服务端壳（T7）：统一 RPC 客户端入口。
//!
//! 同源约束（策划案 L69）：CLI 与 MCP Server 两种壳复用同一 [`engine::Engine`]，
//! 编排/审批/审计逻辑一律下沉 runtime，壳层只做传输与呈现。
//!
//! - [`engine`]：Store / Router / ToolHost / Runtime 一次装配；
//! - [`mcp`]：stdio JSON-RPC 2.0 MCP Server（任务级工具面 + 审批通道）；
//! - [`cli`]：命令行子命令（run / status / audit / tools / bundle）；
//! - [`serve`]：本地 Web / 云端 HTTP 服务壳（REST + EVENT/v1 SSE + SPA 静态托管）。

pub mod alerts;
pub mod backup;
pub mod cli;
pub mod doctor;
pub mod engine;
pub mod mcp;
pub mod serve;

pub use engine::{Engine, EngineOptions};

/// 包版本（`--version` 与 MCP `serverInfo` 共用）。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
