//! Anthropic Claude provider
//!
//! Wraps our native Rust claude-sdk to provide Claude models via the
//! ModelProvider trait. Supports Claude 3.5 Sonnet, Opus, Haiku, and
//! future models.

use crate::provider::{
    CompletionRequest, CompletionStream, ContentBlock, MessageContent, MessageRole, ModelProvider,
    ProviderHealth, StreamEvent as ProviderStreamEvent, ToolDefinition,
};
use crate::token_accounting::RequestUsage;
use crate::{AgentError, Result};
use async_trait::async_trait;
use claude_sdk::{ClaudeClient, ConversationBuilder, StreamEvent as ClaudeStreamEvent};
use futures::StreamExt;
use tracing::debug;

/// Anthropic provider using claude-sdk
pub struct AnthropicProvider {
    client: ClaudeClient,
    model: String,
    enable_caching: bool,
}

impl AnthropicProvider {
    /// Create provider with API key
    pub fn new(api_key: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            client: ClaudeClient::anthropic(api_key),
            model: model.into(),
            enable_caching: false,
        }
    }

    /// Enable prompt caching for system prompts
    pub fn with_caching(mut self, enable: bool) -> Self {
        self.enable_caching = enable;
        self
    }

    /// Convert our unified request to Claude SDK format: the system prompt, and the messages.
    fn build_conversation(
        &self,
        request: &CompletionRequest,
    ) -> (ConversationBuilder, Vec<claude_sdk::Message>) {
        let mut builder = ConversationBuilder::new();
        let mut messages = Vec::new();

        // System prompt
        if let Some(ref system) = request.system_prompt {
            builder = if request.enable_caching {
                builder.with_cached_system(system)
            } else {
                builder.with_system(system)
            };
        }

        for msg in &request.messages {
            let content = match &msg.content {
                MessageContent::Text(text) => {
                    convert_block(&ContentBlock::Text { text: text.clone() })
                        .into_iter()
                        .collect()
                }
                MessageContent::Blocks(blocks) => {
                    blocks.iter().filter_map(convert_block).collect::<Vec<_>>()
                }
            };
            let role = match msg.role {
                MessageRole::User => claude_sdk::Role::User,
                MessageRole::Assistant => claude_sdk::Role::Assistant,
                // Handled separately
                MessageRole::System => continue,
            };
            if !content.is_empty() {
                messages.push(claude_sdk::Message { role, content });
            }
        }

        if request.enable_caching {
            mark_for_cache(&mut messages);
        }

        (builder, messages)
    }

    /// Convert Claude SDK tools to our format
    fn convert_tools(&self, tools: &[ToolDefinition]) -> Vec<claude_sdk::Tool> {
        tools
            .iter()
            .map(|t| claude_sdk::Tool {
                name: t.name.clone(),
                description: t.description.clone(),
                input_schema: t.input_schema.clone(),
                cache_control: None,
                // The Messages API refuses fields it does not know on a custom tool
                // ("Extra inputs are not permitted"); None keeps them out of the JSON.
                disable_user_input: None,
                input_examples: None,
            })
            .collect()
    }
}

#[async_trait]
impl ModelProvider for AnthropicProvider {
    async fn complete(&mut self, request: CompletionRequest) -> Result<CompletionStream> {
        debug!("Anthropic provider completing with model: {}", self.model);

        let (conversation, messages) = self.build_conversation(&request);
        let tools = self.convert_tools(&request.tools);
        let mut sdk_request = conversation
            .with_tools(tools)
            .build(&self.model, request.max_tokens);
        sdk_request.messages = messages;
        let stream = self.client.send_streaming(sdk_request).await?;

        let unified_stream = stream.scan(ToolCalls::default(), |calls, event_result| {
            let event = event_result
                .map_err(AgentError::from)
                .and_then(|event| calls.convert(event));
            futures::future::ready(Some(event))
        });

        Ok(Box::pin(unified_stream))
    }

    fn max_context_tokens(&self) -> usize {
        // Claude 3.5 Sonnet: 200k context
        200_000
    }

    fn provider_name(&self) -> &str {
        "anthropic"
    }

    fn model_name(&self) -> &str {
        &self.model
    }

    async fn health_check(&self) -> Result<ProviderHealth> {
        // For now, assume healthy if we have an API key
        // TODO: Make actual API health check request
        Ok(ProviderHealth {
            available: true,
            latency_ms: None,
            error: None,
        })
    }
}

