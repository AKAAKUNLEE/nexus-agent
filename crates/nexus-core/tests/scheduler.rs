//! T3 调度器故障注入测试套件。
//!
//! 覆盖：依赖顺序、并发上限、重试退避、级联取消、不可重试快败、断点续跑、
//! 任务取消、双调度器并发互斥、随机故障收敛、审计完整性、检查点携带、deadline。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use nexus_core::{
    ExecError, Scheduler, SchedulerConfig, SubTaskExecutor, SubTaskOutcome, SubTaskRequest,
};
use nexus_protocol::{
    Budget, Constraints, PROTOCOL_VERSION, Privacy, Role, SubTask, TaskCard, Usage,
};
use nexus_store::Store;
use serde_json::{Value, json};

// ---------------- 测试脚手架 ----------------

/// 测试执行器：按「剩余失败次数」注入失败，可注入延迟、检查点快照、可重试性；
/// 记录每次调用的 (subtask_id, attempt, 收到的 checkpoint)，并追踪并发峰值。
struct MockExecutor {
    fail_remaining: Mutex<HashMap<String, usize>>,
    retryable: Mutex<HashMap<String, bool>>,
    delay_ms: Mutex<HashMap<String, u64>>,
    snapshot: Mutex<HashMap<String, Value>>,
    calls: Mutex<Vec<(String, i64, Option<Value>)>>,
    current: AtomicUsize,
    peak: AtomicUsize,
}

impl MockExecutor {
    fn new() -> Self {
        Self {
            fail_remaining: Mutex::new(HashMap::new()),
            retryable: Mutex::new(HashMap::new()),
            delay_ms: Mutex::new(HashMap::new()),
            snapshot: Mutex::new(HashMap::new()),
            calls: Mutex::new(Vec::new()),
            current: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        }
    }

    /// 注入：`id` 的前 n 次执行失败；`retryable` 决定调度器是否退避重试。
    fn fail_n_times(&self, id: &str, n: usize, retryable: bool) {
        self.fail_remaining
            .lock()
            .unwrap()
            .insert(id.to_string(), n);
        self.retryable
            .lock()
            .unwrap()
            .insert(id.to_string(), retryable);
    }

    fn set_delay(&self, id: &str, ms: u64) {
        self.delay_ms.lock().unwrap().insert(id.to_string(), ms);
    }

    fn set_snapshot(&self, id: &str, snapshot: Value) {
        self.snapshot
            .lock()
            .unwrap()
            .insert(id.to_string(), snapshot);
    }

    fn call_count(&self, id: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(cid, _, _)| cid == id)
            .count()
    }

    /// `id` 的全部调用：(attempt, 收到的 checkpoint)。
    fn calls_for(&self, id: &str) -> Vec<(i64, Option<Value>)> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(cid, _, _)| cid == id)
            .map(|(_, attempt, ckpt)| (*attempt, ckpt.clone()))
            .collect()
    }

    fn peak(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }
}

impl SubTaskExecutor for MockExecutor {
    fn execute(&self, req: &SubTaskRequest) -> Result<SubTaskOutcome, ExecError> {
        let cur = self.current.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(cur, Ordering::SeqCst);
        self.calls.lock().unwrap().push((
            req.subtask_id.clone(),
            req.attempt,
            req.checkpoint.clone(),
        ));

        if let Some(ms) = self.delay_ms.lock().unwrap().get(&req.subtask_id).copied() {
            std::thread::sleep(Duration::from_millis(ms));
        }

        let outcome = {
            let mut remaining = self.fail_remaining.lock().unwrap();
            let should_fail = match remaining.get_mut(&req.subtask_id) {
                Some(n) if *n > 0 => {
                    *n -= 1;
                    true
                }
                _ => false,
            };
            if should_fail {
                let retryable = self
                    .retryable
                    .lock()
                    .unwrap()
                    .get(&req.subtask_id)
                    .copied()
                    .unwrap_or(true);
                Err(ExecError {
                    message: format!("injected failure: {}", req.subtask_id),
                    retryable,
                })
            } else {
                Ok(SubTaskOutcome {
                    summary: format!("done:{}", req.subtask_id),
                    artifacts: Vec::new(),
                    usage: Usage::default(),
                    snapshot: self.snapshot.lock().unwrap().get(&req.subtask_id).cloned(),
                })
            }
        };

        self.current.fetch_sub(1, Ordering::SeqCst);
        outcome
    }
}

fn sub(id: &str, deps: &[&str], max_retries: u8) -> SubTask {
    SubTask {
        id: id.to_string(),
        role: Role::Executor,
        depends_on: deps.iter().map(|d| d.to_string()).collect(),
        input: format!("input-{id}"),
        budget: Budget {
            max_retries,
            ..Default::default()
        },
    }
}

