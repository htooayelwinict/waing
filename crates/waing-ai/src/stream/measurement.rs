use super::*;

/// Provider counters before the legacy message defaults missing fields to zero.
/// Prompt includes cache tokens. Google reports generated and thought tokens separately.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Measurements {
    pub prompt: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    pub reasoning: Option<u64>,
    pub total: Option<u64>,
    separate_thoughts: bool,
}

fn keep(slot: &mut Option<u64>, value: Option<u64>) {
    if let Some(n) = value
        && (n != 0 || slot.is_none())
    {
        *slot = Some(n);
    }
}

// Bedrock may report inputTokens inclusive of cache, or count cache separately.
// Only add cache when this same event's counters prove the latter convention.
pub(super) fn bedrock_prompt(u: &Value) -> Option<u64> {
    let input = u["inputTokens"].as_u64()?;
    let combined = input
        .checked_add(u["cacheReadInputTokens"].as_u64().unwrap_or_default())
        .and_then(|n| n.checked_add(u["cacheWriteInputTokens"].as_u64().unwrap_or_default()));
    if let (Some(prompt), Some(output), Some(total)) = (
        combined,
        u["outputTokens"].as_u64(),
        u["totalTokens"].as_u64(),
    ) && prompt.checked_add(output) == Some(total)
    {
        return Some(prompt);
    }
    Some(input)
}

impl Measurements {
    pub fn cost(&self, model: &crate::catalog::Model) -> Option<f64> {
        let cache_read = self.cache_read.unwrap_or_default();
        let cache_write = self.cache_write.unwrap_or_default();
        let input = self
            .prompt?
            .checked_sub(cache_read)?
            .checked_sub(cache_write)?;
        let mut output = self.output?;
        if self.separate_thoughts {
            output = output.checked_add(self.reasoning.unwrap_or_default())?;
        }
        model.cost(&Usage {
            input,
            output,
            cache_read,
            cache_write,
            ..Usage::default()
        })
    }

    pub(crate) fn record_responses(&mut self, v: &Value) {
        if matches!(
            v["type"].as_str(),
            Some(
                "response.created"
                    | "response.in_progress"
                    | "response.completed"
                    | "response.incomplete"
            )
        ) {
            self.record(Protocol::Responses, &v["response"]["usage"]);
        }
    }

    pub(super) fn record(&mut self, p: Protocol, u: &Value) {
        if !u.is_object() {
            return;
        }
        use Protocol::*;
        // Match aliases recognized by the compatibility decoder. Do not derive
        // a missing input measurement from output, cache or billing totals.
        let paths: [&[&str]; 6] = match p {
            Chat | Mistral => [
                &["/prompt_tokens", "/promptTokens"],
                &["/completion_tokens", "/completionTokens"],
                &[
                    "/prompt_tokens_details/cached_tokens",
                    "/promptTokensDetails/cachedTokens",
                    "/prompt_token_details/cached_tokens",
                    "/promptTokenDetails/cachedTokens",
                    "/num_cached_tokens",
                    "/numCachedTokens",
                    "/prompt_cache_hit_tokens",
                ],
                &["/prompt_tokens_details/cache_write_tokens"],
                &["/completion_tokens_details/reasoning_tokens"],
                &["/total_tokens", "/totalTokens"],
            ],
            Google | Vertex => [
                &["/promptTokenCount"],
                &["/candidatesTokenCount"],
                &["/cachedContentTokenCount"],
                &[],
                &["/thoughtsTokenCount"],
                &["/totalTokenCount"],
            ],
            Bedrock => [
                &[],
                &["/outputTokens"],
                &["/cacheReadInputTokens"],
                &["/cacheWriteInputTokens"],
                &[],
                &["/totalTokens"],
            ],
            Responses | Azure | Codex => [
                &["/input_tokens"],
                &["/output_tokens"],
                &["/input_tokens_details/cached_tokens"],
                &["/input_tokens_details/cache_write_tokens"],
                &["/output_tokens_details/reasoning_tokens"],
                &["/total_tokens"],
            ],
            Anthropic => return,
        };
        if p == Bedrock {
            keep(&mut self.prompt, bedrock_prompt(u));
        }
        self.separate_thoughts = matches!(p, Google | Vertex);
        let fields = [
            &mut self.prompt,
            &mut self.output,
            &mut self.cache_read,
            &mut self.cache_write,
            &mut self.reasoning,
            &mut self.total,
        ];
        for (slot, aliases) in fields.into_iter().zip(paths) {
            for path in aliases {
                let n = u.pointer(path).and_then(Value::as_u64);
                keep(slot, n);
                if n.is_some_and(|n| n > 0) {
                    break;
                }
            }
        }
    }
}
