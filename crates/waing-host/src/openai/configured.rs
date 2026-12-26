//! A configured API-key endpoint. Never serialized into a runner bootstrap.
use super::*;
use providers::Decoder;
use crate::{models::Model, runtime::Call};

mod azure;

enum Purpose<'a> {
    Chat(Option<&'a str>),
    Constrained(&'a str, &'a str),
    Summary,
}

/// The caller must approve the selected model's endpoint before binding its key.
#[derive(Clone)]
pub struct Configured {
    model: Model,
    protocol: Protocol,
    request: Arc<transport::Request>,
    sensitive: Vec<String>,
    tools: Vec<Value>,
    instructions: String,
    generation: Value,
}

impl Configured {
    /// Validate the entire destination and framing before accepting a credential.
    pub fn endpoint(model: &Model) -> Result<String, Error> {
        let base = model
            .extra
            .get("baseUrl")
            .and_then(Value::as_str)
            .ok_or(Error::Invalid)?;
        let suffix = match Self::protocol(model)? {
            Protocol::Chat => "/chat/completions",
            Protocol::Responses => "/responses",
            Protocol::Azure => return azure::endpoint(base),
            _ => return Err(Error::Unsupported),
        };
        let base = base.trim_end_matches('/');
        if base.contains(['?', '#']) || !catalog::valid(base) {
            return Err(Error::Invalid);
        }
        Ok(if base.ends_with(suffix) {
            base.to_owned()
        } else {
            format!("{base}{suffix}")
        })
    }

    fn protocol(model: &Model) -> Result<Protocol, Error> {
        Protocol::new(
            model
                .extra
                .get("api")
                .and_then(Value::as_str)
                .ok_or(Error::Invalid)?,
        )
    }

