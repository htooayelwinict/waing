//! Tool arguments are coerced and validated by the tool's JSON schema, as
//! `waing/ai/validation.py` does, before any hook or policy sees the call.
use serde_json::{Value, json};
use std::sync::{Mutex, atomic::AtomicBool};
use waing_host::{contracts::*, r#loop::*, runtime, validation};

fn record() -> Value {
    serde_json::from_str(include_str!("reference/validation.json")).unwrap()
}
/// Every case of one group that answers differently from the reference.
fn differences(group: &str) -> Vec<String> {
    let record = record();
    let cases = record[group].as_array().unwrap();
    assert!(!cases.is_empty(), "no reference cases in {group}");
    cases
        .iter()
        .filter_map(|case| {
            let got = match validation::arguments(
                case["tool"].as_str().unwrap(),
                &case["schema"],
                &case["arguments"],
            ) {
                Ok(coerced) => json!({"ok":coerced}),
                Err(text) => json!({"error":text}),
            };
            (got != case["answer"]).then(|| {
                format!(
                    "{}\n  native:    {got}\n  reference: {}",
                    case["name"], case["answer"]
                )
            })
        })
        .collect()
}

// tests/test_ai_validation.py:23, :42, :63, :76, :100, :117 and :219, and
// every keyword the native validator enforces.
#[test]
fn arguments_match_the_reference() {
    let diffs = differences("cases");
    assert!(diffs.is_empty(), "{}", diffs.join("\n"));
}
// The reference echoes the arguments in the order the model wrote them.
#[test]
fn arguments_keep_the_order_the_model_wrote() {
    let diffs = differences("order");
    assert!(diffs.is_empty(), "{}", diffs.join("\n"));
}
#[test]
fn pattern_keywords_match_the_reference() {
    let diffs = differences("pending");
    assert!(diffs.is_empty(), "{}", diffs.join("\n"));
}

#[test]
fn pattern_search_uses_python_regex_matching() {
    let schema = json!({"properties": {"value": {"pattern": r"(?P<word>\w+)-(?P=word)$"}}});
    let args = json!({"value": "prefix: café-café\n"});
    assert_eq!(validation::arguments("check", &schema, &args), Ok(args));
    let args = json!({"value": "prefix: café-no\n"});
    assert_eq!(
        validation::arguments("check", &schema, &args).unwrap_err(),
        concat!(
            "Validation failed for tool \"check\":\n",
            "  - check.value: 'prefix: café-no\\n' does not match '(?P<word>\\\\w+)-(?P=word)$'\n\n",
            "Received arguments:\n{\n  \"value\": \"prefix: café-no\\n\"\n}",
        )
    );
}

#[test]
fn pattern_python_strict_end_anchor() {
    let schema = json!({"properties": {"value": {"pattern": r"x\Z"}}});
    let args = json!({"value":"x"});
    assert_eq!(validation::arguments("check", &schema, &args), Ok(args));
    assert_eq!(
        validation::arguments("check", &schema, &json!({"value":"x\n"})),
        Err(concat!(
            "Validation failed for tool \"check\":\n  - check.value: 'x\\n' does not match 'x\\\\Z'",
            "\n\nReceived arguments:\n{\n  \"value\": \"x\\n\"\n}",
        ).into()),
    );

    for (pattern, text) in [(r"x\\Z", r"x\Z"), (r"[\\Z]+\Z", r"\Z"), (r"x$", "x\n")] {
        let schema = json!({"properties": {"value": {"pattern": pattern}}});
        let args = json!({"value": text});
        assert_eq!(validation::arguments("check", &schema, &args), Ok(args));
    }
}

#[test]
fn pattern_python_additional_items_admission_follows_schema_draft() {
    for draft in [None, Some("https://json-schema.org/draft/2020-12/schema")] {
        let mut schema = json!({"properties": {"value": {"additionalItems": {"pattern": "["}}}});
        if let Some(draft) = draft {
            schema["$schema"] = json!(draft);
        }
        let args = json!({"value":[]});
        assert_eq!(validation::arguments("check", &schema, &args), Ok(args));
    }
    let legacy = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "properties": {"value": {"additionalItems": {"pattern": "["}}},
    });
    assert_eq!(
        validation::arguments("check", &legacy, &json!({"value":[]})),
        Err("invalid schema for tool check: '[' is not a 'regex'".into()),
    );
}

