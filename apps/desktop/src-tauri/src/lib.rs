//! NexusAgent 桌面壳（T8）：常驻内核会话 + 环回 HTTP 网关。
//!
//! 壳不做任何编排（策划案 L69 同源约束）——只负责三件事：
//!   1. 内核进程生命周期（[`kernel::KernelSession`]，spawn `nexus-server --mcp`）
//!   2. 环回 HTTP 网关（[`gateway::Gateway`]，前端唯一入口）
//!   3. 端口/token 下发：主窗口 `initialization_script` 在页面加载前注入
//!      `window.__NEXUS_GATEWAY__`，前端纯 `fetch`、不依赖 Tauri API 与权限。

mod gateway;
mod kernel;

pub fn run() {
    // 1. 常驻内核会话（解析顺序见 kernel 模块文档）。
    let session = kernel::KernelSession::launch().expect("failed to launch nexus-server kernel");

    // 2. 环回网关：dev 固定端口（Vite 代理回退），release 随机端口 + token。
    let mut gateway = gateway::Gateway::start(session.clone(), gateway::GatewayConfig::for_build())
        .expect("failed to start loopback gateway");

    // 3. 端口/token 注入前端（先于任何页面脚本执行）。
    let script = format!(
        "window.__NEXUS_GATEWAY__ = {{\"port\": {}, \"token\": \"{}\"}};",
        gateway.port(),
        gateway.token()
    );

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .setup(move |app| {
            // 主窗口在代码中创建：`initialization_script` 只在
            // `WebviewWindowBuilder` 上提供（Builder 级没有），故窗口
            // 定义不放 tauri.conf.json（conf 中 windows 留空）。
            tauri::WebviewWindowBuilder::new(
                app,
                "main",
                tauri::WebviewUrl::App("index.html".into()),
            )
            .title("NexusAgent")
            .inner_size(1280.0, 800.0)
            .min_inner_size(900.0, 600.0)
            .initialization_script(script.as_str())
            .build()?;
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(move |_handle, event| {
            // 退出时收线：先停网关，再优雅关闭内核（内核应答 shutdown 后自退）。
            if matches!(event, tauri::RunEvent::Exit) {
                gateway.stop();
                session.shutdown();
            }
        });
}