fn card(code: &str, dag: Vec<SubTask>, max_parallel: u8, deadline_secs: Option<u64>) -> TaskCard {
    TaskCard {
        protocol_version: PROTOCOL_VERSION.to_string(),
        code: code.to_string(),
        goal: format!("goal of {code}"),
        dag,
        constraints: Constraints {
            deadline_secs,
            max_parallel,
            privacy: Privacy::Local,
        },
        approval_policy: Default::default(),
        context_refs: Vec::new(),
    }
}

/// 快速退避配置：让重试类测试保持毫秒级。
fn fast_config() -> SchedulerConfig {
    SchedulerConfig {
        retry_base_ms: 5,
        retry_cap_ms: 50,
    }
}

/// xorshift64：避免引入 rand 依赖，且故障序列可精确复现。
fn xorshift(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

// ---------------- 12 项故障注入测试 ----------------

/// ① 线性链：严格按依赖顺序 s1 -> s2 -> s3 执行。
#[test]
fn linear_chain_runs_in_dependency_order() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    store
        .insert_task(&card(
            "T-CHAIN",
            vec![
                sub("s1", &[], 0),
                sub("s2", &["s1"], 0),
                sub("s3", &["s2"], 0),
            ],
            3,
            None,
        ))
        .unwrap();
    let mock = MockExecutor::new();
    let sched = Scheduler::new(store.clone(), fast_config());
    let report = sched.run_task("T-CHAIN", &mock).unwrap();

    assert_eq!(report.status, "done");
    assert_eq!(report.total, 3);
    assert_eq!(report.done, 3);
    let order: Vec<String> = mock
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(id, _, _)| id.clone())
        .collect();
    assert_eq!(order, vec!["s1", "s2", "s3"]);
}

/// ② 并发上限：6 个独立叶子 + max_parallel=2，峰值并发不超过 2。
#[test]
fn parallel_cap_respected() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let dag: Vec<SubTask> = (0..6).map(|i| sub(&format!("leaf{i}"), &[], 0)).collect();
    store.insert_task(&card("T-PAR", dag, 2, None)).unwrap();
    let mock = MockExecutor::new();
    for i in 0..6 {
        mock.set_delay(&format!("leaf{i}"), 30);
    }
    let sched = Scheduler::new(store.clone(), fast_config());
    let report = sched.run_task("T-PAR", &mock).unwrap();

    assert_eq!(report.status, "done");
    assert_eq!(report.done, 6);
    assert!(
        mock.peak() <= 2,
        "peak concurrency {} exceeded cap 2",
        mock.peak()
    );
}

/// ③ 重试后成功：可重试失败 2 次 + max_retries=2 → 第 3 次成功，审计留有退避重试记录。
#[test]
fn retryable_failure_then_success() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    store
        .insert_task(&card("T-RETRY", vec![sub("s1", &[], 2)], 3, None))
        .unwrap();
    let mock = MockExecutor::new();
    mock.fail_n_times("s1", 2, true);
    let sched = Scheduler::new(store.clone(), fast_config());
    let report = sched.run_task("T-RETRY", &mock).unwrap();

    assert_eq!(report.status, "done");
    assert_eq!(report.attempts_total, 3);
    let attempts: Vec<i64> = mock.calls_for("s1").into_iter().map(|(a, _)| a).collect();
    assert_eq!(attempts, vec![1, 2, 3]);
    let rows = store.list_subtasks("T-RETRY").unwrap();
    assert_eq!(rows[0].status, "done");
    assert_eq!(rows[0].attempt, 3);
    let retries = store
        .query_audit(Some("T-RETRY"), Some("subtask_retry"), 100)
        .unwrap();
    assert_eq!(retries.len(), 2);
}