#[test]
fn pattern_python_ascii_mode_matches_the_reference() {
    let schema = json!({"properties": {"value": {"pattern": r"(?a)^\w+$"}}});
    let args = json!({"value":"word_09"});
    assert_eq!(validation::arguments("check", &schema, &args), Ok(args));
    assert_eq!(
        validation::arguments("check", &schema, &json!({"value":"café"})),
        Err(concat!(
            "Validation failed for tool \"check\":\n  - check.value: 'café' does not match '(?a)^\\\\w+$'",
            "\n\nReceived arguments:\n{\n  \"value\": \"café\"\n}",
        ).into()),
    );

    for (pattern, text) in [(r"(?ai)^[A-Z]+$", "k"), (r"(?a)^.$", "é"), (r"(?a)^\w+(?u:\w)$", "wordé")] {
        let schema = json!({"properties": {"value": {"pattern": pattern}}});
        let args = json!({"value": text});
        assert_eq!(validation::arguments("check", &schema, &args), Ok(args));
    }
}

#[test]
fn pattern_properties_apply_every_matching_schema_at_the_nested_path() {
    let schema = json!({"properties": {"rows": {"type": "array", "items": {
        "properties": {"x-id": {"type": "integer", "minimum": 1}},
        "patternProperties": {"^x-": {"minimum": 3}, "id$": {"maximum": 5}},
        "additionalProperties": false,
    }}}});
    assert_eq!(
        validation::arguments("check", &schema, &json!({"rows": [{"x-id": "4"}]})),
        Ok(json!({"rows": [{"x-id": 4}]})),
    );
    for (value, problem) in [
        ("2", "2 is less than the minimum of 3"),
        ("6", "6 is greater than the maximum of 5"),
        ("0", "0 is less than the minimum of 1"),
    ] {
        let args = json!({"rows": [{"x-id": value}]});
        let expected = format!(
            "Validation failed for tool \"check\":\n  - check.rows[0].x-id: {problem}\n\nReceived arguments:\n{}",
            serde_json::to_string_pretty(&args).unwrap(),
        );
        assert_eq!(validation::arguments("check", &schema, &args), Err(expected));
    }
}

#[test]
fn pattern_properties_report_sorted_unmatched_keys_and_patterns() {
    let schema = json!({
        "properties": {"named": {}},
        "patternProperties": {"^z": {}, "mid": {}},
        "additionalProperties": false,
    });
    for (args, problem) in [
        (json!({"amidst": 1, "z1": 2, "named": 3, "bad": 4}),
            "'bad' does not match any of the regexes: '^z', 'mid'"),
        (json!({"z-last": 1, "wrong": 2, "bad": 3}),
            "'bad', 'wrong' do not match any of the regexes: '^z', 'mid'"),
    ] {
        let expected = format!(
            "Validation failed for tool \"check\":\n  - check: {problem}\n\nReceived arguments:\n{}",
            serde_json::to_string_pretty(&args).unwrap(),
        );
        assert_eq!(validation::arguments("check", &schema, &args), Err(expected));
    }
}

#[test]
fn pattern_properties_additional_keys_follow_the_reference_regex_union() {
    for (patterns, args, problem) in [
        (json!({"": {}}), json!({"x": 3}), "'x' does not match any of the regexes: ''"),
        (json!({r"^a(.)$": {}, r"^b(.)\1$": {}}), json!({"bxx": 3}),
            "'bxx' does not match any of the regexes: '^a(.)$', '^b(.)\\\\1$'"),
    ] {
        let schema = json!({"patternProperties": patterns, "additionalProperties": false});
        let expected = format!(
            "Validation failed for tool \"check\":\n  - check: {problem}\n\nReceived arguments:\n{}",
            serde_json::to_string_pretty(&args).unwrap(),
        );
        assert_eq!(validation::arguments("check", &schema, &args), Err(expected));
    }
}

