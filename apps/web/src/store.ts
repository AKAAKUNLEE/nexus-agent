// 唯一全局 store（useSyncExternalStore，零状态库）+ 轮询调度。
import { useSyncExternalStore } from "react";
import { callTool, fetchState, healthz, rpc, ToolError } from "./api";
import type {
  ApprovalItem,
  AuditEntry,
  AuditPayload,
  ConfigView,
  RunPayload,
  StateSnapshot,
  TaskCard,
  TaskStatus,
  TaskSummary,
  UsageSummary,
  ViewName,
} from "./types";

export interface AppState {
  connected: boolean;
  kernelAlive: boolean;
  degraded: string | null;
  view: ViewName;
  tasks: TaskSummary[];
  selectedCode: string | null;
  status: TaskStatus | null;
  running: boolean;
  lastReport: string | null;
  approvals: ApprovalItem[];
  notificationsSeen: Set<string>;
  ledgerCode: string | null;
  entries: AuditEntry[];
  lastSeq: number;
  usage: UsageSummary | null;
  config: ConfigView | null;
  configSaved: boolean;
  error: string | null;
}

const initial: AppState = {
  connected: false,
  kernelAlive: false,
  degraded: null,
  view: "tasks",
  tasks: [],
  selectedCode: null,
  status: null,
  running: false,
  lastReport: null,
  approvals: [],
  notificationsSeen: new Set<string>(),
  ledgerCode: null,
  entries: [],
  lastSeq: 0,
  usage: null,
  config: null,
  configSaved: false,
  error: null,
};

let state: AppState = initial;
const listeners = new Set<() => void>();

function emit(): void {
  for (const listener of listeners) listener();
}

export function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function getState(): AppState {
  return state;
}

export function setState(patch: Partial<AppState>): void {
  let changed = false;
  for (const [key, value] of Object.entries(patch)) {
    if (!Object.is((state as any)[key], value)) {
      changed = true;
      break;
    }
  }
  if (!changed) return;
  state = { ...state, ...patch };
  emit();
}

export function useAppState(): AppState {
  return useSyncExternalStore(subscribe, getState, getState);
}

