//! 阶段二本地 Web 控制台与桌面壳入口（WorkBuddy 式任务工作台）。
//!
//! 零外部 HTTP 依赖：`std::net::TcpListener` + HTTP/1.1，绑定 127.0.0.1，
//! 所有 API 直接调用 [`Workbench`]，与 CLI / MCP 内核同源。
//! `--desktop` 在启动该服务后以浏览器 App 模式打开同一工作台。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::Arc;
use std::thread;

use nexus_store::audit::AuditEntry;
use serde_json::{Value, json};

use crate::workbench::{ApprovalDecisionRequest, StartRequest, Workbench, approval_json};

pub struct WebOptions {
    pub host: String,
    pub port: u16,
    pub desktop: bool,
    pub open_browser: bool,
}

impl Default for WebOptions {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_owned(),
            port: 8765,
            desktop: false,
            open_browser: true,
        }
    }
}

pub fn serve(workbench: Arc<Workbench>, options: &WebOptions) -> Result<(), String> {
    let addr = format!("{}:{}", options.host, options.port);
    let listener = TcpListener::bind(&addr).map_err(|e| format!("bind {addr}: {e}"))?;
    let local = listener
        .local_addr()
        .map_err(|e| format!("local_addr: {e}"))?;
    let url = format!("http://{local}/");
    println!("NexusAgent workbench listening on {url}");
    if options.desktop && options.open_browser {
        open_desktop(&url);
    }
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let wb = Arc::clone(&workbench);
                let _ = thread::Builder::new()
                    .name("nexus-web-conn".into())
                    .spawn(move || handle_connection(stream, &wb));
            }
            Err(_) => break,
        }
    }
    Ok(())
}

/// 以桌面 App 窗口形态打开工作台（Edge App 模式优先，回退默认浏览器）。
pub fn open_desktop(url: &str) -> bool {
    let candidates = [
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
    ];
    for path in candidates {
        if std::path::Path::new(path).is_file()
            && Command::new(path)
                .arg(format!("--app={url}"))
                .spawn()
                .is_ok()
        {
            return true;
        }
    }
    Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .spawn()
        .is_ok()
}

fn handle_connection(mut stream: std::net::TcpStream, wb: &Workbench) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut head = String::new();
    if reader.read_line(&mut head)? == 0 {
        return Ok(());
    }
    let mut parts = head.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_uppercase();
    let path = parts.next().unwrap_or("/").to_owned();
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body)?;
    }
    let (status, content_type, payload) = route(wb, &method, &path, &body);
    let reason = match status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(&payload)?;
    stream.flush()
}

fn route(wb: &Workbench, method: &str, path: &str, body: &[u8]) -> (u16, &'static str, Vec<u8>) {
    let (path_only, query) = path.split_once('?').unwrap_or((path, ""));
    let segments: Vec<&str> = path_only.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();

    match (method, segments.as_slice()) {
        ("GET", []) => (200, "text/html; charset=utf-8", INDEX_HTML.as_bytes().to_vec()),
        ("GET", ["api", "doctor"]) => ok_json(wb.doctor()),
        ("GET", ["api", "sessions"]) => {
            let limit = query_param(query, "limit").and_then(|v| v.parse().ok()).unwrap_or(200);
            ok_result(wb.list(limit).map(|v| serde_json::to_value(v).unwrap()))
        }
        ("POST", ["api", "sessions"]) => {
            let req: StartRequest = match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(e) => return bad_request(e.to_string()),
            };
            ok_result(wb.start(req).map(|v| serde_json::to_value(v).unwrap()))
        }
        ("GET", ["api", "sessions", id]) => {
            ok_result(wb.get(id).map(|v| serde_json::to_value(v).unwrap()))
        }
        ("POST", ["api", "sessions", id, "cancel"]) => {
            ok_result(wb.cancel(id).map(|v| serde_json::to_value(v).unwrap()))
        }
        ("GET", ["api", "sessions", id, "events"]) => {
            let limit = query_param(query, "limit").and_then(|v| v.parse().ok()).unwrap_or(500);
            ok_result(wb.events(id, limit).map(Value::Array))
        }
        ("GET", ["api", "sessions", id, "audit"]) => {
            let limit = query_param(query, "limit").and_then(|v| v.parse().ok()).unwrap_or(500);
            ok_result(wb.audit(id, limit).map(|v| serde_json::to_value(v).unwrap()))
        }
        ("GET", ["api", "sessions", id, "transcript"]) => {
            ok_result(wb.transcript(id).map(|v| serde_json::to_value(v).unwrap()))
        }
        ("GET", ["api", "approvals"]) => {
            let pending: Vec<Value> = match wb.pending_approvals() {
                Ok(rows) => rows.iter().map(approval_json).collect(),
                Err(e) => return error_json(e),
            };
            ok_json(json!({"items": pending}))
        }
        ("POST", ["api", "approvals", code, "decide"]) => {
            let mut v: Value = match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(e) => return bad_request(e.to_string()),
            };
            if let Some(obj) = v.as_object_mut() {
                obj.insert("code".into(), json!(code));
            }
            let req: ApprovalDecisionRequest = match serde_json::from_value(v) {
                Ok(v) => v,
                Err(e) => return bad_request(e.to_string()),
            };
            ok_result(wb.decide_approval(&req))
        }
        ("GET", ["api", "events", "stream"]) => {
            let session_id = query_param(query, "session_id").unwrap_or("");
            let after: Option<i64> = query_param(query, "after_seq")
                .and_then(|v| v.parse().ok());
            let limit = query_param(query, "limit").and_then(|v| v.parse().ok()).unwrap_or(200);
            let entries = wb.engine().store.query_audit_since(
                if session_id.is_empty() { None } else { Some(session_id) },
                None,
                after,
                limit,
            );
            match entries {
                Ok(entries) => {
                    let mut sse = String::from("retry: 1000\n");
                    for e in entries {
                        sse.push_str(&format!("data: {}\n\n", audit_sse_json(&e)));
                    }
                    (200, "text/event-stream; charset=utf-8", sse.into_bytes())
                }
                Err(e) => error_json(format!("query stream: {e}")),
            }
        }
        (_, ["api", ..]) => (405, "application/json", json!({"error": "method not allowed"}).to_string().into_bytes()),
        _ => (404, "application/json", json!({"error": "not found"}).to_string().into_bytes()),
    }
}

