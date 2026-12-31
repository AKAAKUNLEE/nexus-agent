// 网关发现与 HTTP/JSON-RPC 封装。前端只认 HTTP，不直接调用 Tauri API。
import type { GatewayInfo, StateSnapshot } from "./types";

declare global {
  interface Window {
    __NEXUS_GATEWAY__?: Partial<GatewayInfo>;
  }
}

let requestId = 0;

export class RpcError extends Error {
  readonly code: number;
  constructor(code: number, message: string) {
    super(message);
    this.name = "RpcError";
    this.code = code;
  }
}

export class ToolError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "ToolError";
  }
}

export function gatewayInfo(): GatewayInfo {
  const injected = window.__NEXUS_GATEWAY__;
  if (injected && typeof injected.port === "number" && injected.port > 0) {
    return { port: injected.port, token: typeof injected.token === "string" ? injected.token : "" };
  }
  // 纯浏览器 dev：经 vite 代理（/rpc /state /healthz → 127.0.0.1:17624）。
  return { port: 0, token: "" };
}

function baseUrl(): string {
  const { port } = gatewayInfo();
  return port > 0 ? `http://127.0.0.1:${port}` : "";
}

function authHeaders(): Record<string, string> {
  const { token } = gatewayInfo();
  return token ? { Authorization: `Bearer ${token}` } : {};
}

export async function rpc<T = any>(method: string, params?: unknown): Promise<T> {
  const body = JSON.stringify({
    jsonrpc: "2.0",
    id: ++requestId,
    method,
    params: params ?? {},
  });
  const resp = await fetch(`${baseUrl()}/rpc`, {
    method: "POST",
    headers: { "Content-Type": "application/json", ...authHeaders() },
    body,
  });
  if (resp.status === 401) throw new RpcError(401, "网关 token 无效（401）");
  if (!resp.ok) throw new RpcError(resp.status, `网关 HTTP ${resp.status}`);
  const frame = await resp.json();
  if (frame?.error) {
    throw new RpcError(frame.error.code ?? -32000, frame.error.message ?? "RPC 错误");
  }
  return frame?.result as T;
}

interface ToolCallResult {
  content?: Array<{ type: string; text: string }>;
  isError?: boolean;
}

export async function callTool<T = any>(name: string, args?: unknown): Promise<T> {
  const result = await rpc<ToolCallResult>("tools/call", {
    name,
    arguments: args ?? {},
  });
  const text = result?.content?.find((c) => c.type === "text")?.text ?? "";
  if (result?.isError) throw new ToolError(text || `工具失败：${name}`);
  // MCP 载荷是 JSON 字符串，需二次 parse；兼容空字符串。
  return (text ? JSON.parse(text) : {}) as T;
}

export async function fetchState(): Promise<StateSnapshot> {
  const resp = await fetch(`${baseUrl()}/state`, {
    method: "GET",
    headers: authHeaders(),
  });
  if (!resp.ok) throw new RpcError(resp.status, `状态探针 HTTP ${resp.status}`);
  return (await resp.json()) as StateSnapshot;
}

export async function healthz(): Promise<boolean> {
  const resp = await fetch(`${baseUrl()}/healthz`, { method: "GET" });
  if (!resp.ok) return false;
  const body = await resp.json();
  return Boolean(body?.ok && body?.kernel_alive);
}
