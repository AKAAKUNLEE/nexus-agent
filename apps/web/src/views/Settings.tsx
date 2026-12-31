import { useEffect, useState } from "react";
import { refreshConfig, saveConfig, useAppState } from "../store";
import type { ConfigView } from "../types";

interface Editable {
  local_base_url: string;
  local_model: string;
  local_api_key: string;
  platform_enabled: boolean;
  platform_base_url: string;
  platform_model: string;
  platform_api_key: string;
}

function fromConfig(cfg: ConfigView | null): Editable {
  return {
    local_base_url: cfg?.local?.base_url ?? "",
    local_model: cfg?.local?.model ?? "",
    local_api_key: "", // 掩码不可回写，留空表示保持不变
    platform_enabled: cfg?.platform?.enabled ?? false,
    platform_base_url: cfg?.platform?.base_url ?? "",
    platform_model: cfg?.platform?.model ?? "",
    platform_api_key: "",
  };
}

export function Settings() {
  const s = useAppState();
  const [edit, setEdit] = useState<Editable>(() => fromConfig(s.config));
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    if (s.config) setEdit(fromConfig(s.config));
  }, [s.config]);

  const cfg = s.config;
  const patches: Array<{ section: string; key: string; value: string | number | boolean }> = [];
  if (cfg?.local) {
    if (edit.local_base_url !== (cfg.local.base_url ?? "")) patches.push({ section: "local", key: "base_url", value: edit.local_base_url });
    if (edit.local_model !== (cfg.local.model ?? "")) patches.push({ section: "local", key: "model", value: edit.local_model });
    if (edit.local_api_key.trim()) patches.push({ section: "local", key: "api_key", value: edit.local_api_key.trim() });
  }
  if (cfg?.platform) {
    if (edit.platform_enabled !== cfg.platform.enabled) patches.push({ section: "platform", key: "enabled", value: edit.platform_enabled });
    if (edit.platform_base_url !== (cfg.platform.base_url ?? "")) patches.push({ section: "platform", key: "base_url", value: edit.platform_base_url });
    if (edit.platform_model !== (cfg.platform.model ?? "")) patches.push({ section: "platform", key: "model", value: edit.platform_model });
    if (edit.platform_api_key.trim()) patches.push({ section: "platform", key: "api_key", value: edit.platform_api_key.trim() });
  }

  const handleSave = async () => {
    if (!patches.length) return;
    setSaving(true);
    await saveConfig(patches);
    setSaving(false);
    setEdit((e) => ({ ...e, local_api_key: "", platform_api_key: "" }));
  };

  return (
    <div>
      <div className="card-head">
        <h2 style={{ margin: 0 }}>模型配置</h2>
        <div className="card-actions">
          <button type="button" className="btn" onClick={() => void refreshConfig()}>重新读取</button>
          <button type="button" className="btn primary" disabled={saving || patches.length === 0 || !cfg}
            onClick={() => void handleSave()}>
            {saving ? "保存中…" : `保存改动 (${patches.length})`}
          </button>
        </div>
      </div>

      {s.configSaved && (
        <div className="banner warn">
          <strong>配置已保存，需重启内核后生效。</strong>
          <span>重启桌面应用即可重新加载 Config/model.toml。</span>
        </div>
      )}

      {!cfg ? (
        <div className="panel empty">正在读取配置…</div>
      ) : (
        <>
          <div className="panel">
            <h3>配置文件路径</h3>
            <div className="mono muted">{cfg.path}</div>
          </div>

          <div className="panel space">
            <h3>本地模型 [local]</h3>
            {!cfg.local ? (
              <div className="empty">未配置 [local]</div>
            ) : (
              <div className="form-grid">
                <label className="field"><span>base_url</span>
                  <input value={edit.local_base_url} onChange={(e) => setEdit({ ...edit, local_base_url: e.target.value })} />
                </label>
                <label className="field"><span>model</span>
                  <input value={edit.local_model} onChange={(e) => setEdit({ ...edit, local_model: e.target.value })} />
                </label>
                <label className="field"><span>api_key（当前：{cfg.local.api_key ?? "未设置"}，留空保持不变）</span>
                  <input type="password" placeholder="留空保持不变" value={edit.local_api_key}
                    onChange={(e) => setEdit({ ...edit, local_api_key: e.target.value })} />
                </label>
              </div>
            )}
          </div>

          <div className="panel space">
            <h3>平台兜底 [platform]</h3>
            {!cfg.platform ? (
              <div className="empty">未配置 [platform]</div>
            ) : (
              <>
                <label style={{ display: "flex", alignItems: "center", gap: 8, marginBottom: 10 }}>
                  <input type="checkbox" style={{ width: "auto" }} checked={edit.platform_enabled}
                    onChange={(e) => setEdit({ ...edit, platform_enabled: e.target.checked })} />
                  <span>enabled（当前：{String(cfg.platform.enabled)}）</span>
                </label>
                <div className="form-grid">
                  <label className="field"><span>base_url</span>
                    <input value={edit.platform_base_url} onChange={(e) => setEdit({ ...edit, platform_base_url: e.target.value })} />
                  </label>
                  <label className="field"><span>model</span>
                    <input value={edit.platform_model} onChange={(e) => setEdit({ ...edit, platform_model: e.target.value })} />
                  </label>
                  <label className="field"><span>api_key（当前：{cfg.platform.api_key ?? "未设置"}，留空保持不变）</span>
                    <input type="password" placeholder="留空保持不变" value={edit.platform_api_key}
                      onChange={(e) => setEdit({ ...edit, platform_api_key: e.target.value })} />
                  </label>
                </div>
              </>
            )}
          </div>

          <div className="panel space">
            <h3>BYOK 供应商（只读）</h3>
            {cfg.byok.length === 0 ? <div className="empty">无 BYOK 供应商</div> : (
              <table>
                <thead><tr><th>name</th><th>protocol</th><th>base_url</th><th>model</th><th>api_key</th></tr></thead>
                <tbody>
                  {cfg.byok.map((p, i) => (
                    <tr key={`${p.name}-${i}`}>
                      <td className="code">{p.name}</td>
                      <td>{p.protocol}</td>
                      <td className="mono">{p.base_url}</td>
                      <td className="code">{p.model ?? "-"}</td>
                      <td className="code">{p.api_key}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            )}
          </div>

          {(cfg.skipped.length > 0 || cfg.prices.length > 0) && (
            <div className="row space">
              {cfg.skipped.length > 0 && (
                <div className="panel grow">
                  <h3>跳过的配置</h3>
                  {cfg.skipped.map((x, i) => <div key={i} className="muted" style={{ marginBottom: 4 }}>
                    <span className="code">{x.name}</span>：{x.reason}
                  </div>)}
                </div>
              )}
              {cfg.prices.length > 0 && (
                <div className="panel grow">
                  <h3>价目覆盖</h3>
                  <table>
                    <thead><tr><th>model</th><th>input / 1M</th><th>output / 1M</th></tr></thead>
                    <tbody>
                      {cfg.prices.map((p) => <tr key={p.model}>
                        <td className="code">{p.model}</td>
                        <td>{p.per_1m_input}</td>
                        <td>{p.per_1m_output}</td>
                      </tr>)}
                    </tbody>
                  </table>
                </div>
              )}
            </div>
          )}
        </>
      )}
    </div>
  );
}