/// ④ 永久失败级联：s1 恒败（不可重试）→ pending 后代 s2/s3 被级联取消。
#[test]
fn permanent_failure_cascades_to_descendants() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    store
        .insert_task(&card(
            "T-CASCADE",
            vec![
                sub("s1", &[], 3),
                sub("s2", &["s1"], 0),
                sub("s3", &["s2"], 0),
            ],
            3,
            None,
        ))
        .unwrap();
    let mock = MockExecutor::new();
    mock.fail_n_times("s1", usize::MAX, false);
    let sched = Scheduler::new(store.clone(), fast_config());
    let report = sched.run_task("T-CASCADE", &mock).unwrap();

    assert_eq!(report.status, "failed");
    assert_eq!(report.done, 0);
    assert_eq!(report.failed, 1);
    assert_eq!(report.cancelled, 2);
    assert_eq!(mock.call_count("s1"), 1);
    assert_eq!(mock.call_count("s2"), 0);
    assert_eq!(mock.call_count("s3"), 0);

    let rows = store.list_subtasks("T-CASCADE").unwrap();
    let by_id: HashMap<&str, &str> = rows
        .iter()
        .map(|r| (r.subtask_id.as_str(), r.status.as_str()))
        .collect();
    assert_eq!(by_id["s1"], "failed");
    assert_eq!(by_id["s2"], "cancelled");
    assert_eq!(by_id["s3"], "cancelled");

    let cascade = store
        .query_audit(Some("T-CASCADE"), Some("cascade_cancel"), 100)
        .unwrap();
    assert!(cascade.len() >= 2);
    let mut targets: Vec<&str> = cascade
        .iter()
        .filter_map(|e| e.subtask_id.as_deref())
        .collect();
    targets.sort();
    targets.dedup();
    assert_eq!(targets, vec!["s2", "s3"]);
}

/// ⑤ 不可重试快败：max_retries=3 但失败不可重试 → 立即终结，不产生任何重试。
#[test]
fn non_retryable_fails_without_retry() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    store
        .insert_task(&card(
            "T-FASTFAIL",
            vec![sub("s1", &[], 3), sub("s2", &["s1"], 0)],
            3,
            None,
        ))
        .unwrap();
    let mock = MockExecutor::new();
    mock.fail_n_times("s1", 1, false);
    let sched = Scheduler::new(store.clone(), fast_config());
    let report = sched.run_task("T-FASTFAIL", &mock).unwrap();

    assert_eq!(report.status, "failed");
    assert_eq!(mock.call_count("s1"), 1); // 未重试
    assert_eq!(mock.call_count("s2"), 0);
    let retries = store
        .query_audit(Some("T-FASTFAIL"), Some("subtask_retry"), 100)
        .unwrap();
    assert!(retries.is_empty());
    let failed = store
        .query_audit(Some("T-FASTFAIL"), Some("subtask_failed"), 100)
        .unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].payload["retryable"], json!(false));
}

/// ⑥ 断点续跑：done 不重跑；模拟中断把 s2 置回 failed 后，仅 s2 重跑。
#[test]
fn resume_does_not_rerun_done() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    store
        .insert_task(&card(
            "T-RESUME",
            vec![
                sub("s1", &[], 0),
                sub("s2", &["s1"], 0),
                sub("s3", &["s2"], 0),
            ],
            3,
            None,
        ))
        .unwrap();
    let mock = MockExecutor::new();
    let sched = Scheduler::new(store.clone(), fast_config());

    let r1 = sched.run_task("T-RESUME", &mock).unwrap();
    assert_eq!(r1.status, "done");

    // 模拟「执行 s2 时崩溃」：s2 置回 failed（可被认领），s1/s3 保持 done
    store
        .set_subtask_status("T-RESUME", "s2", "failed", 1, None)
        .unwrap();
    let r2 = sched.run_task("T-RESUME", &mock).unwrap();
    assert_eq!(r2.status, "done");
    assert_eq!(r2.done, 3);

    assert_eq!(mock.call_count("s1"), 1); // done 不重跑
    assert_eq!(mock.call_count("s2"), 2); // 重跑
    assert_eq!(mock.call_count("s3"), 1); // done 不重跑
}

/// ⑦ 取消：s1 在途时请求取消 → s1 收尾完成，s2/s3 不再执行，任务状态 cancelled。
#[test]
fn cancel_stops_pending_work() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    store
        .insert_task(&card(
            "T-CANCEL",
            vec![
                sub("s1", &[], 0),
                sub("s2", &["s1"], 0),
                sub("s3", &["s2"], 0),
            ],
            3,
            None,
        ))
        .unwrap();
    let mock = Arc::new(MockExecutor::new());
    mock.set_delay("s1", 300); // s1 跑一段时间，留出取消窗口
    let sched = Arc::new(Scheduler::new(store.clone(), fast_config()));

    let canceller = {
        let sched = Arc::clone(&sched);
        let mock_ref = Arc::clone(&mock); // 线程需要 'static：走 Arc 共享
        std::thread::spawn(move || {
            // 等 s1 真正开始执行后再取消，确保考察的是「在途取消」而非「起跑前取消」
            for _ in 0..200 {
                if mock_ref.call_count("s1") >= 1 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            sched.cancel_task("T-CANCEL").unwrap();
        })
    };
    let report = sched.run_task("T-CANCEL", &*mock).unwrap();
    canceller.join().unwrap();

    assert_eq!(report.status, "cancelled");
    assert_eq!(report.done, 1); // s1 已在途，收尾完成
    assert_eq!(report.cancelled, 2);
    assert_eq!(mock.call_count("s1"), 1);
    assert_eq!(mock.call_count("s2"), 0);
    assert_eq!(mock.call_count("s3"), 0);

    let tasks = store.list_tasks(None).unwrap();
    assert_eq!(tasks[0].status, "cancelled");
    let cancelled_audits = store
        .query_audit(Some("T-CANCEL"), Some("task_cancelled"), 100)
        .unwrap();
    assert!(cancelled_audits.len() >= 2);
}

