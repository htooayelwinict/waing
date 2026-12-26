//! The one client a Bots runner is bound to. The supervisor passes the flag and the
//! private bootstrap frame. Both select a type, so neither can change the other's route.
use super::{anthropic::Anthropic, *};

#[derive(Clone)]
pub enum Client {
    OpenAi(OpenAi),
    Anthropic(Anthropic),
    Bedrock(Bedrock),
}
impl From<OpenAi> for Client {
    fn from(client: OpenAi) -> Self {
        Self::OpenAi(client)
    }
}
impl From<Anthropic> for Client {
    fn from(client: Anthropic) -> Self {
        Self::Anthropic(client)
    }
}
impl From<Bedrock> for Client {
    fn from(client: Bedrock) -> Self {
        Self::Bedrock(client)
    }
}
impl Client {
    pub fn flag(&self) -> &'static str {
        match self {
            Self::OpenAi(_) => "--openai",
            Self::Anthropic(_) => "--anthropic",
            Self::Bedrock(_) => "--bedrock",
        }
    }
    pub fn route(&self) -> String {
        match self {
            Self::OpenAi(client) => client.route(),
            Self::Anthropic(client) => client.route(),
            Self::Bedrock(client) => client.route(),
        }
    }
    /// Signed as the session owner. The OpenAI form must not change, or existing
    /// sessions would no longer open.
    pub fn identity(&self, session: &str) -> Value {
        match self {
            Self::OpenAi(client) => json!([session, "openai", client.binding()]),
            Self::Anthropic(client) => json!([session, "anthropic", client.binding()]),
            Self::Bedrock(client) => json!([session, "amazon-bedrock", client.binding()]),
        }
    }
    #[doc(hidden)]
    pub fn bootstrap(&self, out: impl Write) -> std::io::Result<()> {
        match self {
            Self::OpenAi(client) => client.bootstrap(out),
            Self::Anthropic(client) => client.bootstrap(out),
            Self::Bedrock(client) => client.bootstrap(out),
        }
    }
    /// None when the flag does not name a client.
    #[doc(hidden)]
    pub fn receive(flag: &str, input: impl Read) -> std::io::Result<Option<Self>> {
        let client = match flag {
            "--openai" => OpenAi::receive(input)?.into(),
            "--anthropic" => Anthropic::receive(input)?.into(),
            "--bedrock" => Bedrock::receive(input)?.into(),
            _ => return Ok(None),
        };
        // The runner still has one thread here, which older libcurl requires.
        transport::initialize().map_err(std::io::Error::other)?;
        Ok(Some(client))
    }
    pub fn run_notifying(
        &self,
        handle: &Handle,
        epoch: u64,
        request: TurnRequest,
        context: Option<Value>,
        started: impl FnOnce(&Receipt),
    ) -> Result<Receipt, Error> {
        match self {
            Self::OpenAi(client) => client.run_notifying(handle, epoch, request, context, started),
            Self::Anthropic(client) => {
                client.run_notifying(handle, epoch, request, context, started)
            }
            Self::Bedrock(client) => client.run_notifying(handle, epoch, request, context, started),
        }
    }
}
