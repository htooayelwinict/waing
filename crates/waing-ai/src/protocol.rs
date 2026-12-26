//! Provider protocol names and compatibility aliases.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Chat,
    Responses,
    Azure,
    Codex,
    Anthropic,
    Google,
    Vertex,
    Mistral,
    Bedrock,
}

impl Protocol {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match canonical(s) {
            "openai-completions" => Self::Chat,
            "openai-responses" => Self::Responses,
            "azure-openai-responses" => Self::Azure,
            "openai-codex-responses" => Self::Codex,
            "anthropic-messages" => Self::Anthropic,
            "google-generative-ai" => Self::Google,
            "google-vertex" => Self::Vertex,
            "mistral-conversations" => Self::Mistral,
            "bedrock-converse-stream" => Self::Bedrock,
            _ => return None,
        })
    }

    pub fn api(self) -> &'static str {
        match self {
            Self::Chat => "openai-completions",
            Self::Responses => "openai-responses",
            Self::Azure => "azure-openai-responses",
            Self::Codex => "openai-codex-responses",
            Self::Anthropic => "anthropic-messages",
            Self::Google => "google-generative-ai",
            Self::Vertex => "google-vertex",
            Self::Mistral => "mistral-conversations",
            Self::Bedrock => "bedrock-converse-stream",
        }
    }
}

pub fn canonical(s: &str) -> &str {
    match s {
        "anthropic_messages" => "anthropic-messages",
        "azure_openai_responses" => "azure-openai-responses",
        "bedrock_converse" => "bedrock-converse-stream",
        "bedrock_converse_stream" => "bedrock-converse-stream",
        "chat_completions" => "openai-completions",
        "google_generative_ai" => "google-generative-ai",
        "google_vertex" => "google-vertex",
        "mistral_conversations" => "mistral-conversations",
        "openai_codex_responses" => "openai-codex-responses",
        "openai_responses" => "openai-responses",
        _ => s,
    }
}