#[test]
fn pattern_properties_do_not_change_coercion() {
    let schema = json!({"type":"object",
        "patternProperties": {"^x": {"type":"integer", "minimum": 2}},
        "additionalProperties": {"type":"integer", "maximum": 1},
    });
    assert_eq!(
        validation::arguments("check", &schema, &json!({"x1":"3", "other":"1"})),
        Ok(json!({"x1":3, "other":1})),
    );
    assert_eq!(
        validation::arguments("check", &schema, &json!({"x1":"3", "other":"2"})),
        Err(concat!(
            "Validation failed for tool \"check\":\n  - check.other: 2 is greater than the maximum of 1",
            "\n\nReceived arguments:\n{\n  \"x1\": \"3\",\n  \"other\": \"2\"\n}",
        ).into()),
    );
    let schema = json!({"patternProperties": {"^x": {"type":"integer"}}});
    assert_eq!(
        validation::arguments("check", &schema, &json!({"x1":"3"})),
        Err(concat!(
            "Validation failed for tool \"check\":\n  - check.x1: expected integer",
            "\n\nReceived arguments:\n{\n  \"x1\": \"3\"\n}",
        ).into()),
    );
}

#[test]
fn pattern_properties_false_schema_reports_the_container() {
    let schema = json!({"properties": {"row": {"patternProperties": {"^x": false}}}});
    assert_eq!(
        validation::arguments("check", &schema, &json!({"row":{"x1":3}})),
        Err(concat!(
            "Validation failed for tool \"check\":\n  - check.row: False schema does not allow 3",
            "\n\nReceived arguments:\n{\n  \"row\": {\n    \"x1\": 3\n  }\n}",
        ).into()),
    );
}

#[test]
fn pattern_invalid_regex_reports_a_schema_error_even_if_the_property_is_missing() {
    for schema in [
        json!({"properties": {"unused": {"pattern": "["}}}),
        json!({"patternProperties": {"[": {}}}),
    ] {
        assert_eq!(
            validation::arguments("check", &schema, &json!({})),
            Err("invalid schema for tool check: '[' is not a 'regex'".into()),
        );
    }
}
// The reference deep-copies before it coerces (test_ai_validation.py:76).
#[test]
fn the_original_arguments_are_not_changed() {
    let record = record();
    let case = &record["cases"][0];
    let before = case["arguments"].clone();
    let coerced = validation::arguments("read", &case["schema"], &case["arguments"]).unwrap();
    assert_eq!(case["arguments"], before);
    assert_eq!(
        coerced,
        json!({"limit":100,"offset":3,"path":"src/file.py"})
    );
}

