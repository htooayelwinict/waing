//! Bedrock ConverseStream with AWS bearer authentication. Only the model ID
//! enters the path. Neither the key nor a caller-provided URL selects the host.
use super::{providers::Decoder, *};

const PROVIDER: &str = "amazon-bedrock";
const API: Protocol = Protocol::Bedrock;
#[cfg(any(test, debug_assertions))]
const LOCAL: &str = "dummy-test";
const FRAME: &str = "bedrock-v1";

pub(super) use waing_ai::registered::offline;
/// Uses a supplied bearer token only. This client does not run the AWS
/// credential chain or sign requests. ConverseStream frames must have
/// string headers, with at most 128 KiB of headers per frame and 16 MiB
/// for the complete framed response. Text is released after validation.
#[derive(Clone)]
pub struct Bedrock {
    model: String,
    region: String,
    port: Option<u16>,
    url: String,
    bearer: Arc<str>,
    instructions: Arc<str>,
    tools: Arc<[Value]>,
    summary_limit: Option<u64>,
    generation: Value,
}
impl Bedrock {
    /// Supply AWS_REGION or AWS_DEFAULT_REGION. An empty region selects the
    /// ARN's region if present, then the built-in US East endpoint.
    pub fn new(model: &str, region: &str, bearer: &str) -> Result<Self, Error> {
        if offline() {
            return Err(Error::Unsupported);
        }
        let region = match region.trim() {
            "" if model.starts_with("arn:") => model
                .split(':')
                .nth(3)
                .filter(|s| !s.is_empty())
                .unwrap_or("us-east-1"),
            "" => "us-east-1",
            name => name,
        };
        if !waing_ai::registered::valid_bedrock(region, bearer) {
            return Err(Error::Invalid);
        }
        Self::build(model, region, None, bearer)
    }

    #[doc(hidden)]
    #[cfg(any(test, debug_assertions))]
    pub fn loopback(model: &str, port: u16) -> Result<Self, Error> {
        if offline() || port == 0 {
            return Err(Error::Invalid);
        }
        Self::build(model, "", Some(port), LOCAL)
    }

    fn build(model: &str, region: &str, port: Option<u16>, key: &str) -> Result<Self, Error> {
        let path = waing_ai::registered::bedrock_path(model).ok_or(Error::Invalid)?;
        let origin = match port {
            Some(port) => format!("http://127.0.0.1:{port}"),
            None => {
                let suffix = if region.starts_with("cn-") {
                    "amazonaws.com.cn"
                } else {
                    "amazonaws.com"
                };
                format!("https://bedrock-runtime.{region}.{suffix}")
            }
        };
        Ok(Self {
            model: model.into(),
            region: region.into(),
            port,
            url: format!("{origin}/model/{path}/converse-stream"),
            bearer: key.into(),
            instructions: "".into(),
            tools: Arc::new([]),
            summary_limit: None,
            generation: json!({}),
        })
    }

    pub fn route(&self) -> String {
        let region = if self.port.is_some() { "loopback" } else { &self.region };
        let cap = self.generation["max_tokens"].as_u64().unwrap_or_default();
        format!("rust-bedrock-v1/{region}/{}/{cap}/{}", self.port.unwrap_or_default(), self.model)
    }

    pub fn binding(&self) -> (&str, &str, Option<u16>, Option<u64>) {
        (&self.model, &self.region, self.port, self.generation["max_tokens"].as_u64())
    }

    // The private runner frame carries only the endpoint selectors, bearer and
    // optional output cap. Reject settings the receiver cannot reproduce.
    pub(super) fn bootstrap(&self, mut out: impl Write) -> std::io::Result<()> {
        use std::io::ErrorKind::InvalidInput;
        let params = self.generation.as_object().ok_or(InvalidInput)?;
        if !self.tools.is_empty()
            || !self.instructions.is_empty()
            || self.summary_limit.is_some()
            || params.keys().any(|key| key != "max_tokens")
        {
            return Err(InvalidInput.into());
        }
        let cap = match params.get("max_tokens") {
            None => 0,
            Some(value) => value.as_u64().filter(|n| *n > 0).ok_or(InvalidInput)?,
        };
        for field in [FRAME, &self.model, &self.region, &self.bearer] {
            let len = u16::try_from(field.len()).map_err(|_| InvalidInput)?;
            out.write_all(&len.to_be_bytes())?;
            out.write_all(field.as_bytes())?;
        }
        out.write_all(&self.port.unwrap_or_default().to_be_bytes())?;
        out.write_all(&cap.to_be_bytes())
    }

