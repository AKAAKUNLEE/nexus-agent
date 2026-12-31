//! DAG 调度器：有界并行、CAS 认领、重试退避、级联取消、取消、断点续跑、全程审计。
//!
//! 协调循环每轮：取消归一 → 级联归一 → 终结检查 → 派发（CAS 认领）→ 等待结果。
//! worker 在 scoped 线程内同步执行注入的 [`SubTaskExecutor`]。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nexus_protocol::SubTask;
use nexus_store::Store;
use serde_json::{Value, json};

use crate::error::{CoreError, Result};
use crate::executor::{ExecError, SubTaskExecutor, SubTaskOutcome, SubTaskRequest};
use crate::graph;

pub const AUDIT_TASK_STARTED: &str = "task_started";
pub const AUDIT_SUBTASK_CLAIMED: &str = "subtask_claimed";
pub const AUDIT_SUBTASK_DONE: &str = "subtask_done";
pub const AUDIT_SUBTASK_RETRY: &str = "subtask_retry";
pub const AUDIT_SUBTASK_FAILED: &str = "subtask_failed";
pub const AUDIT_CASCADE_CANCEL: &str = "cascade_cancel";
pub const AUDIT_TASK_CANCELLED: &str = "task_cancelled";
pub const AUDIT_TASK_FINISHED: &str = "task_finished";

#[derive(Debug, Clone)]
pub struct SchedulerConfig {
    pub retry_base_ms: u64,
    pub retry_cap_ms: u64,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            retry_base_ms: 100,
            retry_cap_ms: 5_000,
        }
    }
}

/// 协调循环的可变簿记：作为整体可变引用传给结果处理函数，保持参数列表精简。
#[derive(Default)]
struct RetryBookkeeping {
    /// 子任务 id → 退避到期时刻（可重试失败回 pending 后，等到期再派发）。
    retry_at: HashMap<String, Instant>,
    /// 本轮已终结失败的子任务：同轮内不再派发；
    /// 上次运行遗留的 failed 行不在其中，仍可认领续跑。
    local_failed: HashSet<String>,
}

#[derive(Debug, Clone)]
pub struct RunReport {
    pub task_code: String,
    pub status: String,
    pub total: usize,
    pub done: usize,
    pub failed: usize,
    pub cancelled: usize,
    pub attempts_total: u64,
    pub elapsed_ms: u64,
}

struct WorkResult {
    subtask_id: String,
    attempt: i64,
    outcome: std::result::Result<SubTaskOutcome, ExecError>,
}

fn is_terminal(status: &str) -> bool {
    matches!(status, "done" | "failed" | "cancelled")
}

/// 指数退避：base * 2^(attempt-1)，封顶 cap。
fn backoff_ms(base: u64, cap: u64, attempt: i64) -> u64 {
    let exp = attempt.saturating_sub(1).min(16) as u32;
    base.saturating_mul(1u64 << exp).min(cap)
}

fn now_system_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub struct Scheduler {
    store: Arc<Store>,
    config: SchedulerConfig,
    /// 任务码 → 取消标志。可由 [`Scheduler::with_cancels`] 注入外部登记表，
    /// 使取消请求跨多次 `run_task` 调用持续生效（T8：桌面壳的「取消任务」）。
    cancels: CancelRegistry,
}

/// 取消登记表：任务码 → 取消标志。
///
/// 由上层（[`nexus_runtime::Runtime`]）常驻持有并注入调度器——调度器是
/// 每次执行临时构造的，标志若存在它内部就会随执行结束被丢弃。
pub type CancelRegistry = Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>;

