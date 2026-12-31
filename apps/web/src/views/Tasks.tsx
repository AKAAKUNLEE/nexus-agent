import { useState } from "react";
import { cancelTask, resumeTask, selectTask, submitCard, useAppState } from "../store";
import type { ApprovalPolicy, Privacy, Role, SubTaskForm, SubTaskView, TaskCard, TaskStatus } from "../types";

const ROLES: Role[] = ["planner", "researcher", "executor", "reviewer"];
const PRIVACIES: Privacy[] = ["local", "byok", "cloud"];
const POLICIES: ApprovalPolicy[] = ["on_high_risk", "always", "never"];
const TERMINAL = new Set(["done", "failed", "cancelled"]);

function statusTag(status: string) {
  return <span className={`tag ${status}`}>{status}</span>;
}

function timeText(ms: number): string {
  return ms ? new Date(ms).toLocaleString() : "-";
}

function defaultCode(): string {
  const d = new Date();
  const ymd = `${d.getFullYear()}${String(d.getMonth() + 1).padStart(2, "0")}${String(d.getDate()).padStart(2, "0")}`;
  const rnd = Math.random().toString(16).slice(2, 6);
  return `task-${ymd}-${rnd}`;
}

function defaultDraft() {
  return {
    code: defaultCode(),
    goal: "",
    max_parallel: 3,
    privacy: "local" as Privacy,
    approval_policy: "on_high_risk" as ApprovalPolicy,
    subtasks: [
      { id: "s1", role: "executor" as Role, depends_on: [], input: "第一步执行", max_retries: 0 },
      { id: "s2", role: "reviewer" as Role, depends_on: ["s1"], input: "复核并汇总", max_retries: 0 },
    ] as SubTaskForm[],
  };
}

function validateDraft(d: ReturnType<typeof defaultDraft>): string[] {
  const errors: string[] = [];
  if (!d.code.trim()) errors.push("任务 code 不能为空");
  if (!d.goal.trim()) errors.push("请填写任务目标 goal");
  if (d.subtasks.length === 0) errors.push("DAG 至少需要一个子任务");
  const ids = new Set<string>();
  for (const st of d.subtasks) {
    const id = st.id.trim();
    if (!id) errors.push("子任务 id 不能为空");
    else if (ids.has(id)) errors.push(`子任务 id 重复：${id}`);
    else ids.add(id);
  }
  for (const st of d.subtasks) {
    for (const dep of st.depends_on) {
      if (dep === st.id) errors.push(`自依赖：${st.id}`);
      else if (!ids.has(dep)) errors.push(`未知依赖：${st.id} → ${dep}`);
    }
  }
  // Kahn 环检测（与 nexus_protocol::validate 一致）
  const indeg = new Map<string, number>();
  const adj = new Map<string, string[]>();
  for (const st of d.subtasks) {
    const id = st.id.trim();
    indeg.set(id, 0);
    for (const dep of st.depends_on) {
      indeg.set(id, (indeg.get(id) ?? 0) + 1);
      adj.set(dep, [...(adj.get(dep) ?? []), id]);
    }
  }
  const queue = [...indeg.entries()].filter(([, deg]) => deg === 0).map(([id]) => id);
  let processed = 0;
  while (queue.length) {
    const id = queue.shift()!;
    processed++;
    for (const next of adj.get(id) ?? []) {
      const deg = (indeg.get(next) ?? 0) - 1;
      indeg.set(next, deg);
      if (deg === 0) queue.push(next);
    }
  }
  if (processed !== indeg.size) errors.push("DAG 存在循环依赖");
  if (d.max_parallel < 1) errors.push("max_parallel 必须 ≥ 1");
  return errors;
}

function toCard(d: ReturnType<typeof defaultDraft>): TaskCard {
  return {
    protocol_version: "v1",
    code: d.code.trim(),
    goal: d.goal.trim(),
    dag: d.subtasks.map((st) => ({
      id: st.id.trim(),
      role: st.role,
      depends_on: st.depends_on.filter(Boolean),
      input: st.input,
      budget: { max_retries: st.max_retries },
    })),
    constraints: { max_parallel: d.max_parallel, privacy: d.privacy },
    approval_policy: d.approval_policy,
    context_refs: [],
  };
}

// ---------------------------------------------------------------------------
// 自绘 SVG DAG（Sugiyama 简化分层：拓扑分层 → 层内按 id 排序 → 网格坐标）
// ---------------------------------------------------------------------------