    pub(super) fn receive(mut input: impl Read) -> std::io::Result<Self> {
        use std::io::ErrorKind::InvalidData;
        let mut field = |limit: usize| -> std::io::Result<String> {
            let mut size = [0; 2];
            input.read_exact(&mut size)?;
            let size = usize::from(u16::from_be_bytes(size));
            if size > limit {
                return Err(InvalidData.into());
            }
            let mut bytes = vec![0; size];
            input.read_exact(&mut bytes)?;
            String::from_utf8(bytes).map_err(|_| InvalidData.into())
        };
        if field(FRAME.len())? != FRAME {
            return Err(InvalidData.into());
        }
        let (model, region, key) = (field(2048)?, field(63)?, field(16384)?);
        let mut port = [0; 2];
        let mut cap = [0; 8];
        input.read_exact(&mut port)?;
        input.read_exact(&mut cap)?;
        let mut client = match u16::from_be_bytes(port) {
            0 if !region.is_empty() && region.trim() == region => Self::new(&model, &region, &key),
            #[cfg(any(test, debug_assertions))]
            port if port != 0 && region.is_empty() && key == LOCAL => Self::loopback(&model, port),
            _ => Err(Error::Invalid),
        }
        .map_err(|_| InvalidData)?;
        let cap = u64::from_be_bytes(cap);
        if cap != 0 {
            client.generation = json!({"max_tokens": cap});
        }
        Ok(client)
    }

    pub fn run_notifying(
        &self,
        handle: &Handle,
        epoch: u64,
        request: TurnRequest,
        context: Option<Value>,
        started: impl FnOnce(&Receipt),
    ) -> Result<Receipt, Error> {
        if !self.tools.is_empty() {
            return Err(Error::Invalid);
        }
        runtime::Driver::new(self, &NoTools)
            .run_notifying_for_reply(handle, epoch, request, context, started)
    }

    pub fn with_tools(mut self, tools: Vec<Value>) -> Result<Self, Error> {
        providers::prepare::check_tools(&tools)?;
        self.tools = tools.into();
        Ok(self)
    }
    pub fn with_instructions(mut self, text: &str) -> Self {
        self.instructions = text.into();
        self
    }

    pub fn with_generation_params(mut self, raw: Value) -> Result<Self, Error> {
        if !raw.is_object() { return Err(Error::Invalid); }
        self.generation = raw;
        Ok(self)
    }

    pub(super) fn request(&self) -> transport::Request {
        waing_ai::registered::bedrock_request(self.url.clone(), &self.bearer)
    }

    fn body(&self, history: &[Message]) -> Result<Value, Error> {
        let target = Target::new(API, PROVIDER, &self.model);
        let messages: Vec<_>;
        let history = if self.instructions.is_empty()
            || history.first().is_some_and(|m| m.role == "system")
        {
            history
        } else {
            let system = Message {
                role: "system".into(),
                fields: serde_json::Map::from_iter([(
                    "content".into(),
                    json!(&*self.instructions),
                )]),
            };
            messages = std::iter::once(system)
                .chain(history.iter().cloned())
                .collect();
            &messages
        };
        let mut body = prepare_for(&target, history, &self.tools)?;
        let room = target.output_limit(history, &self.tools);
        let limit = self.summary_limit.map_or(room, |cap| room.min(cap));
        let generation = waing_ai::models::providers::serialize_generation(
            PROVIDER, "bedrock_converse_stream", &self.generation, !self.tools.is_empty(),
        ).map_err(|_| Error::Invalid)?;
        let mut config = serde_json::Map::new();
        config.insert("maxTokens".into(), json!(generation.max_tokens.as_u64().map_or(limit, |value| value.min(limit))));
        if !generation.temperature.is_null() { config.insert("temperature".into(), generation.temperature); }
        if let Some(top_p) = generation.overrides.get("top_p") { config.insert("topP".into(), top_p.clone()); }
        body["inferenceConfig"] = Value::Object(config);
        Ok(body)
    }
}