/// Ask for everything up to the last block that can say so to be cached, so that the next
/// request of a tool loop reads the conversation from there instead of paying for it again.
// ponytail: claude-sdk 1.0 cannot mark a tool result, so the newest results are cached one
// request late.
fn mark_for_cache(messages: &mut [claude_sdk::Message]) {
    let last = messages
        .iter_mut()
        .rev()
        .flat_map(|m| m.content.iter_mut().rev())
        .find_map(|block| match block {
            claude_sdk::ContentBlock::Text { cache_control, .. }
            | claude_sdk::ContentBlock::ToolUse { cache_control, .. } => Some(cache_control),
            _ => None,
        });
    if let Some(mark) = last {
        *mark = Some(claude_sdk::types::CacheControl::ephemeral());
    }
}

/// One block of a message, in the SDK's form. `None`: blank text, which the API refuses.
fn convert_block(block: &ContentBlock) -> Option<claude_sdk::ContentBlock> {
    Some(match block.clone() {
        ContentBlock::Text { text } if text.trim().is_empty() => return None,
        ContentBlock::Text { text } => claude_sdk::ContentBlock::Text {
            text,
            cache_control: None,
            citations: None,
        },
        ContentBlock::ToolUse { id, name, input } => claude_sdk::ContentBlock::ToolUse {
            id,
            name,
            input,
            cache_control: None,
        },
        ContentBlock::ToolResult {
            tool_use_id,
            content,
        } => claude_sdk::ContentBlock::ToolResult {
            tool_use_id,
            content: Some(content),
            is_error: None,
        },
        ContentBlock::Thinking {
            thinking,
            signature,
        } => claude_sdk::ContentBlock::Thinking {
            thinking,
            signature,
        },
        ContentBlock::RedactedThinking { data } => {
            claude_sdk::ContentBlock::RedactedThinking { data }
        }
    })
}

/// Tool calls being streamed, by content-block index. A tool's input arrives as pieces of
/// JSON (`input_json_delta`) between its block's start and stop; the call is complete, and
/// reported as [`ProviderStreamEvent::ToolCallComplete`], only at the stop. Reasoning is
/// gathered the same way, as (thinking, signature). What the request read is said at the start
/// of the stream and what the model wrote at its end, so the first is kept for the second.
#[derive(Default)]
struct ToolCalls {
    open: std::collections::HashMap<usize, (String, String, String)>,
    thinking: std::collections::HashMap<usize, (String, String)>,
    read: RequestUsage,
}

