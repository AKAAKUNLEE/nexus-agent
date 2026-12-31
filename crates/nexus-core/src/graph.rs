//! DAG 结构纯函数：依赖者映射、就绪集、级联取消目标。
//! 环检测不在这里——入库前已由 `nexus_protocol::validate` 保证无环。

use std::collections::{HashMap, HashSet};

use nexus_store::SubTaskRow;

/// id → 直接依赖者列表。
pub fn dependents_map(rows: &[SubTaskRow]) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = rows
        .iter()
        .map(|r| (r.subtask_id.clone(), Vec::new()))
        .collect();
    for row in rows {
        for dep in &row.depends_on {
            map.entry(dep.clone())
                .or_default()
                .push(row.subtask_id.clone());
        }
    }
    map
}

/// 就绪子任务 id：status 为 pending，或 failed 且未被 `blocked_failed`（本轮已终结失败）
/// 阻挡，且全部依赖已 done。
///
/// failed 行代表「上次运行遗留的未完成工作」，可被重新认领实现断点续跑；
/// `blocked_failed` 保证本轮内刚失败（含重试耗尽/不可重试/deadline）的子任务不会被同轮再次派发。
pub fn ready_ids(
    rows: &[SubTaskRow],
    done: &HashSet<String>,
    blocked_failed: &HashSet<String>,
) -> Vec<String> {
    rows.iter()
        .filter(|r| match r.status.as_str() {
            "pending" => true,
            "failed" => !blocked_failed.contains(&r.subtask_id),
            _ => false,
        })
        .filter(|r| r.depends_on.iter().all(|d| done.contains(d)))
        .map(|r| r.subtask_id.clone())
        .collect()
}

/// 某失败子任务的全部 pending 后代（BFS），即级联取消目标。
pub fn cascade_targets(
    rows: &[SubTaskRow],
    dependents: &HashMap<String, Vec<String>>,
    failed_id: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut queue = vec![failed_id.to_string()];
    while let Some(id) = queue.pop() {
        let Some(children) = dependents.get(id.as_str()) else {
            continue;
        };
        for child in children.clone() {
            if !visited.insert(child.clone()) {
                continue;
            }
            if rows
                .iter()
                .any(|r| r.subtask_id == child && r.status == "pending")
            {
                out.push(child.clone());
            }
            queue.push(child);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, status: &str, deps: &[&str]) -> SubTaskRow {
        SubTaskRow {
            task_code: "T-1".into(),
            subtask_id: id.into(),
            role: "executor".into(),
            status: status.into(),
            attempt: 0,
            input: String::new(),
            depends_on: deps.iter().map(|s| s.to_string()).collect(),
            result: None,
        }
    }

    #[test]
    fn dependents_map_covers_all_ids() {
        let rows = vec![
            row("a", "done", &[]),
            row("b", "pending", &["a"]),
            row("c", "pending", &["a"]),
        ];
        let map = dependents_map(&rows);
        assert_eq!(
            map.get("a").unwrap(),
            &vec!["b".to_string(), "c".to_string()]
        );
        assert!(map.contains_key("b") && map.contains_key("c"));
    }

    #[test]
    fn ready_ids_filters_by_deps() {
        let rows = vec![
            row("a", "done", &[]),
            row("b", "pending", &["a"]),
            row("c", "pending", &["b"]),
            row("d", "pending", &[]),
            row("e", "failed", &["a"]),
        ];
        let done: HashSet<String> = ["a".to_string()].into_iter().collect();
        let mut ready = ready_ids(&rows, &done, &HashSet::new());
        ready.sort();
        // 依赖已 done 的 pending（b、d）+ 未被阻挡的 failed（e，续跑可认领）；c 被 pending 的 b 挡住
        assert_eq!(
            ready,
            vec!["b".to_string(), "d".to_string(), "e".to_string()]
        );
        let blocked: HashSet<String> = ["e".to_string()].into_iter().collect();
        let mut ready = ready_ids(&rows, &done, &blocked);
        ready.sort();
        assert_eq!(ready, vec!["b".to_string(), "d".to_string()]);
    }

    #[test]
    fn cascade_targets_bfs_pending_descendants() {
        let rows = vec![
            row("a", "failed", &[]),
            row("b", "pending", &["a"]),
            row("c", "pending", &["b"]),
            row("d", "done", &["a"]),
            row("e", "pending", &["d"]),
        ];
        let map = dependents_map(&rows);
        let mut targets = cascade_targets(&rows, &map, "a");
        targets.sort();
        // b、c 被级联；d 已 done 不算；e 依赖 d（done）不在 a 的后代 pending 链上……
        // e 确实是 a 的后代（a→d→e），但 d 已 done，按 BFS 仍会访问到 e 且其为 pending。
        assert_eq!(
            targets,
            vec!["b".to_string(), "c".to_string(), "e".to_string()]
        );
    }
}
