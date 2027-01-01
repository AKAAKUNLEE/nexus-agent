//! T2 仓储层集成测试：全部离线，使用临时文件库或内存库。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use nexus_protocol::{Budget, PROTOCOL_VERSION, Role, SubTask, TaskCard};
use nexus_store::{
    APPROVAL_APPROVED, APPROVAL_PENDING, APPROVAL_REJECTED, ApprovalInput, Store, StoreError,
};
use serde_json::{Value, json};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// 当前 schema 版本（新增迁移时只改这里）。
const SCHEMA_VERSION: i64 = 13;

fn temp_store() -> (PathBuf, Store) {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("nexus-store-t2-{}-{n}.db", std::process::id()));
    cleanup_files(&path);
    let store = Store::open(&path).expect("open store");
    (path, store)
}

fn cleanup_files(path: &Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(format!("{}-wal", path.display()));
    let _ = std::fs::remove_file(format!("{}-shm", path.display()));
}

fn sample_card() -> TaskCard {
    TaskCard {
        protocol_version: PROTOCOL_VERSION.into(),
        code: "NEX7Q-1".into(),
        goal: "整理竞品资料并产出简报".into(),
        dag: vec![
            SubTask {
                id: "s1".into(),
                role: Role::Planner,
                depends_on: vec![],
                input: "拆解目标".into(),
                budget: Budget::default(),
            },
            SubTask {
                id: "s2".into(),
                role: Role::Researcher,
                depends_on: vec!["s1".into()],
                input: "检索".into(),
                budget: Budget::default(),
            },
            SubTask {
                id: "s3".into(),
                role: Role::Researcher,
                depends_on: vec!["s1".into()],
                input: "检索".into(),
                budget: Budget::default(),
            },
        ],
        constraints: Default::default(),
        approval_policy: Default::default(),
        context_refs: vec![],
    }
}

#[test]
fn migration_idempotent() {
    let (path, store) = temp_store();
    assert_eq!(store.user_version().unwrap(), SCHEMA_VERSION);
    drop(store);

    let store2 = Store::open(&path).unwrap();
    assert_eq!(store2.user_version().unwrap(), SCHEMA_VERSION);
    cleanup_files(&path);
}

#[test]
fn task_card_roundtrip() {
    let (path, store) = temp_store();
    let card = sample_card();
    store.insert_task(&card).unwrap();

    let loaded = store.get_task("NEX7Q-1").unwrap();
    assert_eq!(loaded, card);

    let tasks = store.list_tasks(None).unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].status, "pending");

    store.set_task_status("NEX7Q-1", "running").unwrap();
    assert_eq!(store.list_tasks(Some("running")).unwrap().len(), 1);
    assert_eq!(store.list_tasks(Some("done")).unwrap().len(), 0);
    cleanup_files(&path);
}

#[test]
fn invalid_card_rejected() {
    let (path, store) = temp_store();
    let mut card = sample_card();
    // 制造 s1 <-> s2 环
    card.dag[0].depends_on = vec!["s2".into()];
    let err = store.insert_task(&card).unwrap_err();
    assert!(matches!(err, StoreError::Protocol(_)));
    assert!(store.list_tasks(None).unwrap().is_empty());
    cleanup_files(&path);
}

#[test]
fn subtask_flow_and_resumable() {
    let (path, store) = temp_store();
    store.insert_task(&sample_card()).unwrap();

    let rows = store.list_subtasks("NEX7Q-1").unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|r| r.status == "pending"));
    assert_eq!(rows[1].depends_on, vec!["s1".to_string()]);

    store
        .set_subtask_status(
            "NEX7Q-1",
            "s1",
            "done",
            1,
            Some(&json!({"summary": "拆解完成"})),
        )
        .unwrap();
    store
        .set_subtask_status("NEX7Q-1", "s2", "cancelled", 0, None)
        .unwrap();

    // done 不重跑：resumable 只剩 s3
    let resumable = store.resumable_subtasks("NEX7Q-1").unwrap();
    let ids: Vec<&str> = resumable.iter().map(|r| r.subtask_id.as_str()).collect();
    assert_eq!(ids, vec!["s3"]);

    let s1 = store
        .list_subtasks("NEX7Q-1")
        .unwrap()
        .into_iter()
        .find(|r| r.subtask_id == "s1")
        .unwrap();
    assert_eq!(s1.attempt, 1);
    assert_eq!(s1.result.unwrap()["summary"], "拆解完成");

    let err = store
        .set_subtask_status("NEX7Q-1", "ghost", "done", 0, None)
        .unwrap_err();
    assert!(matches!(err, StoreError::NotFound(_)));
    cleanup_files(&path);
}