impl runtime::Model for Bedrock {
    fn compaction_route(&self) -> Option<(models::Model, Arc<dyn runtime::Model + Send>)> {
        Some((summary_model(PROVIDER, &self.model), Arc::new(self.clone())))
    }

    fn stream_constrained(&self, call: runtime::Call<'_>, rules: &str) -> Response {
        self.stream_measured(call, Some(rules)).0
    }
    fn stream_measured(
        &self,
        call: runtime::Call<'_>,
        instructions: Option<&str>,
    ) -> (Response, Option<runtime::Measurements>) {
        let Some(rules) = instructions else {
            return self.measured_answer(call.history, call.abort, call.text);
        };
        let Some(instructions) = mandatory_instructions(&self.instructions, rules, call.history)
        else {
            return (refused_constraints(), None);
        };
        let mut client = self.clone();
        client.instructions = instructions;
        client.measured_answer(call.history, call.abort, call.text)
    }
    fn summarize(&self, call: &crate::compaction::Call<'_>) -> Response {
        let mut client = self.clone();
        client.summary_limit = (call.max_tokens > 0).then_some(call.max_tokens);
        client.tools = Arc::new([]);
        client.instructions = "".into();
        client.respond(&[summary_input(call)], call.cancel, &mut |_| {})
    }

    fn respond(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> Response {
        self.measured_answer(history, abort, emit).0
    }
}

impl Bedrock {
    fn measured_answer(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> (Response, Option<runtime::Measurements>) {
        let fail = |reason| {
            let mut r = Decoder::default().finish(API, PROVIDER, &self.model, abort, Some(reason));
            r.message.fields.insert("retryable".into(), json!(false));
            (r, None)
        };
        if offline() || abort.load(Ordering::SeqCst) {
            return fail("Bedrock disabled");
        }
        let Ok(mut body) = self.body(history) else {
            return fail("Invalid Bedrock request");
        };
        let window = Target::new(API, PROVIDER, &self.model).context_window();
        let room = output_room(&body, window, true).unwrap_or(0);
        if room == 0 {
            return fail("Request exceeds the context window");
        }
        let limit = &mut body["inferenceConfig"]["maxTokens"];
        *limit = json!(limit.as_u64().unwrap_or(1).min(room));
        let request = self.request();
        let mut frames = Frames::for_request(&self.model, body.get("toolConfig").is_some());
        let (verdict, _, _) = transport::post_deadline(&request, transport::Acceptance::OkOnly,
            &body.to_string(), abort, super::generation_deadline(&self.generation), &mut |bytes| {
            frames.push(bytes, abort)
        });
        match verdict {
            Verdict::Answered => {}
            Verdict::Refused { status, .. } => {
                let (mut r, _) = fail("Bedrock request refused");
                r.message.fields.insert(
                    "error_message".into(),
                    json!(transport::refusal_text(
                        Some("Bedrock"),
                        status,
                        &[],
                        &self.bearer
                    )),
                );
                r.message
                    .fields
                    .insert("retryable".into(), json!(verdict.retryable()));
                return (r, None);
            }
            _ => return fail("Bedrock stream incomplete or invalid"),
        }
        let Some(outcome) = frames.finish_measured(&self.model, abort) else {
            return fail("Bedrock stream incomplete or invalid");
        };
        let response = outcome.response;
        if response.message.fields.contains_key("error_message") {
            return fail("Invalid Bedrock response");
        }
        let text = response.message.text();
        if text.contains(self.bearer.as_ref())
            || response.message.fields["content"]
                .to_string()
                .contains(self.bearer.as_ref())
            || (self.tools.is_empty() && response.message.fields["stop_reason"] == "toolUse")
        {
            return fail("Bedrock response withheld");
        }
        if abort.load(Ordering::SeqCst)
            || (!text.is_empty()
                && !transport::contained(|| {
                    emit(&text);
                    true
                }))
        {
            return fail("Bedrock observer interrupted");
        }
        (response, Some(outcome.measured))
    }
}

pub(super) use waing_ai::aws::Frames;
#[cfg(test)]
use waing_ai::aws::crc32;

#[cfg(test)]
mod tests;
