//! NexusAgent 统一入口（T7）：CLI + MCP Server 壳。
//!
//! 用法：
//!   nexus-server --version           打印版本
//!   nexus-server mcp | --mcp         启动 stdio MCP Server（JSON-RPC 2.0，stdout 只走协议）
//!   nexus-server run --card FILE     执行任务卡（TASK-CARD/v1），RESULT-BLOCK → stdout
//!   nexus-server status CODE         查询任务状态与子任务明细
//!   nexus-server audit CODE          查询审计账本（--kind KIND --limit N）
//!   nexus-server tools               列出内置工具
//!   nexus-server --serve [--host ..] [--port ..]   启动本地 Web 服务（REST + SSE + SPA）
//!   nexus-server --cloud [--host ..] [--port ..]   启动云端服务（同壳，默认 0.0.0.0 + 强制 token）
//!   nexus-server bundle export CODE [--out FILE]   导出 TASK-BUNDLE/v1
//!
//! 协议实现见 [`nexus_server::mcp`]，子命令见 [`nexus_server::cli`]，
//! HTTP 壳见 [`nexus_server::serve`]，能力装配见 [`nexus_server::engine`]。

use nexus_server::{VERSION, backup, cli, doctor, engine, mcp, serve};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") | Some("-V") => println!("nexus-server {VERSION}"),
        // `--mcp` 兼容旧命令行（Tauri 壳 spike 现成用法）。
        Some("--mcp") | Some("mcp") => serve_mcp(),
        Some("--serve") | Some("serve") => {
            std::process::exit(serve::dispatch(&args[1..], "local-web"));
        }
        Some("--cloud") | Some("cloud") => {
            std::process::exit(serve::dispatch(&args[1..], "cloud"));
        }
        Some("backup") | Some("restore") | Some("gc") => {
            std::process::exit(backup::dispatch(&args));
        }
        Some("doctor") => {
            std::process::exit(doctor::dispatch(&args[1..]));
        }
        _ => std::process::exit(cli::dispatch(&args)),
    }
}

/// MCP 壳：便携默认装配 + ChannelGate 审批通道，交 [`mcp::serve`] 主循环。
///
/// 装配失败不猝死：降级服务（握手/工具清单可用，任务类工具回明确原因），
/// 壳层不会因一份缺失的 `Config/model.toml` 失去整个内核会话。
fn serve_mcp() {
    let options = engine::EngineOptions::portable_defaults();
    match engine::open_with_channel_gate(&options) {
        Ok(engine) => {
            // 重启恢复：上一进程遗留的待决审批按 fail-safe 结清为拒绝。
            // 提示走 stderr——stdout 只走协议帧。
            let recovered = engine.recover_pending_approvals();
            if recovered > 0 {
                eprintln!("recovered {recovered} stale approval(s): denied fail-safe");
            }
            mcp::serve(engine);
        }
        Err(err) => {
            eprintln!("engine init failed: {err}");
            mcp::serve_degraded(err.to_string());
        }
    }
}