function errText(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

function noteError(err: unknown): void {
  const text = errText(err);
  setState({
    error: text,
    degraded: text.includes("engine unavailable") ? text : state.degraded,
  });
}

// ---------------------------------------------------------------------------
// 主动操作
// ---------------------------------------------------------------------------

export function setView(view: ViewName): void {
  setState({ view, error: null });
}

export function clearError(): void {
  setState({ error: null });
}

export function selectTask(code: string | null): void {
  setState({ selectedCode: code, status: null, lastReport: null, error: null });
  if (code) void refreshStatus(code);
}

export function setLedgerCode(code: string | null): void {
  if (code === state.ledgerCode) return;
  setState({ ledgerCode: code, entries: [], lastSeq: 0, error: null });
  if (code) void refreshLedger(code);
}

export async function refreshTasks(): Promise<void> {
  try {
    const payload = await callTool<{ tasks: TaskSummary[] }>("tasks", { limit: 100 });
    setState({ connected: true, tasks: payload.tasks ?? [] });
  } catch (err) {
    noteConnectionFailure(err);
  }
}

export async function refreshStatus(code: string): Promise<void> {
  try {
    const payload = await callTool<{ task: TaskStatus }>("task_status", { code });
    setState({ connected: true, status: payload.task ?? null });
  } catch (err) {
    noteConnectionFailure(err);
    if (err instanceof ToolError) setState({ status: null });
  }
}

export async function refreshApprovals(): Promise<void> {
  try {
    const payload = await callTool<{ items: ApprovalItem[] }>("approvals_pending");
    const fresh = payload.items ?? [];
    // 与 /state drain 通知合并，按 code 去重（通知可能早于全量轮询）。
    const merged = [...fresh];
    const codes = new Set(fresh.map((a) => a.code));
    for (const item of state.approvals) {
      if (!codes.has(item.code)) merged.push(item);
    }
    setState({ connected: true, approvals: merged });
  } catch (err) {
    noteConnectionFailure(err);
  }
}

export async function refreshLedger(code?: string | null): Promise<void> {
  const target = code === undefined ? state.ledgerCode : code;
  if (!target) {
    setState({ entries: [], lastSeq: 0 });
    return;
  }
  try {
    const payload = await callTool<{ audit: AuditPayload }>("audit_query", {
      code: target,
      after_seq: state.lastSeq,
      limit: 200,
    });
    const incoming = payload.audit?.entries ?? [];
    if (incoming.length === 0) {
      setState({ connected: true });
      return;
    }
    const seen = new Set(state.entries.map((e) => e.seq));
    const extra = incoming.filter((e) => !seen.has(e.seq));
    const lastSeq = Math.max(state.lastSeq, ...incoming.map((e) => e.seq));
    setState({
      connected: true,
      entries: extra.length ? [...state.entries, ...extra] : state.entries,
      lastSeq,
    });
  } catch (err) {
    noteConnectionFailure(err);
  }
}

export async function refreshUsage(): Promise<void> {
  try {
    const usage = await callTool<UsageSummary>("usage_summary");
    setState({ connected: true, usage });
  } catch (err) {
    noteConnectionFailure(err);
  }
}

export async function refreshConfig(): Promise<void> {
  try {
    const config = await callTool<ConfigView>("config_get");
    setState({ connected: true, config });
  } catch (err) {
    noteConnectionFailure(err);
  }
}

export function submitCard(card: TaskCard): void {
  setState({ running: true, error: null });
  // tool_task_run 的 HTTP 响应会阻塞至任务终态；不 await，靠 task_status 轮询推进 UI。
  void callTool<RunPayload>("task_run", { card })
    .then((payload) => {
      const report = payload?.report;
      setState({
        running: false,
        connected: true,
        degraded: null,
        error: null,
        lastReport: report
          ? `任务 ${report.task_code}：${report.status}（done ${report.done}/${report.total}，failed ${report.failed}，cancelled ${report.cancelled}，${report.elapsed_ms}ms）`
          : "任务已提交并返回",
      });
      void refreshTasks();
      if (state.selectedCode === card.code) void refreshStatus(card.code);
    })
    .catch((err) => {
      setState({ running: false });
      noteError(err);
      if (err instanceof ToolError && err.message.includes("engine unavailable")) {
        return;
      }
      noteConnectionFailure(err);
    });

  // 乐观插入列表并选中，使 DAG 立即出现。
  setState({
    tasks: [
      {
        code: card.code,
        goal: card.goal,
        status: "pending",
        created_ms: Date.now(),
      },
      ...state.tasks.filter((t) => t.code !== card.code),
    ],
    selectedCode: card.code,
    status: null,
  });
}

export async function cancelTask(code: string): Promise<void> {
  try {
    await callTool("task_cancel", { code });
    setState({ error: null, connected: true });
    void refreshTasks();
    void refreshStatus(code);
  } catch (err) {
    noteError(err);
  }
}

export function resumeTask(code: string): void {
  setState({ running: true, error: null });
  void callTool<RunPayload>("task_resume", { code })
    .then((payload) => {
      const report = payload?.report;
      setState({
        running: false,
        connected: true,
        lastReport: report
          ? `续跑 ${report.task_code}：${report.status}（done ${report.done}/${report.total}）`
          : "续跑完成",
      });
      void refreshTasks();
      if (state.selectedCode === code) void refreshStatus(code);
    })
    .catch((err) => {
      setState({ running: false });
      noteError(err);
      noteConnectionFailure(err);
    });
}

export async function respondApproval(
  code: string,
  approved: boolean,
  reason?: string,
): Promise<void> {
  try {
    await rpc("approval/respond", { code, approved, reason: reason?.trim() || undefined });
    setState({
      approvals: state.approvals.filter((a) => a.code !== code),
      error: null,
      connected: true,
    });
  } catch (err) {
    noteError(err);
    noteConnectionFailure(err);
  }
}

export async function saveConfig(
  patches: Array<{ section: string; key: string; value: string | number | boolean }>,
): Promise<void> {
  try {
    for (const patch of patches) {
      await callTool("config_set", patch);
    }
    setState({ configSaved: true, error: null, connected: true });
    await refreshConfig();
  } catch (err) {
    noteError(err);
    noteConnectionFailure(err);
  }
}

function noteConnectionFailure(err: unknown): void {
  const text = errText(err);
  const dead = /fetch|network|Failed to|401|HTTP|kernel unavailable|kernel dead/i.test(text);
  if (dead) {
    setState({ connected: false });
  }
}

// ---------------------------------------------------------------------------
// 轮询（drain 语义的 /state 统一在此消费）
// ---------------------------------------------------------------------------

function consumeState(snapshot: StateSnapshot): void {
  const seen = state.notificationsSeen;
  let nextSeen: Set<string> | null = null;
  const additions: ApprovalItem[] = [];
  for (const notice of snapshot.notifications ?? []) {
    if (notice.method !== "notifications/approval_request") continue;
    const params = notice.params ?? {};
    const code = params.code;
    if (!code || seen.has(code)) continue;
    if (!nextSeen) nextSeen = new Set(seen);
    nextSeen.add(code);
    if (!state.approvals.some((a) => a.code === code)) {
      additions.push({
        code,
        task_code: params.task_code ?? "",
        subtask_id: params.subtask_id ?? null,
        kind: params.kind ?? "",
        risk: params.risk ?? "",
        tool: params.tool ?? "",
        detail: params.detail ?? "",
        requested_ms: params.requested_ms ?? Date.now(),
      });
    }
  }
  setState({
    connected: true,
    kernelAlive: Boolean(snapshot.kernel?.alive),
    notificationsSeen: nextSeen ?? seen,
    approvals: additions.length ? [...state.approvals, ...additions] : state.approvals,
  });
}

function guard(inFlight: { value: boolean }, fn: () => Promise<void>): void {
  if (inFlight.value) return;
  inFlight.value = true;
  void fn().finally(() => {
    inFlight.value = false;
  });
}

let started = false;

export function startPolling(): void {
  if (started) return;
  started = true;

  const health = { value: false };
  const statePoll = { value: false };
  const tasksPoll = { value: false };
  const statusPoll = { value: false };
  const approvalsPoll = { value: false };
  const ledgerPoll = { value: false };
  const usagePoll = { value: false };
  const configPoll = { value: false };

  setInterval(() => {
    guard(health, async () => {
      try {
        const alive = await healthz();
        setState({ connected: true, kernelAlive: alive });
      } catch {
        setState({ connected: false });
      }
    });
  }, 5000);

  // /state 的 notifications 是 drain 语义：这里的轮询即增量推送消费端。
  setInterval(() => {
    guard(statePoll, async () => {
      try {
        consumeState(await fetchState());
      } catch {
        setState({ connected: false });
      }
    });
  }, 1000);

  setInterval(() => {
    if (state.view !== "tasks") return;
    guard(tasksPoll, refreshTasks);
  }, 3000);

  setInterval(() => {
    if (state.view !== "tasks" || !state.selectedCode) return;
    const target = state.selectedCode;
    guard(statusPoll, () => refreshStatus(target));
  }, 2000);

  setInterval(() => {
    if (state.view !== "approvals") return;
    guard(approvalsPoll, refreshApprovals);
  }, 2000);

  setInterval(() => {
    if (state.view !== "ledger") return;
    guard(ledgerPoll, () => refreshLedger());
  }, 3000);

  setInterval(() => {
    if (state.view !== "ledger") return;
    guard(usagePoll, refreshUsage);
  }, 5000);

  setInterval(() => {
    if (state.view !== "settings" || state.config) return;
    guard(configPoll, refreshConfig);
  }, 3000);

  // 首轮立即拉取。
  void healthz()
    .then((alive) => setState({ connected: true, kernelAlive: alive }))
    .catch(() => setState({ connected: false }));
  void refreshTasks();
  void refreshApprovals();
}
