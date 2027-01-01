//! 工具参数有效性预判（阶段一）。
//!
//! 在审批门禁与 `ToolHost::execute` 之前，依据工具已声明的 JSON Schema
//! （`required` / `properties[].type` / `enum`）与少量通用语义做调用前校验：
//! - 提前拦截明显无效的参数（缺必填、类型不符、空数组、路径越界、非法 URL），
//!   避免无谓的审批噪声与沙箱失败；
//! - 预判失败以可诊断错误回喂模型（工具纠错链路），
//!   不绕过、不替代角色权限位与审批门禁；
//! - 仅做参数有效性检查，不新增破坏性命令黑名单等安全策略。

use nexus_protocol::ToolSpec;
use serde_json::Value;

pub const AUDIT_TOOL_PREFLIGHT: &str = "tool.preflight";

#[derive(Debug, Clone, PartialEq)]
pub struct PreflightVerdict {
    pub ok: bool,
    pub code: String,
    pub reason: String,
}

impl PreflightVerdict {
    fn pass() -> Self {
        Self {
            ok: true,
            code: String::new(),
            reason: String::new(),
        }
    }

    fn fail(code: &str, reason: impl Into<String>) -> Self {
        Self {
            ok: false,
            code: code.to_owned(),
            reason: reason.into(),
        }
    }
}

/// 校验一次工具调用的参数；返回可回喂模型的诊断结论。
pub fn check(spec: &ToolSpec, args: &Value) -> PreflightVerdict {
    let Some(obj) = args.as_object() else {
        return PreflightVerdict::fail("invalid_arguments", "tool arguments must be a JSON object");
    };
    let schema = &spec.parameters;
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for key in required.iter().filter_map(Value::as_str) {
            let Some(value) = obj.get(key) else {
                return PreflightVerdict::fail("missing_argument", format!("missing required argument '{key}'"));
            };
            if is_empty_value(value) {
                return PreflightVerdict::fail(
                    "empty_argument",
                    format!("required argument '{key}' must not be empty"),
                );
            }
        }
    }
    if let Some(props) = schema.get("properties").and_then(Value::as_object) {
        for (key, value) in obj {
            let Some(def) = props.get(key) else {
                continue;
            };
            if let Some(expected) = def.get("type").and_then(Value::as_str)
                && !matches_type(expected, value)
            {
                return PreflightVerdict::fail(
                    "invalid_type",
                    format!("argument '{key}' should be {expected}"),
                );
            }
            if let Some(enum_values) = def.get("enum").and_then(Value::as_array)
                && !enum_values.iter().any(|v| v == value)
            {
                return PreflightVerdict::fail(
                    "invalid_enum",
                    format!("argument '{key}' is outside allowed values"),
                );
            }
        }
    }
    check_semantics(spec.name.as_str(), obj)
}

fn is_empty_value(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        _ => false,
    }
}

fn matches_type(expected: &str, value: &Value) -> bool {
    match expected {
        "string" => value.is_string(),
        "integer" => value.as_i64().is_some(),
        "number" => value.as_f64().is_some(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => true,
    }
}

fn check_semantics(tool: &str, obj: &serde_json::Map<String, Value>) -> PreflightVerdict {
    if let Some(path) = obj.get("path").and_then(Value::as_str) {
        let trimmed = path.trim();
        if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.starts_with('\\') {
            return PreflightVerdict::fail("invalid_path", "path must be a non-empty relative workspace path");
        }
        if path.split(['/', '\\']).any(|seg| seg == "..") {
            return PreflightVerdict::fail("invalid_path", "path must not contain '..' traversal");
        }
        if std::path::Path::new(trimmed)
            .components()
            .any(|c| matches!(c, std::path::Component::Prefix(_) | std::path::Component::RootDir))
        {
            return PreflightVerdict::fail("invalid_path", "path must stay inside workspace root");
        }
    }
    if let Some(url) = obj.get("url").and_then(Value::as_str) {
        let lower = url.to_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://")) {
            return PreflightVerdict::fail("invalid_url", "url must start with http:// or https://");
        }
    }
    if tool == "shell_exec"
        && let Some(argv) = obj.get("argv").and_then(Value::as_array)
        && argv.iter().any(|v| !v.is_string() || v.as_str().is_some_and(str::is_empty))
    {
        return PreflightVerdict::fail("invalid_arguments", "argv must be an array of non-empty strings");
    }
    PreflightVerdict::pass()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_protocol::PermissionSet;
    use serde_json::json;

    fn spec(name: &str, required: &[&str], props: Value) -> ToolSpec {
        ToolSpec {
            name: name.to_owned(),
            description: String::new(),
            parameters: json!({
                "type": "object",
                "properties": props,
                "required": required,
            }),
            permissions: PermissionSet::from_permissions(&[]),
        }
    }

    #[test]
    fn preflight_catches_schema_and_semantic_errors() {
        let fs = spec(
            "fs_read",
            &["path"],
            json!({"path": {"type": "string"}, "max_bytes": {"type": "integer"}}),
        );
        assert!(check(&fs, &json!({"path": "."})).ok);
        assert_eq!(check(&fs, &json!({})).code, "missing_argument");
        assert_eq!(check(&fs, &json!({"path": 123})).code, "invalid_type");
        assert_eq!(check(&fs, &json!({"path": "../secret"})).code, "invalid_path");
        assert_eq!(check(&fs, &json!({"path": "C:\\secret"})).code, "invalid_path");

        let http = spec("http_fetch", &["url"], json!({"url": {"type": "string"}}));
        assert!(check(&http, &json!({"url": "https://example.com"})).ok);
        assert_eq!(check(&http, &json!({"url": "file:///etc/passwd"})).code, "invalid_url");

        let mode = spec(
            "mode_tool",
            &["mode"],
            json!({"mode": {"type": "string", "enum": ["fast", "safe"]}}),
        );
        assert!(check(&mode, &json!({"mode": "safe"})).ok);
        assert_eq!(check(&mode, &json!({"mode": "unknown"})).code, "invalid_enum");
    }
}
