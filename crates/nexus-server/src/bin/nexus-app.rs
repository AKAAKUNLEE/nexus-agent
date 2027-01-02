//! 无控制台 GUI 可执行入口：双击直接打开桌面工作台，不弹小黑窗。
//!
//! 不传参数时默认以低内存紧凑模式启动 `desktop` 工作台；
//! 传参数时透传给 `nexus-server` 子命令（便于诊断、MCP/IDE 桥接等场景）。
#![cfg_attr(windows, windows_subsystem = "windows")]

use nexus_server::{VERSION, cli};

#[cfg(windows)]
#[link(name = "user32")]
unsafe extern "system" {
    fn MessageBoxW(hwnd: isize, text: *const u16, caption: *const u16, u_type: u32) -> i32;
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        args = vec!["desktop".to_owned(), "--compact".to_owned()];
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        alert(&format!("NexusAgent {VERSION}"));
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        alert(
            "NexusAgent 桌面应用：双击直接打开工作台（无控制台窗口）。\n\
             支持透传 nexus-server 的子命令与参数，例如 --version / doctor / desktop --port 9000。",
        );
        return;
    }
    let code = cli::dispatch(&args);
    if code != 0 {
        alert(&format!(
            "NexusAgent 启动失败（退出码 {code}）。\n\
             请检查 Config/model.toml 与端口占用；命令行运行 nexus-server.exe 查看详细错误。"
        ));
    }
    std::process::exit(code);
}

#[cfg(windows)]
fn alert(message: &str) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = OsStr::new(message).encode_wide().chain(Some(0)).collect();
    let caption: Vec<u16> = OsStr::new("NexusAgent").encode_wide().chain(Some(0)).collect();
    unsafe {
        MessageBoxW(0, wide.as_ptr(), caption.as_ptr(), 0x40);
    }
}

#[cfg(not(windows))]
fn alert(message: &str) {
    eprintln!("{message}");
}