const NODE_W = 150;
const NODE_H = 44;
const GAP_X = 90;
const GAP_Y = 24;
const STATUS_COLOR: Record<string, string> = {
  pending: "#5b6373",
  running: "#4f8cff",
  done: "#37c98b",
  failed: "#f26b6b",
  cancelled: "#f0b449",
  blocked: "#8b95a6",
};

interface DagNode {
  id: string;
  x: number;
  y: number;
  level: number;
}

function layoutDag(status: TaskStatus): { nodes: DagNode[]; width: number; height: number; cycle: boolean } {
  const subs = status.subtasks ?? [];
  const byId = new Map(subs.map((s) => [s.subtask_id, s]));
  const level = new Map<string, number>();
  const indeg = new Map<string, number>();
  const adj = new Map<string, string[]>();
  for (const s of subs) {
    const id = s.subtask_id;
    indeg.set(id, 0);
    level.set(id, 0);
    for (const dep of s.depends_on ?? []) {
      if (!byId.has(dep)) continue;
      indeg.set(id, (indeg.get(id) ?? 0) + 1);
      adj.set(dep, [...(adj.get(dep) ?? []), id]);
    }
  }
  const queue = [...indeg.entries()].filter(([, deg]) => deg === 0).map(([id]) => id).sort();
  let processed = 0;
  while (queue.length) {
    const id = queue.shift()!;
    processed++;
    for (const next of adj.get(id) ?? []) {
      level.set(next, Math.max(level.get(next) ?? 0, (level.get(id) ?? 0) + 1));
      const deg = (indeg.get(next) ?? 0) - 1;
      indeg.set(next, deg);
      if (deg === 0) queue.push(next);
    }
  }
  const cycle = processed !== subs.length;
  const groups = new Map<number, string[]>();
  for (let i = 0; i < subs.length; i++) {
    const lvl = cycle ? 0 : level.get(subs[i].subtask_id) ?? 0;
    groups.set(lvl, [...(groups.get(lvl) ?? []), subs[i].subtask_id]);
  }
  const levels = [...groups.keys()].sort((a, b) => a - b);
  const nodes: DagNode[] = [];
  let maxRows = 0;
  for (const lvl of levels) {
    const ids = (groups.get(lvl) ?? []).sort();
    maxRows = Math.max(maxRows, ids.length);
    ids.forEach((id, row) => {
      nodes.push({ id, level: lvl, x: lvl * (NODE_W + GAP_X), y: row * (NODE_H + GAP_Y) });
    });
  }
  const width = Math.max(240, levels.length * (NODE_W + GAP_X));
  const height = Math.max(140, maxRows * (NODE_H + GAP_Y) + 20);
  return { nodes, width, height, cycle };
}

function DagGraph({ status }: { status: TaskStatus }) {
  const { nodes, width, height, cycle } = layoutDag(status);
  if (nodes.length === 0) {
    return <div className="empty">暂无子任务节点</div>;
  }
  const pos = new Map(nodes.map((n) => [n.id, n]));
  const byId = new Map((status.subtasks ?? []).map((s) => [s.subtask_id, s]));
  return (
    <div className="dag-wrap">
      {cycle && <div className="banner warn" style={{ margin: 8 }}>检测到非法环依赖，已退化为单列展示</div>}
      <svg width={width} height={height} viewBox={`0 0 ${width} ${height}`}>
        <defs>
          <marker id="dag-arrow" markerWidth="8" markerHeight="8" refX="7" refY="4" orient="auto">
            <path d="M0,0 L8,4 L0,8 z" fill="#6d7789" />
          </marker>
        </defs>
        {nodes.map((node) =>
          (byId.get(node.id)?.depends_on ?? []).map((dep) => {
            const from = pos.get(dep);
            if (!from) return null;
            return (
              <path
                key={`${dep}->${node.id}`}
                d={`M ${from.x + NODE_W} ${from.y + NODE_H / 2} L ${node.x} ${node.y + NODE_H / 2}`}
                stroke="#6d7789"
                strokeWidth="1.5"
                markerEnd="url(#dag-arrow)"
                fill="none"
              />
            );
          }),
        )}
        {nodes.map((node) => {
          const sub = byId.get(node.id);
          const color = STATUS_COLOR[sub?.status ?? "pending"] ?? "#5b6373";
          return (
            <g key={node.id}>
              <rect
                x={node.x}
                y={node.y}
                width={NODE_W}
                height={NODE_H}
                rx="6"
                fill="#20242d"
                stroke={color}
                strokeWidth="2"
              />
              <text x={node.x + 10} y={node.y + 18} fill="#e6e9ef" fontSize="12" fontWeight="600">
                {node.id.length > 18 ? `${node.id.slice(0, 17)}…` : node.id}
              </text>
              <text x={node.x + 10} y={node.y + 34} fill="#8b95a6" fontSize="11">
                {sub?.role ?? ""} · {sub?.status ?? ""}
                {sub && sub.attempt > 1 ? ` · ×${sub.attempt}` : ""}
              </text>
            </g>
          );
        })}
      </svg>
    </div>
  );
}