fn message(role: &str, content: Value, stop: Option<&str>) -> Message {
    let mut m: Message = serde_json::from_value(json!({"role":role,"content":content})).unwrap();
    if let Some(stop) = stop {
        m.fields.insert("stop_reason".into(), json!(stop));
    }
    m
}
/// One tool call, then a plain answer. `validate` stands for the tool's schema.
#[derive(Default)]
struct Checked {
    unknown: bool,
    order: Mutex<Vec<String>>,
    executed: Mutex<Vec<Value>>,
}
impl Checked {
    fn note(&self, step: &str) {
        self.order.lock().unwrap().push(step.into());
    }
}
impl Callbacks for Checked {
    fn offered(&self, _: &Value) -> Result<(), String> {
        self.note("offered");
        if self.unknown {
            Err("Tool take not found".into())
        } else {
            Ok(())
        }
    }
    fn validate(&self, call: &mut Value) -> Result<(), String> {
        self.note("validate");
        let schema =
            json!({"type":"object","properties":{"count":{"type":"integer"}},"required":["count"]});
        call["arguments"] = validation::arguments("take", &schema, &call["arguments"])?;
        Ok(())
    }
    fn before_tool_call(&self, _: &str, _: &str, arguments: &mut Value) -> Result<(), String> {
        self.note(&format!("before {arguments}"));
        Ok(())
    }
    fn respond(&self, history: &[Message]) -> Response {
        let first = history.last().is_some_and(|m| m.role == "user");
        let message = if first {
            let arguments = match history[0].text().as_str() {
                "missing" => json!({}),
                "null" => Value::Null,
                _ => json!({"count":"42.0"}),
            };
            message(
                "assistant",
                json!([{"type":"toolCall","name":"take","id":"call_1","arguments":arguments}]),
                Some("toolUse"),
            )
        } else {
            message(
                "assistant",
                json!([{"type":"text","text":"done"}]),
                Some("stop"),
            )
        };
        Response {
            message,
            events: vec!["start", "done"],
        }
    }
    fn authorize(&self, call: &Value) -> Result<(), String> {
        self.note(&format!("authorize {}", call["arguments"]));
        Ok(())
    }
    fn execute(&self, call: &Value, _: &AtomicBool) -> ToolResult {
        self.executed
            .lock()
            .unwrap()
            .push(call["arguments"].clone());
        ToolResult::Success {
            text: "ok".into(),
            terminate: false,
        }
    }
}
fn run(callbacks: &Checked, text: &str) -> TurnOutcome {
    let mut state = SessionState::new(callbacks);
    run_turn(
        &mut state,
        TurnRequest {
            operation: OperationId::new("fixture").unwrap(),
            turn: Turn::Prompt {
                text: text.into(),
                images: vec![],
            },
        },
    )
    .unwrap()
}
fn end(outcome: &TurnOutcome) -> &LoopEvent {
    outcome
        .events
        .iter()
        .find(|e| e.kind == "tool_execution_end")
        .unwrap()
}

// agent_loop.py:720-751: the hook, the policy and the tool get the coerced
// copy, and the model's own message keeps what it wrote.
#[test]
fn the_tool_runs_with_the_coerced_arguments() {
    let callbacks = Checked::default();
    let outcome = run(&callbacks, "coerce");
    assert_eq!(*callbacks.executed.lock().unwrap(), [json!({"count":42})]);
    assert_eq!(
        *callbacks.order.lock().unwrap(),
        [
            "offered",
            "validate",
            r#"before {"count":42}"#,
            r#"authorize {"count":42}"#
        ]
    );
    assert_eq!(
        outcome.messages[1].fields["content"][0]["arguments"],
        json!({"count":"42.0"})
    );
    assert_eq!(end(&outcome).reason, None);
}
// agent_loop.py:752-758: invalid arguments end the call before the hook and
// the policy, with the validator's text and the reason invalid_arguments.
#[test]
fn invalid_arguments_end_the_call_before_the_hook_and_the_policy() {
    let callbacks = Checked::default();
    let outcome = run(&callbacks, "missing");
    assert!(callbacks.executed.lock().unwrap().is_empty());
    assert_eq!(*callbacks.order.lock().unwrap(), ["offered", "validate"]);
    let result = &outcome.messages[2];
    assert_eq!(result.role, "toolResult");
    assert_eq!(result.fields["is_error"], true);
    assert_eq!(
        result.text(),
        "Validation failed for tool \"take\":\n  - take: missing required property 'count'\n\nReceived arguments:\n{}"
    );
    assert_eq!(end(&outcome).reason, Some("invalid_arguments"));
}
// validation.py:43-45: missing arguments are an empty object, so the schema
// answers, not the loop's own identity check.
#[test]
fn missing_arguments_are_validated_as_an_empty_object() {
    let callbacks = Checked::default();
    let outcome = run(&callbacks, "null");
    assert_eq!(
        outcome.messages[2].text(),
        "Validation failed for tool \"take\":\n  - take: missing required property 'count'\n\nReceived arguments:\nnull"
    );
    assert_eq!(end(&outcome).reason, Some("invalid_arguments"));
}
// agent_loop.py:712-719: an unknown tool is answered before its arguments are read.
#[test]
fn an_unknown_tool_is_answered_before_validation() {
    let callbacks = Checked {
        unknown: true,
        ..Default::default()
    };
    let outcome = run(&callbacks, "missing");
    assert_eq!(*callbacks.order.lock().unwrap(), ["offered"]);
    assert_eq!(end(&outcome).reason, Some("unknown_tool"));
}

