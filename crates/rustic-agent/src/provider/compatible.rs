use super::openai::OpenAiProvider;
use super::{AiProvider, AiResponse, Message, ModelInfo, ProviderConfig, StreamCallback, ToolDef};
use anyhow::Result;
use async_trait::async_trait;

/// Generic OpenAI-compatible provider.
/// Works with OpenRouter, Grok, Gemini (via OpenAI-compatible endpoint), local models, etc.
/// Delegates to OpenAI provider with custom base_url.
pub struct CompatibleProvider {
    inner: OpenAiProvider,
    provider_name: String,
}

impl CompatibleProvider {
    pub fn new(name: String) -> Self {
        Self {
            inner: OpenAiProvider::new(),
            provider_name: name,
        }
    }

    /// Provider on the process-wide client (agent-runtime callers only).
    pub fn shared(name: String) -> Self {
        Self {
            inner: OpenAiProvider::shared(),
            provider_name: name,
        }
    }
}

#[async_trait]
impl AiProvider for CompatibleProvider {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolDef],
        config: &ProviderConfig,
        stream_cb: Option<StreamCallback>,
    ) -> Result<AiResponse> {
        // The base_url in config should already point to the compatible endpoint
        self.inner.chat(messages, tools, config, stream_cb).await
    }

    fn name(&self) -> &str {
        &self.provider_name
    }

    fn available_models(&self) -> Vec<ModelInfo> {
        // Compatible providers have user-configured models
        vec![]
    }
}
