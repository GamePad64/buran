//! Session-title generation from a configured small model (ADR 0015's
//! `[roles] title`). One short call after the session's first user
//! message; on ANY failure (model unset is handled by the caller, error,
//! empty output) the harness falls back to the `session_title`
//! truncation rule — a title is cosmetics and must never fail a turn.

use crate::llm::client::ChatEvent;
use buran_core::config::ResolvedModel;
use buran_core::llm::{ChatMessage, ChatRequest, Role};

/// The user-turn text is truncated before it rides to the title model:
/// titles come from intent, not from attachments.
const PROMPT_INPUT_CAP: usize = 2000;

pub const TITLE_PROMPT: &str = "Generate a session title of at most 6 words in the user's language. Return only the title text, no quotes, no punctuation around it.";

/// The generated title, or the truncation fallback — never an error.
pub fn or_fallback(result: anyhow::Result<String>, raw: &str) -> String {
    match result {
        Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
        _ => buran_core::session::session_title(raw, buran_core::session::TITLE_MAX_CHARS),
    }
}

/// One streaming call to the title model, text collected across deltas.
pub async fn generate_title(
    model: &ResolvedModel,
    first_user_message: &str,
) -> anyhow::Result<String> {
    let llm = crate::llm::LlmClient::new(&buran_core::config::ProviderConfig {
        name: format!("title/{}", model.provider),
        base_url: model.base_url.clone(),
        model: model.model.clone(),
        api_key: model.api_key.clone(),
        context_window: model.context_window,
    })?;

    let messages = vec![
        ChatMessage {
            role: Role::System,
            content: Some(TITLE_PROMPT.to_string()),
            tool_calls: Vec::new(),
            tool_call_id: None,
        },
        ChatMessage {
            role: Role::User,
            content: Some(first_user_message.chars().take(PROMPT_INPUT_CAP).collect()),
            tool_calls: Vec::new(),
            tool_call_id: None,
        },
    ];
    let req = ChatRequest::new(llm.model_name().to_string(), messages);
    let mut stream = llm.stream_chat(&req).await?;
    let mut title = String::new();
    loop {
        match stream.next().await? {
            Some(ChatEvent::Delta(text)) => title.push_str(&text),
            Some(_) => {}
            None => break,
        }
    }
    Ok(title)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_carries_the_six_word_rule() {
        assert!(TITLE_PROMPT.contains("at most 6 words"));
        assert!(TITLE_PROMPT.contains("no quotes"));
    }

    #[test]
    fn fallback_on_error_and_empty_output() {
        let raw = "a very long first message that needs the truncation rule to kick in here";
        let t = or_fallback(Err(anyhow::anyhow!("model down")), raw);
        assert_eq!(
            t,
            buran_core::session::session_title(raw, buran_core::session::TITLE_MAX_CHARS)
        );
        let t = or_fallback(Ok("   ".into()), raw);
        assert_eq!(
            t,
            buran_core::session::session_title(raw, buran_core::session::TITLE_MAX_CHARS)
        );
        // A real title passes through trimmed.
        assert_eq!(
            or_fallback(Ok("  Fix the parser  ".into()), raw),
            "Fix the parser"
        );
    }
}
