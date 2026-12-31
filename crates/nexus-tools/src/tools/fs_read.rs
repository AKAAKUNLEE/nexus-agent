//! `fs_read`：工作区文件读取 / 目录列举（沙箱内，[Read]）。

use std::io::Read;

use nexus_protocol::{Permission, PermissionSet, ToolSpec};
use serde_json::{Value, json};

use crate::Tool;
use crate::context::ToolContext;
use crate::error::{Result, ToolError, ToolErrorKind};
use crate::sandbox::resolve_within;
use crate::tools::map_io;

/// 默认单文件读取上限（1 MiB）。
const DEFAULT_MAX_BYTES: u64 = 1 << 20;

pub struct FsRead;

impl Tool for FsRead {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "fs_read".into(),
            description: "读取工作区文件内容或列举目录（沙箱内；路径越界拒绝）".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "相对工作区根的路径，默认 '.'"},
                    "max_bytes": {"type": "integer", "description": "文件读取上限，默认 1 MiB"}
                }
            }),
            permissions: PermissionSet::from_permissions(&[Permission::Read]),
        }
    }

    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<Value> {
        let path_arg = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let max_bytes = args
            .get("max_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_MAX_BYTES) as usize;
        let resolved = resolve_within(&ctx.workspace_root, path_arg)?;

        if resolved.is_dir() {
            let mut entries = Vec::new();
            let rd = std::fs::read_dir(&resolved).map_err(|e| map_io(&resolved, e))?;
            for entry in rd {
                let entry = entry.map_err(|e| map_io(&resolved, e))?;
                let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                entries.push(json!({
                    "name": entry.file_name().to_string_lossy(),
                    "is_dir": is_dir,
                }));
            }
            entries.sort_by(|a, b| {
                let an = a.get("name").and_then(Value::as_str).unwrap_or("");
                let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
                an.cmp(bn)
            });
            return Ok(json!({ "path": path_arg, "dir": true, "entries": entries }));
        }

        if !resolved.is_file() {
            return Err(ToolError::new(
                ToolErrorKind::NotFound,
                format!("path '{path_arg}' not found"),
            ));
        }

        let mut file = std::fs::File::open(&resolved).map_err(|e| map_io(&resolved, e))?;
        let mut buf = Vec::new();
        file.by_ref()
            .take(max_bytes as u64 + 1)
            .read_to_end(&mut buf)
            .map_err(|e| map_io(&resolved, e))?;
        let truncated = buf.len() > max_bytes;
        if truncated {
            buf.truncate(max_bytes);
        }
        Ok(json!({
            "path": path_arg,
            "dir": false,
            "content": String::from_utf8_lossy(&buf),
            "truncated": truncated,
            "bytes": buf.len(),
        }))
    }
}
