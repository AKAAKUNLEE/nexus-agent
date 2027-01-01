//! 命令行壳（T7-C）：`run` / `status` / `audit` / `tools`。
//!
//! 输出约定：
//! - `run`：RESULT-BLOCK JSON → stdout（机器可读），执行摘要与审批提示 → stderr；
//! - 查询类（`status`/`audit`/`tools`）：JSON → stdout，便于脚本与 agent 消费；
//!   查询只读仓储，**不需要模型配置**（缺 `Config/model.toml` 也能查账本）。
//!
//! 退出码：`0` 成功；`1` 任务未完成（failed / cancelled / 计划被拒）或查询失败；
//! `2` 用法错误、任务卡非法或引擎装配失败。
//!
//! 审批（D5）：默认交互——stderr 打印摘要、stdin 读一行决定，EOF/空行/无法解析
//! 一律拒绝（fail-safe：宁可错停不可错放）；`--yes` 走策略自动放行（actor=policy）。

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

use nexus_protocol::{
    ApprovalPolicy, Constraints, Privacy, ResultStatus, TaskBundle, TaskCard, bundle_fingerprint,
    validate, validate_bundle,
};
use nexus_runtime::{
    AdaptiveOptions, ApprovalDecision, ApprovalGate, ApprovalResponder, ChannelGate, PolicyGate,
    RunOutcome, RuntimeError,
};
use nexus_store::Store;
use nexus_tools::{HostConfig, ToolHost};
use serde_json::{Value, json};

use crate::engine::EngineOptions;
use crate::mcp::{audit_json, subtask_json};

/// 默认审计条数上限（与 MCP 壳一致）。
const DEFAULT_AUDIT_LIMIT: i64 = 200;
const MAX_AUDIT_LIMIT: i64 = 1000;
/// 无值开关（其余 `--key` 一律带值）。
const BOOL_FLAGS: [&str; 3] = ["yes", "no-coding-loop", "no-repo-context"];

/// 子命令分发；返回进程退出码。
pub fn dispatch(args: &[String]) -> i32 {
    let Some(command) = args.first().map(String::as_str) else {
        usage();
        return 2;
    };
    if matches!(command, "-h" | "--help" | "help") {
        usage();
        return 0;
    }
    let parsed = parse(&args[1..]);
    match command {
        "run" => cmd_run(&parsed),
        "status" => cmd_status(&parsed),
        "audit" => cmd_audit(&parsed),
        "tools" => cmd_tools(),
        "bundle" => cmd_bundle(&parsed),
        "adaptive" => cmd_adaptive(&parsed),
        "memory" => cmd_memory(&parsed),
        "skills" => cmd_skills(&parsed),
        "skill" => cmd_skill(&parsed),
        "replans" => cmd_replans(&parsed),
        "reflections" => cmd_reflections(&parsed),
        "templates" => cmd_templates(&parsed),
        "template" => cmd_template(&parsed),
        "feedback" => cmd_feedback(&parsed),
        "cases" => cmd_cases(&parsed),
        "candidates" => cmd_candidates(&parsed),
        "codemap" => cmd_codemap(&parsed),
        "changes" => cmd_changes(&parsed),
        other => {
            eprintln!("unknown command: {other}");
            usage();
            2
        }
    }
}

// ---------------------------------------------------------------------------
// 参数解析（手写，零新增依赖）
// ---------------------------------------------------------------------------

/// 解析结果：位置参数 + `--key value` / `--flag` 选项。
struct Parsed {
    positionals: Vec<String>,
    opts: Vec<(String, Option<String>)>,
}

impl Parsed {
    fn has(&self, name: &str) -> bool {
        self.opts.iter().any(|(key, _)| key == name)
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.opts
            .iter()
            .find(|(key, _)| key == name)
            .and_then(|(_, value)| value.as_deref())
    }
}

