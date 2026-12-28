//! Context window management
//!
//! Tracks total token count in conversation, prunes oldest messages when
//! approaching the context limit, and summarizes pruned content. Keeps
//! system prompt and recent N messages intact.

use crate::provider::{Message, MessageContent, MessageRole};
use serde::{Deserialize, Serialize};

/// Configuration for context window management
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextConfig {
    pub max_context_tokens: usize,
    pub keep_recent_messages: usize,
    pub prune_threshold: f64,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            max_context_tokens: 128_000,
            keep_recent_messages: 10,
            prune_threshold: 0.85,
        }
    }
}

impl ContextConfig {
    pub fn new(max_tokens: usize) -> Self {
        Self {
            max_context_tokens: max_tokens,
            ..Default::default()
        }
    }

    pub fn with_keep_recent(mut self, n: usize) -> Self {
        self.keep_recent_messages = n;
        self
    }

    pub fn with_prune_threshold(mut self, threshold: f64) -> Self {
        self.prune_threshold = threshold;
        self
    }
}

/// Context window manager
pub struct ContextManager {
    config: ContextConfig,
    estimated_tokens: usize,
}

impl ContextManager {
    pub fn new(config: ContextConfig) -> Self {
        Self {
            config,
            estimated_tokens: 0,
        }
    }

    /// Estimate token count for a message (rough: ~4 chars per token)
    pub fn estimate_tokens(message: &Message) -> usize {
        let text_len = match &message.content {
            MessageContent::Text(t) => t.len(),
            MessageContent::Blocks(blocks) => blocks
                .iter()
                .map(|b| match b {
                    crate::provider::ContentBlock::Text { text } => text.len(),
                    crate::provider::ContentBlock::ToolUse { input, .. } => input.to_string().len(),
                    crate::provider::ContentBlock::ToolResult { content, .. } => content.len(),
                    crate::provider::ContentBlock::Thinking {
                        thinking,
                        signature,
                    } => thinking.len() + signature.as_ref().map_or(0, String::len),
                    crate::provider::ContentBlock::RedactedThinking { data } => data.len(),
                })
                .sum(),
        };
        // Role overhead + content tokens (rough estimate: 4 chars/token)
        4 + text_len / 4
    }

    /// Estimate total tokens for a list of messages
    pub fn estimate_total(messages: &[Message]) -> usize {
        messages.iter().map(Self::estimate_tokens).sum()
    }

    /// Update internal token estimate
    pub fn update_estimate(&mut self, messages: &[Message]) {
        self.estimated_tokens = Self::estimate_total(messages);
    }

    /// Check if context is approaching the limit
    pub fn should_prune(&self, messages: &[Message]) -> bool {
        let total = Self::estimate_total(messages);
        total as f64 > self.config.max_context_tokens as f64 * self.config.prune_threshold
    }

    /// Prune messages to fit within context window
    ///
    /// Strategy:
    /// 1. Always keep system messages (index 0 if system) and the first message, which says
    ///    what to do
    /// 2. Always keep the most recent N messages, and the calls their tool results answer
    /// 3. Summarize pruned messages into a single condensed context message
    ///
    /// The kept messages lose their reasoning: a provider refuses it once what came before
    /// it has changed.
    pub fn prune(&mut self, messages: &[Message]) -> Vec<Message> {
        if !self.should_prune(messages) {
            self.update_estimate(messages);
            return messages.to_vec();
        }

        let mut result = Vec::new();

        // Find system messages to preserve
        let system_messages: Vec<&Message> = messages
            .iter()
            .filter(|m| matches!(m.role, MessageRole::System))
            .collect();

        // Non-system messages
        let non_system: Vec<&Message> = messages
            .iter()
            .filter(|m| !matches!(m.role, MessageRole::System))
            .collect();

        let mut recent_start = non_system
            .len()
            .saturating_sub(self.config.keep_recent_messages);
        while recent_start > 0
            && non_system
                .get(recent_start)
                .is_some_and(|m| m.content.has_tool_results())
        {
            recent_start -= 1;
        }

        // Add system messages first
        for msg in &system_messages {
            result.push((*msg).clone());
        }

        // If there are messages to prune, create a summary
        if recent_start > 0 {
            result.push(non_system[0].clone());
        }
        if recent_start > 1 {
            // From the user: providers leave out system messages in the conversation.
            result.push(Message {
                role: MessageRole::User,
                content: MessageContent::Text(
                    self.summarize_messages(&non_system[1..recent_start]),
                ),
            });
        }

        // Add recent messages
        for msg in &non_system[recent_start..] {
            let mut msg = (*msg).clone();
            if let MessageContent::Blocks(blocks) = &mut msg.content {
                blocks.retain(|b| {
                    !matches!(
                        b,
                        crate::provider::ContentBlock::Thinking { .. }
                            | crate::provider::ContentBlock::RedactedThinking { .. }
                    )
                });
                if blocks.is_empty() {
                    continue;
                }
            }
            result.push(msg);
        }

        self.update_estimate(&result);
        result
    }

