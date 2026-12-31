//! 工作区沙箱：路径归一与挂载根约束（策划案 L150）。
//!
//! 算法：先找目标路径最深的**存在祖先**并 canonicalize
//! （Windows：`\\?\` 长路径形式、短路径展开、symlink/junction 解析、大小写归一），
//! 再逐段拼接剩余尾部组件（仅允许 `Normal` 单段，拒绝 `..`），最后前缀校验。
//! canonicalize 之后拼接的尾部全为单段，故 `starts_with` 校验不会被词法 `..` 绕过。

use std::path::{Component, Path, PathBuf};

use crate::error::{Result, ToolError, ToolErrorKind};

/// 归一化挂载根（所有 [`resolve_within`] 调用必须使用已归一的 root）。
pub fn canonical_root(root: &Path) -> Result<PathBuf> {
    root.canonicalize().map_err(|e| {
        ToolError::new(
            ToolErrorKind::Io,
            format!("canonicalize workspace root {}: {e}", root.display()),
        )
    })
}

/// 在 `root`（已归一）内解析 `target`，返回沙箱内归一化绝对路径。
///
/// - 相对路径先 join 到 root；绝对路径按原样检查；
/// - 已存在目标（含 symlink/junction）canonicalize 到真实位置；
/// - 新文件目标在最深存在祖先处 canonicalize，尾部组件必须为单段；
/// - 越出 root 前缀或含非法组件 → [`ToolErrorKind::Sandbox`]。
pub fn resolve_within(root: &Path, target: &str) -> Result<PathBuf> {
    if target.trim().is_empty() {
        return Err(ToolError::new(ToolErrorKind::InvalidArgs, "empty path"));
    }
    let path = Path::new(target);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(target)
    };

    // 找最深存在祖先（root 本身存在，必然终止；UNC 边缘情况报错）。
    let mut ancestor = joined.as_path();
    while !ancestor.exists() {
        ancestor = ancestor.parent().ok_or_else(|| {
            ToolError::new(
                ToolErrorKind::InvalidArgs,
                format!("path '{target}' has no existing ancestor"),
            )
        })?;
    }
    let base = ancestor.canonicalize().map_err(|e| {
        ToolError::new(
            ToolErrorKind::Sandbox,
            format!("canonicalize '{}': {e}", ancestor.display()),
        )
    })?;
    let base = if base.starts_with(root) {
        base
    } else {
        return Err(ToolError::new(
            ToolErrorKind::Sandbox,
            format!("path '{target}' escapes workspace root"),
        ));
    };

    // 尾部组件逐段拼接：仅允许 Normal 单段（`..` 在存在祖先之后出现即越界）。
    let joined_comps: Vec<Component> = joined.components().collect();
    let ancestor_comps = ancestor.components().count();
    let mut resolved = base;
    for comp in joined_comps.into_iter().skip(ancestor_comps) {
        match comp {
            Component::Normal(segment) => resolved.push(segment),
            other => {
                return Err(ToolError::new(
                    ToolErrorKind::Sandbox,
                    format!("path '{target}' has invalid component {other:?} in new-file tail"),
                ));
            }
        }
    }

    if !resolved.starts_with(root) {
        return Err(ToolError::new(
            ToolErrorKind::Sandbox,
            format!("path '{target}' escapes workspace root"),
        ));
    }
    Ok(resolved)
}
