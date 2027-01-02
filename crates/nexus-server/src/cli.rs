//! Claude Code 式终端壳 + WorkBuddy 式多形态外壳（阶段二）。
//!
//! 子命令：
//!   nexus-server                      进入交互式终端（`/exit` `/clear` `/compact` `/help`）
//!   nexus-server run --goal TEXT      单次自主循环（流式事件 + 证据复核）
//!   nexus-server mcp                  stdio MCP Server（JSON-RPC 2.0）
//!   nexus-server serve [--port N]     本地 Web 任务工作台
//!   nexus-server desktop [--port N]   桌面壳（浏览器 App 模式打开任务工作台）
//!   nexus-server sessions             任务工作台会话列表 / 状态
//!   nexus-server cancel --session ID  请求取消会话
//!   nexus-server approve --code CODE  批准一条待决审批
//!   nexus-server deny --code CODE     拒绝一条待决审批
//!   nexus-server audit [--session ID] [--kind K] [--limit N]
//!   nexus-server transcript --session ID [--limit N]
//!   nexus-server clear --session ID
//!   nexus-server approvals            待决审批
//!   nexus-server tools                内置工具清单
//!   nexus-server doctor               配置与 provider 诊断
//!
//! 输出约定：`--json` 下事件以 NDJSON 逐条输出到 stdout，最后一行为最终
//! `LoopOutcome` JSON；默认模式把模型文本与进度直接渲染到终端，审批提示走 stderr。
//! 退出码：`0` Done；`1` Failed/Cancelled；`2` 用法或装配错误。

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;

use nexus_protocol::{ApprovalPolicy, Budget, LoopEvent, Privacy, ResultStatus};
use nexus_runtime::{LoopOptions, LoopOutcome};
use serde_json::{Value, json};

use crate::engine::{Engine, EngineOptions, GateChoice};
use crate::workbench::{ApprovalDecisionRequest, AssistantMode, Workbench};

const VALUE_FLAGS: &[&str] = &[
    "goal",
    "workspace",
    "db",
    "config",
    "privacy",
    "approval",
    "mode",
    "gate",
    "verify",
    "shell-allow",
    "budget-tokens",
    "budget-cost-micros",
    "model",
    "max-tool-rounds",
    "session",
    "limit",
    "kind",
    "verify-timeout",
    "approval-timeout",
    "host",
    "port",
    "code",
    "actor",
    "reason",
    "tenant",
    "name",
    "token",
    "role",
    "path",
    "status",
    "sessions-per-day",
    "tokens-per-day",
    "cost-per-day",
    "output",
];
const BOOL_FLAGS: &[&str] = &[
    "yes",
    "json",
    "resume",
    "help",
    "version",
    "no-open",
    "approve",
    "deny",
    "multi-tenant",
    "compact",
];
const DEFAULT_LIMIT: i64 = 200;
const MAX_LIMIT: i64 = 2_000;

struct Parsed {
    positionals: Vec<String>,
    opts: Vec<(String, Option<String>)>,
}

impl Parsed {
    fn has(&self, name: &str) -> bool {
        self.opts.iter().any(|(k, _)| k == name)
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.opts
            .iter()
            .find(|(k, _)| k == name)
            .and_then(|(_, v)| v.as_deref())
    }

    fn values(&self, name: &str) -> Vec<&str> {
        self.opts
            .iter()
            .filter(|(k, _)| k == name)
            .filter_map(|(_, v)| v.as_deref())
            .collect()
    }

    fn limit(&self) -> Result<i64, String> {
        match self.value("limit") {
            Some(raw) => raw
                .parse::<i64>()
                .map(|v| v.clamp(1, MAX_LIMIT))
                .map_err(|_| format!("invalid --limit: {raw}")),
            None => Ok(DEFAULT_LIMIT),
        }
    }
}

fn parse(args: &[String]) -> Result<Parsed, String> {
    let mut positionals = Vec::new();
    let mut opts = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if let Some(name) = arg.strip_prefix("--") {
            if BOOL_FLAGS.contains(&name) {
                opts.push((name.to_owned(), None));
            } else if VALUE_FLAGS.contains(&name) {
                let value = args
                    .get(i + 1)
                    .filter(|v| !v.starts_with("--"))
                    .ok_or_else(|| format!("--{name} requires a value"))?;
                opts.push((name.to_owned(), Some(value.clone())));
                i += 1;
            } else {
                return Err(format!("unknown option: --{name}"));
            }
        } else {
            positionals.push(arg.to_owned());
        }
        i += 1;
    }
    Ok(Parsed { positionals, opts })
}

