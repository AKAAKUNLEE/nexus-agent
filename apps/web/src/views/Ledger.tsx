import { useEffect, useState } from "react";
import { refreshLedger, refreshUsage, setLedgerCode, useAppState } from "../store";
import type { AuditEntry } from "../types";

function timeText(ms: number): string {
  return ms ? new Date(ms).toLocaleString() : "-";
}

function payloadText(payload: AuditEntry["payload"]): string {
  if (!payload) return "";
  try {
    return JSON.stringify(payload);
  } catch {
    return String(payload);
  }
}

export function Ledger() {
  const s = useAppState();
  const [expanded, setExpanded] = useState<Set<number>>(new Set());
  const [refreshing, setRefreshing] = useState(false);

  // audit_query 需指定 task_code（精确匹配），默认跟随任务列表的第一个/当前选中任务。
  useEffect(() => {
    if (!s.ledgerCode && s.tasks.length > 0) {
      setLedgerCode(s.selectedCode && s.tasks.some((t) => t.code === s.selectedCode) ? s.selectedCode : s.tasks[0].code);
    }
  }, [s.ledgerCode, s.selectedCode, s.tasks]);

  const usage = s.usage;
  const toggle = (seq: number) => {
    setExpanded((prev) => {
      const next = new Set(prev);
      if (next.has(seq)) next.delete(seq);
      else next.add(seq);
      return next;
    });
  };

  return (
    <div>
      <div className="stats">
        <div className="stat"><div className="k">模型调用</div><div className="v">{usage?.calls ?? 0}</div></div>
        <div className="stat"><div className="k">输入 / 输出 tokens</div><div className="v">{usage?.tokens_in ?? 0} / {usage?.tokens_out ?? 0}</div></div>
        <div className="stat"><div className="k">成本（微单位）</div><div className="v">{usage?.cost_micros ?? 0}</div></div>
        <div className="stat"><div className="k">涉及任务数</div><div className="v">{usage?.tasks ?? 0}</div></div>
      </div>
      <div className="muted" style={{ marginTop: 6, fontSize: 11 }}>
        用量汇总为全库口径（model_call 审计无任务归属）；下方审计流按任务 code 查询，经 after_seq 增量刷新。
      </div>

      <div className="panel space">
        <div className="card-head">
          <h3 style={{ margin: 0 }}>审计流 <span className="muted" style={{ fontWeight: 400 }}>({s.entries.length} 条，游标 seq &gt; {s.lastSeq})</span></h3>
          <div className="card-actions">
            <select style={{ width: 240 }} value={s.ledgerCode ?? ""} onChange={(e) => {
              setLedgerCode(e.target.value || null);
              setExpanded(new Set());
            }}>
              <option value="">选择任务查看审计…</option>
              {s.tasks.map((t) => <option key={t.code} value={t.code}>{t.code}</option>)}
            </select>
            <button type="button" className="btn" disabled={refreshing} onClick={async () => {
              setRefreshing(true);
              await Promise.all([
                refreshUsage(),
                s.ledgerCode ? refreshLedger(s.ledgerCode) : Promise.resolve(),
              ]);
              setRefreshing(false);
            }}>立即刷新</button>
          </div>
        </div>
        {!s.ledgerCode ? (
          <div className="empty">请先选择一个任务</div>
        ) : s.entries.length === 0 ? (
          <div className="empty">暂无审计记录（任务开始执行后自动增量出现）</div>
        ) : (
          <table>
            <thead><tr><th>seq</th><th>时间</th><th>kind</th><th>subtask</th><th>actor</th><th>payload</th></tr></thead>
            <tbody>
              {s.entries.map((e) => {
                const text = payloadText(e.payload);
                const open = expanded.has(e.seq);
                return (
                  <tr key={e.seq}>
                    <td className="code">{e.seq}</td>
                    <td>{timeText(e.ts_ms)}</td>
                    <td><span className="tag">{e.kind}</span></td>
                    <td className="code">{e.subtask_id || "-"}</td>
                    <td className="code">{e.actor || "-"}</td>
                    <td className="mono" style={{ cursor: text ? "pointer" : "default", maxWidth: 420 }}
                      title={text ? "点击展开/收起" : undefined}
                      onClick={() => text && toggle(e.seq)}>
                      {text ? (open ? text : `${text.slice(0, 80)}${text.length > 80 ? "…" : ""}`) : "-"}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        )}
      </div>
    </div>
  );
}
