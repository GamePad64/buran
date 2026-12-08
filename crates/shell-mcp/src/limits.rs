//! Guardrail limits: per-call values clamped to these caps.

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_timeout_ms: u64,
    pub max_output_bytes: u64,
    pub kill_grace_ms: u64,
}