// ---------------------------------------------------------------------------
// 新建任务卡表单
// ---------------------------------------------------------------------------

function CardForm({ onClose }: { onClose: () => void }) {
  const [draft, setDraft] = useState(defaultDraft);
  const [errors, setErrors] = useState<string[]>([]);
  const running = useAppState().running;

  const updateSub = (idx: number, patch: Partial<SubTaskForm>) => {
    setDraft((d) => ({
      ...d,
      subtasks: d.subtasks.map((s, i) => (i === idx ? { ...s, ...patch } : s)),
    }));
  };

  const handleSubmit = () => {
    const errs = validateDraft(draft);
    setErrors(errs);
    if (errs.length) return;
    submitCard(toCard(draft));
    onClose();
  };

  return (
    <div className="panel space">
      <div className="card-head">
        <h3 style={{ margin: 0 }}>新建任务卡（TASK-CARD/v1）</h3>
        <button type="button" className="btn" style={{ marginLeft: "auto" }} onClick={onClose}>收起</button>
      </div>
      <div className="form-grid">
        <label className="field"><span>任务 code</span>
          <input value={draft.code} onChange={(e) => setDraft({ ...draft, code: e.target.value })} />
        </label>
        <label className="field"><span>任务目标 goal</span>
          <input value={draft.goal} placeholder="例如：分析并汇总两份材料" onChange={(e) => setDraft({ ...draft, goal: e.target.value })} />
        </label>
        <label className="field"><span>最大并行 max_parallel</span>
          <input type="number" min={1} value={draft.max_parallel} onChange={(e) => setDraft({ ...draft, max_parallel: Number(e.target.value) })} />
        </label>
        <label className="field"><span>隐私层级 privacy</span>
          <select value={draft.privacy} onChange={(e) => setDraft({ ...draft, privacy: e.target.value as Privacy })}>
            {PRIVACIES.map((p) => <option key={p} value={p}>{p}</option>)}
          </select>
        </label>
        <label className="field"><span>审批策略 approval_policy</span>
          <select value={draft.approval_policy} onChange={(e) => setDraft({ ...draft, approval_policy: e.target.value as ApprovalPolicy })}>
            {POLICIES.map((p) => <option key={p} value={p}>{p}</option>)}
          </select>
        </label>
      </div>

      <h3 style={{ margin: "16px 0 8px" }}>DAG 子任务</h3>
      <div className="subtask-row" style={{ color: "var(--muted)", fontSize: 12, marginBottom: 6 }}>
        <span>id</span><span>role</span><span>depends_on（逗号分隔）</span><span>input</span><span>max_retries</span><span />
      </div>
      {draft.subtasks.map((st, idx) => (
        <div className="subtask-row" key={idx} style={{ marginBottom: 6 }}>
          <input value={st.id} onChange={(e) => updateSub(idx, { id: e.target.value })} />
          <select value={st.role} onChange={(e) => updateSub(idx, { role: e.target.value as Role })}>
            {ROLES.map((r) => <option key={r} value={r}>{r}</option>)}
          </select>
          <input value={st.depends_on.join(",")} placeholder="无依赖留空"
            onChange={(e) => updateSub(idx, { depends_on: e.target.value.split(",").map((x) => x.trim()).filter(Boolean) })} />
          <input value={st.input} onChange={(e) => updateSub(idx, { input: e.target.value })} />
          <input type="number" min={0} value={st.max_retries} onChange={(e) => updateSub(idx, { max_retries: Number(e.target.value) })} />
          <button type="button" className="btn" onClick={() => setDraft((d) => ({ ...d, subtasks: d.subtasks.filter((_, i) => i !== idx) }))}>删</button>
        </div>
      ))}
      <div style={{ display: "flex", gap: 8, marginTop: 10 }}>
        <button type="button" className="btn" onClick={() => setDraft((d) => ({
          ...d,
          subtasks: [...d.subtasks, {
            id: `s${d.subtasks.length + 1}`, role: "executor", depends_on: [], input: "", max_retries: 0,
          }],
        }))}>+ 添加子任务</button>
        <button type="button" className="btn primary" disabled={running} onClick={handleSubmit}>
          {running ? "执行中…" : "提交并执行"}
        </button>
      </div>
      {errors.length > 0 && (
        <div className="banner err space" style={{ flexDirection: "column", alignItems: "flex-start" }}>
          {errors.map((e, i) => <div key={i}>{e}</div>)}
        </div>
      )}
    </div>
  );
}

