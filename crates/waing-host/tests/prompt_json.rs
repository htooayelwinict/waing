//! Compact JSON pricing in context_estimate.py, separate from tail repr.
use serde_json::{Value, json};
use waing_host::{
    context::{Timing, estimate, measure},
    contracts::Message,
};

type Case = (Value, usize, usize, u64, [bool; 3]);

fn cases() -> impl Iterator<Item = Case> {
    include_str!("reference/prompt_json.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
}

fn assistant(arguments: &Value) -> Message {
    serde_json::from_value(json!({"role":"assistant","content":[
        {"type":"toolCall","id":"c","name":"t","arguments":arguments}
    ]}))
    .unwrap()
}

#[test]
fn reference_prompt_json_prices_all_four_rounding_positions() {
    for (arguments, width, tokens, _, _) in cases() {
        assert_eq!((2 + width).div_ceil(4), tokens);
        assert_eq!(estimate(&assistant(&arguments)), tokens, "{arguments}");
    }
}

#[test]
fn reference_prompt_json_preflight_below_at_and_above_trigger() {
    for (arguments, _, tokens, trigger, decisions) in cases() {
        let actual = [trigger - 1, trigger, trigger + 1].map(|target| {
            let other = "a".repeat(4 * (target as usize - tokens));
            let user = serde_json::from_value(json!({"role":"user","content":other})).unwrap();
            let total = measure("", &[user, assistant(&arguments)], &[]).total();
            Timing::new(trigger, 3).preflight(total as u64, false)
        });
        assert_eq!(actual, decisions, "{arguments}");
    }
}