#[test]
fn restart_recovery() {
    let (path, store) = temp_store();
    store.insert_session("sess-1", "今日工作").unwrap();
    store.insert_task(&sample_card()).unwrap();
    store.set_task_status("NEX7Q-1", "running").unwrap();
    store.put_kv("counter", "42").unwrap();
    drop(store);

    let store2 = Store::open(&path).unwrap();
    assert_eq!(store2.user_version().unwrap(), SCHEMA_VERSION);
    assert_eq!(store2.journal_mode().unwrap().to_lowercase(), "wal");
    assert_eq!(store2.get_task("NEX7Q-1").unwrap(), sample_card());
    assert_eq!(
        store2
            .get_session("sess-1")
            .unwrap()
            .expect("session")
            .title,
        "今日工作"
    );
    assert_eq!(store2.get_kv("counter").unwrap().as_deref(), Some("42"));
    assert_eq!(store2.list_subtasks("NEX7Q-1").unwrap().len(), 3);
    cleanup_files(&path);
}

#[test]
fn checkpoint_latest_and_list() {
    let (path, store) = temp_store();
    store.insert_task(&sample_card()).unwrap();
    store
        .write_checkpoint("NEX7Q-1", "s2", 1, &json!({"step": 1}))
        .unwrap();
    store
        .write_checkpoint("NEX7Q-1", "s2", 2, &json!({"step": 2}))
        .unwrap();
    store
        .write_checkpoint("NEX7Q-1", "s2", 3, &json!({"step": 3}))
        .unwrap();
    // 同 seq 覆盖
    store
        .write_checkpoint("NEX7Q-1", "s2", 2, &json!({"step": 2, "revised": true}))
        .unwrap();

    let latest = store
        .latest_checkpoint("NEX7Q-1", "s2")
        .unwrap()
        .expect("latest");
    assert_eq!(latest.0, 3);
    assert_eq!(latest.1["step"], 3);

    let all = store.list_checkpoints("NEX7Q-1", "s2").unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all[1].1["revised"], true);

    assert!(store.latest_checkpoint("NEX7Q-1", "s9").unwrap().is_none());
    cleanup_files(&path);
}

#[test]
fn audit_order_and_filters() {
    let (path, store) = temp_store();
    store.insert_task(&sample_card()).unwrap();
    store
        .append_audit(
            "task_created",
            Some("NEX7Q-1"),
            None,
            Some("user"),
            &json!({"code": "NEX7Q-1"}),
        )
        .unwrap();
    store
        .append_audit(
            "subtask_started",
            Some("NEX7Q-1"),
            Some("s2"),
            Some("agent"),
            &json!({}),
        )
        .unwrap();
    store
        .append_audit("task_done", Some("OTHER-1"), None, Some("user"), &json!({}))
        .unwrap();
    store
        .append_audit(
            "subtask_done",
            Some("NEX7Q-1"),
            Some("s2"),
            Some("agent"),
            &json!({}),
        )
        .unwrap();

    let all = store.query_audit(None, None, 100).unwrap();
    assert_eq!(all.len(), 4);
    assert!(all.windows(2).all(|w| w[0].seq < w[1].seq));
    assert_eq!(all[0].kind, "task_created");

    assert_eq!(
        store.query_audit(Some("NEX7Q-1"), None, 100).unwrap().len(),
        3
    );
    let by_kind = store
        .query_audit(None, Some("subtask_started"), 100)
        .unwrap();
    assert_eq!(by_kind.len(), 1);
    assert_eq!(by_kind[0].subtask_id.as_deref(), Some("s2"));

    // 只追加语义：无 update/delete API，新记录 seq 单调更大
    let seq = store
        .append_audit("task_done", None, None, None, &json!({}))
        .unwrap();
    assert!(seq > all.last().unwrap().seq);
    cleanup_files(&path);
}

