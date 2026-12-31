// 与 crates/nexus-server/src/mcp.rs 与 crates/nexus-protocol/src/lib.rs 的载荷对齐。

export interface GatewayInfo {
  port: number;
  token: string;
}

export type Role = "planner" | "researcher" | "executor" | "reviewer";
export type Privacy = "local" | "byok" | "cloud";
export type ApprovalPolicy = "on_high_risk" | "always" | "never";

export interface SubTaskForm {
  id: string;
  role: Role;
  depends_on: string[];
  input: string;
  max_retries: number;
  max_tokens?: number;
  max_cost_micros?: number;
}

export interface TaskCard {
  protocol_version: "v1";
  code: string;
  goal: string;
  dag: Array<{
    id: string;
    role: Role;
    depends_on: string[];
    input: string;
    budget: {
      max_retries: number;
      max_tokens?: number;
      max_cost_micros?: number;
    };
  }>;
  constraints: {
    max_parallel: number;
    privacy: Privacy;
    deadline_secs?: number;
  };
  approval_policy: ApprovalPolicy;
  context_refs: string[];
}

export interface TaskSummary {
  code: string;
  goal: string;
  status: string;
  created_ms: number;
}

export interface SubTaskView {
  subtask_id: string;
  role: string;
  status: string;
  attempt: number;
  input: string;
  depends_on: string[];
  result?: string | Record<string, unknown> | unknown[] | null;
}

export interface TaskStatus {
  code: string;
  status: string;
  subtask_count: number;
  subtasks: SubTaskView[];
}

export interface RunReport {
  task_code: string;
  status: string;
  total: number;
  done: number;
  failed: number;
  cancelled: number;
  attempts_total: number;
  elapsed_ms: number;
}

export interface RunPayload {
  result: string;
  report: RunReport;
  plan_approval?: unknown;
}

export interface AuditEntry {
  seq: number;
  ts_ms: number;
  kind: string;
  task_code: string | null;
  subtask_id: string | null;
  actor: string | null;
  payload: Record<string, unknown> | null;
}

export interface AuditPayload {
  code: string;
  count: number;
  entries: AuditEntry[];
}

export interface ApprovalItem {
  code: string;
  task_code: string;
  subtask_id: string | null;
  kind: string;
  risk: string;
  tool: string | null;
  detail: string | Record<string, unknown> | null;
  requested_ms: number;
}

export interface UsageKind {
  count: number;
  tokens_in: number;
  tokens_out: number;
  cost_micros: number;
}

export interface UsageSummary {
  scope: string;
  code: string | null;
  tasks: number;
  calls: number;
  tokens_in: number;
  tokens_out: number;
  cost_micros: number;
  by_kind: Record<string, UsageKind>;
}

export interface ModelEndpoint {
  base_url: string;
  model: string | null;
  api_key: string | null;
}

export interface ByokProvider extends ModelEndpoint {
  name: string;
  protocol: string;
}

export interface PlatformConfig extends ModelEndpoint {
  enabled: boolean;
}

export interface ConfigView {
  path: string;
  local: ModelEndpoint | null;
  byok: ByokProvider[];
  platform: PlatformConfig | null;
  skipped: Array<{ name: string; reason: string }>;
  prices: Array<{ model: string; per_1m_input: number; per_1m_output: number }>;
}

export interface StateSnapshot {
  ok: boolean;
  kernel: { alive: boolean };
  notifications: Array<{
    jsonrpc?: string;
    method?: string;
    params?: Partial<ApprovalItem>;
  }>;
}

export type ViewName = "tasks" | "approvals" | "ledger" | "settings";
