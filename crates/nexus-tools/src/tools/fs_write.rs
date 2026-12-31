//! `fs_write`：工作区文件写入 / 追加（沙箱内，[Write]；自动建父目录）。

use std::io::Write;

use nexus_protocol::{Permission, PermissionSet, ToolSpec};
use serde_json::{Value, json};

use crate::Tool;
use crate::context::ToolContext;
use crate::error::{Result, ToolError, ToolErrorKind};
use crate::sandbox::resolve_within;
use crate::tools::map_io;

pub struct FsWrite;

impl Tool for FsWrite {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "fs_write".into(),
            description: "写入或追加工作区文件（沙箱内；自动创建父目录；路径越界拒绝）".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"},
                    "append": {"type": "boolean", "description": "默认 false（覆盖写）"}
                },
                "required": ["path", "content"]
            }),
            permissions: PermissionSet::from_permissions(&[Permission::Write]),
        }
    }

    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<Value> {
        let path_arg = args
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::new(ToolErrorKind::InvalidArgs, "missing 'path'"))?;
        let content = args
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::new(ToolErrorKind::InvalidArgs, "missing 'content'"))?;
        let append = args.get("append").and_then(Value::as_bool).unwrap_or(false);

        let resolved = resolve_within(&ctx.workspace_root, path_arg)?;
        if let Some(parent) = resolved.parent() {
            std::fs::create_dir_all(parent).map_err(|e| map_io(parent, e))?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).write(true).append(append);
        if !append {
            opts.truncate(true);
        }
        let mut file = opts.open(&resolved).map_err(|e| map_io(&resolved, e))?;
        file.write_all(content.as_bytes())
            .map_err(|e| map_io(&resolved, e))?;
        Ok(json!({
            "path": path_arg,
            "bytes_written": content.len(),
            "appended": append,
        }))
    }
}