/// 子命令分发；返回进程退出码。
pub fn dispatch(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("-h") | Some("--help") | Some("help") => {
            usage();
            0
        }
        Some("-V") | Some("--version") => {
            println!("nexus-server {}", crate::VERSION);
            0
        }
        Some("run") => cmd_run(&args[1..]),
        Some("mcp") => cmd_mcp(&args[1..]),
        Some("ide") => cmd_ide(&args[1..]),
        Some("serve") => cmd_serve(&args[1..], false),
        Some("desktop") => cmd_serve(&args[1..], true),
        Some("sessions") => cmd_sessions(&args[1..]),
        Some("cancel") => cmd_cancel(&args[1..]),
        Some("approve") => cmd_decide(&args[1..], true),
        Some("deny") => cmd_decide(&args[1..], false),
        Some("audit") => cmd_audit(&args[1..]),
        Some("transcript") => cmd_transcript(&args[1..]),
        Some("clear") => cmd_clear(&args[1..]),
        Some("approvals") => cmd_approvals(&args[1..]),
        Some("tools") => cmd_tools(),
        Some("doctor") => cmd_doctor(&args[1..]),
        Some("tenant") | Some("token") | Some("quota") | Some("backup") | Some("restore")
        | Some("compliance") => cmd_governance(args),
        Some("repl") | Some("chat") | None => cmd_repl(args),
        Some(other) => {
            eprintln!("unknown command: {other}");
            usage();
            2
        }
    }
}

fn build_options(parsed: &Parsed) -> Result<EngineOptions, String> {
    let mut options = EngineOptions::portable_defaults();
    if let Some(v) = parsed.value("workspace") {
        options.workspace_root = PathBuf::from(v);
    }
    if let Some(v) = parsed.value("db") {
        options.db_path = PathBuf::from(v);
    }
    if let Some(v) = parsed.value("config") {
        options.config_path = PathBuf::from(v);
    }
    let allows = parsed.values("shell-allow");
    if !allows.is_empty() {
        options.shell_whitelist = allows
            .into_iter()
            .flat_map(|s| s.split(','))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
    }
    options.approval_policy = match parsed.value("approval") {
        Some("never") => ApprovalPolicy::Never,
        Some("always") => ApprovalPolicy::Always,
        Some("on-high-risk") | None => ApprovalPolicy::OnHighRisk,
        Some(other) => return Err(format!("invalid --approval: {other}")),
    };
    options.privacy = match parsed.value("privacy") {
        Some("local") | None => Privacy::Local,
        Some("byok") => Privacy::Byok,
        Some("cloud") => Privacy::Cloud,
        Some(other) => return Err(format!("invalid --privacy: {other}")),
    };
    options.model = parsed.value("model").map(str::to_owned);
    options.gate = if parsed.has("yes") {
        GateChoice::AutoApprove
    } else if let Some(raw) = parsed.value("gate") {
        GateChoice::parse(raw).ok_or_else(|| format!("invalid --gate: {raw}"))?
    } else {
        GateChoice::Tty
    };
    if let Some(raw) = parsed.value("max-tool-rounds") {
        options.max_tool_rounds = raw
            .parse::<usize>()
            .map_err(|_| format!("invalid --max-tool-rounds: {raw}"))?
            .clamp(1, 100);
    }
    if let Some(raw) = parsed.value("verify-timeout") {
        options.verify_timeout = std::time::Duration::from_secs(
            raw.parse::<u64>()
                .map_err(|_| format!("invalid --verify-timeout: {raw}"))?
                .clamp(1, 7200),
        );
    }
    if let Some(raw) = parsed.value("approval-timeout") {
        options.approval_timeout = std::time::Duration::from_secs(
            raw.parse::<u64>()
                .map_err(|_| format!("invalid --approval-timeout: {raw}"))?
                .clamp(1, 7200),
        );
    }
    if parsed.has("compact") {
        options.compact = true;
        options.max_context_chars = options.max_context_chars.min(16_000);
        options.max_tool_rounds = options.max_tool_rounds.min(8);
    }
    Ok(options)
}