fn parse(args: &[String]) -> Parsed {
    let mut positionals = Vec::new();
    let mut opts = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if let Some(name) = arg.strip_prefix("--") {
            let next = args.get(index + 1);
            let takes_value =
                !BOOL_FLAGS.contains(&name) && next.is_some_and(|v| !v.starts_with("--"));
            opts.push((
                name.to_owned(),
                if takes_value { next.cloned() } else { None },
            ));
            if takes_value {
                index += 1;
            }
        } else {
            positionals.push(arg.clone());
        }
        index += 1;
    }
    Parsed { positionals, opts }
}

// ---------------------------------------------------------------------------
// run
// ---------------------------------------------------------------------------

fn cmd_run(parsed: &Parsed) -> i32 {
    let Some(card_path) = parsed.value("card") else {
        eprintln!("run requires --card FILE");
        return 2;
    };
    let text = match std::fs::read_to_string(card_path) {
        Ok(text) => text,
        Err(err) => {
            eprintln!("read card {card_path}: {err}");
            return 2;
        }
    };
    let card: TaskCard = match serde_json::from_str(&text) {
        Ok(card) => card,
        Err(err) => {
            eprintln!("invalid task card {card_path}: {err}");
            return 2;
        }
    };
    if let Err(err) = validate(&card) {
        eprintln!("invalid task card {card_path}: {err}");
        return 2;
    }

    let mut options = EngineOptions::portable_defaults();
    if let Some(value) = parsed.value("workspace") {
        options.workspace_root = PathBuf::from(value);
    }
    if let Some(value) = parsed.value("db") {
        options.db_path = PathBuf::from(value);
    }
    if let Some(value) = parsed.value("config") {
        options.config_path = Some(PathBuf::from(value));
    }

    // 门禁：`--yes` 策略放行；默认交互审批（响应端交 stdin 线程）。
    let gate: Arc<dyn ApprovalGate> = if parsed.has("yes") {
        Arc::new(PolicyGate::auto_approve())
    } else {
        let (gate, responder) = ChannelGate::pair(options.approval_timeout);
        spawn_interactive_approval(responder);
        gate
    };

    let engine = match crate::engine::Engine::open(&options, gate, None) {
        Ok(engine) => engine,
        Err(err) => {
            eprintln!("engine init failed: {err}");
            return 2;
        }
    };

    match engine.runtime().run(&card) {
        Ok(outcome) => {
            print_json(&json!({ "result": outcome.result }));
            eprintln!("{}", summary_line(&outcome));
            match outcome.result.status {
                ResultStatus::Done => 0,
                _ => 1,
            }
        }
        Err(RuntimeError::PlanRejected(reason)) => {
            eprintln!("plan approval rejected: {reason}");
            1
        }
        Err(other) => {
            eprintln!("run failed: {other}");
            1
        }
    }
}

/// 执行摘要（stderr；stdout 只走 RESULT-BLOCK）。
fn summary_line(outcome: &RunOutcome) -> String {
    let report = &outcome.report;
    let approval = match &outcome.plan_approval {
        Some(decision) if decision.approved => "plan_approval=approved".to_owned(),
        Some(_) => "plan_approval=rejected".to_owned(),
        None => "plan_approval=skipped".to_owned(),
    };
    format!(
        "task {} {}: subtasks {}/{} done, {} failed, {} cancelled | attempts {} | {}ms | {approval}",
        report.task_code,
        report.status,
        report.done,
        report.total,
        report.failed,
        report.cancelled,
        report.attempts_total,
        report.elapsed_ms,
    )
}

/// 交互审批线程：stderr 提示 → stdin 读一行 → 回送决定。
///
/// EOF 或无法解析 → 拒绝并退出线程；响应端随之释放，后续门禁立即得到拒绝
/// （fail-safe，且不必空等 `approval_timeout`）。
fn spawn_interactive_approval(responder: ApprovalResponder) {
    thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut line = String::new();
        while let Some(req) = responder.recv_request() {
            eprint!(
                "[approval] {} task={} risk={} tool={} detail={} — approve? [y/N] ",
                req.kind.as_str(),
                req.task_code,
                req.risk.as_str(),
                req.tool.as_deref().unwrap_or("-"),
                compact_detail(&req.detail),
            );
            let _ = std::io::stderr().flush();
            line.clear();
            match stdin.read_line(&mut line) {
                Ok(0) | Err(_) => {
                    let _ = responder.respond(
                        &req.code,
                        ApprovalDecision::rejected("cli", "no answer (stdin closed)"),
                    );
                    break;
                }
                Ok(_) => {
                    if !responder.respond(&req.code, parse_decision(line.trim())) {
                        break;
                    }
                }
            }
        }
    });
}

