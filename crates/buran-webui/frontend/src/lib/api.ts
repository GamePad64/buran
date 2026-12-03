// Wire contract with the webui backend (crates/buran-webui/src/http.rs).
// Envelope field casing is snake_case on this channel; the hub JSON-RPC
// protocol's camelCase is translated inside the webui and never leaks here.

export type Json = Record<string, unknown>;

// --- Outbound (webui → browser) ---

export type SessionUpdateEnvelope = {
  type: 'session_update';
  session_id: string;
  /** Hub update payload, flattened: `sessionUpdate`, `content`, etc. */
  [key: string]: unknown;
};

export type PermissionOption = {
  /** ACP PermissionOption kind/name; opaque to us, passed through. */
  name?: string;
  kind?: string;
  option_id?: unknown;
  [key: string]: unknown;
};

export type PermissionRequestEnvelope = {
  type: 'permission_request';
  session_id: string;
  request_id: number;
  /** Flattened ACP request payload: `options`, `toolCall`, etc. */
  options?: PermissionOption[];
  [key: string]: unknown;
};

export type PermissionResolvedEnvelope = {
  type: 'permission_resolved';
  session_id: string;
  request_id: number;
  [key: string]: unknown;
};

export type SessionInfo = {
  session_id: string;
  cwd: string;
};

export type SessionsEnvelope = {
  type: 'sessions';
  sessions: SessionInfo[];
};

export type OutEnvelope =
  | SessionUpdateEnvelope
  | PermissionRequestEnvelope
  | PermissionResolvedEnvelope
  | SessionsEnvelope
  | { type: 'error'; message: string };

// --- Inbound (browser → webui) ---

export type PromptBlock = { type: 'text'; text: string };

export type InEnvelope =
  | { type: 'prompt'; session_id: string; blocks: PromptBlock[] }
  | { type: 'cancel'; session_id: string }
  | { type: 'permission'; session_id: string; request_id: number; outcome: unknown }
  | { type: 'new_session'; cwd: string }
  | { type: 'attach'; session_id: string }
  | { type: 'detach'; session_id: string };

export function encode(env: InEnvelope): string {
  return JSON.stringify(env);
}

/** Decode an outbound envelope; unknown shapes become an error envelope. */
export function decode(raw: string): OutEnvelope {
  const v = JSON.parse(raw) as { type?: string };
  switch (v.type) {
    case 'session_update':
    case 'permission_request':
    case 'permission_resolved':
    case 'sessions':
    case 'error':
      return v as OutEnvelope;
    default:
      return { type: 'error', message: `unrecognized envelope type: ${String(v.type)}` };
  }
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
