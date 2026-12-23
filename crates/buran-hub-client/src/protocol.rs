//! Hub protocol types: JSON-RPC envelopes over the hub socket.
//!
//! v1 dialect is length-delimited JSON (see `framing`). Requests serialize as
//! JSON-RPC envelopes (`method` + `params`, camelCase fields) so the hub can
//! forward them nearly verbatim to attached agents; `_buran/` methods are
//! buran-specific extensions.

use serde::{Deserialize, Serialize};

/// A client-to-hub request. Serializes as `{ "method": ..., "params": ... }`;
/// the connection layer adds `jsonrpc` and `id`.
#[derive(Debug, Clone)]
pub enum HubRequest {
    /// ACP handshake: the hub negotiates the protocol version and — with
    /// `client_capabilities` present — registers the connection as a
    /// fs/terminal delegate (the same params shape the `attach` stdio
    /// bridge forwards verbatim; the socket client declares them itself).
    Initialize {
        protocol_version: u32,
        client_capabilities: serde_json::Value,
    },
    NewSession(SessionNewParams),
    LoadSession {
        session_id: String,
        /// Fork (copy-on-start) instead of resume: the hub spawns the
        /// child with `--fork <store_id>`, a NEW transcript id is minted
        /// and returned as `sessionId`. `false` = plain resume.
        fork: bool,
    },
    Prompt {
        session_id: String,
        blocks: Vec<serde_json::Value>,
    },
    Cancel {
        session_id: String,
    },
    SetSessionMode {
        session_id: String,
        mode_id: String,
    },
    SetSessionModel {
        session_id: String,
        model_id: String,
    },
    PermissionReply {
        request_id: i64,
        outcome: serde_json::Value,
    },
    ListSessions,
    /// The hub's own connectome link (errors when `--connectome` is off).
    HubLink,
}

impl HubRequest {
    /// JSON-RPC method name on the wire.
    pub fn method(&self) -> &'static str {
        match self {
            HubRequest::Initialize { .. } => "initialize",
            HubRequest::NewSession(_) => "session/new",
            HubRequest::LoadSession { .. } => "session/load",
            HubRequest::Prompt { .. } => "session/prompt",
            HubRequest::Cancel { .. } => "session/cancel",
            HubRequest::SetSessionMode { .. } => "session/set_mode",
            HubRequest::SetSessionModel { .. } => "session/set_model",
            HubRequest::PermissionReply { .. } => "_buran/permissionReply",
            HubRequest::ListSessions => "_buran/hubListSessions",
            HubRequest::HubLink => "_buran/hubLink",
        }
    }

    /// Request params as a JSON value (object, or null for `ListSessions`).
    pub fn params(&self) -> serde_json::Value {
        match self {
            HubRequest::Initialize {
                protocol_version,
                client_capabilities,
            } => serde_json::json!({
                "protocolVersion": protocol_version,
                "clientCapabilities": client_capabilities,
            }),
            HubRequest::NewSession(p) => serde_json::to_value(p).expect("params serialize"),
            HubRequest::LoadSession { session_id, fork } => {
                serde_json::json!({ "sessionId": session_id, "fork": fork })
            }
            HubRequest::Prompt { session_id, blocks } => {
                serde_json::json!({ "sessionId": session_id, "blocks": blocks })
            }
            HubRequest::Cancel { session_id } => serde_json::json!({ "sessionId": session_id }),
            HubRequest::SetSessionMode {
                session_id,
                mode_id,
            } => serde_json::json!({ "sessionId": session_id, "modeId": mode_id }),
            HubRequest::SetSessionModel {
                session_id,
                model_id,
            } => serde_json::json!({ "sessionId": session_id, "modelId": model_id }),
            HubRequest::PermissionReply {
                request_id,
                outcome,
            } => serde_json::json!({ "request_id": request_id, "outcome": outcome }),
            HubRequest::ListSessions | HubRequest::HubLink => serde_json::Value::Null,
        }
    }
}

impl Serialize for HubRequest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut s = serializer.serialize_struct("HubRequest", 2)?;
        s.serialize_field("method", self.method())?;
        s.serialize_field("params", &self.params())?;
        s.end()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionNewParams {
    pub cwd: String,
    #[serde(default)]
    pub mcp_servers: Vec<serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_sessions_serializes_extension_method() {
        let req = HubRequest::ListSessions;
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["method"], "_buran/hubListSessions");
    }

    #[test]
    fn permission_reply_carries_outcome() {
        let req = HubRequest::PermissionReply {
            request_id: 7,
            outcome: serde_json::json!({"optionId": "allow", "kind": "allow_once"}),
        };
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["method"], "_buran/permissionReply");
        assert_eq!(v["params"]["request_id"], 7);
    }
}