/// 决定解析：`y*` 批准；`n*` 拒绝（可带 `: 原因`）；其余一律拒绝。
fn parse_decision(line: &str) -> ApprovalDecision {
    let mut chars = line.chars();
    match chars.next() {
        Some('y') | Some('Y') => ApprovalDecision::approved("cli"),
        Some('n') | Some('N') => {
            let reason = line[1..].trim_start_matches([':', '－', '-', ' ']).trim();
            if reason.is_empty() {
                ApprovalDecision::rejected("cli", "denied at prompt")
            } else {
                ApprovalDecision::rejected("cli", reason)
            }
        }
        _ => ApprovalDecision::rejected("cli", format!("unrecognized answer: {line}")),
    }
}

/// 审批明细单行化（stderr 提示不撑爆终端）。
fn compact_detail(detail: &Value) -> String {
    let text = detail.to_string();
    const LIMIT: usize = 240;
    if text.chars().count() <= LIMIT {
        return text;
    }
    let head: String = text.chars().take(LIMIT).collect();
    format!("{head}…")
}

// ---------------------------------------------------------------------------
// status / audit / tools（只读，无需模型配置）
// ---------------------------------------------------------------------------

fn open_store(parsed: &Parsed) -> Result<Store, String> {
    let path = parsed
        .value("db")
        .map(PathBuf::from)
        .unwrap_or_else(|| EngineOptions::portable_defaults().db_path);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    Store::open(&path).map_err(|err| format!("open store {}: {err}", path.display()))
}

fn cmd_status(parsed: &Parsed) -> i32 {
    let Some(code) = parsed.positionals.first() else {
        eprintln!("status requires a task code");
        return 2;
    };
    let store = match open_store(parsed) {
        Ok(store) => store,
        Err(err) => {
            eprintln!("{err}");
            return 1;
        }
    };
    match status_json(&store, code) {
        Ok(value) => {
            print_json(&value);
            0
        }
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

pub(crate) fn status_json(store: &Store, code: &str) -> Result<Value, String> {
    let tasks = store.list_tasks(None).map_err(|err| err.to_string())?;
    let summary = tasks
        .iter()
        .find(|task| task.code == code)
        .ok_or_else(|| format!("task not found: {code}"))?;
    let subtasks = store.list_subtasks(code).map_err(|err| err.to_string())?;
    Ok(json!({
        "code": code,
        "goal": summary.goal,
        "status": summary.status,
        "created_ms": summary.created_ms,
        "subtasks": subtasks.iter().map(subtask_json).collect::<Vec<_>>(),
    }))
}

fn cmd_audit(parsed: &Parsed) -> i32 {
    let Some(code) = parsed.positionals.first() else {
        eprintln!("audit requires a task code");
        return 2;
    };
    let limit = match parsed.value("limit") {
        Some(raw) => match raw.parse::<i64>() {
            Ok(value) => value.clamp(1, MAX_AUDIT_LIMIT),
            Err(_) => {
                eprintln!("invalid --limit: {raw}");
                return 2;
            }
        },
        None => DEFAULT_AUDIT_LIMIT,
    };
    let store = match open_store(parsed) {
        Ok(store) => store,
        Err(err) => {
            eprintln!("{err}");
            return 1;
        }
    };
    let entries = match store.query_audit(Some(code), parsed.value("kind"), limit) {
        Ok(entries) => entries,
        Err(err) => {
            eprintln!("{err}");
            return 1;
        }
    };
    print_json(&json!({
        "code": code,
        "count": entries.len(),
        "entries": entries.iter().map(audit_json).collect::<Vec<_>>(),
    }));
    0
}

fn cmd_tools() -> i32 {
    let specs = ToolHost::new(HostConfig::default()).registry().list_specs();
    print_json(&json!({
        "tools": specs.iter().map(|spec| json!({
            "name": spec.name,
            "description": spec.description,
            "input_schema": spec.parameters,
            "permissions": spec.permissions,
        })).collect::<Vec<_>>(),
    }));
    0
}

// ---------------------------------------------------------------------------
// bundle export / import / verify（M2：TASK-BUNDLE/v1 跨形态可移植快照）
// ---------------------------------------------------------------------------

fn read_bundle(path: &str) -> std::result::Result<TaskBundle, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| format!("read bundle {path}: {err}"))?;
    let bundle: TaskBundle =
        serde_json::from_str(&text).map_err(|err| format!("invalid bundle {path}: {err}"))?;
    validate_bundle(&bundle).map_err(|err| format!("invalid bundle {path}: {err}"))?;
    Ok(bundle)
}

