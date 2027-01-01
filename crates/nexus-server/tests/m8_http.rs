//! M8 自适应智能层 HTTP 端到端测试：记忆租户隔离、技能审批门禁、重规划查询与自适应任务受理。

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use common::{MockResponse, MockServer, TempWorkspace, write_config};
use nexus_server::engine::EngineOptions;
use nexus_server::serve::{ServeOptions, spawn};
use nexus_store::{
    AgentCaseInput, AgentFeedbackInput, CASE_OUTCOME_SUCCESS, CASE_SCOPE_TENANT, ChangeSetInput,
    FEEDBACK_OUTCOME_SUCCESS, FEEDBACK_TARGET_MEMORY, MEMORY_SCOPE_TENANT, PlanCandidateInput,
    ROLE_MEMBER, ROLE_OWNER, RepoFileInput, Store,
};
use serde_json::{Value, json};

fn http(port: u16, method: &str, path: &str, token: Option<&str>, body: Option<&str>) -> (u16, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to serve");
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let body = body.unwrap_or("");
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(t) = token {
        head.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).expect("write head");
    stream.write_all(body.as_bytes()).expect("write body");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response");
    let raw = String::from_utf8_lossy(&raw).into_owned();
    let (_, content) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status = raw
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("http status");
    let value = serde_json::from_str(content).unwrap_or_else(|_| json!({"raw": content}));
    (status, value)
}

fn setup(tag: &str) -> (TempWorkspace, std::path::PathBuf, u16, MockServer) {
    let counter = Arc::new(AtomicUsize::new(0));
    let c = counter.clone();
    let model = MockServer::start(move |req| {
        let n = c.fetch_add(1, Ordering::SeqCst);
        let content = if req.body.contains("你是 NexusAgent 的规划器") {
            // 关闭 LLM 规划：返回非法 JSON 触发确定性启发式兜底
            "not a plan"
        } else if req.body.contains("REVIEW:") || n % 3 == 2 {
            "REVIEW:PASS 验收通过"
        } else {
            "完成子任务"
        };
        MockResponse::json(200, common::chat_body(content, 5, 3))
    });
    let ws = TempWorkspace::new(tag);
    let config = write_config(&ws.root, &model.url);
    let db = ws.root.join("Data").join("nexus.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let running = spawn(ServeOptions {
        host: "127.0.0.1".into(),
        port: 0,
        token: None,
        web_dir: None,
        engine: EngineOptions {
            db_path: db.clone(),
            config_path: Some(config),
            workspace_root: ws.root.clone(),
            approval_timeout: Duration::from_secs(10),
        },
        service: "cloud",
        multi_tenant: true,
        rate_limit_per_min: 0,
        token_ttl_days: 0,
        alert_webhook: String::new(),
    })
    .expect("spawn cloud");
    (ws, db, running.port, model)
}

fn token_for(db: &Path, tenant: &str, role: &str) -> String {
    let store = Store::open(db).unwrap();
    let t = store.create_tenant(tenant, "pro").unwrap();
    let u = store.create_user(&t.id, &format!("{tenant}-{role}"), role).unwrap();
    let (_, tok) = store.issue_token(&u.id, "m8").unwrap();
    tok
}

