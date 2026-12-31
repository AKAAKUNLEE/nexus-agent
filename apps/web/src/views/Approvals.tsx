import { useState } from "react";
import { respondApproval, useAppState } from "../store";
import type { ApprovalItem } from "../types";

function timeText(ms: number): string {
  return ms ? new Date(ms).toLocaleString() : "-";
}

function detailText(detail: ApprovalItem["detail"]): string {
  if (detail == null || detail === "") return "-";
  if (typeof detail === "string") return detail;
  try {
    return JSON.stringify(detail, null, 2);
  } catch {
    return String(detail);
  }
}

function ApprovalCard({ item }: { item: ApprovalItem }) {
  const [rejecting, setRejecting] = useState(false);
  const [reason, setReason] = useState("");
  const [busy, setBusy] = useState(false);

  const decide = async (approved: boolean) => {
    setBusy(true);
    await respondApproval(item.code, approved, approved ? undefined : reason || "rejected in UI");
    setBusy(false);
    setRejecting(false);
    setReason("");
  };

  return (
    <div className="card">
      <div className="card-head">
        <span className="code">{item.code}</span>
        <span className={`tag ${item.risk === "high" ? "high" : ""}`}>risk: {item.risk || "-"}</span>
        <span className="tag">{item.kind || "approval"}</span>
        <span className="muted" style={{ fontSize: 11 }}>{timeText(item.requested_ms)}</span>
        <div className="card-actions">
          <button type="button" className="btn primary" disabled={busy} onClick={() => void decide(true)}>批准</button>
          <button type="button" className="btn danger" disabled={busy} onClick={() => setRejecting((v) => !v)}>拒绝</button>
        </div>
      </div>
      <dl className="kv">
        <dt>task_code</dt><dd className="code">{item.task_code || "-"}</dd>
        <dt>subtask_id</dt><dd className="code">{item.subtask_id || "-"}</dd>
        <dt>tool</dt><dd className="code">{item.tool || "-"}</dd>
        <dt>detail</dt><dd className="mono">{detailText(item.detail)}</dd>
      </dl>
      {rejecting && (
        <div style={{ marginTop: 10 }}>
          <label className="field"><span>拒绝理由（留空则记为 rejected in UI）</span>
            <textarea rows={2} value={reason} onChange={(e) => setReason(e.target.value)} />
          </label>
          <div style={{ marginTop: 8, display: "flex", gap: 8 }}>
            <button type="button" className="btn danger" disabled={busy} onClick={() => void decide(false)}>确认拒绝</button>
            <button type="button" className="btn" onClick={() => setRejecting(false)}>取消</button>
          </div>
        </div>
      )}
    </div>
  );
}

export function Approvals() {
  const items = useAppState().approvals;
  return (
    <div>
      <h2 style={{ marginTop: 0 }}>待决审批 <span className="muted" style={{ fontWeight: 400 }}>({items.length})</span></h2>
      {items.length === 0 ? (
        <div className="panel empty">当前没有待决审批请求。高风险操作或 approval_policy=always 的任务会在此列出。</div>
      ) : (
        <div className="card-list">
          {items.map((item) => <ApprovalCard key={item.code} item={item} />)}
        </div>
      )}
    </div>
  );
}
