//! 插件宿主测试：正常生命周期 / manifest 白名单越权拒绝 / RPC 超时树杀 /
//! 非法 stdout → Plugin 错误 / stderr 噪声不破坏协议 / manifest 校验 / ToolHost 集成。
//!
//! mock 插件为 `src/bin/mock_plugin.rs`（cargo 经 `CARGO_BIN_EXE_mock_plugin` 定位）。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nexus_protocol::ToolCall;
use nexus_tools::{
    HostConfig, PluginManifest, ToolContext, ToolErrorKind, ToolHost, ToolRegistry, plugin_tools,
};
use serde_json::json;

fn mock_plugin_path() -> String {
    std::env::var("CARGO_BIN_EXE_mock_plugin")
        .expect("CARGO_BIN_EXE_mock_plugin must be set by cargo when running integration tests")
}

/// 构造 manifest JSON：授予全部权限（最小授权校验的上限），声明指定工具名。
fn manifest_json(tool_names: &[&str]) -> String {
    let tools: Vec<serde_json::Value> = tool_names
        .iter()
        .map(|n| json!({"name": n, "description": format!("{n} tool"), "permissions": {}}))
        .collect();
    json!({
        "name": "test-plugin",
        "version": "0.1.0",
        "permissions": {"read": true, "write": true, "exec": true, "network": true},
        "command": [mock_plugin_path()],
        "tools": tools,
    })
    .to_string()
}

fn spawn(
    tool_names: &[&str],
    rpc_timeout: Duration,
    env: &[(&str, &str)],
) -> nexus_tools::PluginHost {
    let manifest =
        PluginManifest::from_json_str(&manifest_json(tool_names)).expect("valid manifest");
    nexus_tools::PluginHost::spawn_with_env(manifest, rpc_timeout, env).expect("spawn mock plugin")
}

#[test]
fn normal_lifecycle() {
    let mut host = spawn(&["echo", "slow"], Duration::from_secs(10), &[]);
    let init = host.initialize().expect("initialize");
    assert_eq!(init["name"], "mock-plugin");

    let tools = host.list_tools().expect("list_tools");
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert!(names.contains(&"echo"));
    assert!(names.contains(&"slow"));

    let out = host
        .call_tool("echo", json!({"msg": "hi"}))
        .expect("call echo");
    assert_eq!(out["echoed"]["msg"], "hi");

    host.shutdown().expect("shutdown");
}

#[test]
fn whitelist_rejects_undeclared_tool() {
    // manifest 仅声明 echo；slow 存在于插件但未被清单授权 → 宿主层拒绝（不转发）。
    let mut host = spawn(&["echo"], Duration::from_secs(10), &[]);
    host.initialize().expect("initialize");
    let err = host.call_tool("slow", json!({})).unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::Denied);
    assert!(err.message.contains("not declared"));
    host.shutdown().expect("shutdown");
}

#[test]
fn rpc_timeout_kills_plugin() {
    // slow 工具睡 30s；RPC 超时 500ms → Timeout + 进程树终止。
    let mut host = spawn(&["echo", "slow"], Duration::from_millis(500), &[]);
    host.initialize().expect("initialize");
    let start = Instant::now();
    let err = host.call_tool("slow", json!({})).unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::Timeout);
    // 超时应快速返回（~500ms + 树杀收尾），远小于 30s。
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[test]
fn malformed_stdout_is_plugin_error() {
    let mut host = spawn(
        &["echo"],
        Duration::from_secs(10),
        &[("MOCK_PLUGIN_MALFORMED", "1")],
    );
    let err = host.initialize().unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::Plugin);
    assert!(err.message.contains("malformed"));
}

#[test]
fn stderr_noise_does_not_break_protocol() {
    let mut host = spawn(
        &["echo"],
        Duration::from_secs(10),
        &[("MOCK_PLUGIN_STDERR_NOISE", "1")],
    );
    host.initialize().expect("initialize with stderr noise");
    let out = host
        .call_tool("echo", json!({"v": 1}))
        .expect("call still works");
    assert_eq!(out["echoed"]["v"], 1);
    host.shutdown().expect("shutdown");
}

#[test]
fn manifest_validation_rejects_bad_shapes() {
    // 空 command
    let bad = json!({"name":"p","version":"1","permissions":{},"command":[],
        "tools":[{"name":"a","permissions":{}}]});
    assert!(PluginManifest::from_json_str(&bad.to_string()).is_err());
    // 空 tools
    let bad = json!({"name":"p","version":"1","permissions":{},"command":["x"],"tools":[]});
    assert!(PluginManifest::from_json_str(&bad.to_string()).is_err());
    // 重复工具名
    let bad = json!({"name":"p","version":"1","permissions":{"read":true},"command":["x"],
        "tools":[{"name":"a","permissions":{}},{"name":"a","permissions":{}}]});
    assert!(PluginManifest::from_json_str(&bad.to_string()).is_err());
    // 工具权限超出插件授权（最小授权违规）
    let bad = json!({"name":"p","version":"1","permissions":{"read":true},"command":["x"],
        "tools":[{"name":"a","permissions":{"write":true}}]});
    assert!(PluginManifest::from_json_str(&bad.to_string()).is_err());
}

#[test]
fn plugin_tool_integrates_with_tool_host() {
    // 插件工具注册进 ToolRegistry，经 ToolHost 门禁 + 执行（端到端集成）。
    let mut host = spawn(&["echo"], Duration::from_secs(10), &[]);
    host.initialize().expect("initialize");
    let specs = host.manifest().tools.clone();
    let arc_host = Arc::new(Mutex::new(host));
    let tools = plugin_tools(&specs, arc_host.clone());
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].spec().name, "echo");

    let mut registry = ToolRegistry::new();
    for t in tools {
        registry.register(t).expect("register plugin tool");
    }
    let tool_host = ToolHost::with_registry(registry, HostConfig::default());

    // echo 工具权限集为空：任意授权（含空）放行。
    let ctx = ToolContext::new(std::env::temp_dir(), "PLUGIN-INT");
    let call = ToolCall {
        tool: "echo".into(),
        args: json!({"k": "v"}),
        call_id: None,
    };
    let out = tool_host
        .execute(&call, &ctx)
        .expect("plugin tool via ToolHost");
    assert_eq!(out["echoed"]["k"], "v");
}