impl ToolCalls {
    /// Convert one SDK stream event. Events with nothing to report become an empty text delta.
    fn convert(&mut self, event: ClaudeStreamEvent) -> Result<ProviderStreamEvent> {
        let nothing = |index| ProviderStreamEvent::TextDelta {
            text: String::new(),
            index,
        };
        match event {
            ClaudeStreamEvent::ContentBlockStart {
                content_block: claude_sdk::ContentBlock::ToolUse { id, name, .. },
                index,
            } => {
                self.open
                    .insert(index, (id.clone(), name.clone(), String::new()));
                Ok(ProviderStreamEvent::ToolCallStart { id, name })
            }
            ClaudeStreamEvent::ContentBlockStart {
                content_block:
                    claude_sdk::ContentBlock::Thinking {
                        thinking,
                        signature,
                    },
                index,
            } => {
                self.thinking
                    .insert(index, (thinking, signature.unwrap_or_default()));
                Ok(nothing(index))
            }
            ClaudeStreamEvent::ContentBlockStart {
                content_block: claude_sdk::ContentBlock::RedactedThinking { data },
                ..
            } => Ok(ProviderStreamEvent::Thinking(
                ContentBlock::RedactedThinking { data },
            )),
            ClaudeStreamEvent::ContentBlockDelta { delta, index } => {
                if let Some(text) = delta.text() {
                    return Ok(ProviderStreamEvent::TextDelta {
                        text: text.to_string(),
                        index,
                    });
                }
                if let (Some(json), Some((_, _, input))) =
                    (delta.partial_json(), self.open.get_mut(&index))
                {
                    input.push_str(json);
                }
                // Thinking and signature deltas are not shown.
                if let Some((thinking, signature)) = self.thinking.get_mut(&index) {
                    thinking.push_str(delta.thinking().unwrap_or_default());
                    signature.push_str(delta.signature().unwrap_or_default());
                }
                Ok(nothing(index))
            }
            ClaudeStreamEvent::ContentBlockStop { index } => {
                if let Some((thinking, signature)) = self.thinking.remove(&index) {
                    return Ok(ProviderStreamEvent::Thinking(ContentBlock::Thinking {
                        thinking,
                        signature: Some(signature),
                    }));
                }
                let Some((id, name, input)) = self.open.remove(&index) else {
                    return Ok(nothing(index));
                };
                // A tool with no parameters streams no JSON at all.
                let input = if input.trim().is_empty() {
                    serde_json::json!({})
                } else {
                    serde_json::from_str(&input).map_err(|e| {
                        AgentError::Protocol(format!("tool {name}: input is not JSON: {e}"))
                    })?
                };
                Ok(ProviderStreamEvent::ToolCallComplete { id, name, input })
            }
            ClaudeStreamEvent::MessageStart { message } => {
                let usage = message.usage;
                self.read = RequestUsage {
                    input_tokens: u64::from(usage.input_tokens)
                        + u64::from(usage.cache_creation_input_tokens.unwrap_or_default()),
                    output_tokens: u64::from(usage.output_tokens),
                    cached_tokens: u64::from(usage.cache_read_input_tokens.unwrap_or_default()),
                };
                Ok(ProviderStreamEvent::Usage(self.read))
            }
            ClaudeStreamEvent::MessageDelta { usage, .. } => {
                Ok(ProviderStreamEvent::Usage(RequestUsage {
                    output_tokens: u64::from(usage.output_tokens),
                    ..self.read
                }))
            }
            ClaudeStreamEvent::MessageStop => Ok(ProviderStreamEvent::Done),
            ClaudeStreamEvent::Error { error } => Ok(ProviderStreamEvent::Error {
                message: format!("{error:?}"),
            }),
            _ => Ok(nothing(0)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sse(json: serde_json::Value) -> ClaudeStreamEvent {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn a_streamed_tool_call_completes_with_its_assembled_input() {
        let mut calls = ToolCalls::default();
        let events = [
            sse(
                serde_json::json!({"type": "content_block_start", "index": 1,
                "content_block": {"type": "tool_use", "id": "t1", "name": "file_read", "input": {}}}),
            ),
            sse(
                serde_json::json!({"type": "content_block_delta", "index": 1,
                "delta": {"type": "input_json_delta", "partial_json": "{\"path\": \"REA"}}),
            ),
            sse(
                serde_json::json!({"type": "content_block_delta", "index": 1,
                "delta": {"type": "input_json_delta", "partial_json": "DME.md\"}"}}),
            ),
            sse(serde_json::json!({"type": "content_block_stop", "index": 1})),
        ];
        let out: Vec<_> = events
            .into_iter()
            .map(|e| calls.convert(e).unwrap())
            .collect();
        assert!(
            matches!(&out[0], ProviderStreamEvent::ToolCallStart { name, .. } if name == "file_read")
        );
        let ProviderStreamEvent::ToolCallComplete { id, name, input } = &out[3] else {
            panic!("no completed call: {out:?}");
        };
        assert_eq!((id.as_str(), name.as_str()), ("t1", "file_read"));
        assert_eq!(input, &serde_json::json!({"path": "README.md"}));
    }

    #[test]
    fn a_tool_call_with_no_input_completes_with_an_empty_object() {
        let mut calls = ToolCalls::default();
        calls
            .convert(sse(
                serde_json::json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "tool_use", "id": "t", "name": "search", "input": {}}}),
            ))
            .unwrap();
        let done = calls
            .convert(sse(
                serde_json::json!({"type": "content_block_stop", "index": 0}),
            ))
            .unwrap();
        assert!(
            matches!(done, ProviderStreamEvent::ToolCallComplete { input, .. } if input == serde_json::json!({}))
        );
    }

    #[test]
    fn a_turn_goes_back_as_the_model_wrote_it() {
        use crate::provider::Message;
        let mut calls = ToolCalls::default();
        let mut thought = None;
        for event in [
            serde_json::json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
            serde_json::json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": ""}}),
            serde_json::json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "signature_delta", "signature": "EqMB"}}),
            serde_json::json!({"type": "content_block_stop", "index": 0}),
        ] {
            if let ProviderStreamEvent::Thinking(block) = calls.convert(sse(event)).unwrap() {
                thought = Some(block);
            }
        }
        let mut request = CompletionRequest::new();
        request.messages = vec![
            Message {
                role: MessageRole::User,
                content: MessageContent::Text("go".into()),
            },
            Message {
                role: MessageRole::Assistant,
                content: MessageContent::Blocks(vec![
                    thought.unwrap(),
                    ContentBlock::Text { text: " ".into() },
                    ContentBlock::ToolUse {
                        id: "t1".into(),
                        name: "shell".into(),
                        input: serde_json::json!({"command": "ls"}),
                    },
                ]),
            },
            Message {
                role: MessageRole::User,
                content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                    tool_use_id: "t1".into(),
                    content: "a.txt".into(),
                }]),
            },
        ];
        let (_, messages) = AnthropicProvider::new("k", "m").build_conversation(&request);
        assert_eq!(
            serde_json::to_value(&messages).unwrap(),
            serde_json::json!([
                {"role": "user", "content": [{"type": "text", "text": "go"}]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "", "signature": "EqMB"},
                    {"type": "tool_use", "id": "t1", "name": "shell", "input": {"command": "ls"}}]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": "a.txt"}]}
            ])
        );
    }

    #[test]
    fn a_tool_loop_is_cached_up_to_its_last_call() {
        use crate::provider::Message;
        let call = |id: &str| Message {
            role: MessageRole::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::ToolUse {
                id: id.into(),
                name: "shell".into(),
                input: serde_json::json!({}),
            }]),
        };
        let result = |id: &str| Message {
            role: MessageRole::User,
            content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                tool_use_id: id.into(),
                content: "ok".into(),
            }]),
        };
        let mut request = CompletionRequest::new().enable_caching();
        request.messages = vec![Message {
            role: MessageRole::User,
            content: MessageContent::Text("go".into()),
        }];
        let marked = |request: &CompletionRequest| -> Vec<String> {
            let (_, messages) = AnthropicProvider::new("k", "m").build_conversation(request);
            let json = serde_json::to_value(&messages).unwrap();
            json.as_array()
                .unwrap()
                .iter()
                .flat_map(|m| m["content"].as_array().unwrap().clone())
                .filter(|b| b["cache_control"]["type"] == "ephemeral")
                .map(|b| b["id"].as_str().or(b["text"].as_str()).unwrap().to_string())
                .collect()
        };
        assert_eq!(marked(&request), ["go"]);
        request
            .messages
            .extend([call("t1"), result("t1"), call("t2"), result("t2")]);
        assert_eq!(marked(&request), ["t2"], "one mark, on the newest call");
        request.enable_caching = false;
        assert!(marked(&request).is_empty());
    }

    #[test]
    fn usage_is_what_the_api_counted() {
        let mut calls = ToolCalls::default();
        calls
            .convert(sse(
                serde_json::json!({"type": "message_start", "message": {
                "id": "m", "type": "message", "role": "assistant", "model": "m", "content": [],
                "usage": {"input_tokens": 3, "output_tokens": 1,
                    "cache_creation_input_tokens": 40, "cache_read_input_tokens": 5000}}}),
            ))
            .unwrap();
        let end = calls
            .convert(sse(serde_json::json!({"type": "message_delta",
                "delta": {"stop_reason": "tool_use"},
                "usage": {"input_tokens": 3, "output_tokens": 70}})))
            .unwrap();
        let ProviderStreamEvent::Usage(used) = end else {
            panic!("{end:?}");
        };
        let counted = RequestUsage {
            input_tokens: 43,
            output_tokens: 70,
            cached_tokens: 5000,
        };
        assert_eq!(used, counted);
    }

    #[test]
    fn text_blocks_still_stream_as_text() {
        let mut calls = ToolCalls::default();
        let ev = calls
            .convert(sse(
                serde_json::json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "text_delta", "text": "PASS: ok"}}),
            ))
            .unwrap();
        assert!(matches!(ev, ProviderStreamEvent::TextDelta { text, .. } if text == "PASS: ok"));
        let stop = calls
            .convert(sse(
                serde_json::json!({"type": "content_block_stop", "index": 0}),
            ))
            .unwrap();
        assert!(matches!(stop, ProviderStreamEvent::TextDelta { text, .. } if text.is_empty()));
    }

    #[test]
    fn tools_carry_only_fields_the_messages_api_accepts() {
        let provider = AnthropicProvider::new("k", "m");
        let tools = provider.convert_tools(&[ToolDefinition {
            name: "file_read".into(),
            description: "read".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }]);
        let json = serde_json::to_value(&tools[0]).unwrap();
        let mut keys: Vec<_> = json.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["description", "input_schema", "name"]);
    }

    #[test]
    fn test_provider_creation() {
        let provider = AnthropicProvider::new("test-key", "claude-3-5-sonnet-20241022");
        assert_eq!(provider.provider_name(), "anthropic");
        assert_eq!(provider.model_name(), "claude-3-5-sonnet-20241022");
        assert!(provider.supports_streaming());
        assert_eq!(provider.max_context_tokens(), 200_000);
    }
}