#[test]
fn m8_http_memory_isolation_skills_rbac_and_adaptive_acceptance() {
    let (_ws, db, port, _model) = setup("m8-http");
    let owner_a = token_for(&db, "Acme", ROLE_OWNER);
    let member_a = token_for(&db, "Acme", ROLE_MEMBER);
    let owner_b = token_for(&db, "Beta", ROLE_OWNER);

    // 1) 记忆写入强制租户作用域，跨租户不可见
    let (status, body) = http(
        port,
        "POST",
        "/api/memories",
        Some(&owner_a),
        Some(&json!({
            "title": "部署前核对配置",
            "content": "先检查 model.toml",
            "tags": ["deploy", "config"],
            "scope": "global"
        }).to_string()),
    );
    assert_eq!(status, 201, "body={body}");
    assert_eq!(body["memory"]["scope"], MEMORY_SCOPE_TENANT);
    assert!(!body["memory"]["tenant_id"].as_str().unwrap().is_empty());

    let (_, found) = http(port, "GET", "/api/memories?q=deploy", Some(&owner_a), None);
    assert_eq!(found["count"], 1);
    let (_, hidden) = http(port, "GET", "/api/memories?q=deploy", Some(&owner_b), None);
    assert_eq!(hidden["count"], 0);

    // 2) 沉淀技能默认待审批；member 不可审批，owner 可启用
    let store = Store::open(&db).unwrap();
    store
        .save_agent_skill(nexus_store::AgentSkillInput {
            id: "s-http".into(),
            name: "deploy-check".into(),
            description: "部署前检查".into(),
            trigger_tags: vec!["deploy".into()],
            steps: vec!["fs_read".into()],
            required_perms: "read".into(),
            risk: "low".into(),
            approval_required: true,
            source_task_code: "seed".into(),
            enabled: false,
        })
        .unwrap();
    let (_, skills) = http(port, "GET", "/api/skills", Some(&member_a), None);
    assert_eq!(skills["count"], 1);
    assert_eq!(skills["skills"][0]["enabled"], false);

    let (status, _) = http(
        port,
        "POST",
        "/api/skills/enable",
        Some(&member_a),
        Some(&json!({"name": "deploy-check"}).to_string()),
    );
    assert_eq!(status, 403);
    let (status, _) = http(
        port,
        "POST",
        "/api/skills/enable",
        Some(&owner_a),
        Some(&json!({"name": "deploy-check"}).to_string()),
    );
    assert_eq!(status, 200);
    let (_, enabled) = http(port, "GET", "/api/skills?enabled_only=true", Some(&owner_a), None);
    assert_eq!(enabled["count"], 1);

    // 3) 自适应受理 + 异步落库（记忆、技能、重规划账本）
    let (status, accepted) = http(
        port,
        "POST",
        "/api/adaptive",
        Some(&owner_a),
        Some(&json!({"goal": "整理会议纪要", "approval_policy": "never"}).to_string()),
    );
    assert_eq!(status, 202, "body={accepted}");
    assert_eq!(accepted["mode"], "adaptive");

    let mut found_task = false;
    for _ in 0..40 {
        let (_, tasks) = http(port, "GET", "/api/tasks", Some(&owner_a), None);
        if tasks["tasks"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|t| t["code"].as_str().is_some_and(|c| c.starts_with("adaptive-"))))
        {
            found_task = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(found_task, "adaptive task should be recorded");
    let (status, _) = http(port, "GET", "/api/replans?code=unknown", Some(&owner_a), None);
    assert_eq!(status, 403);
    let (status, replans) = http(
        port,
        "GET",
        &format!("/api/replans?code={}", accepted["code"].as_str().unwrap()),
        Some(&owner_a),
        None,
    );
    assert_eq!(status, 200);
    assert_eq!(replans["count"], 0);
}

#[test]
fn m9_http_reflections_templates_and_rbac() {
    let (_ws, db, port, _model) = setup("m9-http");
    let owner_a = token_for(&db, "Acme", ROLE_OWNER);
    let member_a = token_for(&db, "Acme", ROLE_MEMBER);
    let owner_b = token_for(&db, "Beta", ROLE_OWNER);
    let store = Store::open(&db).unwrap();
    // 建立归属 Acme 的任务以便验证反思可见性
    store
        .insert_task(&nexus_protocol::TaskCard {
            protocol_version: nexus_protocol::PROTOCOL_VERSION.to_owned(),
            code: "adaptive-m9".into(),
            goal: "检查部署清单".into(),
            dag: vec![nexus_protocol::SubTask {
                id: "research".into(),
                role: nexus_protocol::Role::Researcher,
                depends_on: vec![],
                input: "检查".into(),
                budget: Default::default(),
            }],
            constraints: nexus_protocol::Constraints::default(),
            approval_policy: nexus_protocol::ApprovalPolicy::Never,
            context_refs: Vec::new(),
        })
        .unwrap();
    let tenant_id = store
        .list_tenants()
        .unwrap()
        .into_iter()
        .find(|t| t.name == "Acme")
        .unwrap()
        .id;
    store.claim_task_tenant("adaptive-m9", &tenant_id).unwrap();
    let refl = store
        .save_agent_reflection("adaptive-m9", 1, "检查部署清单", "success", 0.95, vec!["2/2 完成".into()], "保持计划")
        .unwrap();
    let tpl = store
        .save_agent_plan_template(nexus_store::AgentPlanTemplateInput {
            id: "tpl-http".into(),
            name: "deploy-check".into(),
            pattern_key: "deploy".into(),
            title: "部署核对".into(),
            goal_hint: "检查部署清单".into(),
            tags: vec!["deploy".into()],
            dag: json!({"dag": []}),
            required_perms: "read".into(),
            scope: nexus_store::TEMPLATE_SCOPE_TENANT.to_owned(),
            tenant_id: tenant_id.clone(),
        })
        .unwrap();
    assert!(!tpl.enabled);

    let (status, list) = http(port, "GET", "/api/reflections?code=adaptive-m9", Some(&owner_a), None);
    assert_eq!(status, 200, "body={list}");
    assert_eq!(list["count"], 1);
    assert_eq!(list["reflections"][0]["seq"], refl.seq);
    let (status, _) = http(port, "GET", "/api/reflections?code=adaptive-m9", Some(&owner_b), None);
    assert_eq!(status, 403);
    let (_, all) = http(port, "GET", "/api/reflections", Some(&owner_b), None);
    assert_eq!(all["count"], 0, "跨租户反思不可见");

    let (_, templates) = http(port, "GET", "/api/templates", Some(&owner_a), None);
    assert_eq!(templates["count"], 1);
    assert_eq!(templates["templates"][0]["enabled"], false);
    let (_, other_templates) = http(port, "GET", "/api/templates", Some(&owner_b), None);
    assert_eq!(other_templates["count"], 0);

    let (status, _) = http(
        port,
        "POST",
        "/api/templates/enable",
        Some(&member_a),
        Some(&json!({"id": "tpl-http"}).to_string()),
    );
    assert_eq!(status, 403);
    let (status, _) = http(
        port,
        "POST",
        "/api/templates/enable",
        Some(&owner_b),
        Some(&json!({"id": "tpl-http"}).to_string()),
    );
    assert_eq!(status, 403);
    let (status, enabled) = http(
        port,
        "POST",
        "/api/templates/enable",
        Some(&owner_a),
        Some(&json!({"id": "tpl-http"}).to_string()),
    );
    assert_eq!(status, 200, "body={enabled}");
    assert_eq!(enabled["enabled"], true);
    let (_, enabled_list) = http(port, "GET", "/api/templates?enabled_only=true", Some(&owner_a), None);
    assert_eq!(enabled_list["count"], 1);
}

#[test]
fn m10_http_feedback_ledger_tenant_isolation() {
    let (_ws, db, port, _model) = setup("m10-http");
    let owner_a = token_for(&db, "Acme", ROLE_OWNER);
    let owner_b = token_for(&db, "Beta", ROLE_OWNER);
    let store = Store::open(&db).unwrap();
    let tenants = store.list_tenants().unwrap();
    let id_a = tenants.iter().find(|t| t.name == "Acme").unwrap().id.clone();
    let id_b = tenants.iter().find(|t| t.name == "Beta").unwrap().id.clone();
    for (tenant_id, target) in [(&id_a, "mem-a"), (&id_b, "mem-b")] {
        store
            .apply_agent_feedback(AgentFeedbackInput {
                task_code: "t-fb-http".into(),
                round: 1,
                tenant_id: tenant_id.clone(),
                target_type: FEEDBACK_TARGET_MEMORY.into(),
                target_id: target.into(),
                outcome: FEEDBACK_OUTCOME_SUCCESS.into(),
                reason: "http check".into(),
            })
            .unwrap();
    }

    let (status, list_a) = http(port, "GET", "/api/feedback?limit=50", Some(&owner_a), None);
    assert_eq!(status, 200, "body={list_a}");
    assert_eq!(list_a["count"], 1);
    assert_eq!(list_a["feedback"][0]["target_id"], "mem-a");
    let (_, list_b) = http(port, "GET", "/api/feedback?limit=50", Some(&owner_b), None);
    assert_eq!(list_b["count"], 1);
    assert_eq!(list_b["feedback"][0]["target_id"], "mem-b");
    let (_, filtered) = http(
        port,
        "GET",
        "/api/feedback?target_type=memory&target_id=mem-a",
        Some(&owner_a),
        None,
    );
    assert_eq!(filtered["count"], 1);
    let (status, _) = http(port, "GET", "/api/feedback", None, None);
    assert_eq!(status, 401);
}

#[test]
fn m11_http_case_ledger_tenant_isolation() {
    let (_ws, db, port, _model) = setup("m11-http");
    let owner_a = token_for(&db, "Acme", ROLE_OWNER);
    let owner_b = token_for(&db, "Beta", ROLE_OWNER);
    let store = Store::open(&db).unwrap();
    let tenants = store.list_tenants().unwrap();
    let id_a = tenants.iter().find(|t| t.name == "Acme").unwrap().id.clone();
    let id_b = tenants.iter().find(|t| t.name == "Beta").unwrap().id.clone();
    for (tenant_id, suffix) in [(&id_a, "a"), (&id_b, "b")] {
        store
            .save_agent_case(AgentCaseInput {
                id: format!("case-{suffix}"),
                goal: format!("检查服务健康-{suffix}"),
                tags: vec!["健康".into()],
                outcome: CASE_OUTCOME_SUCCESS.into(),
                clarifications: vec!["验收标准是什么？".into()],
                assumptions: vec!["按最小交付执行".into()],
                dag_pattern: json!([{"id": "research", "role": "researcher"}]),
                lesson: "先只读诊断".into(),
                scope: CASE_SCOPE_TENANT.into(),
                tenant_id: tenant_id.clone(),
            })
            .unwrap();
    }

    let (status, list_a) = http(port, "GET", "/api/cases?limit=50", Some(&owner_a), None);
    assert_eq!(status, 200, "body={list_a}");
    assert_eq!(list_a["count"], 1);
    assert_eq!(list_a["cases"][0]["id"], "case-a");
    let (_, list_b) = http(port, "GET", "/api/cases?limit=50", Some(&owner_b), None);
    assert_eq!(list_b["count"], 1);
    assert_eq!(list_b["cases"][0]["id"], "case-b");
    let (_, filtered) = http(
        port,
        "GET",
        "/api/cases?outcome=failure",
        Some(&owner_a),
        None,
    );
    assert_eq!(filtered["count"], 0);
    let (status, _) = http(port, "GET", "/api/cases", None, None);
    assert_eq!(status, 401);
}

#[test]
fn m12_http_candidate_ledger_tenant_isolation() {
    let (_ws, db, port, _model) = setup("m12-http");
    let owner_a = token_for(&db, "Acme", ROLE_OWNER);
    let owner_b = token_for(&db, "Beta", ROLE_OWNER);
    let store = Store::open(&db).unwrap();
    let tenants = store.list_tenants().unwrap();
    let id_a = tenants.iter().find(|t| t.name == "Acme").unwrap().id.clone();
    let id_b = tenants.iter().find(|t| t.name == "Beta").unwrap().id.clone();
    for (tenant_id, suffix) in [(&id_a, "a"), (&id_b, "b")] {
        store
            .save_plan_candidates(&[
                PlanCandidateInput {
                    id: format!("cand-{suffix}-coding"),
                    task_code: format!("task-{suffix}"),
                    round: 1,
                    strategy: "coding".into(),
                    dag: json!([{"id": "requirements"}]),
                    score: 2.1,
                    reasons: vec!["研发闭环含独立测试验证阶段".into()],
                    selected: true,
                    tenant_id: tenant_id.clone(),
                },
                PlanCandidateInput {
                    id: format!("cand-{suffix}-lean"),
                    task_code: format!("task-{suffix}"),
                    round: 1,
                    strategy: "lean".into(),
                    dag: json!([{"id": "deliver"}]),
                    score: 0.8,
                    reasons: vec!["fewer steps".into()],
                    selected: false,
                    tenant_id: tenant_id.clone(),
                },
            ])
            .unwrap();
    }

    let (status, list_a) = http(port, "GET", "/api/candidates?limit=50", Some(&owner_a), None);
    assert_eq!(status, 200, "body={list_a}");
    assert_eq!(list_a["count"], 2);
    assert!(list_a["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["id"] == "cand-a-coding" && c["selected"] == true));
    let (_, list_b) = http(port, "GET", "/api/candidates?limit=50", Some(&owner_b), None);
    assert_eq!(list_b["count"], 2);
    assert!(list_b["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["tenant_id"] == id_b));
    let (_, filtered) = http(
        port,
        "GET",
        "/api/candidates?code=task-a",
        Some(&owner_a),
        None,
    );
    assert_eq!(filtered["count"], 2);
    assert!(filtered["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["task_code"] == "task-a"));
    let (status, _) = http(port, "GET", "/api/candidates", None, None);
    assert_eq!(status, 401);
}

#[test]
fn m13_http_repo_map_and_changes_tenant_isolation() {
    let (_ws, db, port, _model) = setup("m13-http");
    let owner_a = token_for(&db, "Acme", ROLE_OWNER);
    let owner_b = token_for(&db, "Beta", ROLE_OWNER);
    let store = Store::open(&db).unwrap();
    let tenants = store.list_tenants().unwrap();
    let id_a = tenants.iter().find(|t| t.name == "Acme").unwrap().id.clone();
    let id_b = tenants.iter().find(|t| t.name == "Beta").unwrap().id.clone();
    for (tenant_id, suffix) in [(&id_a, "a"), (&id_b, "b")] {
        store
            .save_repo_files(&[RepoFileInput {
                path: format!("src/{suffix}.rs"),
                language: "rust".into(),
                symbols: vec![format!("fn_{suffix}")],
                imports: vec!["crate/common".into()],
                hash: "deadbeef".into(),
                lines: 12,
                tenant_id: tenant_id.clone(),
            }])
            .unwrap();
        store
            .save_change_set(&ChangeSetInput {
                id: format!("cs-{suffix}"),
                task_code: format!("task-{suffix}"),
                round: 1,
                files: vec![format!("src/{suffix}.rs")],
                impact: vec!["src/main.rs".into()],
                verification: vec!["cargo test -p nexus-runtime".into()],
                status: "completed".into(),
                tenant_id: tenant_id.clone(),
            })
            .unwrap();
    }

    let (status, map_a) = http(port, "GET", "/api/repo-map?limit=50", Some(&owner_a), None);
    assert_eq!(status, 200, "body={map_a}");
    assert_eq!(map_a["count"], 1);
    assert_eq!(map_a["files"][0]["path"], "src/a.rs");
    let (_, map_b) = http(port, "GET", "/api/repo-map?limit=50", Some(&owner_b), None);
    assert_eq!(map_b["files"][0]["path"], "src/b.rs");

    let (status, changes_a) = http(port, "GET", "/api/changes?limit=50", Some(&owner_a), None);
    assert_eq!(status, 200, "body={changes_a}");
    assert_eq!(changes_a["count"], 1);
    assert_eq!(changes_a["changes"][0]["id"], "cs-a");
    let (_, filtered) = http(
        port,
        "GET",
        "/api/changes?code=task-a",
        Some(&owner_a),
        None,
    );
    assert_eq!(filtered["count"], 1);
    let (_, empty) = http(
        port,
        "GET",
        "/api/changes?code=task-b",
        Some(&owner_a),
        None,
    );
    assert_eq!(empty["count"], 0);

    let (status, _) = http(port, "GET", "/api/repo-map", None, None);
    assert_eq!(status, 401);
    let (status, _) = http(port, "GET", "/api/changes", None, None);
    assert_eq!(status, 401);
}