fn cmd_bundle(parsed: &Parsed) -> i32 {
    let Some(action) = parsed.positionals.first().map(String::as_str) else {
        eprintln!("bundle requires export|import|verify");
        return 2;
    };
    match action {
        "export" => {
            let Some(code) = parsed.positionals.get(1) else {
                eprintln!("bundle export requires a task code");
                return 2;
            };
            let store = match open_store(parsed) {
                Ok(store) => store,
                Err(err) => {
                    eprintln!("{err}");
                    return 1;
                }
            };
            let bundle = match store.export_bundle(code) {
                Ok(bundle) => bundle,
                Err(err) => {
                    eprintln!("export bundle {code}: {err}");
                    return 1;
                }
            };
            let text = serde_json::to_string_pretty(&bundle).unwrap_or_default();
            match parsed.value("out") {
                Some(path) => {
                    if let Err(err) = std::fs::write(path, format!("{text}\n")) {
                        eprintln!("write bundle {path}: {err}");
                        return 1;
                    }
                    eprintln!("exported {code} -> {path} (fingerprint={})", bundle_fingerprint(&bundle));
                }
                None => println!("{text}"),
            }
            0
        }
        "import" => {
            let Some(path) = parsed.positionals.get(1) else {
                eprintln!("bundle import requires FILE");
                return 2;
            };
            let bundle = match read_bundle(path) {
                Ok(bundle) => bundle,
                Err(err) => {
                    eprintln!("{err}");
                    return 2;
                }
            };
            let store = match open_store(parsed) {
                Ok(store) => store,
                Err(err) => {
                    eprintln!("{err}");
                    return 1;
                }
            };
            if let Err(err) = store.import_bundle(&bundle) {
                eprintln!("import bundle {path}: {err}");
                return 1;
            }
            print_json(&json!({
                "ok": true,
                "task_code": bundle.task.code,
                "fingerprint": bundle_fingerprint(&bundle),
            }));
            0
        }
        "verify" => {
            let Some(path) = parsed.positionals.get(1) else {
                eprintln!("bundle verify requires FILE");
                return 2;
            };
            let bundle = match read_bundle(path) {
                Ok(bundle) => bundle,
                Err(err) => {
                    eprintln!("{err}");
                    return 2;
                }
            };
            print_json(&json!({
                "ok": true,
                "task_code": bundle.task.code,
                "task_status": bundle.task_status,
                "subtasks": bundle.subtasks.len(),
                "audit": bundle.audit.len(),
                "fingerprint": bundle_fingerprint(&bundle),
            }));
            0
        }
        other => {
            eprintln!("unknown bundle action: {other}");
            2
        }
    }
}

// ---------------------------------------------------------------------------
// M8 自适应智能层：adaptive / memory / skills / skill / replans
// ---------------------------------------------------------------------------