fn build_loop_options(parsed: &Parsed) -> Result<LoopOptions, String> {
    let goal = parsed
        .value("goal")
        .or_else(|| parsed.positionals.first().map(String::as_str))
        .ok_or_else(|| "run requires --goal TEXT".to_owned())?;
    let mut options = LoopOptions::new(goal);
    if let Some(id) = parsed.value("session") {
        options.session_id = id.to_owned();
    }
    options.privacy = match parsed.value("privacy") {
        Some("local") | None => Privacy::Local,
        Some("byok") => Privacy::Byok,
        Some("cloud") => Privacy::Cloud,
        Some(other) => return Err(format!("invalid --privacy: {other}")),
    };
    options.approval_policy = match parsed.value("approval") {
        Some("never") => ApprovalPolicy::Never,
        Some("always") => ApprovalPolicy::Always,
        Some("on-high-risk") | None => ApprovalPolicy::OnHighRisk,
        Some(other) => return Err(format!("invalid --approval: {other}")),
    };
    options.model = parsed.value("model").map(str::to_owned);
    options.resume = parsed.has("resume");
    let mode = match parsed.value("mode") {
        None => AssistantMode::Normal,
        Some(raw) => AssistantMode::parse(raw)
            .ok_or_else(|| format!("invalid --mode: {raw} (expected normal|plan|ask)"))?,
    };
    options.authorized = mode.authorized();
    options.mode_directive = Some(mode.directive().to_owned());
    if let Some(v) = parsed.value("verify") {
        options.verify_command = if mode.allows_verify() {
            v.split_whitespace().map(str::to_owned).collect()
        } else {
            Vec::new()
        };
    }
    let mut budget = Budget::default();
    if let Some(v) = parsed.value("budget-tokens") {
        budget.max_tokens = Some(
            v.parse::<u32>()
                .map_err(|_| format!("invalid --budget-tokens: {v}"))?,
        );
    }
    if let Some(v) = parsed.value("budget-cost-micros") {
        budget.max_cost_micros = Some(
            v.parse::<u64>()
                .map_err(|_| format!("invalid --budget-cost-micros: {v}"))?,
        );
    }
    options.budget = budget;
    Ok(options)
}

fn open_engine(parsed: &Parsed) -> Result<Engine, String> {
    let options = build_options(parsed)?;
    Engine::open(&options)
}

fn cmd_run(args: &[String]) -> i32 {
    let parsed = match parse(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let opts = match build_loop_options(&parsed) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let engine = match open_engine(&parsed) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("engine init failed: {e}");
            return 2;
        }
    };
    let (stale_approvals, interrupted) = engine.recover_pending();
    if stale_approvals > 0 || interrupted > 0 {
        eprintln!("[recover] denied {stale_approvals} stale approval(s), failed {interrupted} interrupted session(s) fail-safe");
    }

    let json_mode = parsed.has("json");
    match engine.loop_kernel.run(&opts) {
        Ok(outcome) => {
            render(&outcome, json_mode);
            if outcome.status == ResultStatus::Done { 0 } else { 1 }
        }
        Err(err) => {
            eprintln!("loop failed: {err}");
            1
        }
    }
}

fn cmd_repl(args: &[String]) -> i32 {
    let parsed = match parse(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let engine = match open_engine(&parsed) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("engine init failed: {e}");
            return 2;
        }
    };
    let (stale_approvals, interrupted) = engine.recover_pending();
    if stale_approvals > 0 || interrupted > 0 {
        eprintln!("[recover] denied {stale_approvals} stale approval(s), failed {interrupted} interrupted session(s) fail-safe");
    }
    let mut loop_opts = match build_loop_options(&Parsed {
        positionals: Vec::new(),
        opts: parsed.opts.clone(),
    })
    .or_else(|_| build_loop_options(&Parsed {
        positionals: vec!["interactive".to_owned()],
        opts: parsed.opts.clone(),
    })) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    loop_opts.goal.clear();
    loop_opts.resume = true;
    let session_id = loop_opts.session_id.clone();
    let json_mode = parsed.has("json");

    eprintln!(
        "NexusAgent {} · session {} · workspace {}\n输入目标开始自主循环；/help 查看命令，/exit 退出。",
        crate::VERSION,
        session_id,
        engine.options.workspace_root.display()
    );
    let stdin = std::io::stdin();
    let mut line = String::new();
    loop {
        print!("\n> ");
        let _ = std::io::stdout().flush();
        line.clear();
        match stdin.lock().read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err) => {
                eprintln!("read stdin: {err}");
                return 1;
            }
        }
        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        match input {
            "/exit" | "/quit" | ":q" => break,
            "/help" => {
                eprintln!("/exit 退出 · /clear 清空会话 · /compact 压缩历史 · /session 查看会话号");
                continue;
            }
            "/session" => {
                println!("{session_id}");
                continue;
            }
            "/clear" => match engine.store.clear_transcripts(&session_id) {
                Ok(n) => eprintln!("cleared {n} transcript entries"),
                Err(e) => eprintln!("clear failed: {e}"),
            },
            "/compact" => match engine.loop_kernel.compact(&session_id, 4) {
                Ok(n) => eprintln!("compacted {n} entries"),
                Err(e) => eprintln!("compact failed: {e}"),
            },
            _ => {
                loop_opts.goal = input.to_owned();
                match engine.loop_kernel.run(&loop_opts) {
                    Ok(outcome) => render(&outcome, json_mode),
                    Err(err) => eprintln!("loop failed: {err}"),
                }
            }
        }
    }
    0
}

