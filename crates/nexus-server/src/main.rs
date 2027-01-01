//! NexusAgent 阶段一统一入口：Claude Code 式终端自主循环内核。

use nexus_server::{VERSION, cli};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "--version" || a == "-V") {
        println!("nexus-server {VERSION}");
        return;
    }
    std::process::exit(cli::dispatch(&args));
}
