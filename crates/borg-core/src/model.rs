use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Provider-neutral conversation state for Borg-owned agent loops.
///
/// Provider adapters translate this contract to their wire format while Borg
/// remains responsible for persistence and tool execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum ModelMessage {
    System {
        content: String,
    },
    User {
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<ModelInputAttachment>,
    },
    Assistant {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<String>,
        /// Provider-native reasoning blocks preserved byte-for-byte across
        /// tool rounds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_details: Option<Value>,
        /// Opaque model output needed for lossless replay by the originating
        /// protocol. Other adapters must not forward it as request fields.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_state: Option<ModelProviderState>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ModelToolCall>,
    },
    Tool {
        tool_call_id: String,
        content: String,
        /// Images a tool returned alongside its text (screenshots, rendered
        /// charts, MCP image blocks). Encoders that cannot attach images to a
        /// tool result carry them in a follow-up user message instead.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<ModelInputAttachment>,
    },
}

/// Best-effort transport cursor. Local messages remain authoritative.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnthropicMessageThread {
    pub previous_message_id: Option<String>,
    pub prefix_hash: String,
    pub message_count: usize,
    pub settings_hash: String,
    pub prompt_hash: String,
    pub strip_replay_thinking: bool,
    pub scope_hash: String,
    pub replayed: bool,
    pub disabled: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "protocol", rename_all = "snake_case")]
pub enum ModelProviderState {
    OpenAiResponses {
        output: Vec<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account_identity: Option<String>,
        /// Borg-authored settings retain the original request effort while
        /// supported effort updates are replayed at their conversation positions.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_effort: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effective_effort: Option<String>,
    },
    AnthropicMessages {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread: Option<Box<AnthropicMessageThread>>,
        content: Vec<Value>,
        /// Display-only indexes into `content`; absent in older saved states.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        narration_block_indexes: Option<Vec<usize>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account_identity: Option<String>,
    },
    /// Historical native Gemini payload. Kept to read existing journals; never
    /// sent to Antigravity or written by the ACP route.
    Gemini {
        parts: Vec<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account_identity: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInputAttachment {
    pub media_type: String,
    pub data_base64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
}

impl ModelMessage {
    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self::Tool {
            tool_call_id: tool_call_id.into(),
            content: content.into(),
            attachments: Vec::new(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::User {
            content: content.into(),
            attachments: Vec::new(),
        }
    }

    pub fn user_with_attachments(
        content: impl Into<String>,
        attachments: Vec<ModelInputAttachment>,
    ) -> Self {
        Self::User {
            content: content.into(),
            attachments,
        }
    }

    pub fn assistant(
        content: Option<String>,
        reasoning_content: Option<String>,
        reasoning_details: Option<Value>,
        tool_calls: Vec<ModelToolCall>,
    ) -> Self {
        Self::Assistant {
            content,
            reasoning_content,
            reasoning_details,
            provider_state: None,
            tool_calls,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: ModelFunctionCall,
}

impl ModelToolCall {
    pub fn function(id: String, name: String, arguments: String) -> Self {
        Self {
            id,
            kind: "function".to_string(),
            function: ModelFunctionCall { name, arguments },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelFunctionCall {
    pub name: String,
    pub arguments: String,
}

/// One callable function exposed by a Borg harness.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

impl ModelToolDefinition {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
    ) -> Result<Self, String> {
        let name = name.into();
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(format!(
                "tool name {name} must be 1-64 ASCII letters, digits, underscores, or hyphens"
            ));
        }
        if !input_schema.is_object() {
            return Err(format!("tool {name} input schema must be a JSON object"));
        }
        Ok(Self {
            name,
            description: description.into(),
            input_schema,
        })
    }

    pub fn from_mcp_spec(spec: &Value) -> Result<Self, String> {
        let name = spec
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .ok_or_else(|| "tool spec is missing a nonempty name".to_string())?;
        let description = spec
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let input_schema = spec
            .get("inputSchema")
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        Self::new(name, description, input_schema)
    }

    pub fn chat_completions_value(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": self.name,
                "description": self.description,
                "parameters": self.input_schema,
            }
        })
    }
}

/// A routing token the provider issues on the first request of a turn and
/// expects back on every later request of that turn, retries included (Codex
/// `x-codex-turn-state`). Clones share it, so every request built for one turn
/// carries the same slot; a new turn starts from an empty one.
#[derive(Debug, Clone, Default)]
pub struct TurnRouting(std::sync::Arc<std::sync::OnceLock<String>>);

impl TurnRouting {
    pub fn get(&self) -> Option<&str> {
        self.0.get().map(String::as_str)
    }

    /// Keep the first token issued in the turn; later ones are ignored.
    pub fn record(&self, token: &str) {
        let _ = self.0.set(token.to_string());
    }
}

#[derive(Debug, Clone)]
pub struct ModelTurnRequest {
    /// Explicit fast routing; adapters must reject it when unsupported.
    pub fast: bool,
    pub ultrafast: bool,
    /// Stable idempotency key for one provider request.
    pub request_id: Option<String>,
    /// Stable provider-routing identity for the whole logical session.
    pub session_id: Option<String>,
    /// Cache identity for the current canonical session prefix.
    pub prompt_cache_key: Option<String>,
    pub turn_routing: TurnRouting,
    pub messages: Vec<ModelMessage>,
    pub tools: Vec<ModelToolDefinition>,
    pub output_schema: Option<Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_text_only_user_messages_remain_replayable() {
        let message: ModelMessage =
            serde_json::from_value(json!({"role": "user", "content": "hello"}))
                .expect("legacy message");
        assert_eq!(message, ModelMessage::user("hello"));
    }
}