/// ⑧ 双调度器共享同一 Store：每个子任务恰好执行一次（CAS 认领互斥）。
#[test]
fn dual_scheduler_each_subtask_executed_once() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    store
        .insert_task(&card(
            "T-DUAL",
            vec![sub("s1", &[], 0), sub("s2", &["s1"], 0), sub("s3", &[], 0)],
            2,
            None,
        ))
        .unwrap();
    let mock = Arc::new(MockExecutor::new());
    for i in 1..=3 {
        mock.set_delay(&format!("s{i}"), 20);
    }

    let sched_a = Scheduler::new(store.clone(), fast_config());
    let sched_b = Scheduler::new(store.clone(), fast_config());
    let mock_a = Arc::clone(&mock);
    let mock_b = Arc::clone(&mock);

    let h1 = std::thread::spawn(move || sched_a.run_task("T-DUAL", &*mock_a).unwrap());
    let h2 = std::thread::spawn(move || sched_b.run_task("T-DUAL", &*mock_b).unwrap());
    let r1 = h1.join().unwrap();
    let r2 = h2.join().unwrap();

    assert_eq!(r1.status, "done");
    assert_eq!(r2.status, "done");
    assert_eq!(r1.done, 3);
    assert_eq!(r2.done, 3);
    for id in ["s1", "s2", "s3"] {
        assert_eq!(
            mock.call_count(id),
            1,
            "subtask {id} executed more than once under dual schedulers"
        );
    }
}

/// ⑨ 随机故障 30 轮：任意 DAG + 随机可重试/不可重试故障，全部收敛且尝试次数有界。
#[test]
fn random_faults_always_converge() {
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    for round in 0..30u64 {
        let n = 4 + (xorshift(&mut seed) % 5) as usize; // 4..=8 个子任务
        let ids: Vec<String> = (0..n).map(|i| format!("r{round}s{i}")).collect();
        let mut dag = Vec::with_capacity(n);
        let mut retry_map: HashMap<String, u8> = HashMap::new();
        for (i, id) in ids.iter().enumerate() {
            // 每个节点随机依赖部分前驱（只向前引用，天然无环）
            let deps: Vec<String> = (0..i)
                .filter(|_| xorshift(&mut seed).is_multiple_of(3))
                .map(|j| ids[j].clone())
                .collect();
            let dep_refs: Vec<&str> = deps.iter().map(String::as_str).collect();
            let retries = (xorshift(&mut seed) % 4) as u8; // 0..=3
            retry_map.insert(id.clone(), retries);
            dag.push(sub(id, &dep_refs, retries));
        }
        let code = format!("T-RAND-{round}");
        let store = Arc::new(Store::open_in_memory().unwrap());
        store.insert_task(&card(&code, dag, 3, None)).unwrap();

        let mock = MockExecutor::new();
        for id in &ids {
            if xorshift(&mut seed) % 5 < 3 {
                // 约 60% 子任务注入至多 2 次失败，一半不可重试
                mock.fail_n_times(
                    id,
                    (xorshift(&mut seed) % 3) as usize,
                    xorshift(&mut seed).is_multiple_of(2),
                );
            }
        }

        let sched = Scheduler::new(store.clone(), fast_config());
        let report = sched.run_task(&code, &mock).unwrap();

        assert_eq!(report.total, n, "round {round}");
        assert_eq!(
            report.done + report.failed + report.cancelled,
            n,
            "round {round}: report counts inconsistent"
        );
        assert!(
            matches!(report.status.as_str(), "done" | "failed" | "cancelled"),
            "round {round}: unexpected status {}",
            report.status
        );
        // 全部终结，无 pending/running 残留
        let rows = store.list_subtasks(&code).unwrap();
        assert!(
            rows.iter()
                .all(|r| matches!(r.status.as_str(), "done" | "failed" | "cancelled")),
            "round {round}: non-terminal subtasks remain"
        );
        // 每个子任务执行次数不超过 max_retries + 1
        for row in &rows {
            let bound = retry_map[&row.subtask_id] as usize + 1;
            assert!(
                mock.call_count(&row.subtask_id) <= bound,
                "round {round}: {} exceeded attempt bound {bound}",
                row.subtask_id
            );
        }
    }
}

