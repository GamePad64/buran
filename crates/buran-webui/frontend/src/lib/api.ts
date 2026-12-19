// Wire contract with the webui backend (crates/buran-webui/src/http.rs).
// The browser ↔ webui WS channel speaks JSON-RPC 2.0: the browser sends
// requests (with `id`), the webui answers result/error with the same `id`
// and emits notifications (no `id`) for hub-driven events. Params casing
// is camelCase on this channel (matching the hub dialect); it is NOT
// translated by the webui.

export type Json = Record<string, unknown>;

// --- Inbound (browser → webui): JSON-RPC requests ---

export type PromptBlock = { type: 'text'; text: string };

export type RpcId = number | string | null;

export type RpcError = { code: number; message: string; data?: unknown };

/** A JSON-RPC request the browser sends over the WS. */
export type RpcRequest = {
  jsonrpc: '2.0';
  id: RpcId;
  method: string;
  params?: unknown;
};

export type SessionInfo = {
  session_id: string;
  cwd: string;
};

// --- Outbound (webui → browser): JSON-RPC notifications ---

/** `session/update`: the hub's ACP session update as params. */
export type SessionUpdateNotification = {
  method: 'session/update';
  params: { sessionId: string; update: Record<string, unknown> };
};

export type PermissionOption = {
  /** ACP PermissionOption kind/name; opaque to us, passed through. */
  name?: string;
  kind?: string;
  option_id?: unknown;
  [key: string]: unknown;
};

/** `permission/request` (translated from `_buran/permissionRequest`). */
export type PermissionRequestNotification = {
  method: 'permission/request';
  params: {
    sessionId?: string;
    request_id: number;
    request?: Record<string, unknown>;
  };
};

/** `permission/resolved` (translated from `_buran/permissionResolved`). */
export type PermissionResolvedNotification = {
  method: 'permission/resolved';
  params: { sessionId?: string; request_id: number; choice?: unknown };
};

/** Any webui → browser frame: a notification (method, no id). */
export type RpcNotification =
  | SessionUpdateNotification
  | PermissionRequestNotification
  | PermissionResolvedNotification
  | { method: string; params?: unknown };

/** Decode an outbound frame; a response-looking frame (with id) or an
 * unknown method still surfaces as a generic notification. */
export function decodeNotification(raw: string): RpcNotification {
  const v = JSON.parse(raw) as RpcNotification & { id?: RpcId };
  if (v.method === undefined) {
    return { method: '_unknown', params: { raw: v } };
  }
  return v;
}

export function encodeRequest(req: RpcRequest): string {
  return JSON.stringify({ jsonrpc: '2.0', ...req });
}

/** Next JSON-RPC request id (module-level counter; ids are per-connection
 * in practice but uniqueness across the page is simpler and sufficient). */
let nextId = 1;
export function rpcId(): number {
  return nextId++;
}

// --- Connect dialog: hub-link QR (Task 5) ---

/** The `GET /api/qr` payload: the hub's connectome link rendered as an
 * embeddable SVG document (the dialog injects it via `{@html}`). */
export type QrPayload = { svg: string; name: string };

/** Fetch the hub-link QR from the webui. Token-gated like every /api
 * route: `token` rides the query string (the same channel the WS uses).
 * Returns null on 404 (hub without `--connectome`) - the dialog shows an
 * explanation instead of an invented QR. */
export async function fetchQr(token?: string): Promise<QrPayload | null> {
  const url = `/api/qr${token ? `?token=${encodeURIComponent(token)}` : ''}`;
  const res = await fetch(url);
  if (res.status === 404) return null;
  if (!res.ok) throw new Error(`qr fetch failed: ${res.status}`);
  const svg = await res.text();
  if (!svg.startsWith('<svg')) throw new Error('qr endpoint returned non-SVG');
  return { svg, name: 'buran-hub' };
}
