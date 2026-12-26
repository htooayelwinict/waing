use serde_json::json;
use waing_host::contracts::Usage;
use waing_host::models::*;
#[test]
fn shipped() {
    let m = catalog();
    assert_eq!(m.len(), 1424);
    let x = exact("AMAZON-BEDROCK / amazon.nova-2-lite-v1:0", &m).unwrap();
    assert_eq!((x.context_window, x.max_tokens), (1000000, 65535))
}
#[test]
fn patterns() {
    let m = [Model::new("p", "a:0"), Model::new("q", "a:0")];
    assert!(exact("a:0", &m).is_none());
    assert_eq!(
        pattern("p/a:0:high", &m).map(|v| v.thinking),
        Some(Some("high"))
    );
    assert_eq!(
        pattern("p/a:0:bad", &m).unwrap().warning.unwrap(),
        "Invalid thinking level \"bad\" in pattern \"p/a:0:bad\". Using default instead."
    )
}
#[test]
fn reviewer() {
    let a = Model::new("p", "a");
    let w = Model::new("p", "worker");
    assert_eq!(
        select(Role::Reviewer, &a, None, &[(Role::Worker, &w)], &[]).map(|m| m.id.as_str()),
        Some("worker")
    );
    assert!(select(Role::Vision, &a, None, &[], &[]).is_none())
}
#[test]
fn overrides() {
    assert_eq!(
        generation(&[
            json!({"temperature":1,"stop":["a"]}),
            json!({"temperature":0,"stop":[]})
        ]),
        json!({"temperature":0,"stop":["a"]})
    )
}
#[test]
fn tier() {
    let mut m = Model::new("p", "a");
    let u = Usage {
        cache_write: 400000,
        cache_write_1h: 400000,
        ..Default::default()
    };
    assert_eq!(m.cost(&u), None);
    m.cost=Some(serde_json::from_value(json!({"input":1,"tiers":[{"inputTokensAbove":399999,"input":3},{"inputTokensAbove":400000,"input":5}]})).unwrap());
    assert_eq!(m.cost(&u), Some(2.4))
}
#[test]
fn initial_order() {
    let m = [Model::new("demo", "a"), Model::new("openai", "gpt-5.4")];
    let selected = initial(
        &m,
        None,
        &[(&m[0], Some("high"))],
        true,
        Some(("demo", "gone")),
        None,
    )
    .unwrap();
    assert_eq!(selected.model.id, "gpt-5.4");
    assert_eq!(
        selected.warning.as_deref(),
        Some("Configured default \"demo/gone\" is unavailable; using \"openai/gpt-5.4\".")
    );
    assert_eq!(
        initial(&m, None, &[(&m[0], Some("high"))], false, None, None)
            .unwrap()
            .thinking,
        Some("high")
    );
}
use waing_host::models::providers::*;
#[test]
fn public_image() {
    let m = ImageModel::new("id", "p", "a").unwrap();
    assert_eq!(m.output, ["image"])
}
#[test]
fn record_keys() {
    assert!(!valid_catalog(
        &json!({"p":{"a":{"id":"b","provider":"p","api":"x"}}})
    ));
    assert!(valid_catalog(
        &serde_json::from_str(include_str!("../../waing-ai/src/models/builtin_models.json")).unwrap()
    ))
}
#[test]
fn aliases() {
    assert_eq!(normalize(" STEP "), "stepfun");
    assert_eq!(normalize("llama.cpp"), "custom")
}
#[test]
fn descriptors() {
    assert_eq!(providers().len(), 37);
    assert_eq!(mode("anthropic"), "anthropic_messages");
    assert_eq!(mode("unknown"), "chat_completions")
}
#[test]
fn transports() {
    assert_eq!(canonical("chat_completions"), "openai-completions");
    assert!(supported("bedrock_converse"));
    assert!(!supported("unknown"))
}
#[test]
fn profile() {
    assert_eq!(hostname("https://Example.org:123/a"), "example.org");
    assert_eq!(
        models_url("", "https://example.org/").as_deref(),
        Some("https://example.org/models")
    )
}
#[test]
fn remote_policy() {
    assert!(!allowed_url("http://example.org"));
    assert!(allowed_url("http://[::1]:123/models"));
    assert!(!allowed_url("https://user@example.org"));
    assert_eq!(model_ids(br#"{"data":[{},{"id":"x"}]}"#).unwrap(), ["x"]);
    assert!(model_ids(&vec![b' '; 2097153]).is_err())
}
#[test]
fn session_headers() {
    assert_eq!(
        identity_headers("x", "https://a.opencode.ai", "s"),
        json!({"x-opencode-client":"waing","x-opencode-session":"s"})
    );
    assert!(identity_headers("x", "https://fakeopencode.ai", "s").is_null())
}
#[test]
fn parameters() {
    let x = payload(
        "anthropic",
        "anthropic_messages",
        &json!({"temperature":2,"stop":["x"],"tool_choice":"required"}),
        true,
    )
    .unwrap();
    assert_eq!(
        x.overrides,
        json!({"stop_sequences":["x"],"tool_choice":{"type":"any"}})
    );
    assert_eq!(x.warnings, ["temperature", "tool_choice"]);
    assert!(x.temperature.is_null());
}
#[test]
fn registry() {
    assert_eq!(
        compat(
            &json!({"chatTemplateKwargs":{"a":1},"other":{"x":1}}),
            &json!({"chatTemplateKwargs":{"b":2},"other":{"y":2}})
        ),
        json!({"chatTemplateKwargs":{"a":1,"b":2},"other":{"y":2}})
    )
}
#[test]
fn publish_once() {
    let mut state = json!({});
    let mut n = 0;
    for _ in 0..2 {
        publish(&mut state, json!({"seed":2}), |_| {
            n += 1;
            Ok(())
        })
        .unwrap()
    }
    assert_eq!(n, 1);
    assert!(publish(&mut state, json!({}), |_| Err("store")).is_err());
    assert_eq!(state["seed"], 2)
}
#[test]
fn cycle() {
    assert_eq!(next_thinking("high", &["off", "high"], true), Some("off"));
    assert_eq!(next_thinking("off", &["off", "high"], false), None)
}
#[test]
fn warning_actions() {
    let p = payload(
        "anthropic",
        "anthropic_messages",
        &json!({"temperature":2,"tool_choice":"required"}),
        true,
    )
    .unwrap();
    assert_eq!(p.details[1].action, "translated");
    assert_eq!(
        p.details[1].reason,
        "Anthropic names required tool use 'any'."
    );
    assert_eq!(
        p.details[0].reason,
        "Anthropic Messages temperature must be between 0 and 1."
    )
}

// Reference diffs (25.03). reference/models.json is written by reference/models.py
// from the Python reference over the same shipped catalog. Each case reports every
// difference rather than stopping at the first.
mod reference {
    use serde_json::{Value, json};
    use std::collections::HashMap;
    use waing_host::contracts::Usage;
    use waing_host::models::providers::payload;
    use waing_host::models::*;

    fn record() -> Value {
        serde_json::from_str(include_str!("reference/models.json")).unwrap()
    }
    fn key(m: &Model) -> String {
        format!("{}/{}", m.provider, m.id)
    }
    fn report(cases: usize, diffs: Vec<String>) {
        assert!(cases > 0, "no reference cases");
        assert!(
            diffs.is_empty(),
            "reference diff: {} of {cases} cases differ from the Python reference:\n{}",
            diffs.len(),
            diffs
                .iter()
                .take(25)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    #[test]
    fn reference_catalog_exact_match_and_limits() {
        let r = record();
        let m = catalog();
        let by: HashMap<String, &Model> = m.iter().map(|v| (key(v), v)).collect();
        let rows = r["models"].as_array().unwrap();
        let mut diffs = vec![];
        if rows.len() != m.len() {
            diffs.push(format!(
                "catalog size {} vs reference {}",
                m.len(),
                rows.len()
            ));
        }
        for (row, expected) in rows.iter().zip(r["exact"].as_array().unwrap()) {
            let name = row[0].as_str().unwrap();
            let Some(model) = by.get(name) else {
                diffs.push(format!("{name}: missing from the native catalog"));
                continue;
            };
            let limits = json!([model.context_window, model.max_tokens]);
            if limits != json!([row[1], row[2]]) {
                diffs.push(format!(
                    "{name}: limits {limits} vs [{}, {}]",
                    row[1], row[2]
                ));
            }
            let spellings = [
                name.to_owned(),
                format!(" {} / {} ", model.provider.to_uppercase(), model.id),
                model.id.clone(),
            ];
            for (spelling, want) in spellings.iter().zip(expected.as_array().unwrap()) {
                let want = match want.as_str() {
                    None => None,
                    Some("=") => Some(name.to_owned()),
                    Some(other) => Some(other.to_owned()),
                };
                let got = exact(spelling, &m).map(key);
                if got != want {
                    diffs.push(format!("exact({spelling:?}): {got:?} vs {want:?}"));
                }
            }
        }
        report(rows.len(), diffs)
    }

    #[test]
    fn reference_patterns_thinking_and_warnings() {
        let r = record();
        let m = catalog();
        let cases = r["patterns"].as_array().unwrap();
        let mut diffs = vec![];
        for case in cases {
            let p = case[0].as_str().unwrap();
            let got = match pattern(p, &m) {
                Some(hit) => json!([key(hit.model), hit.thinking, hit.warning]),
                None => json!([null, null, null]),
            };
            let want = json!([case[1], case[2], case[3]]);
            if got != want {
                diffs.push(format!("pattern({p:?}): {got} vs {want}"));
            }
        }
        report(cases.len(), diffs)
    }

    #[test]
    fn reference_role_selection() {
        fn role(name: &str) -> Role {
            match name {
                "primary" => Role::Primary,
                "worker" => Role::Worker,
                "reviewer" => Role::Reviewer,
                "compression" => Role::Compression,
                "vision" => Role::Vision,
                _ => panic!("unknown role {name}"),
            }
        }

        let r = record();
        let m = catalog();
        let cases = r["roles"].as_array().unwrap();
        let mut diffs = vec![];
        for case in cases {
            let requested = role(case[0].as_str().unwrap());
            let primary = exact(case[1].as_str().unwrap(), &m).unwrap();
            let explicit = case[2].as_str().map(|name| exact(name, &m).unwrap());
            let bindings: Vec<_> = case[3]
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (role(k), exact(v.as_str().unwrap(), &m).unwrap()))
                .collect();
            let settings: Vec<_> = case[4]
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (role(k), pattern(v.as_str().unwrap(), &m).unwrap().model))
                .collect();
            let got = select(requested, primary, explicit, &bindings, &settings).map(key);
            if json!(got) != case[5] {
                diffs.push(format!("role case {case}: selected {got:?}"));
            }
        }
        report(cases.len(), diffs)
    }

    #[test]
    fn reference_custom_price_availability_and_total() {
        let usage = Usage {
            input: 100,
            ..Default::default()
        };
        let check = |m: &Model, available, total| {
            assert_eq!(m.has_price(), available, "{m:?}");
            assert_eq!(m.cost(&usage), total, "{m:?}");
        };
        check(&Model::new("custom", "unresolved"), false, None);
        for provider in ["custom", "stepfun"] {
            let selected = resolve_cli("probe", Some(provider), None, &[], |_| false)
                .unwrap()
                .unwrap();
            check(&selected.model, false, Some(0.0));
        }
        // A zero bill for these input tokens does not imply the rates are unknown.
        for (rates, available, total) in [
            (json!({"input":0}), false, 0.0),
            (json!({"input":2}), true, 0.0002),
            (json!({"output":2}), true, 0.0),
            (json!({"cacheRead":1}), true, 0.0),
            (json!({"cacheWrite":1}), true, 0.0),
            (
                json!({"tiers":[{"inputTokensAbove":1000,"input":1}]}),
                true,
                0.0,
            ),
        ] {
            let base: Model = serde_json::from_value(json!({
                "provider":"custom", "id":"base", "cost":rates, "contextWindow":32_768, "maxTokens":777
            }))
            .unwrap();
            for id in ["base", "other"] {
                let selected = resolve_cli(
                    id,
                    Some("custom"),
                    None,
                    std::slice::from_ref(&base),
                    |_| false,
                )
                .unwrap()
                .unwrap();
                assert_eq!(selected.model.id, id);
                assert_eq!(selected.model.context_window, 32_768);
                assert_eq!(selected.model.max_tokens, 777);
                check(&selected.model, available, Some(total));
            }
        }
    }

    #[test]
    fn reference_cost_and_unknown_price() {
        let r = record();
        let m = catalog();
        let by: HashMap<String, &Model> = m.iter().map(|v| (key(v), v)).collect();
        let usages: Vec<Usage> = r["usages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| Usage {
                input: u["input"].as_u64().unwrap(),
                output: u["output"].as_u64().unwrap(),
                cache_read: u["cache_read"].as_u64().unwrap(),
                cache_write: u["cache_write"].as_u64().unwrap(),
                cache_write_1h: u["cache_write_1h"].as_u64().unwrap(),
                ..Default::default()
            })
            .collect();
        let rows = r["models"].as_array().unwrap();
        let mut diffs = vec![];
        let costs = r["cost"].as_array().unwrap();
        assert_eq!(costs.len(), rows.len());
        for (row, totals) in rows.iter().zip(costs) {
            let name = row[0].as_str().unwrap();
            let model = by[name];
            assert_eq!(
                !model.has_price(),
                row[3].as_bool().unwrap(),
                "{name} unknown price"
            );
            assert_eq!(usages.len(), totals.as_array().unwrap().len());
            for (u, want) in usages.iter().zip(totals.as_array().unwrap()) {
                let want = want.as_f64().unwrap();
                match model.cost(u) {
                    Some(got) if (got - want).abs() <= 1e-9 * want.abs().max(1.0) => {}
                    got => diffs.push(format!(
                        "cost({name}): {got:?} vs {want} (reference price unknown: {})",
                        row[3]
                    )),
                }
            }
        }
        report(rows.len(), diffs)
    }

    #[test]
    fn reference_generation_payload_overrides_and_warnings() {
        let r = record();
        let reasons = r["reasons"].as_array().unwrap();
        let cases = r["payloads"].as_array().unwrap();
        let mut diffs = vec![];
        for case in cases {
            let (provider, mode) = (case[0].as_str().unwrap(), case[1].as_str().unwrap());
            let params = &r["params"][case[2].as_u64().unwrap() as usize];
            let tools = case[3].as_bool().unwrap();
            let want = json!({
                "temperature": case[4], "max_tokens": case[5], "preferences": case[6],
                "overrides": case[7],
                "warnings": case[8].as_array().unwrap().iter()
                    .map(|w| json!([w[0], w[1], reasons[w[2].as_u64().unwrap() as usize]]))
                    .collect::<Vec<_>>(),
            });
            let got = match payload(provider, mode, params, tools) {
                Ok(p) => json!({
                    "temperature": p.temperature, "max_tokens": p.max_tokens,
                    "preferences": p.preferences, "overrides": p.overrides,
                    "warnings": p.details.iter().map(|w| json!([w.param, w.action, w.reason]))
                        .collect::<Vec<_>>(),
                }),
                Err(e) => json!({"error": e}),
            };
            if got != want {
                diffs.push(format!("payload({provider}, {mode}, {params}, tools={tools}):\n  native    {got}\n  reference {want}"));
            }
        }
        report(cases.len(), diffs)
    }
}
