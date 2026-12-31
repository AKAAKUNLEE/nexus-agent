//! TASK-BUNDLE/v1（M2）：任务包导出/导入与确定性回放指纹。
//!
//! 任务包是一个任务在某一形态（桌面 / CLI+MCP / 本地 Web / 云端）执行完的
//! 完整可移植快照：任务卡、任务状态、子任务结果、只追加审计流。
//! 导入到另一形态的全新库后，用 [`bundle_fingerprint`] 比对同源回放是否一致。
//!
//! 指纹只覆盖语义内容（任务卡 + 任务状态 + 有序子任务 + 有序审计事件），
//! 忽略数据库自增 `seq` 与时间戳，从而允许不同形态、不同历史起点的库互相比对。

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{PROTOCOL_VERSION, TaskCard, validate};

pub const BUNDLE_VERSION: &str = "v1";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BundleSubTask {
    pub subtask_id: String,
    pub role: String,
    pub status: String,
    pub attempt: i64,
    pub input: String,
    pub depends_on: Vec<String>,
    pub result: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BundleAuditEntry {
    pub seq: i64,
    pub ts_ms: i64,
    pub kind: String,
    pub task_code: Option<String>,
    pub subtask_id: Option<String>,
    pub actor: Option<String>,
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskBundle {
    pub bundle_version: String,
    pub protocol_version: String,
    pub task: TaskCard,
    pub task_status: String,
    pub subtasks: Vec<BundleSubTask>,
    pub audit: Vec<BundleAuditEntry>,
}

#[derive(Debug, thiserror::Error)]
pub enum BundleError {
    #[error("unsupported bundle version: {0}")]
    UnsupportedVersion(String),
    #[error("invalid task card: {0}")]
    InvalidCard(String),
    #[error("subtask set mismatch: {0}")]
    SubtaskMismatch(String),
    #[error("audit seq not strictly increasing at index {0}")]
    AuditOrder(usize),
}

/// 校验任务包结构合法性（与 [`validate`] 一致的版本与 DAG 规则）。
pub fn validate_bundle(bundle: &TaskBundle) -> std::result::Result<(), BundleError> {
    if bundle.bundle_version != BUNDLE_VERSION {
        return Err(BundleError::UnsupportedVersion(bundle.bundle_version.clone()));
    }
    if bundle.protocol_version != PROTOCOL_VERSION {
        return Err(BundleError::UnsupportedVersion(bundle.protocol_version.clone()));
    }
    validate(&bundle.task).map_err(|e| BundleError::InvalidCard(e.to_string()))?;

    let expected: Vec<&str> = bundle.task.dag.iter().map(|s| s.id.as_str()).collect();
    let actual: Vec<&str> = bundle.subtasks.iter().map(|s| s.subtask_id.as_str()).collect();
    if expected.len() != actual.len() || expected.iter().any(|id| !actual.contains(id)) {
        return Err(BundleError::SubtaskMismatch(format!(
            "card dag {expected:?} vs bundle subtasks {actual:?}"
        )));
    }

    for (i, pair) in bundle.audit.windows(2).enumerate() {
        if pair[1].seq <= pair[0].seq {
            return Err(BundleError::AuditOrder(i + 1));
        }
    }
    Ok(())
}

/// FNV-1a 64 位摘要（零新依赖；非密码学用途，仅做同源回放一致性比对）。
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// 单条审计的语义形态：忽略绝对 seq/ts_ms，并归一化审批随机码。
///
/// 审批 `code` 每次运行由内核随机生成（防猜测），不属于业务语义；
/// 不归一化会导致同一任务在四形态独立回放时指纹必然不同（M2-C）。
fn audit_semantic(entry: &BundleAuditEntry) -> Value {
    let mut payload = entry.payload.clone();
    if matches!(entry.kind.as_str(), "approval_requested" | "approval_decision")
        && let Some(obj) = payload.as_object_mut()
    {
        obj.insert("code".to_owned(), Value::from("<approval>"));
    }
    json!({
        "kind": entry.kind,
        "task_code": entry.task_code,
        "subtask_id": entry.subtask_id,
        "actor": entry.actor,
        "payload": payload,
    })
}

/// 递归归一化耗时类字段（每次执行实测值不同，不属回放语义）。
fn scrub_timing(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                if matches!(key.as_str(), "elapsed_ms" | "latency_ms" | "duration_ms") {
                    *child = Value::from("<timing>");
                } else {
                    scrub_timing(child);
                }
            }
        }
        Value::Array(items) => {
            for child in items {
                scrub_timing(child);
            }
        }
        _ => {}
    }
}