fn render(outcome: &LoopOutcome, json_mode: bool) {
    if json_mode {
        let mut stdout = std::io::stdout();
        for event in &outcome.events {
            if let Ok(line) = serde_json::to_string(event) {
                let _ = writeln!(stdout, "{line}");
            }
        }
        let _ = writeln!(stdout, "{}", json!({"outcome": outcome}));
        let _ = stdout.flush();
        return;
    }
    for event in &outcome.events {
        render_event(event);
    }
    eprintln!(
        "[done] status={:?} rounds={} self_repairs={} verdict={} exit={:?} usage={:?}",
        outcome.status,
        outcome.rounds,
        outcome.evidence.rounds,
        outcome.evidence.verdict,
        outcome.evidence.exit_code,
        outcome.evidence.usage,
    );
    if !outcome.summary.is_empty() {
        println!("{}", outcome.summary);
    }
}

fn render_event(event: &LoopEvent) {
    let payload = &event.payload;
    match event.kind.as_str() {
        "loop_start" => eprintln!(
            "[loop] session={} privacy={} approval={}",
            event.session_id,
            payload["privacy"].as_str().unwrap_or("-"),
            payload["approval_policy"].as_str().unwrap_or("-"),
        ),
        "model_text" => {
            if let Some(text) = payload["text"].as_str()
                && !text.is_empty()
            {
                println!("{text}");
            }
        }
        "tool_call" => eprintln!(
            "› {} {}",
            payload["tool"].as_str().unwrap_or("?"),
            truncate(&payload["args"].to_string(), 300)
        ),
        "tool_result" => eprintln!(
            "  {} {}",
            if payload["ok"].as_bool().unwrap_or(false) {
                "✓"
            } else {
                "✗"
            },
            truncate(payload["content"].as_str().unwrap_or(""), 300)
        ),
        "approval" => eprintln!(
            "[approval] {} tool={} approved={} actor={}",
            payload["kind"].as_str().unwrap_or("-"),
            payload["tool"].as_str().unwrap_or("-"),
            payload["approved"].as_bool().unwrap_or(false),
            payload["actor"].as_str().unwrap_or("-"),
        ),
        "verification" => eprintln!(
            "[verify] passed={} exit={:?} verdict={}",
            payload["passed"].as_bool().unwrap_or(false),
            payload["exit_code"].as_i64(),
            payload["verdict"].as_str().unwrap_or("-"),
        ),
        "self_repair" => eprintln!("[repair] {}", truncate(&payload.to_string(), 300)),
        "tool_preflight" | "model_error" => {
            eprintln!("[{}] {}", event.kind, truncate(&payload.to_string(), 300))
        }
        "loop_end" => eprintln!("[end] {}", truncate(&payload.to_string(), 300)),
        _ => {}
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        let head: String = s.chars().take(max).collect();
        format!("{head}…")
    }
}

fn open_store(parsed: &Parsed) -> Result<nexus_store::Store, String> {
    let path = parsed
        .value("db")
        .map(PathBuf::from)
        .unwrap_or_else(|| EngineOptions::portable_defaults().db_path);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    nexus_store::Store::open(&path)
        .map_err(|e| format!("open store {}: {e}", path.display()))
}

fn print_json(value: &Value) {
    let mut stdout = std::io::stdout();
    let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    let _ = writeln!(stdout, "{text}");
    let _ = stdout.flush();
}

