use crate::Usage;
use serde::Deserialize;
use serde_json::Value;
#[derive(Clone, Default, Debug, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Model {
    pub id: String,
    pub provider: String,
    pub name: String,
    pub context_window: u64,
    pub max_tokens: u64,
    pub input: Vec<String>,
    pub cost: Option<Price>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}
#[derive(Clone, Default, Debug, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Price {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub input_tokens_above: u64,
    pub tiers: Vec<Price>,
}
impl Model {
    pub fn new(provider: &str, id: &str) -> Self {
        Self {
            provider: provider.into(),
            id: id.into(),
            input: vec!["text".into()],
            ..Default::default()
        }
    }
    /// Availability depends on the rates, even when a particular usage costs zero.
    pub fn has_price(&self) -> bool {
        self.cost.as_ref().is_some_and(|p| {
            p.input != 0.0
                || p.output != 0.0
                || p.cache_read != 0.0
                || p.cache_write != 0.0
                || !p.tiers.is_empty()
        })
    }

    pub fn cost(&self, u: &Usage) -> Option<f64> {
        let p = self.cost.as_ref()?;
        let r = p
            .tiers
            .iter()
            .filter(|t| u.prompt() > t.input_tokens_above)
            .max_by_key(|t| t.input_tokens_above)
            .unwrap_or(p);
        let write = (r.cache_write * (u.cache_write as f64 - u.cache_write_1h as f64)
            + 2. * r.input * u.cache_write_1h as f64)
            / 1e6;
        Some(
            u.input as f64 / 1e6 * r.input
                + u.output as f64 / 1e6 * r.output
                + u.cache_read as f64 / 1e6 * r.cache_read
                + write,
        )
    }
}