function resultText(result: SubTaskView["result"]): string | null {
  if (result == null || result === "") return null;
  if (typeof result === "string") return result;
  try { return JSON.stringify(result); } catch { return String(result); }
}

export function Tasks() {
  const s = useAppState();
  const [showForm, setShowForm] = useState(false);
  const selected = s.tasks.find((t) => t.code === s.selectedCode);
  const terminal = selected ? TERMINAL.has(selected.status) : true;

  return (
    <div>
      <div className="row">
        <div className="panel col-list">
          <h2>任务列表 <span className="muted" style={{ fontWeight: 400 }}>({s.tasks.length})</span></h2>
          {s.tasks.length === 0 ? (
            <div className="empty">暂无任务，点击右上角新建任务卡</div>
          ) : (
            <table>
              <thead><tr><th>code / goal</th><th>状态</th></tr></thead>
              <tbody>
                {s.tasks.map((t) => (
                  <tr
                    key={t.code}
                    className={`clickable ${s.selectedCode === t.code ? "selected" : ""}`}
                    onClick={() => selectTask(t.code)}
                  >
                    <td>
                      <div className="code">{t.code}</div>
                      <div className="muted" style={{ fontSize: 11 }}>{t.goal || "(无目标)"}</div>
                      <div className="muted" style={{ fontSize: 10 }}>{timeText(t.created_ms)}</div>
                    </td>
                    <td>{statusTag(t.status)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          )}
        </div>

        <div className="panel col-main">
          <div className="card-head">
            <h2 style={{ margin: 0 }}>
              {s.selectedCode ? `任务图 · ${s.selectedCode}` : "任务图"}
            </h2>
            <div className="card-actions">
              {selected && !terminal && (
                <button type="button" className="btn danger" onClick={() => void cancelTask(selected.code)}>取消任务</button>
              )}
              {selected && (selected.status === "failed" || selected.status === "cancelled") && (
                <button type="button" className="btn" disabled={s.running} onClick={() => resumeTask(selected.code)}>断点续跑</button>
              )}
              <button type="button" className="btn primary" onClick={() => setShowForm((v) => !v)}>
                {showForm ? "关闭表单" : "新建任务卡"}
              </button>
            </div>
          </div>
          {s.lastReport && <div className="banner ok">{s.lastReport}</div>}
          {s.status ? (
            <>
              <div style={{ marginBottom: 10, color: "var(--muted)" }}>
                状态：{statusTag(s.status.status)} · 子任务 {s.status.subtask_count}
              </div>
              <DagGraph status={s.status} />
              <table className="space">
                <thead>
                  <tr><th>subtask_id</th><th>role</th><th>状态</th><th>attempt</th><th>depends_on</th><th>结果</th></tr>
                </thead>
                <tbody>
                  {s.status.subtasks.map((st) => (
                    <tr key={st.subtask_id}>
                      <td className="code">{st.subtask_id}</td>
                      <td>{st.role}</td>
                      <td>{statusTag(st.status)}</td>
                      <td>{st.attempt}</td>
                      <td className="mono">{(st.depends_on ?? []).join(", ") || "-"}</td>
                      <td className="mono" title={resultText(st.result) ?? ""}>
                        {resultText(st.result)?.slice(0, 120) ?? "-"}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </>
          ) : (
            <div className="empty">{s.selectedCode ? "正在加载任务图…" : "选择一个任务查看 DAG 执行图，或新建任务卡"}</div>
          )}
        </div>
      </div>
      {showForm && <CardForm onClose={() => setShowForm(false)} />}
    </div>
  );
}