fn engine_from(parsed: &Parsed) -> std::result::Result<crate::engine::Engine, String> {
    let mut options = EngineOptions::portable_defaults();
    if let Some(v) = parsed.value("workspace") {
        options.workspace_root = PathBuf::from(v);
    }
    if let Some(v) = parsed.value("db") {
        options.db_path = PathBuf::from(v);
    }
    if let Some(v) = parsed.value("config") {
        options.config_path = Some(PathBuf::from(v));
    }
    let gate: Arc<dyn ApprovalGate> = if parsed.has("yes") {
        Arc::new(PolicyGate::auto_approve())
    } else {
        let (gate, responder) = ChannelGate::pair(options.approval_timeout);
        spawn_interactive_approval(responder);
        gate
    };
    crate::engine::Engine::open(&options, gate, None).map_err(|e| format!("engine init failed: {e}"))
}

fn cmd_adaptive(parsed: &Parsed) -> i32 {
    let Some(goal) = parsed.positionals.first() else {
        eprintln!("adaptive requires --goal TEXT or positional goal");
        return 2;
    };
    let goal = parsed.value("goal").unwrap_or(goal.as_str());
    let engine = match engine_from(parsed) {
        Ok(engine) => engine,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let privacy = match parsed.value("privacy") {
        Some("byok") => Privacy::Byok,
        Some("cloud") => Privacy::Cloud,
        _ => Privacy::Local,
    };
    let approval_policy = match parsed.value("approval") {
        Some("always") => ApprovalPolicy::Always,
        Some("never") => ApprovalPolicy::Never,
        _ => ApprovalPolicy::OnHighRisk,
    };
    let options = AdaptiveOptions {
        max_replans: parsed
            .value("max-replans")
            .and_then(|v| v.parse().ok())
            .unwrap_or(2),
        max_review_rounds: parsed
            .value("max-review-rounds")
            .and_then(|v| v.parse().ok())
            .unwrap_or(2),
        self_consistency: parsed
            .value("self-consistency")
            .and_then(|v| v.parse().ok())
            .unwrap_or(1),
        allow_llm_plan: !parsed.has("offline-plan"),
        // 编码智能体能力面：编码类目标走目标驱动迭代循环（对标 WorkBuddy Code /
        // Trae），非编码目标维持动态规划 + DAG 调度；两者默认均开启，可用
        // --no-coding-loop / --no-repo-context 显式关闭。
        coding_loop: nexus_runtime::planner::parse_bool_flag(parsed.value("coding-loop"))
            .unwrap_or_else(|| !parsed.has("no-coding-loop")),
        repo_context: nexus_runtime::planner::parse_bool_flag(parsed.value("repo-context"))
            .unwrap_or_else(|| !parsed.has("no-repo-context")),
        ..Default::default()
    };
    match engine.runtime().run_adaptive(
        goal,
        Constraints {
            privacy,
            ..Default::default()
        },
        approval_policy,
        &options,
    ) {
        Ok(outcome) => {
            let status = outcome.status;
            print_json(&json!({
                "code": outcome.code,
                "base_code": outcome.base_code,
                "rounds": outcome.rounds,
                "status": status,
                "replans": outcome.replans,
                "memories_used": outcome.memories_used.iter().map(|m| json!({
                    "id": m.id, "title": m.title, "hits": m.hits
                })).collect::<Vec<_>>(),
                "skills_distilled": outcome.skills_distilled.iter().map(|s| json!({
                    "id": s.id, "name": s.name, "enabled": s.enabled, "approval_required": s.approval_required
                })).collect::<Vec<_>>(),
                "clarifications": outcome.clarifications.iter().map(|c| json!({
                    "question": c.question, "assumption": c.assumption
                })).collect::<Vec<_>>(),
                "cases_distilled": outcome.cases_distilled.iter().map(|c| json!({
                    "id": c.id, "outcome": c.outcome, "score": c.score, "hits": c.hits
                })).collect::<Vec<_>>(),
                "reflections": outcome.reflections.len(),
                "feedback": outcome.feedback.len(),
                "result": outcome.runs.last().map(|r| &r.result),
            }));
            if status == ResultStatus::Done { 0 } else { 1 }
        }
        Err(RuntimeError::PlanRejected(reason)) => {
            eprintln!("plan approval rejected: {reason}");
            1
        }
        Err(e) => {
            eprintln!("adaptive run failed: {e}");
            1
        }
    }
}

fn cmd_memory(parsed: &Parsed) -> i32 {
    let Some(action) = parsed.positionals.first().map(String::as_str) else {
        eprintln!("memory requires search|save|list|delete");
        return 2;
    };
    let store = match open_store(parsed) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    match action {
        "search" => {
            let query = parsed.positionals.get(1).map(String::as_str).unwrap_or("");
            let limit = parsed.value("limit").and_then(|v| v.parse().ok()).unwrap_or(10);
            match store.search_agent_memories(query, None, limit) {
                Ok(rows) => {
                    print_json(&json!({"count": rows.len(), "memories": rows}));
                    0
                }
                Err(e) => {
                    eprintln!("memory search: {e}");
                    1
                }
            }
        }
        "list" => {
            let limit = parsed.value("limit").and_then(|v| v.parse().ok()).unwrap_or(50);
            match store.list_agent_memories(parsed.value("scope"), None, limit) {
                Ok(rows) => {
                    print_json(&json!({"count": rows.len(), "memories": rows}));
                    0
                }
                Err(e) => {
                    eprintln!("memory list: {e}");
                    1
                }
            }
        }
        "save" => {
            let (Some(title), Some(content)) = (parsed.value("title"), parsed.value("content")) else {
                eprintln!("memory save requires --title and --content");
                return 2;
            };
            let input = nexus_store::AgentMemoryInput {
                id: parsed
                    .value("id")
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("mem-{}", nexus_runtime::planner::short_hash(&format!("{title}{content}")))),
                scope: parsed.value("scope").unwrap_or("global").to_owned(),
                tenant_id: parsed.value("tenant").unwrap_or("").to_owned(),
                task_code: parsed.value("task").unwrap_or("").to_owned(),
                kind: parsed.value("kind").unwrap_or("lesson").to_owned(),
                title: title.to_owned(),
                content: content.to_owned(),
                tags: parsed
                    .value("tags")
                    .map(|s| s.split(',').map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()).collect())
                    .unwrap_or_default(),
                score: parsed.value("score").and_then(|v| v.parse().ok()).unwrap_or(1.0),
            };
            match store.save_agent_memory(input) {
                Ok(m) => {
                    print_json(&json!({"memory": m}));
                    0
                }
                Err(e) => {
                    eprintln!("memory save: {e}");
                    1
                }
            }
        }
        "delete" => {
            let Some(id) = parsed.positionals.get(1) else {
                eprintln!("memory delete requires ID");
                return 2;
            };
            match store.delete_agent_memory(id) {
                Ok(true) => {
                    print_json(&json!({"ok": true, "id": id}));
                    0
                }
                Ok(false) => {
                    eprintln!("memory not found: {id}");
                    1
                }
                Err(e) => {
                    eprintln!("memory delete: {e}");
                    1
                }
            }
        }
        other => {
            eprintln!("unknown memory action: {other}");
            2
        }
    }
}

