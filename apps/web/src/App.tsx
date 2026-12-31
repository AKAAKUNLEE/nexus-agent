import type { ReactNode } from "react";
import { App as AppView, BarChart3, ClipboardCheck, Settings, Workflow } from "./views/icons";
import { clearError, setView, useAppState } from "./store";
import type { ViewName } from "./types";
import { Tasks } from "./views/Tasks";
import { Approvals } from "./views/Approvals";
import { Ledger } from "./views/Ledger";
import { Settings as SettingsView } from "./views/Settings";

const NAV: Array<{ id: ViewName; label: string; icon: () => ReactNode }> = [
  { id: "tasks", label: "任务图", icon: Workflow },
  { id: "approvals", label: "审批", icon: ClipboardCheck },
  { id: "ledger", label: "账本", icon: BarChart3 },
  { id: "settings", label: "设置", icon: Settings },
];

export function App() {
  const s = useAppState();
  const statusLabel = !s.connected
    ? "连接中断"
    : s.kernelAlive
      ? "内核在线"
      : "内核失联";
  const statusClass = !s.connected ? "dot red" : s.kernelAlive ? "dot green" : "dot amber";

  return (
    <div className="app">
      <aside className="sidebar">
        <div className="brand">
          <AppView />
          <span>NexusAgent</span>
        </div>
        <nav>
          {NAV.map(({ id, label, icon: Icon }) => (
            <button
              key={id}
              type="button"
              className={`nav-item ${s.view === id ? "active" : ""}`}
              onClick={() => setView(id)}
            >
              <Icon />
              <span>{label}</span>
              {id === "approvals" && s.approvals.length > 0 && (
                <em className="badge">{s.approvals.length}</em>
              )}
            </button>
          ))}
        </nav>
        <div className="sidebar-foot">本地多智能体协作控制台</div>
      </aside>

      <main className="main">
        <header className="topbar">
          <div className="topbar-title">
            {NAV.find((n) => n.id === s.view)?.label ?? "控制台"}
          </div>
          <div className="topbar-status">
            <span className={statusClass} />
            <span>{statusLabel}</span>
          </div>
        </header>

        <div className="banners">
          {s.degraded && (
            <div className="banner warn">
              <strong>内核降级运行：</strong>
              {s.degraded}
              <span className="muted">（只读视图仍可用，请检查模型配置后重启内核）</span>
            </div>
          )}
          {s.error && (
            <div className="banner err">
              <span>{s.error}</span>
              <button type="button" className="link" onClick={clearError}>
                关闭
              </button>
            </div>
          )}
          {!s.connected && (
            <div className="banner warn">
              与内核网关的连接已断开，以下为最近缓存的数据；恢复连接后自动刷新。
            </div>
          )}
        </div>

        <section className="content">
          {s.view === "tasks" && <Tasks />}
          {s.view === "approvals" && <Approvals />}
          {s.view === "ledger" && <Ledger />}
          {s.view === "settings" && <SettingsView />}
        </section>
      </main>
    </div>
  );
}
