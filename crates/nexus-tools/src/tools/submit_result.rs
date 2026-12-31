//! `submit_result`：结果提交（纯转换，[∅ 空权限集]）。
//!
//! 校验参数并产出 [`ResultBlock`](nexus_protocol::ResultBlock)（RESULT-BLOCK/v1）
//! JSON；`code` 取 `ctx.task_code`、`usage` 置零（模型用量由 T6 runtime 合并）。

use nexus_protocol::{PROTOCOL_VERSION, PermissionSet, ResultBlock, ResultStatus, ToolSpec, Usage};
use serde_json::{Value, json};

use crate::Tool;
use crate::context::ToolContext;
use crate::error::{Result, ToolError, ToolErrorKind};

pub struct SubmitResult;

impl Tool for SubmitResult {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "submit_result".into(),
            description:
                "结果提交：校验参数并产出 RESULT-BLOCK/v1 JSON（usage 置零，由 runtime 合并）"
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "status": {"type": "string", "enum": ["done", "failed", "cancelled"]},
                    "summary": {"type": "string"},
                    "artifacts": {"type": "array", "items": {"type": "string"}},
                    "error": {"type": "string"}
                },
                "required": ["status"]
            }),
            permissions: PermissionSet::EMPTY,
        }
    }

    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<Value> {
        let status_str = args
            .get("status")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::new(ToolErrorKind::InvalidArgs, "missing 'status'"))?;
        let status = match status_str {
            "done" => ResultStatus::Done,
            "failed" => ResultStatus::Failed,
            "cancelled" => ResultStatus::Cancelled,
            other => {
                return Err(ToolError::new(
                    ToolErrorKind::InvalidArgs,
                    format!("invalid status '{other}' (expected done/failed/cancelled)"),
                ));
            }
        };
        let summary = args
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let artifacts = args
            .get("artifacts")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let error = args.get("error").and_then(Value::as_str).map(str::to_owned);

        let block = ResultBlock {
            protocol_version: PROTOCOL_VERSION.to_owned(),
            code: ctx.task_code.clone(),
            status,
            summary,
            artifacts,
            usage: Usage::default(),
            error,
        };
        serde_json::to_value(&block)
            .map_err(|e| ToolError::new(ToolErrorKind::Io, format!("serialize result block: {e}")))
    }
}