    pub fn new(
        model: &Model,
        key: &str,
        headers: &[(String, String)],
        parts: Vec<String>,
        tools: Vec<Value>,
        instructions: String,
    ) -> Result<Self, Error> {
        let url = Self::endpoint(model)?;
        if key.is_empty() || key.len() > 4096 || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(Error::Invalid);
        }
        providers::prepare::check_tools(&tools)?;
        let protocol = Self::protocol(model)?;
        let azure = protocol == Protocol::Azure;
        let mut lines = vec![if azure {
            format!("api-key: {key}")
        } else {
            format!("Authorization: Bearer {key}")
        }];
        let mut sensitive = vec![key.to_owned()];
        sensitive.extend(parts.into_iter().filter(|s| !s.is_empty()));
        for (name, value) in headers {
            let lower = name.to_ascii_lowercase();
            if !catalog::valid_header(&lower, value)
                || matches!(lower.as_str(), "content-type" | "accept")
                || (!azure && lower == "authorization")
            {
                return Err(Error::Invalid);
            }
            if azure && matches!(lower.as_str(), "api-key" | "authorization") {
                continue;
            }
            lines.push(format!("{name}: {value}"));
            // Single-character feature flags occur in almost every response.
            // Always guard expanded components and credential-bearing headers.
            if !value.is_empty()
                && (value.len() >= 8
                    || ["key", "auth", "token", "secret", "cookie"]
                        .iter()
                        .any(|n| lower.contains(n)))
            {
                sensitive.push(value.clone());
            }
        }
        Ok(Self {
            model: model.clone(),
            protocol,
            request: Arc::new(transport::Request {
                url,
                headers: lines,
                limits: LIMITS,
            }),
            sensitive,
            tools,
            instructions,
            generation: json!({}),
        })
    }

    pub fn with_generation_params(mut self, raw: Value) -> Result<Self, Error> {
        if !raw.is_object() { return Err(Error::Invalid); }
        self.generation = raw;
        Ok(self)
    }

    fn answer(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
        purpose: Purpose<'_>,
    ) -> Result<waing_ai::stream::Outcome, Failure> {
        let constrained = matches!(purpose, Purpose::Constrained(..));
        let defaults=serde_json::json!({});
        let params=if matches!(purpose,Purpose::Summary) { &defaults } else { &self.generation };
        let (instructions, tools, thinking) = match purpose {
            Purpose::Constrained(level, text) => (text, self.tools.as_slice(), Some(level)),
            Purpose::Chat(level) => (self.instructions.as_str(), self.tools.as_slice(), level),
            Purpose::Summary => ("", &[][..], None),
        };
        let mut messages = Vec::new();
        if !instructions.is_empty() {
            messages.push(Message {
                role: "system".into(),
                fields: serde_json::Map::from_iter([("content".into(), json!(instructions))]),
            });
        }
        messages.extend_from_slice(history);
        let target = Target::from_model(self.protocol, &self.model);
        let mut body =
            prepare_for(&target, &messages, tools).map_err(|_| "Invalid provider request")?;
        let mode = match self.protocol {
            Protocol::Responses => "openai_responses",
            Protocol::Azure => "azure_openai_responses",
            Protocol::Chat => "chat_completions",
            _ => return Err("Unsupported provider request".into()),
        };
        let generation = waing_ai::models::providers::serialize_generation(
            &self.model.provider, mode, params, !tools.is_empty(),
        ).map_err(|_| "Invalid generation parameters")?;
        let window = self.model.context_window;
        let minimum = target.minimum_output();
        let mut limit = if constrained {
            if window == 0 || target.ceiling() < minimum {
                return Err("Cannot budget mandatory constraints".into());
            }
            target.ceiling()
        } else {
            self.model.max_tokens.max(16)
        };
        if window > 0 {
            let room = target.checked_openai_room(&body)?;
            limit = limit.min(room.saturating_sub(4096).max(minimum));
        }
        if let Some(requested) = generation.max_tokens.as_u64() { limit = limit.min(requested); }
        if constrained || generation.max_tokens.is_u64() {
            // Preserve the selected dialect's output field and compatibility overrides.
            body = providers::prepare::prepare_limited(&target, &messages, tools, Some(limit))
                .map_err(|_| "Invalid provider request")?;
        } else if self.protocol == Protocol::Azure && self.model.max_tokens > 0 {
            body["max_output_tokens"] = json!(limit);
        }
        if !generation.temperature.is_null() { body["temperature"] = generation.temperature.clone(); }
        if let Some(overrides) = generation.overrides.as_object() {
            for (name, value) in overrides { body[name] = value.clone(); }
        }
        if let Some(preferences)=generation.preferences.as_object() {
            if body.get("provider").is_none() { body["provider"]=json!({}); }
            if let Some(provider)=body["provider"].as_object_mut() {
                for (key,value) in preferences {
                    if key=="sort" { provider.insert(key.clone(),value.clone()); }
                    else { provider.entry(key.clone()).or_insert_with(||value.clone()); }
                }
            }
        }
        if constrained { target.checked_openai_room(&body)?; }
        let responses_thinking = match self.protocol {
            Protocol::Azure => Some(thinking.unwrap_or("off")),
            Protocol::Responses => thinking,
            _ => None,
        };
        if let Some(level) = responses_thinking {
            for (name, value) in target.responses_reasoning(level) {
                body[name] = value;
            }
        }
        let mut decoder = Decoder::default();
        let mut failure = None;
        // A credential can span multiple events. Do not publish a prefix before checking it.
        let mut pending = String::new();
        let acceptance = if self.protocol == Protocol::Azure {
            transport::Acceptance::Success
        } else {
            transport::Acceptance::for_protocol(self.protocol)
        };
        let (verdict, said, cause) = transport::post_deadline(
            &self.request,
            acceptance,
            &body.to_string(),
            abort,
            super::generation_deadline(params),
            &mut |chunk| {
                failure = decoder
                    .push(self.protocol, chunk, abort, &mut |s| pending.push_str(s))
                    .err();
                failure.is_none()
            },
        );
        match verdict {
            Verdict::Answered => {}
            Verdict::Stopped if failure.is_some() => {}
            Verdict::Refused { status, .. } => {
                return Err(Failure {
                    error: transport::refusal_text(
                        self.protocol.named(),
                        status,
                        &said,
                        &self.sensitive[0],
                    ),
                    settled: verdict.settled(cause),
                });
            }
            _ => {
                return Err(Failure::transfer(
                    verdict,
                    cause,
                    "Provider transfer interrupted",
                ));
            }
        }
        let outcome = decoder.finish_outcome(
            self.protocol,
            &self.model.provider,
            &self.model.id,
            abort,
            failure,
        );
        if self.sensitive.iter().any(|v| {
            pending.contains(v) || stream::holds(&outcome.response.message.fields["content"], v)
        }) {
            return Err("Provider response withheld".into());
        }
        if !pending.is_empty() && !abort.load(Ordering::SeqCst) {
            emit(&pending);
        }
        Ok(outcome)
    }

    fn respond_for(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
        purpose: Purpose<'_>,
    ) -> waing_ai::stream::Outcome {
        self.answer(history, abort, emit, purpose)
            .unwrap_or_else(|mut failure| {
                for value in &self.sensitive {
                    failure.error = failure.error.replace(value, "[REDACTED]");
                }
                let mut fields = serde_json::Map::from_iter([
                    ("content".into(), json!([])),
                    (
                        "stop_reason".into(),
                        json!(if abort.load(Ordering::SeqCst) {
                            "aborted"
                        } else {
                            "error"
                        }),
                    ),
                    ("error_message".into(), json!(failure.error)),
                ]);
                if let Some(again) = failure.settled {
                    fields.insert("retryable".into(), json!(again));
                }
                waing_ai::stream::Outcome {
                    preview_gap: false,
                    measured: Default::default(),
                    response: Response {
                        message: Message {
                            role: "assistant".into(),
                            fields,
                        },
                        events: vec!["start", "error"],
                    },
                }
            })
    }
}

impl runtime::Model for Configured {
    fn compaction_route(&self) -> Option<(Model, Arc<dyn runtime::Model + Send>)> {
        let mut model = Model::new(&self.model.provider, &self.model.id);
        model.context_window = self.model.context_window;
        model.max_tokens = self.model.max_tokens;
        Some((model, Arc::new(self.clone())))
    }

    fn summarize(&self, call: &crate::compaction::Call<'_>) -> Response {
        self.respond_for(
            &[summary_input(call)],
            call.cancel,
            &mut |_| {},
            Purpose::Summary,
        )
        .response
    }

    fn respond(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> Response {
        self.respond_for(history, abort, emit, Purpose::Chat(None))
            .response
    }

    fn stream(&self, call: Call<'_>) -> Response {
        self.stream_measured(call, None).0
    }

    fn stream_constrained(&self, call: Call<'_>, instructions: &str) -> Response {
        self.stream_measured(call, Some(instructions)).0
    }

    fn stream_measured(
        &self,
        call: Call<'_>,
        instructions: Option<&str>,
    ) -> (Response, Option<runtime::Measurements>) {
        let level = call.thinking.unwrap_or("off");
        let combined;
        let purpose = if let Some(rules) = instructions {
            let Some(text) = mandatory_instructions(&self.instructions, rules, call.history) else {
                return (refused_constraints(), None);
            };
            combined = text;
            Purpose::Constrained(level, &combined)
        } else {
            Purpose::Chat(Some(level))
        };
        let outcome = self.respond_for(call.history, call.abort, call.text, purpose);
        (outcome.response, Some(outcome.measured))
    }
}
