//! 工具注册表：内置与插件工具统一登记（BTreeMap 按名排序）。

use std::collections::BTreeMap;
use std::sync::Arc;

use nexus_protocol::ToolSpec;

use crate::Tool;
use crate::error::{Result, ToolError, ToolErrorKind};

/// 工具注册表：名称 → 工具实例。`BTreeMap` 保证 [`ToolRegistry::list_specs`] 按名有序。
#[derive(Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册工具；重名 → [`ToolErrorKind::Denied`]（重复注册拒绝）。
    pub fn register(&mut self, tool: Arc<dyn Tool>) -> Result<()> {
        let name = tool.spec().name;
        if self.tools.contains_key(&name) {
            return Err(ToolError::new(
                ToolErrorKind::Denied,
                format!("tool '{name}' already registered (duplicate names rejected)"),
            ));
        }
        self.tools.insert(name, tool);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    /// 全部工具 spec（BTreeMap 值序即名序）。
    pub fn list_specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|t| t.spec()).collect()
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    pub fn names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }
}