    /// Create a condensed summary of pruned messages
    fn summarize_messages(&self, messages: &[&Message]) -> String {
        let mut summary_parts = Vec::new();

        for msg in messages {
            let role_str = match msg.role {
                MessageRole::User => "User",
                MessageRole::Assistant => "Assistant",
                MessageRole::System => continue,
            };

            let text = msg.content.text();
            let short: String = text.chars().take(100).collect();
            let content = if text.is_empty() {
                "[tool interaction]".to_string()
            } else if short.len() < text.len() {
                format!("{short}...")
            } else {
                short
            };

            summary_parts.push(format!("{}: {}", role_str, content));
        }

        format!(
            "[Context summary - {} earlier messages pruned]\n{}",
            messages.len(),
            summary_parts.join("\n")
        )
    }

    /// Get estimated current token count
    pub fn estimated_tokens(&self) -> usize {
        self.estimated_tokens
    }

    /// Get remaining token budget
    pub fn remaining_tokens(&self) -> usize {
        self.config
            .max_context_tokens
            .saturating_sub(self.estimated_tokens)
    }

    /// Get context utilization as a fraction (0.0 to 1.0+)
    pub fn utilization(&self) -> f64 {
        self.estimated_tokens as f64 / self.config.max_context_tokens as f64
    }

    /// Get the context config
    pub fn config(&self) -> &ContextConfig {
        &self.config
    }
}

