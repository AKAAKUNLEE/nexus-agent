//! 协议契约集成测试：全部离线，仅依赖 serde_json。

use nexus_protocol::{
    ApprovalPolicy, Budget, Constraints, Event, PROTOCOL_VERSION, ProtocolError, ResultBlock,
    ResultStatus, Role, SubTask, TaskCard, Usage, parse_task_card, validate,
};

fn sub(id: &str, role: Role, deps: &[&str]) -> SubTask {
    SubTask {
        id: id.into(),
        role,
        depends_on: deps.iter().map(|s| s.to_string()).collect(),
        input: format!("input of {id}"),
        budget: Budget::default(),
    }
}

fn valid_card() -> TaskCard {
    TaskCard {
        protocol_version: PROTOCOL_VERSION.into(),
        code: "NEX7Q-1".into(),
        goal: "整理本周竞品资料并产出简报".into(),
        dag: vec![
            sub("s1", Role::Planner, &[]),
            sub("s2", Role::Researcher, &["s1"]),
            sub("s3", Role::Researcher, &["s1"]),
            sub("s4", Role::Executor, &["s2", "s3"]),
            sub("s5", Role::Reviewer, &["s4"]),
        ],
        constraints: Constraints::default(),
        approval_policy: ApprovalPolicy::default(),
        context_refs: vec![],
    }
}

#[test]
fn valid_dag_passes() {
    assert!(validate(&valid_card()).is_ok());
}

#[test]
fn diamond_dag_passes() {
    let card = TaskCard {
        dag: vec![
            sub("a", Role::Planner, &[]),
            sub("b", Role::Researcher, &["a"]),
            sub("c", Role::Researcher, &["a"]),
            sub("d", Role::Executor, &["b", "c"]),
        ],
        ..valid_card()
    };
    assert!(validate(&card).is_ok());
}

#[test]
fn cycle_rejected() {
    let card = TaskCard {
        dag: vec![
            sub("s1", Role::Planner, &["s2"]),
            sub("s2", Role::Executor, &["s1"]),
        ],
        ..valid_card()
    };
    assert!(matches!(validate(&card), Err(ProtocolError::Cycle(_))));
}

#[test]
fn self_dependency_rejected() {
    let card = TaskCard {
        dag: vec![sub("s1", Role::Planner, &["s1"])],
        ..valid_card()
    };
    assert!(matches!(validate(&card), Err(ProtocolError::Cycle(_))));
}

#[test]
fn dangling_dependency_rejected() {
    let card = TaskCard {
        dag: vec![sub("s1", Role::Planner, &["ghost"])],
        ..valid_card()
    };
    assert!(matches!(
        validate(&card),
        Err(ProtocolError::UnknownDependency { .. })
    ));
}

#[test]
fn duplicate_id_rejected() {
    let card = TaskCard {
        dag: vec![
            sub("s1", Role::Planner, &[]),
            sub("s1", Role::Executor, &[]),
        ],
        ..valid_card()
    };
    assert!(matches!(
        validate(&card),
        Err(ProtocolError::DuplicateId(_))
    ));
}

#[test]
fn empty_dag_rejected() {
    let card = TaskCard {
        dag: vec![],
        ..valid_card()
    };
    assert!(matches!(validate(&card), Err(ProtocolError::EmptyDag)));
}

#[test]
fn wrong_version_rejected() {
    let card = TaskCard {
        protocol_version: "v2".into(),
        ..valid_card()
    };
    assert!(matches!(
        validate(&card),
        Err(ProtocolError::UnsupportedVersion(_))
    ));
}

#[test]
fn missing_version_field_rejected() {
    let json = r#"{
        "code": "NEX7Q-1",
        "goal": "g",
        "dag": [{"id": "s1", "role": "planner"}]
    }"#;
    assert!(parse_task_card(json).is_err());
}

#[test]
fn invalid_role_rejected() {
    let json = r#"{
        "protocol_version": "v1",
        "code": "NEX7Q-1",
        "goal": "g",
        "dag": [{"id": "s1", "role": "hacker"}]
    }"#;
    assert!(parse_task_card(json).is_err());
}

#[test]
fn zero_budget_rejected() {
    let card = TaskCard {
        dag: vec![SubTask {
            budget: Budget {
                max_tokens: Some(0),
                ..Budget::default()
            },
            ..sub("s1", Role::Planner, &[])
        }],
        ..valid_card()
    };
    assert!(matches!(
        validate(&card),
        Err(ProtocolError::InvalidBudget(_, _))
    ));
}

#[test]
fn parse_valid_json_roundtrip() {
    let card = valid_card();
    let json = serde_json::to_string(&card).expect("serialize");
    let parsed = parse_task_card(&json).expect("parse+validate");
    assert_eq!(parsed, card);
}

#[test]
fn result_block_roundtrip() {
    let block = ResultBlock {
        protocol_version: PROTOCOL_VERSION.into(),
        code: "NEX7Q-1-s2".into(),
        status: ResultStatus::Done,
        summary: "检索完成".into(),
        artifacts: vec!["workspace/out/report.md".into()],
        usage: Usage {
            tokens_in: 1200,
            tokens_out: 340,
            cost_micros: 150,
            elapsed_ms: 8200,
        },
        error: None,
    };
    let json = serde_json::to_string(&block).expect("serialize");
    let parsed: ResultBlock = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(parsed, block);
}

#[test]
fn event_roundtrip() {
    let event = Event {
        protocol_version: PROTOCOL_VERSION.into(),
        seq: 42,
        ts_ms: 1_766_900_000_000,
        task_code: "NEX7Q-1".into(),
        subtask_id: Some("s3".into()),
        kind: "tool_call".into(),
        payload: serde_json::json!({"tool": "http_fetch", "ok": true}),
    };
    let json = serde_json::to_string(&event).expect("serialize");
    let parsed: Event = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(parsed, event);
}
