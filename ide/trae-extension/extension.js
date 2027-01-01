// NexusAgent TRAE/IDE 原生扩展：通过 `nexus-server ide` stdio JSON-RPC 桥接入同一终端循环内核。
const vscode = require('vscode');
const cp = require('child_process');
const readline = require('readline');

let child = null;
let pending = new Map();
let nextId = 1;
let output = null;
let status = null;
let currentSession = null;
let initializing = null;

function bridgeArgs() {
  const cfg = vscode.workspace.getConfiguration('nexusAgent');
  const folder = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath || process.cwd();
  return [
    'ide',
    '--workspace', folder,
    '--gate', 'channel',
    ...(cfg.get('extraArgs') || []),
  ];
}

function send(method, params = {}) {
  if (!child || child.killed) {
    return Promise.reject(new Error('NexusAgent IDE bridge is not running'));
  }
  const id = nextId++;
  const frame = JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n';
  return new Promise((resolve, reject) => {
    pending.set(id, { resolve, reject });
    child.stdin.write(frame, (err) => {
      if (err) {
        pending.delete(id);
        reject(err);
      }
    });
  });
}

function notify(method, params = {}) {
  if (child && !child.killed) {
    child.stdin.write(JSON.stringify({ jsonrpc: '2.0', method, params }) + '\n');
  }
}

async function handleApproval(p) {
  output.appendLine(`[审批请求] ${p.code} risk=${p.risk} tool=${p.tool} session=${p.session_id}`);
  const choice = await vscode.window.showQuickPick(
    [
      { label: '批准', value: true, description: `${p.tool || p.kind} (${p.risk})` },
      { label: '拒绝', value: false, description: 'fail-safe deny' },
    ],
    { placeHolder: `NexusAgent 请求审批 ${p.code}` }
  );
  notify('approvals/respond', {
    code: p.code,
    approved: Boolean(choice?.value),
    actor: 'ide',
  });
}

function handleFrame(line) {
  let msg;
  try { msg = JSON.parse(line); } catch { return; }
  if (msg.method === 'notifications/approval_request') {
    void handleApproval(msg.params || {});
    return;
  }
  if (msg.method === 'notifications/ide_event') {
    const e = msg.params?.event || {};
    const text = e.kind === 'model_text' ? (e.payload?.text || '') : JSON.stringify(e.payload || {});
    output.appendLine(`[${e.kind || 'event'}] ${text}`);
    if (e.kind === 'loop_start') status.text = '$(sync~spin) NexusAgent: 运行中';
    if (e.kind === 'loop_end') status.text = '$(check) NexusAgent: 就绪';
    return;
  }
  const waiter = msg.id !== undefined && pending.get(msg.id);
  if (!waiter) return;
  pending.delete(msg.id);
  if (msg.error) waiter.reject(new Error(msg.error.message || 'IDE bridge error'));
  else waiter.resolve(msg.result);
}

function ensureBridge() {
  if (child && !child.killed && initializing) return initializing;
  if (child && !child.killed) return Promise.resolve();
  const cfg = vscode.workspace.getConfiguration('nexusAgent');
  const cmd = cfg.get('executablePath') || 'nexus-server';
  output = output || vscode.window.createOutputChannel('NexusAgent');
  status = status || vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Right, 100);
  status.text = '$(hubot) NexusAgent';
  status.command = 'nexusAgent.showOutput';
  status.show();

  initializing = new Promise((resolve, reject) => {
    child = cp.spawn(cmd, bridgeArgs(), {
      cwd: vscode.workspace.workspaceFolders?.[0]?.uri.fsPath || process.cwd(),
      stdio: ['pipe', 'pipe', 'pipe'],
    });
    child.on('error', (err) => {
      output.appendLine(`[error] 启动桥失败: ${err.message}`);
      pending.forEach((w) => w.reject(err));
      pending.clear();
      initializing = null;
      reject(err);
    });
    child.on('exit', (code) => {
      output.appendLine(`[exit] IDE bridge exited (${code})`);
      pending.forEach((w) => w.reject(new Error(`bridge exited: ${code}`)));
      pending.clear();
      child = null;
      initializing = null;
    });
    child.stderr.on('data', (buf) => output.appendLine(`[stderr] ${String(buf).trim()}`));
    readline.createInterface({ input: child.stdout }).on('line', handleFrame);
  }).then(() => send('initialize', {
    client: 'nexus-agent-ide',
    workspace: vscode.workspace.workspaceFolders?.[0]?.uri.fsPath,
  })).then((info) => {
    output.appendLine(`[ready] ${info.protocol} v${info.version} workspace=${info.workspace}`);
    return info;
  });
  return initializing;
}

function editorContext() {
  const editor = vscode.window.activeTextEditor;
  const doc = editor?.document;
  const uri = doc?.uri;
  const diagnostics = uri
    ? vscode.languages.getDiagnostics(uri).map((d) => `${d.severity}: ${d.message} (line ${d.range.start.line + 1})`)
    : [];
  return {
    file: uri ? vscode.workspace.asRelativePath(uri, false) : undefined,
    language: doc?.languageId,
    selection: editor && !editor.selection.isEmpty ? doc.getText(editor.selection) : undefined,
    diagnostics,
  };
}

async function startTask() {
  try {
    await ensureBridge();
    const goal = await vscode.window.showInputBox({
      prompt: '描述本次自主循环目标（将自动附带当前编辑器上下文）',
      placeHolder: '例如：修复 calc.py 的 add 实现并通过单元测试',
    });
    if (!goal) return;
    const cfg = vscode.workspace.getConfiguration('nexusAgent');
    const modeItems = [
      { label: '普通模式', value: 'normal', description: '自主读写与执行，按审批与验证收口' },
      { label: '计划模式', value: 'plan', description: '只读分析并输出实施计划' },
      { label: '问答模式', value: 'ask', description: '仅答疑，不调用任何工具' },
    ];
    const modePick = await vscode.window.showQuickPick(modeItems, {
      placeHolder: '选择对话助手模式',
      default: modeItems.find(i => i.value === cfg.get('mode')),
    });
    if (!modePick) return;
    await send('editor/context', editorContext());
    const raw = (cfg.get('verifyCommand') || '').trim();
    const res = await send('session/start', {
      goal,
      mode: modePick.value,
      verify_command: modePick.value === 'normal' && raw ? raw.split(/\s+/) : [],
    });
    currentSession = res.id;
    status.text = '$(sync~spin) NexusAgent: 运行中';
    output.show(true);
    output.appendLine(`[session] ${currentSession} 已启动 (${modePick.label})`);
  } catch (err) {
    vscode.window.showErrorMessage(`NexusAgent: ${err.message}`);
  }
}

async function cancelTask() {
  if (!currentSession) return;
  try {
    await send('session/cancel', { session_id: currentSession });
    output.appendLine(`[session] ${currentSession} 已请求取消`);
  } catch (err) {
    vscode.window.showErrorMessage(`NexusAgent: ${err.message}`);
  }
}

function activate(context) {
  context.subscriptions.push(
    vscode.commands.registerCommand('nexusAgent.startTask', startTask),
    vscode.commands.registerCommand('nexusAgent.cancelTask', cancelTask),
    vscode.commands.registerCommand('nexusAgent.showOutput', () => (output || vscode.window.createOutputChannel('NexusAgent')).show(true)),
    { dispose: () => { if (child && !child.killed) child.kill(); } }
  );
}

function deactivate() {
  if (child && !child.killed) child.kill();
}

module.exports = { activate, deactivate, handleFrame };