fn cmd_skills(parsed: &Parsed) -> i32 {
    let store = match open_store(parsed) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    match store.list_agent_skills(parsed.has("enabled-only")) {
        Ok(skills) => {
            print_json(&json!({"count": skills.len(), "skills": skills}));
            0
        }
        Err(e) => {
            eprintln!("skills: {e}");
            1
        }
    }
}

fn cmd_skill(parsed: &Parsed) -> i32 {
    let Some(action) = parsed.positionals.first().map(String::as_str) else {
        eprintln!("skill requires enable|disable|delete");
        return 2;
    };
    let Some(name) = parsed.positionals.get(1) else {
        eprintln!("skill {action} requires NAME or ID");
        return 2;
    };
    let store = match open_store(parsed) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let result = match action {
        "enable" => store.set_agent_skill_enabled(name, true),
        "disable" => store.set_agent_skill_enabled(name, false),
        "delete" => store.delete_agent_skill(name),
        other => {
            eprintln!("unknown skill action: {other}");
            return 2;
        }
    };
    match result {
        Ok(true) => {
            print_json(&json!({"ok": true, "skill": name, "action": action}));
            0
        }
        Ok(false) => {
            eprintln!("skill not found: {name}");
            1
        }
        Err(e) => {
            eprintln!("skill {action}: {e}");
            1
        }
    }
}

