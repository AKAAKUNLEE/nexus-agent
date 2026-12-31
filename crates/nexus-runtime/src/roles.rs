//! 角色路由（T6）：角色 → 系统提示词 + 授权权限集。
//!
//! 路由语义（设计决策 D4）：角色决定**系统提示词**与**工具可见性/授权集**
//! （可见工具 = `ToolSpec.permissions ⊆ 角色授权集`），不强制模型层级——
//! `force_tier` 不在 privacy 链内会得到空链硬错误，角色层强制 tier 会破坏
//! 隐私链语义（策划案 L148 数据主权硬约束）。

use std::collections::HashMap;

use nexus_protocol::{Permission, PermissionSet, Role};

/// 风险分级（审批门禁输入）。序：Low < Medium < High。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RiskLevel {
    Low,
    Medium,
    High,
}

impl RiskLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

/// 权限集风险分级：High=含 Exec、Medium=含 Write/Network、Low=其余。
pub fn risk_of(permissions: PermissionSet) -> RiskLevel {
    if permissions.contains(Permission::Exec) {
        RiskLevel::High
    } else if permissions.contains(Permission::Write) || permissions.contains(Permission::Network) {
        RiskLevel::Medium
    } else {
        RiskLevel::Low
    }
}

/// 单角色路由策略。
#[derive(Debug, Clone)]
pub struct RolePolicy {
    /// 系统提示词（任务目标/约束由 [`crate::context`] 追加）。
    pub system_prompt: String,
    /// 授权权限集：可见工具 = spec.permissions ⊆ 此集；
    /// 同时作为 [`nexus_tools::ToolContext`] 的运行时授权集。
    pub permissions: PermissionSet,
}

/// 角色 → 策略表（默认四专职角色，可逐项覆盖）。
#[derive(Debug, Clone, Default)]
pub struct RoleTable {
    table: HashMap<Role, RolePolicy>,
}

impl RoleTable {
    /// 默认映射：Planner=[Read]、Researcher=[Read,Network]、
    /// Executor=[Read,Write,Exec]、Reviewer=[Read]。
    pub fn new() -> Self {
        Self {
            table: HashMap::from([
                (
                    Role::Planner,
                    RolePolicy {
                        system_prompt: "你是规划专家（Planner）：负责将任务目标拆解为可执行步骤，\
输出结构化、可验证的规划结论。你只有只读工具权限，不要尝试修改系统。"
                            .to_owned(),
                        permissions: PermissionSet::from_permissions(&[Permission::Read]),
                    },
                ),
                (
                    Role::Researcher,
                    RolePolicy {
                        system_prompt: "你是研究专家（Researcher）：负责信息收集与联网检索，\
对关键事实交叉验证，输出带来源的研究结论。你拥有只读与联网权限，不得写入或执行。"
                            .to_owned(),
                        permissions: PermissionSet::from_permissions(&[
                            Permission::Read,
                            Permission::Network,
                        ]),
                    },
                ),
                (
                    Role::Executor,
                    RolePolicy {
                        system_prompt:
                            "你是执行专家（Executor）：负责具体完成任务——读写工作区文件、\
执行白名单命令，并在每步后验证结果。你拥有读、写、执行权限，操作范围以工作区为限。"
                                .to_owned(),
                        permissions: PermissionSet::from_permissions(&[
                            Permission::Read,
                            Permission::Write,
                            Permission::Exec,
                        ]),
                    },
                ),
                (
                    Role::Reviewer,
                    RolePolicy {
                        system_prompt: "你是评审专家（Reviewer）：负责审查既有产物，\
指出缺陷、风险与改进建议，输出明确的评审意见。你只有只读工具权限。"
                            .to_owned(),
                        permissions: PermissionSet::from_permissions(&[Permission::Read]),
                    },
                ),
            ]),
        }
    }

    /// 覆盖单个角色的策略。
    pub fn with(mut self, role: Role, policy: RolePolicy) -> Self {
        self.table.insert(role, policy);
        self
    }

    /// 角色策略（默认表保证四角色齐备；缺项回落最小只读策略）。
    pub fn get(&self, role: Role) -> RolePolicy {
        self.table
            .get(&role)
            .cloned()
            .unwrap_or_else(|| RolePolicy {
                system_prompt: "你是专职 agent，按任务输入完成任务。".to_owned(),
                permissions: PermissionSet::from_permissions(&[Permission::Read]),
            })
    }

    /// 角色授权集的风险分级（计划级风险评估用）。
    pub fn risk_of_role(&self, role: Role) -> RiskLevel {
        risk_of(self.get(role).permissions)
    }
}