impl Scheduler {
    pub fn new(store: Arc<Store>, config: SchedulerConfig) -> Self {
        Self {
            store,
            config,
            cancels: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 复用外部取消登记表（T8）。
    ///
    /// [`Scheduler::new`] 每次构造都带来一张空表，取消标志随调度器一起被丢弃；
    /// 桌面壳需要在任务**运行期间**从另一个线程请求取消，因此登记表必须比
    /// 单次 `run_task` 活得更久——由 [`nexus_runtime::Runtime`] 常驻持有并注入。
    pub fn with_cancels(
        store: Arc<Store>,
        config: SchedulerConfig,
        cancels: CancelRegistry,
    ) -> Self {
        Self {
            store,
            config,
            cancels,
        }
    }

    /// 请求取消任务：停止认领新子任务、pending 转 cancelled；在途 worker 收尾。
    pub fn cancel_task(&self, code: &str) -> Result<()> {
        self.cancel_flag(code).store(true, Ordering::SeqCst);
        Ok(())
    }

    fn cancel_flag(&self, code: &str) -> Arc<AtomicBool> {
        let mut map = self.cancels.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(code.to_string())
            .or_insert_with(|| Arc::new(AtomicBool::new(false)))
            .clone()
    }

    pub fn run_task(&self, code: &str, executor: &dyn SubTaskExecutor) -> Result<RunReport> {
        let card = self.store.get_task(code)?;
        nexus_protocol::validate(&card)?;
        let cancelled = self.cancel_flag(code);
        let start = Instant::now();
        let dag_map: HashMap<&str, &SubTask> =
            card.dag.iter().map(|st| (st.id.as_str(), st)).collect();

        self.store.set_task_status(code, "running")?;
        self.audit(AUDIT_TASK_STARTED, code, None, json!({ "goal": card.goal }))?;

        let max_parallel = (card.constraints.max_parallel as usize).max(1);
        let deadline = card.constraints.deadline_secs.map(Duration::from_secs);

        let (res_tx, res_rx) = mpsc::channel::<WorkResult>();
        let mut in_flight: HashMap<String, i64> = HashMap::new();
        let mut book = RetryBookkeeping::default();
        let mut attempts_total: u64 = 0;
        let mut idle_rounds: u32 = 0;

        std::thread::scope(|scope| -> Result<()> {
            'outer: loop {
                let mut rows = self.store.list_subtasks(code)?;

                // 1) 取消归一：pending -> cancelled
                if cancelled.load(Ordering::SeqCst) {
                    let pending: Vec<(String, i64)> = rows
                        .iter()
                        .filter(|r| r.status == "pending")
                        .map(|r| (r.subtask_id.clone(), r.attempt))
                        .collect();
                    for (id, attempt) in pending {
                        self.store
                            .set_subtask_status(code, &id, "cancelled", attempt, None)?;
                        self.audit(AUDIT_TASK_CANCELLED, code, Some(&id), json!({}))?;
                    }
                    rows = self.store.list_subtasks(code)?;
                }

                // 2) 级联归一：failed/cancelled 的 pending 后代 -> cancelled。
                //    依赖者须全部依赖 done 才可派发；依赖被永久终结为 failed/cancelled 即宣告依赖者死亡。
                //    覆盖「自身失败」与双调度器下「观察到他人失败/取消」两种来源。
                let dependents = graph::dependents_map(&rows);
                let blocked_ids: Vec<String> = rows
                    .iter()
                    .filter(|r| r.status == "failed" || r.status == "cancelled")
                    .map(|r| r.subtask_id.clone())
                    .collect();
                for fid in &blocked_ids {
                    for target in graph::cascade_targets(&rows, &dependents, fid) {
                        if let Some(row) = rows
                            .iter_mut()
                            .find(|r| r.subtask_id == target && r.status == "pending")
                        {
                            row.status = "cancelled".to_string();
                            self.store.set_subtask_status(
                                code,
                                &target,
                                "cancelled",
                                row.attempt,
                                None,
                            )?;
                            self.audit(
                                AUDIT_CASCADE_CANCEL,
                                code,
                                Some(&target),
                                json!({ "due_to": fid }),
                            )?;
                        }
                    }
                }

                // 清理已终结子任务的过期退避计时
                book.retry_at.retain(|id, _| {
                    rows.iter()
                        .any(|r| r.subtask_id == *id && !is_terminal(&r.status))
                });

                // 3) 终结检查：全部终结且没有可续跑认领的 failed 行。
                //    上次运行遗留的 failed 行（不在 local_failed）参与续跑；
                //    本轮刚失败的行（重试耗尽/不可重试/deadline）已在 local_failed，不会再派发。
                let done_ids: HashSet<String> = rows
                    .iter()
                    .filter(|r| r.status == "done")
                    .map(|r| r.subtask_id.clone())
                    .collect();
                let resumable_failed = !cancelled.load(Ordering::SeqCst)
                    && rows.iter().any(|r| {
                        r.status == "failed"
                            && !book.local_failed.contains(&r.subtask_id)
                            && r.depends_on.iter().all(|d| done_ids.contains(d))
                    });
                if rows.iter().all(|r| is_terminal(&r.status)) && !resumable_failed {
                    break 'outer;
                }

                // 4) 派发
                if !cancelled.load(Ordering::SeqCst) && in_flight.len() < max_parallel {
                    let now = Instant::now();
                    let ready: HashSet<String> =
                        graph::ready_ids(&rows, &done_ids, &book.local_failed)
                            .into_iter()
                            .collect();
                    for row in rows.iter_mut() {
                        if in_flight.len() >= max_parallel {
                            break;
                        }
                        if !ready.contains(&row.subtask_id) {
                            continue;
                        }
                        if in_flight.contains_key(&row.subtask_id) {
                            continue;
                        }
                        if let Some(until) = book.retry_at.get(&row.subtask_id)
                            && now < *until
                        {
                            continue;
                        }
                        let Some(st) = dag_map.get(row.subtask_id.as_str()) else {
                            continue;
                        };

                        // deadline 软约束：已过期直接 failed，不执行
                        if let Some(dl) = deadline
                            && start.elapsed() >= dl
                        {
                            self.store.set_subtask_status(
                                code,
                                &row.subtask_id,
                                "failed",
                                row.attempt,
                                Some(&json!({ "error": "deadline_exceeded" })),
                            )?;
                            self.audit(
                                AUDIT_SUBTASK_FAILED,
                                code,
                                Some(&row.subtask_id),
                                json!({ "reason": "deadline_exceeded" }),
                            )?;
                            row.status = "failed".to_string();
                            book.local_failed.insert(row.subtask_id.clone());
                            continue;
                        }

                        // CAS 认领：失败说明被其他调度器抢走
                        if !self
                            .store
                            .claim_subtask(code, &row.subtask_id, row.attempt)?
                        {
                            continue;
                        }
                        let attempt = row.attempt + 1;
                        attempts_total += 1;
                        idle_rounds = 0;
                        in_flight.insert(row.subtask_id.clone(), attempt);
                        book.retry_at.remove(&row.subtask_id);
                        self.audit(
                            AUDIT_SUBTASK_CLAIMED,
                            code,
                            Some(&row.subtask_id),
                            json!({ "attempt": attempt }),
                        )?;

                        let checkpoint = self
                            .store
                            .latest_checkpoint(code, &row.subtask_id)?
                            .map(|(_, v)| v);
                        let req = SubTaskRequest {
                            task_code: code.to_string(),
                            subtask_id: row.subtask_id.clone(),
                            role: st.role,
                            input: st.input.clone(),
                            depends_on: st.depends_on.clone(),
                            attempt,
                            checkpoint,
                            now_ms: now_system_ms(),
                        };
                        let res_tx = res_tx.clone();
                        let cancel = Arc::clone(&cancelled);
                        scope.spawn(move || {
                            let outcome = if cancel.load(Ordering::SeqCst) {
                                Err(ExecError {
                                    message: "cancelled_before_start".into(),
                                    retryable: false,
                                })
                            } else {
                                // executor panic 不应拖死调度器：转为不可重试失败
                                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    executor.execute(&req)
                                })) {
                                    Ok(res) => res,
                                    Err(_) => Err(ExecError {
                                        message: "executor_panic".into(),
                                        retryable: false,
                                    }),
                                }
                            };
                            let _ = res_tx.send(WorkResult {
                                subtask_id: req.subtask_id.clone(),
                                attempt: req.attempt,
                                outcome,
                            });
                        });
                    }
                }

                // 5) 等待
                if !in_flight.is_empty() {
                    let WorkResult {
                        subtask_id,
                        attempt,
                        outcome,
                    } = res_rx
                        .recv()
                        .map_err(|e| CoreError::Channel(e.to_string()))?;
                    in_flight.remove(&subtask_id);
                    idle_rounds = 0;
                    match outcome {
                        Ok(outcome) => self.handle_success(code, &subtask_id, attempt, &outcome)?,
                        Err(err) => self.handle_failure(
                            code,
                            &subtask_id,
                            attempt,
                            err,
                            &dag_map,
                            &mut book,
                        )?,
                    }
                } else if let Some((_, until)) = book.retry_at.iter().min_by_key(|(_, t)| **t) {
                    let sleep = until.saturating_duration_since(Instant::now());
                    if !sleep.is_zero() {
                        std::thread::sleep(sleep);
                    }
                } else {
                    // 本地无工作：重读确认状态，避免快照滞后把他人刚认领的工作误判为 Stuck
                    let fresh = self.store.list_subtasks(code)?;
                    if fresh.iter().all(|r| is_terminal(&r.status)) {
                        // 他人已完成收尾：按正常完成处理
                        break 'outer;
                    }
                    if fresh.iter().any(|r| r.status == "running") {
                        // 其他调度器持有 running 子任务：短轮询等待
                        std::thread::sleep(Duration::from_millis(20));
                    } else {
                        // 状态刚发生变化：回到循环顶重新评估派发/级联；
                        // 连续多轮无任何进展则触发 Stuck 防御，避免空转挂死
                        idle_rounds += 1;
                        if idle_rounds >= 60 {
                            return Err(CoreError::Stuck(format!(
                                "task {code} made no progress for 60 consecutive rounds but subtasks remain unfinished"
                            )));
                        }
                        continue;
                    }
                }
            }
            Ok(())
        })?;

        // 汇总与收尾
        let rows = self.store.list_subtasks(code)?;
        let total = rows.len();
        let done = rows.iter().filter(|r| r.status == "done").count();
        let failed = rows.iter().filter(|r| r.status == "failed").count();
        let cancelled_count = rows.iter().filter(|r| r.status == "cancelled").count();
        let status = if failed > 0 {
            "failed"
        } else if cancelled.load(Ordering::SeqCst) || cancelled_count > 0 {
            "cancelled"
        } else {
            "done"
        };
        self.store.set_task_status(code, status)?;
        self.audit(
            AUDIT_TASK_FINISHED,
            code,
            None,
            json!({
                "status": status,
                "done": done,
                "failed": failed,
                "cancelled": cancelled_count,
            }),
        )?;

        Ok(RunReport {
            task_code: code.to_string(),
            status: status.to_string(),
            total,
            done,
            failed,
            cancelled: cancelled_count,
            attempts_total,
            elapsed_ms: start.elapsed().as_millis() as u64,
        })
    }

    fn handle_success(
        &self,
        code: &str,
        subtask_id: &str,
        attempt: i64,
        outcome: &SubTaskOutcome,
    ) -> Result<()> {
        let result_json = json!({
            "summary": outcome.summary,
            "artifacts": outcome.artifacts,
            "usage": outcome.usage,
        });
        self.store
            .set_subtask_status(code, subtask_id, "done", attempt, Some(&result_json))?;
        if let Some(snapshot) = &outcome.snapshot {
            // seq = attempt：每次认领唯一且单调，天然支持覆盖与追溯
            self.store
                .write_checkpoint(code, subtask_id, attempt, snapshot)?;
        }
        self.audit(
            AUDIT_SUBTASK_DONE,
            code,
            Some(subtask_id),
            json!({ "attempt": attempt }),
        )?;
        Ok(())
    }

    fn handle_failure(
        &self,
        code: &str,
        subtask_id: &str,
        attempt: i64,
        err: ExecError,
        dag_map: &HashMap<&str, &SubTask>,
        book: &mut RetryBookkeeping,
    ) -> Result<()> {
        let max_retries = dag_map
            .get(subtask_id)
            .map(|st| st.budget.max_retries)
            .unwrap_or(0);
        if err.retryable && attempt <= max_retries as i64 {
            self.store
                .set_subtask_status(code, subtask_id, "pending", attempt, None)?;
            let backoff = backoff_ms(self.config.retry_base_ms, self.config.retry_cap_ms, attempt);
            book.retry_at.insert(
                subtask_id.to_string(),
                Instant::now() + Duration::from_millis(backoff),
            );
            self.audit(
                AUDIT_SUBTASK_RETRY,
                code,
                Some(subtask_id),
                json!({ "attempt": attempt, "backoff_ms": backoff }),
            )?;
        } else {
            book.local_failed.insert(subtask_id.to_string());
            self.store.set_subtask_status(
                code,
                subtask_id,
                "failed",
                attempt,
                Some(&json!({ "error": err.message })),
            )?;
            self.audit(
                AUDIT_SUBTASK_FAILED,
                code,
                Some(subtask_id),
                json!({ "attempt": attempt, "message": err.message, "retryable": err.retryable }),
            )?;
            // 依赖者级联取消由主循环下一轮的级联归一统一处理
        }
        Ok(())
    }

    fn audit(
        &self,
        kind: &str,
        code: &str,
        subtask_id: Option<&str>,
        payload: Value,
    ) -> Result<()> {
        self.store
            .append_audit(kind, Some(code), subtask_id, Some("scheduler"), &payload)?;
        Ok(())
    }
}