#[cfg(unix)]
mod local {
    use super::*;
    use waing_host::policy::{Effect, LocalTools, Mode, Policy};

    fn handle() -> Handle {
        let owner = Owner::open(Config {
            version: (1, 0),
            principal: "local".into(),
            policy_revision: 1,
            required: vec![],
        })
        .unwrap();
        owner
            .session(SessionSpec::Create(SessionKey {
                id: SessionId::new("test").unwrap(),
                generation: 1,
            }))
            .unwrap()
    }
    /// The tool result of one `/tool` prompt on the built-in tools.
    fn result(root: &std::path::Path, text: &str) -> Value {
        let h = handle();
        let tools = LocalTools::new(
            root,
            Policy::new(Mode::Enforce, [Effect::Read, Effect::Write]),
        )
        .unwrap();
        let driver = runtime::Driver::new(&runtime::LocalModel, &tools);
        let request = TurnRequest {
            operation: OperationId::new("op").unwrap(),
            turn: Turn::Prompt {
                text: text.into(),
                images: vec![],
            },
        };
        driver.run(&h, 1, request, None).unwrap();
        let OperationState::Terminal { result, .. } =
            h.lookup(OperationId::new("op").unwrap()).unwrap()
        else {
            panic!()
        };
        let trace: Value = serde_json::from_str(&result).unwrap();
        trace["transcript"][2].clone()
    }
    fn lines(root: &std::path::Path) {
        let text: String = (1..=8).map(|n| format!("line {n}\n")).collect();
        std::fs::write(root.join("a.txt"), text).unwrap();
    }