/// ⑩ 审计完整：task_started 起、task_finished 止，seq 严格递增，claim/done 齐全。
#[test]
fn audit_ledger_records_full_lifecycle() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    store
        .insert_task(&card(
            "T-AUDIT",
            vec![sub("s1", &[], 0), sub("s2", &["s1"], 0)],
            3,
            None,
        ))
        .unwrap();
    let mock = MockExecutor::new();
    let sched = Scheduler::new(store.clone(), fast_config());
    let report = sched.run_task("T-AUDIT", &mock).unwrap();
    assert_eq!(report.status, "done");

    let entries = store.query_audit(Some("T-AUDIT"), None, 1000).unwrap();
    assert!(!entries.is_empty());
    for w in entries.windows(2) {
        assert!(w[1].seq > w[0].seq, "audit seq not ascending");
    }
    assert_eq!(entries.first().unwrap().kind, "task_started");
    assert_eq!(entries.last().unwrap().kind, "task_finished");
    assert!(
        entries
            .iter()
            .all(|e| e.task_code.as_deref() == Some("T-AUDIT"))
    );
    for id in ["s1", "s2"] {
        assert!(
            entries
                .iter()
                .any(|e| e.kind == "subtask_claimed" && e.subtask_id.as_deref() == Some(id)),
            "missing subtask_claimed for {id}"
        );
        assert!(
            entries
                .iter()
                .any(|e| e.kind == "subtask_done" && e.subtask_id.as_deref() == Some(id)),
            "missing subtask_done for {id}"
        );
    }
    assert_eq!(entries.last().unwrap().payload["status"], json!("done"));
}

/// ⑪ 检查点：成功快照落库（seq=attempt）；模拟崩溃重跑时携带检查点并以新 seq 覆盖。
#[test]
fn checkpoint_written_and_carried_on_rerun() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    store
        .insert_task(&card("T-CKPT", vec![sub("s1", &[], 0)], 3, None))
        .unwrap();
    let mock = MockExecutor::new();
    mock.set_snapshot("s1", json!({ "progress": 42 }));
    let sched = Scheduler::new(store.clone(), fast_config());

    let r1 = sched.run_task("T-CKPT", &mock).unwrap();
    assert_eq!(r1.status, "done");
    let (seq, snap) = store.latest_checkpoint("T-CKPT", "s1").unwrap().unwrap();
    assert_eq!(seq, 1); // seq = attempt
    assert_eq!(snap, json!({ "progress": 42 }));

    // 模拟崩溃：s1 置回 failed（attempt=1），重跑应认领为 attempt=2 并携带检查点
    store
        .set_subtask_status("T-CKPT", "s1", "failed", 1, None)
        .unwrap();
    let r2 = sched.run_task("T-CKPT", &mock).unwrap();
    assert_eq!(r2.status, "done");

    let calls = mock.calls_for("s1");
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], (1, None));
    assert_eq!(calls[1], (2, Some(json!({ "progress": 42 }))));
    let (seq2, _) = store.latest_checkpoint("T-CKPT", "s1").unwrap().unwrap();
    assert_eq!(seq2, 2); // 以 seq=attempt=2 覆盖
}

/// ⑫ deadline 已过期：子任务直接判 failed（deadline_exceeded），executor 零调用。
#[test]
fn expired_deadline_marks_failed_without_running() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    store
        .insert_task(&card(
            "T-DEADLINE",
            vec![sub("s1", &[], 0), sub("s2", &["s1"], 0)],
            3,
            Some(0), // 立即过期
        ))
        .unwrap();
    let mock = MockExecutor::new();
    let sched = Scheduler::new(store.clone(), fast_config());
    let report = sched.run_task("T-DEADLINE", &mock).unwrap();

    assert_eq!(report.status, "failed");
    assert!(mock.calls.lock().unwrap().is_empty()); // executor 从未被调用
    let rows = store.list_subtasks("T-DEADLINE").unwrap();
    assert!(
        rows.iter()
            .all(|r| r.status == "failed" || r.status == "cancelled")
    );
    let failed_audits = store
        .query_audit(Some("T-DEADLINE"), Some("subtask_failed"), 100)
        .unwrap();
    assert!(!failed_audits.is_empty());
    assert_eq!(
        failed_audits[0].payload["reason"],
        json!("deadline_exceeded")
    );
}
