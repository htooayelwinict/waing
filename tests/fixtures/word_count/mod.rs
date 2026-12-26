//! One trusted factory shared by the external consumer and all host fixtures.
use waing_extensions::{
    Capability, Context, Error, Manifest, Plugin, Registry, Tool, Value, json,
};

pub fn manifest() -> Manifest {
    Manifest {
        id: "sample".into(),
        version: "1.0.0".into(),
        contract: 1,
        tools: vec![Tool {
            name: "sample_words".into(),
            description: "Count words separated by whitespace".into(),
            input: json!({"type":"object","properties":{"text":{"type":"string"}},
                         "required":["text"],"additionalProperties":false}),
            output: json!({"type":"integer","minimum":0}),
            capabilities: vec![Capability::Compute, Capability::Progress],
            sequential: false,
            max_bytes: 4096,
        }],
    }
}

pub fn register(registry: &mut Registry) -> Result<(), Error> {
    registry.register(manifest(), || Ok(Box::new(Words)))
}

struct Words;
impl Plugin for Words {
    fn invoke(&self, ctx: &mut Context<'_>, input: &Value) -> Result<Value, Error> {
        ctx.progress("counting")?;
        Ok(json!(
            input["text"]
                .as_str()
                .ok_or(Error::Input)?
                .split_whitespace()
                .count()
        ))
    }
}