#[test]
fn concurrent_writes_no_deadlock() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let mut handles = Vec::new();
    for t in 0..2u32 {
        let store = Arc::clone(&store);
        handles.push(std::thread::spawn(move || {
            for i in 0..50 {
                store
                    .append_audit(
                        "concurrent",
                        Some("NEX-C"),
                        Some(format!("s{i}").as_str()),
                        Some(format!("t{t}").as_str()),
                        &json!({"i": i}),
                    )
                    .unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let entries = store.query_audit(None, None, 200).unwrap();
    assert_eq!(entries.len(), 100);
    let seqs: HashSet<i64> = entries.iter().map(|e| e.seq).collect();
    assert_eq!(seqs.len(), 100);
}

#[test]
fn kv_roundtrip() {
    let (path, store) = temp_store();
    assert_eq!(store.get_kv("missing").unwrap(), None);
    store.put_kv("k", "v1").unwrap();
    assert_eq!(store.get_kv("k").unwrap().as_deref(), Some("v1"));
    store.put_kv("k", "v2").unwrap();
    assert_eq!(store.get_kv("k").unwrap().as_deref(), Some("v2"));
    assert_eq!(store.journal_mode().unwrap().to_lowercase(), "wal");
    cleanup_files(&path);
}

// ---------------------------------------------------------------------------
// T8：审批持久化（迁移 v2）与审计增量游标
// ---------------------------------------------------------------------------

/// 构造一条待决审批入参（`detail` 由调用方持有）。
fn pending<'a>(code: &'a str, task: &'a str, detail: &'a Value) -> ApprovalInput<'a> {
    ApprovalInput {
        code,
        task_code: task,
        subtask_id: None,
        kind: "plan",
        risk: "low",
        tool: None,
        detail,
    }
}

#[test]
fn migration_v2_applies_on_top_of_v1_database() {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path =
        std::env::temp_dir().join(format!("nexus-store-t8-v1-{}-{n}.db", std::process::id()));
    cleanup_files(&path);

    // 手工搭一个停在 v1 的旧库（只建 tasks 表即可验证升级路径）。
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE tasks (
                id         TEXT PRIMARY KEY,
                code       TEXT NOT NULL UNIQUE,
                goal       TEXT NOT NULL,
                card_json  TEXT NOT NULL,
                status     TEXT NOT NULL,
                created_ms INTEGER NOT NULL,
                updated_ms INTEGER NOT NULL
             );
             INSERT INTO tasks(id, code, goal, card_json, status, created_ms, updated_ms)
             VALUES ('OLD-1', 'OLD-1', '旧库任务', '{}', 'done', 1, 1);
             PRAGMA user_version = 1;",
        )
        .unwrap();
    }

    let store = Store::open(&path).unwrap();
    assert_eq!(
        store.user_version().unwrap(),
        SCHEMA_VERSION,
        "v1 旧库应被升到当前版本"
    );

    // v1 数据完好
    let tasks = store.list_tasks(None).unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].code, "OLD-1");
    assert_eq!(tasks[0].goal, "旧库任务");

    // v2 表可用
    let detail = json!({"note": "v2"});
    store
        .insert_pending_approval(&pending("APR-V2", "OLD-1", &detail))
        .unwrap();
    assert_eq!(store.list_pending_approvals().unwrap().len(), 1);
    cleanup_files(&path);
}

#[test]
fn reopen_is_idempotent_and_preserves_approvals() {
    let (path, store) = temp_store();
    let detail = json!({"step": 1});
    store
        .insert_pending_approval(&pending("APR-REOPEN", "T-REOPEN", &detail))
        .unwrap();
    drop(store);

    let store = Store::open(&path).unwrap();
    assert_eq!(store.user_version().unwrap(), SCHEMA_VERSION);
    let pending_rows = store.list_pending_approvals().unwrap();
    assert_eq!(pending_rows.len(), 1, "重开库不应丢失待决审批");
    assert_eq!(pending_rows[0].status, APPROVAL_PENDING);
    assert_eq!(pending_rows[0].detail, detail);
    cleanup_files(&path);
}