fn cmd_audit(args: &[String]) -> i32 {
    let parsed = match parse(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let limit = match parsed.limit() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let store = match open_store(&parsed) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    match store.query_audit(parsed.value("session"), parsed.value("kind"), limit) {
        Ok(entries) => {
            print_json(&json!({
                "count": entries.len(),
                "entries": entries.iter().map(|e| json!({
                    "seq": e.seq, "ts_ms": e.ts_ms, "kind": e.kind,
                    "session_id": e.session_id, "actor": e.actor, "payload": e.payload,
                })).collect::<Vec<_>>(),
            }));
            0
        }
        Err(e) => {
            eprintln!("audit query: {e}");
            1
        }
    }
}

fn cmd_transcript(args: &[String]) -> i32 {
    let parsed = match parse(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let Some(session) = parsed.value("session") else {
        eprintln!("transcript requires --session ID");
        return 2;
    };
    let limit = match parsed.limit() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let store = match open_store(&parsed) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    match store.query_transcripts(session, limit) {
        Ok(entries) => {
            print_json(&json!({
                "session_id": session,
                "count": entries.len(),
                "entries": entries.iter().map(|e| json!({
                    "seq": e.seq, "role": e.role, "content": e.content,
                    "tool_calls": e.tool_calls, "tool_call_id": e.tool_call_id, "ts_ms": e.ts_ms,
                })).collect::<Vec<_>>(),
            }));
            0
        }
        Err(e) => {
            eprintln!("transcript query: {e}");
            1
        }
    }
}

fn cmd_clear(args: &[String]) -> i32 {
    let parsed = match parse(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let Some(session) = parsed.value("session") else {
        eprintln!("clear requires --session ID");
        return 2;
    };
    let store = match open_store(&parsed) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    match store.clear_transcripts(session) {
        Ok(n) => {
            print_json(&json!({"session_id": session, "cleared": n}));
            0
        }
        Err(e) => {
            eprintln!("clear failed: {e}");
            1
        }
    }
}

fn cmd_approvals(args: &[String]) -> i32 {
    let parsed = match parse(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let store = match open_store(&parsed) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    match store.list_pending_approvals() {
        Ok(rows) => {
            print_json(&json!({
                "count": rows.len(),
                "approvals": rows.iter().map(|r| json!({
                    "code": r.code, "session_id": r.session_id, "kind": r.kind,
                    "risk": r.risk, "tool": r.tool, "detail": r.detail,
                    "requested_ms": r.requested_ms,
                })).collect::<Vec<_>>(),
            }));
            0
        }
        Err(e) => {
            eprintln!("approvals query: {e}");
            1
        }
    }
}

fn cmd_tools() -> i32 {
    let specs = nexus_tools::ToolHost::new(nexus_tools::HostConfig::default())
        .registry()
        .list_specs();
    print_json(&json!({
        "count": specs.len(),
        "tools": specs.iter().map(|s| json!({
            "name": s.name, "description": s.description,
            "input_schema": s.parameters, "permissions": s.permissions,
        })).collect::<Vec<_>>(),
    }));
    0
}

fn cmd_doctor(args: &[String]) -> i32 {
    let parsed = match parse(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let options = match build_options(&parsed) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let config_ok = nexus_model::ModelConfig::load(&options.config_path).is_ok();
    let store_ok = open_store(&parsed).is_ok();
    let mut ready = false;
    if config_ok {
        let cfg = nexus_model::ModelConfig::load(&options.config_path).unwrap();
        let mut price = nexus_model::PriceTable::with_defaults();
        for (m, p) in &cfg.prices {
            price.insert(m.clone(), *p);
        }
        if let Ok(router) = nexus_model::Router::new(&cfg, None, price) {
            ready = router.has_provider_for(options.privacy);
        }
    }
    print_json(&json!({
        "version": crate::VERSION,
        "protocol_version": nexus_protocol::PROTOCOL_VERSION,
        "workspace_root": options.workspace_root,
        "db_path": options.db_path,
        "config_path": options.config_path,
        "config_ok": config_ok,
        "store_ok": store_ok,
        "provider_ready": ready,
        "assistant_modes": ["normal", "plan", "ask"],
        "code_editor": true,
        "editor_max_file_bytes": crate::editor::MAX_FILE_BYTES,
        "embedded_terminals": true,
        "terminal_shells": crate::terminal::SHELLS,
        "compact": options.compact,
        "privacy": format!("{:?}", options.privacy).to_lowercase(),
        "shell_whitelist": options.shell_whitelist,
    }));
    if config_ok && store_ok && ready { 0 } else { 1 }
}

fn open_workbench(parsed: &Parsed) -> Result<Arc<Workbench>, String> {
    let engine = Arc::new(open_engine(parsed)?);
    let _ = engine.recover_pending();
    Ok(Arc::new(Workbench::new(engine)))
}

fn cmd_mcp(args: &[String]) -> i32 {
    let parsed = match parse(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let wb = match open_workbench(&parsed) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("engine init failed: {e}");
            return 2;
        }
    };
    match crate::mcp::serve(wb) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("mcp server failed: {e}");
            1
        }
    }
}

fn cmd_ide(args: &[String]) -> i32 {
    let parsed = match parse(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let wb = match open_workbench(&parsed) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("engine init failed: {e}");
            return 2;
        }
    };
    match crate::ide::serve(wb) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("ide bridge failed: {e}");
            1
        }
    }
}