    // Acceptance 3 and the audit's row L11: `offset:"5"` reads from line 5.
    #[test]
    fn read_with_a_string_offset_starts_at_that_line() {
        let root = tempfile::tempdir().unwrap();
        lines(root.path());
        let got = result(
            root.path(),
            r#"/tool read {"path":"a.txt","offset":"5","limit":"2.0"}"#,
        );
        assert_eq!(got["is_error"], false, "{got}");
        let text = got["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("line 5\nline 6"), "{text}");
        assert!(!text.contains("line 7\n"), "{text}");
    }
    // Acceptance 3: a missing required argument gets the reference's text.
    #[test]
    fn read_without_a_path_gets_the_validation_text() {
        let root = tempfile::tempdir().unwrap();
        lines(root.path());
        let got = result(root.path(), r#"/tool read {"offset":5}"#);
        assert_eq!(got["is_error"], true);
        assert_eq!(
            got["content"][0]["text"],
            "Validation failed for tool \"read\":\n  - read: missing required property 'path'\n\nReceived arguments:\n{\n  \"offset\": 5\n}"
        );
    }
    // edit.py:64-86 runs before validation: the legacy single replacement is
    // reshaped into `edits`, so the schema accepts it.
    #[test]
    fn edit_with_a_legacy_replacement_is_prepared_before_validation() {
        let root = tempfile::tempdir().unwrap();
        lines(root.path());
        let got = result(
            root.path(),
            r#"/tool edit {"path":"a.txt","oldText":"line 2","newText":"second"}"#,
        );
        assert_eq!(got["is_error"], false, "{got}");
        let text = std::fs::read_to_string(root.path().join("a.txt")).unwrap();
        assert!(text.starts_with("line 1\nsecond\nline 3"), "{text}");
    }
    // The shell's own definition is validated too: its command is required.
    #[test]
    fn bash_without_a_command_gets_the_validation_text() {
        let root = tempfile::tempdir().unwrap();
        let tools = LocalTools::new(root.path(), Policy::new(Mode::Disabled, []))
            .unwrap()
            .with_shell();
        let mut call = json!({"name":"bash","id":"c1","arguments":{"timeout":"5"}});
        let refused = runtime::Tools::validate(&tools, &mut call).unwrap_err();
        assert!(
            refused.starts_with("Validation failed for tool \"bash\":\n  - bash: missing required property 'command'"),
            "{refused}"
        );
        let mut call =
            json!({"name":"bash","id":"c1","arguments":{"command":"true","timeout":"5"}});
        runtime::Tools::validate(&tools, &mut call).unwrap();
        assert_eq!(call["arguments"], json!({"command":"true","timeout":5}));
    }
}

// Typed role output is validated as returned, unlike ordinary tool inputs
// (subagent_results.py:109-141). Both submission modes use the same schema.
#[test]
fn typed_results_never_coerce_or_expand_the_grant() {
    let schema = json!({
        "type":"object", "required":["count"], "additionalProperties":false,
        "properties":{"count":{"type":"integer"},"notes":{"type":"array","items":{"type":"string"}}}
    });
    let contract = validation::ResultSchema::new(&schema).unwrap();
    assert_eq!(contract.schema(), &schema);
    let validate = |value: Value| contract.validate(&value).is_ok();
    assert!(validate(json!({"count":7,"notes":["ok"]})));
    for value in [
        json!({"count":"7"}),
        json!({"count":false}),
        json!({"count":null}),
        json!({"count":2,"notes":[4]}),
        json!({"count":0,"extra":1}),
        json!({}),
    ] {
        assert!(!validate(value.clone()), "accepted {value}");
    }
    // Existing ordinary tool callers retain coercion.
    assert_eq!(
        validation::arguments("tool", &schema, &json!({"count":"7"})).unwrap(),
        json!({"count":7})
    );
}

#[test]
fn typed_schemas_refuse_unsupported_or_malformed_rules_before_execution() {
    for rule in [
        json!({"pattern":"["}),
        json!({"$ref":"#/$defs/missing"}),
        json!({"type":"bogus"}),
        json!({"properties":[]}),
        json!({"required":["a","a"]}),
        json!({"required":[42]}),
        json!({"items":42}),
        json!({"minLength":-1}),
        json!({"additionalProperties":null}),
        json!({"items":{"properties":{"nested":{"unevaluatedProperties":0}}}}),
    ] {
        let schema = json!({"type":"object","properties":{"optional":rule}});
        assert_eq!(
            validation::ResultSchema::new(&schema),
            Err(validation::ResultError::UnsupportedSchema),
            "accepted {schema}"
        );
    }
}

#[test]
fn typed_schema_bounds_and_scalar_results() {
    use validation::{ResultError, ResultSchema};
    let schema = ResultSchema::new(&json!({"type":"string","minLength":1,"maxLength":1})).unwrap();
    assert_eq!(schema.validate(&json!("🌷")), Ok(()));
    assert_eq!(schema.validate(&json!("")), Err(ResultError::InvalidResult));
    assert_eq!(
        schema.validate(&json!("ab")),
        Err(ResultError::InvalidResult)
    );
    let array = ResultSchema::new(
        &json!({"type":"array","minItems":1,"maxItems":1,"items":{"type":"boolean"}}),
    )
    .unwrap();
    assert_eq!(array.validate(&json!([true])), Ok(()));
    for bad in [json!([]), json!([1]), json!([true, false])] {
        assert_eq!(array.validate(&bad), Err(ResultError::InvalidResult));
    }
    let mut nested = json!({});
    for _ in 1..32 {
        nested = json!({"items":nested});
    }
    assert!(ResultSchema::new(&nested).is_ok());
    assert_eq!(
        ResultSchema::new(&json!({"items":nested})),
        Err(ResultError::UnsupportedSchema)
    );
    for bad in [json!(true), json!({"description":"a".repeat(65536)})] {
        assert_eq!(ResultSchema::new(&bad), Err(ResultError::UnsupportedSchema));
    }
}

// Captured with agent_roles._validated_schema and both result error functions
// in subagent_results.py:109-138. See test_subagent_structured_results.py:115.
#[test]
fn typed_role_verdict_constraints_match_both_python_result_modes() {
    use validation::{ResultError, ResultSchema};
    let schema = json!({
        "type":"object","minProperties":1,"maxProperties":2,
        "properties":{"verdict":{"enum":["pass","fail"]},
            "reason":{"type":["string","null"]},"approved":{"const":true}}
    });
    let contract = ResultSchema::new(&schema).unwrap();
    for (value, valid) in [
        (json!({}), false),
        (json!({"verdict":"pass"}), true),
        (json!({"verdict":"fail","reason":null}), true),
        (json!({"approved":1}), false),
        (json!({"approved":true}), true),
        (json!({"reason":3}), false),
        (json!({"verdict":"PASS"}), false),
        (json!({"verdict":"pass","reason":"","approved":true}), false),
    ] {
        assert_eq!(contract.validate(&value).is_ok(), valid, "{value}");
    }
    for bad in [
        json!({"type":[]}),
        json!({"type":["string","string"]}),
        json!({"type":["bogus","null"]}),
        json!({"type":["string",1]}),
        json!({"minProperties":-1}),
        json!({"maxProperties":true}),
        json!({"enum":"pass"}),
        json!({"$schema":"https://example.invalid/schema"}),
    ] {
        assert_eq!(
            ResultSchema::new(&bad),
            Err(ResultError::UnsupportedSchema),
            "{bad}"
        );
    }
    for key in ["type", "enum"] {
        let mut rule = json!({key:["string","null"]});
        for _ in 1..32 {
            rule = json!({"items":rule});
        }
        assert_eq!(
            ResultSchema::new(&rule),
            Err(ResultError::UnsupportedSchema)
        );
    }
    // The comma space in enum counts toward the Python byte limit.
    let long = json!({"enum":["x".repeat(65518),"y"]});
    assert_eq!(
        ResultSchema::new(&long),
        Err(ResultError::UnsupportedSchema)
    );
}

// Python agent_roles.py:233-255 admission and subagent_results.py:109-138
// output decisions. Tool-call roles separately forbid reference keywords.
#[test]
fn ordinary_role_draft_matches_python_admission_and_output() {
    let cases: Value = serde_json::from_str(include_str!("reference/role-draft.json")).unwrap();
    for case in cases.as_array().unwrap() {
        let schema = &case["schema"];
        let result = validation::ResultSchema::new(schema);
        assert_eq!(result.is_ok(), case["valid"].as_bool().unwrap(), "admission for {schema}");
        if let Ok(contract) = result {
            assert_eq!(contract.schema(), schema);
            for pair in case["outputs"].as_array().unwrap() {
                assert_eq!(contract.validate(&pair[0]).is_ok(), pair[1].as_bool().unwrap(), "{schema} on {}", pair[0]);
            }
        }
    }
}

#[test]
fn ordinary_role_draft_refuses_unresolved_and_external_references() {
    for reference in ["#/$defs/missing", "file:///nonexistent.json", "https://example.invalid/schema"] {
        let schema = json!({"properties":{"optional":{"$ref":reference}}});
        assert_eq!(validation::ResultSchema::new(&schema), Err(validation::ResultError::UnsupportedSchema));
    }
}

// agent_roles.py:237-242, json.dumps(..., ensure_ascii=False, sort_keys=True).
#[test]
fn ordinary_role_draft_counts_python_float_spelling_in_utf8_bytes() {
    for (spelling, padding) in [("1e-07", 65499), ("1e-05", 65499), ("1e+16", 65499), ("0.0001", 65498)] {
        for prefix in ["", "🌷"] {
            for extra in [0, 1] {
                let description = format!("{prefix}{}", "x".repeat(padding - prefix.len() + extra));
                let encoded = format!(r#"{{"description": "{description}", "minimum": {spelling}}}"#);
                assert_eq!(encoded.len(), 65536 + extra);
                let schema: Value = serde_json::from_str(&encoded).unwrap();
                assert_eq!(
                    validation::ResultSchema::new(&schema).is_ok(),
                    extra == 0,
                    "{spelling} {prefix:?} at {} bytes", encoded.len()
                );
            }
        }
    }
}