/// 计算任务包语义指纹（16 位十六进制）。
pub fn bundle_fingerprint(bundle: &TaskBundle) -> String {
    let mut sorted_subtasks = bundle.subtasks.clone();
    sorted_subtasks.sort_by(|a, b| a.subtask_id.cmp(&b.subtask_id));
    for st in &mut sorted_subtasks {
        if let Some(result) = &mut st.result {
            scrub_timing(result);
        }
    }
    let audit_semantics: Vec<Value> = bundle.audit.iter().map(audit_semantic).collect();
    let payload = serde_json::json!({
        "task": bundle.task,
        "task_status": bundle.task_status,
        // 按 id 排序，消除不同库行序差异
        "subtasks": sorted_subtasks,
        // 忽略绝对 seq / ts_ms，保留有序事件语义内容
        "audit": audit_semantics,
    });
    // serde_json::Value 内部为 BTreeMap，键序稳定
    format!("{:016x}", fnv1a(serde_json::to_string(&payload).unwrap_or_default().as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PROTOCOL_VERSION, Role, SubTask};

    fn sample() -> TaskBundle {
        let card = TaskCard {
            protocol_version: PROTOCOL_VERSION.into(),
            code: "BUNDLE-1".into(),
            goal: "bundle test".into(),
            dag: vec![SubTask {
                id: "s1".into(),
                role: Role::Executor,
                depends_on: vec![],
                input: "do".into(),
                budget: Default::default(),
            }],
            constraints: Default::default(),
            approval_policy: Default::default(),
            context_refs: vec![],
        };
        TaskBundle {
            bundle_version: BUNDLE_VERSION.into(),
            protocol_version: PROTOCOL_VERSION.into(),
            task: card,
            task_status: "done".into(),
            subtasks: vec![BundleSubTask {
                subtask_id: "s1".into(),
                role: "executor".into(),
                status: "done".into(),
                attempt: 1,
                input: "do".into(),
                depends_on: vec![],
                result: Some(serde_json::json!({"summary": "ok"})),
            }],
            audit: vec![
                BundleAuditEntry {
                    seq: 1,
                    ts_ms: 100,
                    kind: "task_created".into(),
                    task_code: Some("BUNDLE-1".into()),
                    subtask_id: None,
                    actor: Some("cli".into()),
                    payload: serde_json::json!({}),
                },
                BundleAuditEntry {
                    seq: 2,
                    ts_ms: 200,
                    kind: "subtask_done".into(),
                    task_code: Some("BUNDLE-1".into()),
                    subtask_id: Some("s1".into()),
                    actor: Some("runtime".into()),
                    payload: serde_json::json!({"summary": "ok"}),
                },
            ],
        }
    }

    #[test]
    fn valid_bundle_and_stable_fingerprint() {
        let b = sample();
        validate_bundle(&b).unwrap();
        let fp = bundle_fingerprint(&b);
        assert_eq!(fp.len(), 16);
        let mut b2 = b.clone();
        // 不同库起点：seq 与时间戳平移、子任务顺序打乱，指纹应保持相同
        for e in &mut b2.audit {
            e.seq += 100;
            e.ts_ms += 50_000;
        }
        assert_eq!(bundle_fingerprint(&b2), fp);
        // 语义变化（结果不同）必须改变指纹
        b2.subtasks[0].result = Some(serde_json::json!({"summary": "different"}));
        assert_ne!(bundle_fingerprint(&b2), fp);
    }

    #[test]
    fn normalizes_random_approval_codes() {
        let mut b = sample();
        b.audit.insert(
            1,
            BundleAuditEntry {
                seq: 2,
                ts_ms: 150,
                kind: "approval_decision".into(),
                task_code: Some("BUNDLE-1".into()),
                subtask_id: None,
                actor: Some("policy".into()),
                payload: serde_json::json!({"code": "APR-RANDOM-1", "approved": true}),
            },
        );
        let mut b2 = b.clone();
        b2.audit[1].payload["code"] = Value::from("APR-RANDOM-2");
        assert_eq!(bundle_fingerprint(&b), bundle_fingerprint(&b2));
        b2.audit[1].payload["approved"] = Value::from(false);
        assert_ne!(bundle_fingerprint(&b), bundle_fingerprint(&b2));
    }

    #[test]
    fn normalizes_runtime_timing_in_results() {
        let mut b = sample();
        b.subtasks[0].result = Some(serde_json::json!({
            "summary": "ok",
            "usage": {"tokens_in": 7, "tokens_out": 3, "elapsed_ms": 8}
        }));
        let mut b2 = b.clone();
        let result = b2.subtasks[0].result.as_mut().expect("result");
        let usage = result["usage"].as_object_mut().expect("usage");
        usage["elapsed_ms"] = Value::from(57);
        assert_eq!(bundle_fingerprint(&b), bundle_fingerprint(&b2));
    }

    #[test]
    fn rejects_bad_version_subtasks_and_audit_order() {
        let mut b = sample();
        b.bundle_version = "v2".into();
        assert!(matches!(
            validate_bundle(&b),
            Err(BundleError::UnsupportedVersion(_))
        ));
        let mut b = sample();
        b.subtasks.clear();
        assert!(matches!(validate_bundle(&b), Err(BundleError::SubtaskMismatch(_))));
        let mut b = sample();
        b.audit[1].seq = 1;
        assert!(matches!(validate_bundle(&b), Err(BundleError::AuditOrder(1))));
    }
}