fn cmd_serve(args: &[String], desktop: bool) -> i32 {
    let parsed = match parse(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let wb = match open_workbench(&parsed) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("engine init failed: {e}");
            return 2;
        }
    };
    let mut opts = crate::web::WebOptions {
        desktop,
        open_browser: !parsed.has("no-open"),
        multi_tenant: parsed.has("multi-tenant"),
        ..Default::default()
    };
    if let Some(host) = parsed.value("host") {
        opts.host = host.to_owned();
    }
    if let Some(raw) = parsed.value("port") {
        match raw.parse::<u16>() {
            Ok(port) => opts.port = port,
            Err(_) => {
                eprintln!("invalid --port: {raw}");
                return 2;
            }
        }
    }
    if !opts.multi_tenant
        && opts.host != "127.0.0.1"
        && opts.host != "localhost"
        && opts.host != "::1"
    {
        eprintln!(
            "refuse to expose unauthenticated workbench on {}; use --multi-tenant",
            opts.host
        );
        return 2;
    }
    match crate::web::serve(wb, &opts) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("workbench server failed: {e}");
            1
        }
    }
}

fn cmd_sessions(args: &[String]) -> i32 {
    let parsed = match parse(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let store = match open_store(&parsed) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let result = if let Some(id) = parsed.value("session") {
        store
            .get_session(id)
            .map(|v| v.map(|s| serde_json::to_value(s).unwrap()).unwrap_or(Value::Null))
    } else {
        let limit = parsed.limit().unwrap_or(200);
        store.list_sessions(limit).map(|v| serde_json::to_value(v).unwrap())
    };
    match result {
        Ok(v) => {
            print_json(&v);
            0
        }
        Err(e) => {
            eprintln!("sessions query: {e}");
            1
        }
    }
}

fn cmd_cancel(args: &[String]) -> i32 {
    let parsed = match parse(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let Some(id) = parsed.value("session") else {
        eprintln!("cancel requires --session ID");
        return 2;
    };
    let store = match open_store(&parsed) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    match store.request_cancel(id) {
        Ok(true) => {
            print_json(&json!({"session_id": id, "cancel_requested": true}));
            0
        }
        Ok(false) => {
            eprintln!("session not found: {id}");
            1
        }
        Err(e) => {
            eprintln!("cancel failed: {e}");
            1
        }
    }
}

fn cmd_decide(args: &[String], approved: bool) -> i32 {
    let parsed = match parse(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let Some(code) = parsed.value("code") else {
        eprintln!("decision requires --code CODE");
        return 2;
    };
    let wb = match open_workbench(&parsed) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("engine init failed: {e}");
            return 2;
        }
    };
    let req = ApprovalDecisionRequest {
        code: code.to_owned(),
        approved,
        actor: parsed
            .value("actor")
            .unwrap_or("cli")
            .to_owned(),
        reason: parsed.value("reason").map(str::to_owned),
    };
    match wb.decide_approval(&req) {
        Ok(v) => {
            print_json(&v);
            0
        }
        Err(e) => {
            eprintln!("approval decision failed: {e}");
            1
        }
    }
}

fn governance_audit(
    store: &nexus_store::Store,
    kind: &str,
    payload: &Value,
) {
    let _ = store.append_audit(kind, None, Some("cli:admin"), payload);
}

fn cmd_governance(args: &[String]) -> i32 {
    let parsed = match parse(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let cmd = parsed.positionals.first().map(String::as_str).unwrap_or("");
    let action = parsed.positionals.get(1).map(String::as_str).unwrap_or("");
    let store = match open_store(&parsed) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    match governance_exec(&parsed, &store) {
        Ok(Some(v)) => {
            print_json(&v);
            0
        }
        Ok(None) => 0,
        Err(e) => {
            eprintln!("{cmd} {action}: {e}");
            1
        }
    }
}

fn governance_exec(
    parsed: &Parsed,
    store: &nexus_store::Store,
) -> Result<Option<Value>, String> {
    let cmd = parsed.positionals.first().map(String::as_str).unwrap_or("");
    let action = parsed.positionals.get(1).map(String::as_str).unwrap_or("");
    let result: Result<Value, String> = match (cmd, action) {
        ("tenant", "create") => {
            let id = parsed.value("tenant").unwrap_or("");
            let name = parsed.value("name").unwrap_or(id);
            if id.is_empty() {
                Err("tenant create requires --tenant ID".to_owned())
            } else {
                store
                    .create_tenant(id, name)
                    .map_err(|e| e.to_string())
                    .map(|()| {
                        governance_audit(store, "governance_tenant_create", &json!({"id": id, "name": name}));
                        json!({"created": true, "id": id, "name": name})
                    })
            }
        }
        ("tenant", "list") => store
            .list_tenants()
            .map(|v| serde_json::to_value(v).unwrap())
            .map_err(|e| e.to_string()),
        ("tenant", "status") => {
            let id = parsed.value("tenant").unwrap_or("");
            let status = parsed.value("status").unwrap_or("");
            if status != nexus_store::TENANT_ACTIVE && status != nexus_store::TENANT_SUSPENDED {
                Err("tenant status requires --status active|suspended".to_owned())
            } else {
                store
                    .set_tenant_status(id, status)
                    .map_err(|e| e.to_string())
                    .and_then(|ok| {
                        if ok {
                            governance_audit(store, "governance_tenant_status", &json!({"id": id, "status": status}));
                            Ok(json!({"id": id, "status": status}))
                        } else {
                            Err(format!("tenant not found: {id}"))
                        }
                    })
            }
        }
        ("token", "issue") => {
            let tid = parsed.value("tenant").unwrap_or("");
            let role = parsed.value("role").unwrap_or(nexus_store::ROLE_MEMBER);
            store
                .issue_token(tid, role)
                .map_err(|e| e.to_string())
                .map(|(id, secret)| {
                    governance_audit(store, "governance_token_issue", &json!({"id": id, "tenant_id": tid, "role": role}));
                    json!({"id": id, "tenant_id": tid, "role": role, "token": secret})
                })
        }
        ("token", "revoke") => {
            let id = parsed.value("token").unwrap_or("");
            store
                .revoke_token(id)
                .map_err(|e| e.to_string())
                .and_then(|ok| {
                    if ok {
                        governance_audit(store, "governance_token_revoke", &json!({"id": id}));
                        Ok(json!({"id": id, "revoked": true}))
                    } else {
                        Err(format!("token not found or already revoked: {id}"))
                    }
                })
        }
        ("quota", "get") => {
            let tid = parsed.value("tenant").unwrap_or("local");
            match (store.get_quota(tid), store.usage_today(tid)) {
                (Ok(q), Ok(u)) => Ok(json!({"quota": q, "usage_today": u})),
                (Err(e), _) | (_, Err(e)) => Err(e.to_string()),
            }
        }
        ("quota", "set") => {
            let tid = parsed.value("tenant").unwrap_or("local");
            let cur = store.get_quota(tid).map_err(|e| e.to_string())?;
            let parse_i64 = |key: &str, default: i64| -> Result<i64, String> {
                match parsed.value(key) {
                    Some(v) => v.parse::<i64>().map_err(|_| format!("invalid --{key}: {v}")),
                    None => Ok(default),
                }
            };
            let sessions = parse_i64("sessions-per-day", cur.max_sessions_per_day)?;
            let tokens = parse_i64("tokens-per-day", cur.max_tokens_per_day)?;
            let cost = parse_i64("cost-per-day", cur.max_cost_micros_per_day)?;
            store
                .set_quota(tid, sessions, tokens, cost)
                .map_err(|e| e.to_string())
                .and_then(|()| {
                    governance_audit(store, "governance_quota_set", &json!({
                        "tenant_id": tid, "max_sessions_per_day": sessions,
                        "max_tokens_per_day": tokens, "max_cost_micros_per_day": cost,
                    }));
                    store.get_quota(tid).map(|q| serde_json::to_value(q).unwrap()).map_err(|e| e.to_string())
                })
        }
        ("backup", "create") => {
            let path = parsed
                .value("path")
                .map(PathBuf::from)
                .ok_or_else(|| "backup create requires --path FILE".to_owned())?;
            let tid = parsed.value("tenant").unwrap_or("local");
            store
                .backup_to(&path, tid)
                .map_err(|e| e.to_string())
                .map(|row| {
                    governance_audit(store, "governance_backup", &serde_json::to_value(&row).unwrap());
                    serde_json::to_value(row).unwrap()
                })
        }
        ("backup", "list") => store
            .list_backups(None, parsed.limit().unwrap_or(50))
            .map(|v| serde_json::to_value(v).unwrap())
            .map_err(|e| e.to_string()),
        ("restore", "") => {
            let path = parsed
                .value("path")
                .map(PathBuf::from)
                .ok_or_else(|| "restore requires --path FILE".to_owned())?;
            store
                .restore_from(&path)
                .map_err(|e| e.to_string())
                .map(|()| json!({"restored": true, "path": path.to_string_lossy()}))
        }
        ("compliance", "") => {
            let rows = store.query_audit(None, None, 50_000).map_err(|e| e.to_string())?;
            let mut csv = String::from("seq,ts_ms,kind,session_id,actor,payload_json\n");
            for e in &rows {
                let cell = |s: &str| {
                    if s.contains([',', '"', '\n', '\r']) {
                        format!("\"{}\"", s.replace('"', "\"\""))
                    } else {
                        s.to_owned()
                    }
                };
                csv.push_str(&[
                    e.seq.to_string(),
                    e.ts_ms.to_string(),
                    cell(&e.kind),
                    cell(e.session_id.as_deref().unwrap_or("")),
                    cell(e.actor.as_deref().unwrap_or("")),
                    cell(&e.payload.to_string()),
                ]
                .join(","));
                csv.push('\n');
            }
            if let Some(out) = parsed.value("output") {
                std::fs::write(out, &csv).map_err(|e| format!("write {out}: {e}"))?;
                Ok(json!({"exported": rows.len(), "path": out}))
            } else {
                print!("{csv}");
                return Ok(None);
            }
        }
        _ => Err(format!("unknown governance command: {cmd} {action}")),
    };
    result.map(Some)
}

pub fn usage() {
    eprintln!(
        "NexusAgent {} — Claude Code 式终端自主循环内核 + 多形态工作台 + IDE 原生桥与企业级治理\n\n\
         usage: nexus-server <command> [options]\n\n\
         commands:\n  \
         (default) / repl               交互式终端（/exit /clear /compact /help）\n  \
         run --goal TEXT               单次自主循环（流式事件 + 验证证据）\n  \
         mcp                           stdio MCP Server（JSON-RPC 2.0）\n  \
         ide                           TRAE/IDE 原生 stdio 桥（nexus-ide/1）\n  \
         serve [--host H] [--port N]   本地/云端 Web 任务工作台\n  \
         desktop [--port N]            桌面壳（浏览器 App 模式）\n  \
         sessions [--session ID]       任务工作台会话列表 / 状态\n  \
         cancel --session ID           请求取消会话\n  \
         approve --code CODE           批准待决审批\n  \
         deny --code CODE              拒绝待决审批\n  \
         audit [--session ID] [--kind K] [--limit N]\n  \
         transcript --session ID [--limit N]\n  \
         clear --session ID            清空会话记录\n  \
         approvals                     列出待决审批\n  \
         tools                         列出内置工具\n  \
         tenant create|list|status     企业级租户治理\n  \
         token issue|revoke            API 令牌签发/吊销\n  \
         quota get|set                 日配额与用量查询\n  \
         backup create|list            在线 SQLite 备份\n  \
         restore --path FILE           在线恢复（需审计）\n  \
         compliance [--output FILE]    合规审计 CSV 导出\n  \
         doctor                        配置与 provider 诊断\n\n\
         common options:\n  \
         --workspace DIR --db PATH --config PATH --model NAME\n  \
         --privacy local|byok|cloud --approval on-high-risk|always|never\n  \
         --mode normal|plan|ask (对话助手模式：普通/计划/问答)\n  \
         --gate tty|auto|deny|channel --yes --verify \"CMD ARGS\" --verify-timeout SECS\n  \
         --shell-allow \"cargo,python,git\" --max-tool-rounds N --approval-timeout SECS\n  \
         --budget-tokens N --budget-cost-micros N --session ID --resume --json\n  \
         --no-open --multi-tenant --compact (低内存模式，serve/desktop) --code CODE --actor NAME --reason TEXT\n  \
         --tenant ID --token ID --role ROLE --path FILE --status active|suspended",
        crate::VERSION
    );
}