#[test]
fn approval_lifecycle_and_resolve_is_idempotent() {
    let (_path, store) = temp_store();
    let detail = json!({"path": "x"});
    store
        .insert_pending_approval(&ApprovalInput {
            code: "APR-A",
            task_code: "T-A",
            subtask_id: Some("s1"),
            kind: "tool_call",
            risk: "high",
            tool: Some("fs_write"),
            detail: &detail,
        })
        .unwrap();
    let empty = json!({});
    store
        .insert_pending_approval(&pending("APR-B", "T-A", &empty))
        .unwrap();

    let rows = store.list_pending_approvals().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|a| a.status == APPROVAL_PENDING));

    let got = store.get_approval("APR-A").unwrap().unwrap();
    assert_eq!(got.task_code, "T-A");
    assert_eq!(got.subtask_id.as_deref(), Some("s1"));
    assert_eq!(got.tool.as_deref(), Some("fs_write"));
    assert_eq!(got.risk, "high");
    assert_eq!(got.detail, detail);
    assert!(got.decided_ms.is_none());

    assert!(
        store
            .resolve_approval("APR-A", APPROVAL_APPROVED, "ui", None)
            .unwrap()
    );
    // 重复决定不得覆盖既有结论
    assert!(
        !store
            .resolve_approval("APR-A", APPROVAL_REJECTED, "ui", Some("late"))
            .unwrap()
    );
    let after = store.get_approval("APR-A").unwrap().unwrap();
    assert_eq!(after.status, APPROVAL_APPROVED);
    assert_eq!(after.actor.as_deref(), Some("ui"));
    assert!(after.reason.is_none());
    assert!(after.decided_ms.is_some());

    // 未知 code：resolve 返回 false，get 返回 None
    assert!(
        !store
            .resolve_approval("APR-NOPE", APPROVAL_APPROVED, "ui", None)
            .unwrap()
    );
    assert!(store.get_approval("APR-NOPE").unwrap().is_none());
}

#[test]
fn approval_code_must_be_unique() {
    let (_path, store) = temp_store();
    let detail = json!({});
    store
        .insert_pending_approval(&pending("APR-DUP", "T-DUP", &detail))
        .unwrap();
    let err = store
        .insert_pending_approval(&pending("APR-DUP", "T-DUP", &detail))
        .unwrap_err();
    assert!(
        matches!(err, StoreError::Db(_)),
        "重复 code 应触发 UNIQUE 冲突，实际 {err:?}"
    );
}

#[test]
fn reject_pending_approvals_is_fail_safe_bulk() {
    let (_path, store) = temp_store();
    let detail = json!({});
    for i in 0..3 {
        let code = format!("APR-F{i}");
        store
            .insert_pending_approval(&pending(&code, "T-F", &detail))
            .unwrap();
    }
    store
        .insert_pending_approval(&pending("APR-KEEP", "T-F", &detail))
        .unwrap();
    store
        .resolve_approval("APR-KEEP", APPROVAL_APPROVED, "ui", None)
        .unwrap();

    let handled = store
        .reject_pending_approvals("system:recovered", "kernel restarted; fail-safe deny")
        .unwrap();
    assert_eq!(handled, 3, "只结清遗留 pending，已决的不算");
    assert!(store.list_pending_approvals().unwrap().is_empty());

    for i in 0..3 {
        let row = store.get_approval(&format!("APR-F{i}")).unwrap().unwrap();
        assert_eq!(row.status, APPROVAL_REJECTED);
        assert_eq!(row.actor.as_deref(), Some("system:recovered"));
        assert!(row.decided_ms.is_some());
    }
    assert_eq!(
        store.get_approval("APR-KEEP").unwrap().unwrap().status,
        APPROVAL_APPROVED
    );
}

#[test]
fn audit_since_cursor_returns_only_newer_entries() {
    let (_path, store) = temp_store();
    for i in 0..3 {
        store
            .append_audit("tick", Some("T-S"), None, None, &json!({"i": i}))
            .unwrap();
    }

    // after_seq=None 与旧 API 等价
    assert_eq!(
        store
            .query_audit_since(Some("T-S"), None, None, 100)
            .unwrap()
            .len(),
        store.query_audit(Some("T-S"), None, 100).unwrap().len()
    );

    let all = store.query_audit(Some("T-S"), None, 100).unwrap();
    let first = all[0].seq;
    let last = all[2].seq;

    let newer = store
        .query_audit_since(Some("T-S"), None, Some(first), 100)
        .unwrap();
    assert_eq!(newer.len(), 2);
    assert_eq!(newer[0].payload["i"], 1);
    assert_eq!(newer[1].payload["i"], 2);
    assert!(newer.windows(2).all(|w| w[0].seq < w[1].seq));

    // 游标追平后为空（增量轮询的收敛条件）
    assert!(
        store
            .query_audit_since(Some("T-S"), None, Some(last), 100)
            .unwrap()
            .is_empty()
    );
}