fn cmd_replans(parsed: &Parsed) -> i32 {
    let Some(code) = parsed.positionals.first() else {
        eprintln!("replans requires a base task code");
        return 2;
    };
    let store = match open_store(parsed) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    match store.list_agent_replans(code) {
        Ok(replans) => {
            print_json(&json!({"count": replans.len(), "replans": replans}));
            0
        }
        Err(e) => {
            eprintln!("replans: {e}");
            1
        }
    }
}

fn cmd_reflections(parsed: &Parsed) -> i32 {
    let store = match open_store(parsed) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let limit = parsed
        .value("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(50);
    match store.list_agent_reflections(parsed.positionals.first().map(String::as_str), limit) {
        Ok(reflections) => {
            print_json(&json!({"count": reflections.len(), "reflections": reflections}));
            0
        }
        Err(e) => {
            eprintln!("reflections: {e}");
            1
        }
    }
}

fn cmd_templates(parsed: &Parsed) -> i32 {
    let store = match open_store(parsed) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    match store.list_agent_plan_templates(parsed.has("enabled-only"), parsed.value("tenant")) {
        Ok(templates) => {
            print_json(&json!({"count": templates.len(), "templates": templates}));
            0
        }
        Err(e) => {
            eprintln!("templates: {e}");
            1
        }
    }
}

fn cmd_template(parsed: &Parsed) -> i32 {
    let Some(action) = parsed.positionals.first().map(String::as_str) else {
        eprintln!("template requires enable|disable|delete");
        return 2;
    };
    let Some(id) = parsed.positionals.get(1) else {
        eprintln!("template {action} requires ID");
        return 2;
    };
    let store = match open_store(parsed) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let result = match action {
        "enable" => store.set_agent_plan_template_enabled(id, true),
        "disable" => store.set_agent_plan_template_enabled(id, false),
        "delete" => store.delete_agent_plan_template(id),
        other => {
            eprintln!("unknown template action: {other}");
            return 2;
        }
    };
    match result {
        Ok(true) => {
            print_json(&json!({"ok": true, "template": id, "action": action}));
            0
        }
        Ok(false) => {
            eprintln!("template not found: {id}");
            1
        }
        Err(e) => {
            eprintln!("template {action}: {e}");
            1
        }
    }
}

fn cmd_feedback(parsed: &Parsed) -> i32 {
    let store = match open_store(parsed) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let limit = parsed
        .value("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(50);
    match store.list_agent_feedback(
        parsed.value("tenant"),
        parsed.value("type"),
        parsed.value("target"),
        limit,
    ) {
        Ok(feedback) => {
            print_json(&json!({"count": feedback.len(), "feedback": feedback}));
            0
        }
        Err(e) => {
            eprintln!("feedback: {e}");
            1
        }
    }
}

fn cmd_cases(parsed: &Parsed) -> i32 {
    let store = match open_store(parsed) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let limit = parsed
        .value("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(50);
    match store.list_agent_cases(parsed.value("tenant"), parsed.value("outcome"), limit) {
        Ok(cases) => {
            print_json(&json!({"count": cases.len(), "cases": cases}));
            0
        }
        Err(e) => {
            eprintln!("cases: {e}");
            1
        }
    }
}

fn cmd_candidates(parsed: &Parsed) -> i32 {
    let store = match open_store(parsed) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let limit = parsed
        .value("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(50);
    match store.list_plan_candidates(parsed.value("code"), parsed.value("tenant"), limit) {
        Ok(candidates) => {
            print_json(&json!({"count": candidates.len(), "candidates": candidates}));
            0
        }
        Err(e) => {
            eprintln!("candidates: {e}");
            1
        }
    }
}

fn cmd_codemap(parsed: &Parsed) -> i32 {
    let store = match open_store(parsed) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let limit = parsed
        .value("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(100);
    if let Some(root) = parsed.value("workspace") {
        let indexed = nexus_runtime::index_workspace(
            std::path::Path::new(root),
            parsed.value("tenant").unwrap_or(""),
        );
        if let Err(e) = store.save_repo_files(&indexed) {
            eprintln!("codemap index: {e}");
            return 1;
        }
    }
    match store.list_repo_files(parsed.value("tenant"), limit) {
        Ok(files) => {
            print_json(&json!({"count": files.len(), "files": files}));
            0
        }
        Err(e) => {
            eprintln!("codemap: {e}");
            1
        }
    }
}

fn cmd_changes(parsed: &Parsed) -> i32 {
    let store = match open_store(parsed) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let limit = parsed
        .value("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(50);
    match store.list_change_sets(parsed.value("code"), parsed.value("tenant"), limit) {
        Ok(changes) => {
            print_json(&json!({"count": changes.len(), "changes": changes}));
            0
        }
        Err(e) => {
            eprintln!("changes: {e}");
            1
        }
    }
}

// ---------------------------------------------------------------------------
// 输出
// ---------------------------------------------------------------------------

fn print_json(value: &Value) {
    let mut stdout = std::io::stdout();
    let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    let _ = writeln!(stdout, "{text}");
    let _ = stdout.flush();
}

pub fn usage() {
    eprintln!(
        "usage: nexus-server <command> [options]\n\ncommands:\n  \
         mcp (--mcp)                  start stdio MCP server (JSON-RPC 2.0)\n  \
         run --card FILE              legacy DAG entry: execute a TASK-CARD/v1\n  \
         (compat alias; prefer `adaptive` for coding goals);\n  \
         RESULT-BLOCK JSON → stdout\n  \
         [--workspace DIR] [--db PATH] [--config PATH] [--yes]\n  \
         status CODE [--db PATH]      print task status and subtasks as JSON\n  \
         audit CODE [--db PATH] [--kind K] [--limit N]\n  \
         print audit ledger as JSON\n  \
         tools                        list builtin tools as JSON\n  \
         bundle export CODE [--out FILE] [--db PATH]\n  \
         export TASK-BUNDLE/v1 (card + status + subtasks + audit)\n  \
         bundle import FILE [--db PATH]  import bundle into a store\n  \
         bundle verify FILE              validate bundle and print fingerprint\n  \
         adaptive --goal TEXT            coding agent: coding goals run a goal-driven\n  \
         iterate loop (sensing→edit/verify→self-repair, aligned with\n  \
         WorkBuddy Code / Trae); non-coding goals run dynamic DAG planning\n  \
         [--max-replans N] [--max-review-rounds N] [--self-consistency N] [--offline-plan]\n  \
         [--coding-loop T|F] [--no-coding-loop] [--repo-context T|F] [--no-repo-context]\n  \
         memory search|list|save|delete  manage cross-task memory ledger\n  \
         skills [--enabled-only] / skill enable|disable|delete NAME\n  \
         replans CODE                    print adaptive replan ledger as JSON\n  \
         reflections [CODE] [--limit N]  print structured self-reflections\n  \
         templates [--enabled-only] [--tenant T] / template enable|disable|delete ID\n  \
         feedback [--type T] [--target ID] [--tenant T] [--limit N]  print experience feedback ledger\n  \
         cases [--outcome S] [--tenant T] [--limit N]  print case reasoning ledger\n  \
         candidates [--code TASK] [--tenant T] [--limit N]  print plan candidate tournament ledger\n  \
         codemap [--workspace DIR] [--tenant T] [--limit N]  index/list local RepoMap ledger\n  \
         changes [--code TASK] [--tenant T] [--limit N]  print change impact & verification plans\n  \
         --version | -h               print version / this help"
    );
}