fn audit_sse_json(e: &AuditEntry) -> String {
    json!({
        "seq": e.seq,
        "ts_ms": e.ts_ms,
        "kind": e.kind,
        "session_id": e.session_id,
        "actor": e.actor,
        "payload": e.payload,
    })
    .to_string()
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|part| {
        let (k, v) = part.split_once('=')?;
        if k == key { Some(v) } else { None }
    })
}

fn ok_json(value: Value) -> (u16, &'static str, Vec<u8>) {
    (200, "application/json; charset=utf-8", value.to_string().into_bytes())
}

fn ok_result(result: Result<Value, String>) -> (u16, &'static str, Vec<u8>) {
    match result {
        Ok(v) => ok_json(v),
        Err(e) => error_json(e),
    }
}

fn bad_request(message: String) -> (u16, &'static str, Vec<u8>) {
    (400, "application/json; charset=utf-8", json!({"error": message}).to_string().into_bytes())
}

fn error_json(message: String) -> (u16, &'static str, Vec<u8>) {
    (404, "application/json; charset=utf-8", json!({"error": message}).to_string().into_bytes())
}

const INDEX_HTML: &str = r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>NexusAgent Workbench</title>
<style>
:root{--bg:#0f1117;--panel:#171a23;--line:#2a2f3d;--text:#e6e9f2;--muted:#939bb0;--accent:#5b8cff;--ok:#3ddc97;--warn:#ffb454;--err:#ff6b6b}
*{box-sizing:border-box}body{margin:0;background:var(--bg);color:var(--text);font:14px/1.5 system-ui,Segoe UI,sans-serif}
header{display:flex;align-items:center;justify-content:space-between;padding:12px 18px;border-bottom:1px solid var(--line);background:var(--panel)}
header b{font-size:16px}header small{color:var(--muted);margin-left:12px}
.grid{display:grid;grid-template-columns:300px 1fr 290px;height:calc(100vh - 53px)}
.col{border-right:1px solid var(--line);padding:14px;overflow:auto}.col:last-child{border-right:0}
h2{margin:0 0 10px;font-size:13px;letter-spacing:.04em;color:var(--muted);text-transform:uppercase}
input,textarea,button{font:inherit;color:var(--text);background:#10131b;border:1px solid var(--line);border-radius:6px;padding:7px 9px}
textarea{width:100%;height:60px;resize:vertical}input{width:100%}
button{cursor:pointer;background:#222838}button:hover{border-color:var(--accent)}
button.primary{background:var(--accent);border-color:var(--accent);color:#fff}
button.danger{background:#3a2028;border-color:#6b3542;color:#ffb3b3}
form{display:grid;gap:8px;margin-bottom:14px}.row{display:flex;gap:8px}.row>*{flex:1}
.item{border:1px solid var(--line);border-radius:8px;padding:10px;margin-bottom:8px;cursor:pointer;background:#131620}
.item.active{border-color:var(--accent)}.item .meta{color:var(--muted);font-size:12px}
.badge{display:inline-block;padding:1px 7px;border-radius:99px;font-size:11px;border:1px solid var(--line)}
.badge.done{color:var(--ok)}.badge.running{color:var(--accent)}.badge.failed{color:var(--err)}.badge.cancelled{color:var(--warn)}
.log{font:12px/1.5 ui-monospace,Consolas,monospace;white-space:pre-wrap;word-break:break-word;background:#10131b;border:1px solid var(--line);border-radius:8px;padding:10px;max-height:calc(100vh - 220px);overflow:auto}
.empty{color:var(--muted)}
</style>
</head>
<body>
<header><div><b>NexusAgent Workbench</b><small id="doctor">loading doctor...</small></div><div><small>阶段二 · 多形态同源内核</small></div></header>
<div class="grid">
  <div class="col">
    <h2>新建任务</h2>
    <form id="newForm">
      <textarea id="goal" placeholder="描述目标，例如：修复 test_calc.py 直到通过" required></textarea>
      <div class="row"><input id="verify" placeholder="验证命令（可选）"></div>
      <button class="primary" type="submit">启动自主循环</button>
    </form>
    <h2>任务列表</h2><div id="sessions"></div>
  </div>
  <div class="col">
    <h2>会话事件 / 审计 <span id="selected" class="muted"></span></h2>
    <div id="events" class="log"><span class="empty">选择一个任务查看事件流</span></div>
  </div>
  <div class="col">
    <h2>待决审批</h2><div id="approvals"><span class="empty">暂无待决审批</span></div>
  </div>
</div>
<script>
const $ = id => document.getElementById(id);
let selected = null, cursor = 0;
const esc = s => String(s).replace(/[&<>]/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;'}[c]));
async function api(path, opts){const r = await fetch(path, opts); return r.json();}
async function refreshDoctor(){const d = await api('/api/doctor'); $('doctor').textContent = `v${d.version} · schema v${d.schema_version} · gate=${d.gate} · ${d.provider_ready?'provider ready':'provider unavailable'}`;}
async function refreshSessions(){
  const d = await api('/api/sessions?limit=100');
  const items = d || [];
  if(!selected && items.length) selected = items[0].id;
  $('sessions').innerHTML = items.length ? items.map(s => `<div class="item ${s.id===selected?'active':''}" onclick="select('${esc(s.id)}')">
    <div><span class="badge ${esc(s.status)}">${esc(s.status)}</span> <b>${esc(s.id)}</b></div>
    <div class="meta">${esc(s.goal)}</div>
    <div class="meta">来源 ${esc(s.source)} · ${new Date(s.created_ms).toLocaleString()}</div>
    ${s.status==='running'?`<button class="danger" onclick="event.stopPropagation();cancelSession('${esc(s.id)}')">取消</button>`:''}
  </div>`).join('') : '<span class="empty">暂无任务</span>';
}
async function select(id){selected = id; cursor = 0; $('selected').textContent = id; await refreshEvents(); refreshSessions();}
async function refreshEvents(){
  if(!selected){return;}
  const d = await api(`/api/events/stream?session_id=${encodeURIComponent(selected)}&after_seq=${cursor}&limit=200`);
  if(d && d.length){cursor = d[d.length-1].seq; const box = $('events');
    if($('events').querySelector('.empty')) box.innerHTML='';
    box.insertAdjacentHTML('beforeend', d.map(e => `<div>[${esc(e.kind)}] ${esc(JSON.stringify(e.payload))}</div>`).join(''));
    box.scrollTop = box.scrollHeight;
  }
}
async function refreshApprovals(){
  const d = await api('/api/approvals');
  const items = (d && d.items) || [];
  $('approvals').innerHTML = items.length ? items.map(a => `<div class="item">
    <div><b>${esc(a.code)}</b> <span class="badge">${esc(a.risk)}</span></div>
    <div class="meta">会话 ${esc(a.session_id)} · ${esc(a.kind)} · ${esc(a.tool||'')}</div>
    <div class="row"><button class="primary" onclick="decide('${esc(a.code)}',true)">批准</button><button class="danger" onclick="decide('${esc(a.code)}',false)">拒绝</button></div>
  </div>`).join('') : '<span class="empty">暂无待决审批</span>';
}
async function decide(code, approved){
  await api(`/api/approvals/${encodeURIComponent(code)}/decide`, {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({approved,actor:'web'})});
  refreshApprovals();
}
async function cancelSession(id){
  await api(`/api/sessions/${encodeURIComponent(id)}/cancel`, {method:'POST'});
  refreshSessions();
}
$('newForm').addEventListener('submit', async e => {
  e.preventDefault();
  const cmd = $('verify').value.trim();
  const body = {goal:$('goal').value.trim(), source:'web', verify_command: cmd ? cmd.split(/\s+/) : []};
  const s = await api('/api/sessions', {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(body)});
  $('goal').value=''; selected = s.id; cursor=0; await refreshSessions(); await refreshEvents();
});
refreshDoctor(); refreshSessions(); refreshApprovals();
setInterval(()=>{refreshSessions();refreshEvents();refreshApprovals();}, 1200);
</script>
</body>
</html>"#;