impl Default for ContextManager {
    fn default() -> Self {
        Self::new(ContextConfig::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_message(role: MessageRole, text: &str) -> Message {
        Message {
            role,
            content: MessageContent::Text(text.to_string()),
        }
    }

    #[test]
    fn test_estimate_tokens() {
        let msg = make_message(MessageRole::User, "Hello world");
        let tokens = ContextManager::estimate_tokens(&msg);
        assert!(tokens > 0);
        assert!(tokens < 20);
    }

    #[test]
    fn test_estimate_total() {
        let messages = vec![
            make_message(MessageRole::User, "Hello"),
            make_message(MessageRole::Assistant, "Hi there!"),
        ];
        let total = ContextManager::estimate_total(&messages);
        assert!(total > 0);
    }

    #[test]
    fn test_should_prune_under_limit() {
        let manager = ContextManager::new(ContextConfig::new(100_000));
        let messages = vec![
            make_message(MessageRole::User, "Hello"),
            make_message(MessageRole::Assistant, "Hi!"),
        ];
        assert!(!manager.should_prune(&messages));
    }

    #[test]
    fn test_should_prune_over_limit() {
        let manager = ContextManager::new(ContextConfig::new(10));
        let long_text = "x".repeat(100);
        let messages = vec![
            make_message(MessageRole::User, &long_text),
            make_message(MessageRole::Assistant, &long_text),
        ];
        assert!(manager.should_prune(&messages));
    }

    #[test]
    fn test_prune_keeps_recent() {
        let config = ContextConfig {
            max_context_tokens: 20,
            keep_recent_messages: 2,
            prune_threshold: 0.5,
        };
        let mut manager = ContextManager::new(config);

        let long = "x".repeat(100);
        let messages = vec![
            make_message(MessageRole::User, &long),
            make_message(MessageRole::Assistant, &long),
            make_message(MessageRole::User, "recent1"),
            make_message(MessageRole::Assistant, "recent2"),
        ];

        let pruned = manager.prune(&messages);

        // Should have: summary message + 2 recent
        assert!(pruned.len() <= 4);

        let last_two: Vec<&str> = pruned
            .iter()
            .rev()
            .take(2)
            .rev()
            .filter_map(|m| match &m.content {
                MessageContent::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert!(last_two.contains(&"recent1"));
        assert!(last_two.contains(&"recent2"));
    }

    #[test]
    fn pruning_keeps_the_job_and_never_parts_a_result_from_its_call() {
        use crate::provider::ContentBlock;
        let mut manager = ContextManager::new(ContextConfig {
            max_context_tokens: 20,
            keep_recent_messages: 1,
            prune_threshold: 0.5,
        });
        let blocks = |role, blocks| Message {
            role,
            content: MessageContent::Blocks(blocks),
        };
        let long = "é".repeat(100);
        let pruned = manager.prune(&[
            make_message(MessageRole::User, "the job"),
            make_message(MessageRole::Assistant, &long),
            make_message(MessageRole::User, &long),
            blocks(
                MessageRole::Assistant,
                vec![
                    ContentBlock::Thinking {
                        thinking: String::new(),
                        signature: Some("s".into()),
                    },
                    ContentBlock::ToolUse {
                        id: "t1".into(),
                        name: "shell".into(),
                        input: serde_json::json!({}),
                    },
                ],
            ),
            blocks(
                MessageRole::User,
                vec![ContentBlock::ToolResult {
                    tool_use_id: "t1".into(),
                    content: "ok".into(),
                }],
            ),
        ]);

        assert_eq!(pruned.len(), 4);
        assert_eq!(pruned[0].content.text(), "the job");
        assert!(pruned[1].content.text().starts_with("[Context summary"));
        assert!(matches!(
            pruned[2].content.blocks(),
            [ContentBlock::ToolUse { .. }]
        ));
        assert!(pruned[3].content.has_tool_results());
    }

    #[test]
    fn test_prune_preserves_system_messages() {
        let config = ContextConfig {
            max_context_tokens: 20,
            keep_recent_messages: 1,
            prune_threshold: 0.5,
        };
        let mut manager = ContextManager::new(config);

        let long = "x".repeat(100);
        let messages = vec![
            make_message(MessageRole::System, "system prompt"),
            make_message(MessageRole::User, &long),
            make_message(MessageRole::Assistant, &long),
            make_message(MessageRole::User, "latest"),
        ];

        let pruned = manager.prune(&messages);

        let has_system = pruned
            .iter()
            .any(|m| matches!(&m.content, MessageContent::Text(t) if t == "system prompt"));
        assert!(has_system);
    }

    #[test]
    fn test_no_prune_when_not_needed() {
        let mut manager = ContextManager::new(ContextConfig::new(1_000_000));
        let messages = vec![
            make_message(MessageRole::User, "Hello"),
            make_message(MessageRole::Assistant, "Hi!"),
        ];
        let result = manager.prune(&messages);
        assert_eq!(result.len(), messages.len());
    }

    #[test]
    fn test_utilization() {
        let mut manager = ContextManager::new(ContextConfig::new(1000));
        let messages = vec![make_message(MessageRole::User, &"x".repeat(2000))];
        manager.update_estimate(&messages);
        assert!(manager.utilization() > 0.0);
    }

    #[test]
    fn test_remaining_tokens() {
        let mut manager = ContextManager::new(ContextConfig::new(1000));
        assert_eq!(manager.remaining_tokens(), 1000);

        let messages = vec![make_message(MessageRole::User, &"x".repeat(400))];
        manager.update_estimate(&messages);
        assert!(manager.remaining_tokens() < 1000);
    }

    #[test]
    fn test_context_config_builder() {
        let config = ContextConfig::new(50_000)
            .with_keep_recent(5)
            .with_prune_threshold(0.7);

        assert_eq!(config.max_context_tokens, 50_000);
        assert_eq!(config.keep_recent_messages, 5);
        assert!((config.prune_threshold - 0.7).abs() < f64::EPSILON);
    }
}
