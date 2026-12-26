use serde_json::json;
use waing_host::context::*;
#[test]
fn bands() {
    for (n, t) in [
        (1000, 850),
        (64000, 54400),
        (128000, 96000),
        (512000, 256000),
    ] {
        assert_eq!(Policy::new(n).budget().map(|b| b.trigger), Some(t))
    }
    assert!(Policy::new(0).budget().is_none())
}
#[test]
fn auxiliary() {
    let mut p = Policy::new(512000);
    p.summarizer = 32000;
    p.summary_output = 2000;
    assert_eq!(
        p.budget().map(|b| (b.trigger, b.tail, b.summary_max)),
        Some((25904, 5180, 10000))
    )
}
#[test]
fn trigger() {
    assert_eq!(
        [849, 850, 851].map(|n| should_compress(n, 850, false, 0)),
        [false, true, true]
    );
    assert!(!should_compress(850, 850, false, 2));
    assert!(!should_compress(850, 850, true, 0))
}
#[test]
fn images() {
    assert_eq!(estimate(&serde_json::from_value(json!({"role":"user","content":[{"type":"text","text":"雪🙂"},{"type":"image","data":"AA==","mime_type":"image/png"}]})).unwrap()),1201)
}
#[test]
fn split() {
    use Kind::*;
    let rows = [User, Calls, Result, User].map(|k| (k, 10));
    assert_eq!(tail_start(&rows, 0, 170, 3, false, false), 1);
    assert_eq!(align(&rows, 2), 1)
}
#[test]
fn overflow() {
    assert!(is_overflow(
        "input token count of 200000 exceeds the maximum"
    ));
    assert!(is_overflow("context_length_exceeded"));
    assert!(!is_overflow("rate limit: too many tokens"));
    assert!(!is_overflow(
        "max_tokens exceeds the context window available_tokens: 10000"
    ))
}
#[test]
fn observed() {
    let m:Vec<waing_host::contracts::Message>=serde_json::from_value(json!([{"role":"assistant","stop_reason":"stop","timestamp":10,"usage":{"input":2000,"output":7000},"content":[]},{"role":"toolResult","timestamp":11,"content":[],"added_tool_names":["read"]}])).unwrap();
    let a = measure(
        "system",
        &m,
        &[json!({"name":"read"}), json!({"name":"old"})],
    );
    assert_eq!((a.usage, a.tools, a.total()), (2000, 5, 2005))
}
#[test]
fn image_data() {
    let v = json!({"data":[{"b64_json":"YQ=="}]});
    assert_eq!(
        parse_images(&v, 1).unwrap()[0].data.as_deref(),
        Some(&b"a"[..])
    );
    assert_eq!(parse_images(&v, 0).unwrap_err(), "response_too_large");
    assert_eq!(
        parse_images(&json!({"data":[{"b64_json":"!"}]}), 10).unwrap_err(),
        "response"
    )
}
#[test]
fn kept_entry() {
    let rows = [(Kind::User, 1); 3];
    let (n, id) = boundary(&rows, &["a", "b", "c"], 170, 3, false);
    assert_eq!((n, id), (1, "b"));
    assert_eq!(boundary(&rows, &[], 170, 3, false).1, "")
}
#[test]
fn compression_feedback() {
    let v = feedback(&[1, 2, 3], &[1], 1000, 1200);
    assert_eq!(v["headline"], "Compressed: 3 → 1 messages");
    assert_eq!(
        v["token_line"],
        "Approx request size: ~1,000 → ~1,200 tokens"
    );
    assert!(v["note"].is_string());
    assert_eq!(feedback(&[1], &[1], 10, 10)["noop"], true)
}
#[test]
fn waiting() {
    let mut t = Timing::new(75000, 2);
    t.compressed(80000);
    assert!(!t.preflight(90000, false));
    assert!(!t.response(-1, false));
    assert!(t.preflight(90000, false))
}
#[test]
fn noisy_estimate() {
    let mut t = Timing::new(75000, 2);
    t.compressed(80000);
    t.response(5000, false);
    assert!(!t.preflight(81000, false));
    assert!(!t.preflight(85000, false));
    assert!(t.preflight(90000, false))
}
#[test]
fn ineffective() {
    let mut t = Timing::new(75000, 2);
    t.compressed(80000);
    assert!(t.response(80000, false));
    t.compressed(80000);
    assert!(!t.response(80000, false));
    t.response(20, false);
    assert!(t.response(90000, false))
}
/// `waing/app.py:888-892`: an error answer reopens preflight, and the next
/// real usage still counts against the compaction that came before it.
#[test]
fn an_error_answer_reopens_preflight_and_keeps_the_verdict() {
    let mut t = Timing::new(75000, 2);
    t.compressed(80000);
    assert!(!t.preflight(90000, false));
    t.failed();
    assert!(t.preflight(90000, false));
    // First strike: this usage judges the compaction before the error.
    assert!(t.response(80000, false));
    t.compressed(80000);
    // Second strike: automatic compaction stops.
    assert!(!t.response(80000, false));
}
#[test]
fn overflow_limit() {
    let mut t = Timing::new(75000, 2);
    assert!(t.try_overflow());
    assert!(t.try_overflow());
    assert!(!t.try_overflow());
    t.reset_overflow();
    assert!(t.try_overflow())
}

// Reference diffs (25.04). reference/context.json is written by reference/context.py
// from the Python reference. Each case reports every difference.
mod reference {
    use serde_json::{Value, json};
    use waing_host::context::*;

    fn record() -> Value {
        serde_json::from_str(include_str!("reference/context.json")).unwrap()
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
    fn reference_budget_trigger_tail_and_summary() {
        let r = record();
        let cases = r["budgets"].as_array().unwrap();
        let mut diffs = vec![];
        for c in cases {
            let mut p = Policy::new(c[0].as_u64().unwrap());
            p.output = c[1].as_u64().unwrap();
            p.threshold = c[2].as_f64().unwrap();
            p.summarizer = c[3].as_u64().unwrap();
            p.summary_output = c[4].as_u64().unwrap();
            p.summary_ratio = c[5].as_f64().unwrap();
            let got = p.budget().map(|b| {
                json!([
                    b.trigger,
                    b.tail,
                    b.summary_max,
                    b.effective,
                    b.soft_ceiling,
                    b.ratio,
                    b.reason
                ])
            });
            let want = json!(c.as_array().unwrap()[6..]);
            if got.as_ref() != Some(&want) {
                diffs.push(format!(
                    "budget{}: {got:?} vs {want}",
                    json!(c.as_array().unwrap()[..6])
                ));
            }
        }
        report(cases.len(), diffs)
    }

    #[test]
    fn reference_overflow_classification() {
        check_overflow("overflow");
    }

    #[test]
    fn reference_overflow_edges() {
        check_overflow("overflow_edges");
    }

    // The output-cap parser and the overflow test must split the same texts
    // the same way: an output-cap error is never a context overflow.
    #[test]
    fn reference_output_caps() {
        let r: Value = serde_json::from_str(include_str!("reference/output_caps.json")).unwrap();
        let cases = r["cases"].as_array().unwrap();
        let mut diffs = vec![];
        for c in cases {
            let text = c[0].as_str().unwrap();
            let got = available_output(text);
            if got != c[1].as_u64() {
                diffs.push(format!("available_output({text:?}): {got:?} vs {}", c[1]));
            }
            let want = c[2].as_bool().unwrap();
            if is_overflow(text) != want {
                diffs.push(format!("is_overflow({text:?}): {} vs {want}", !want));
            }
        }
        report(cases.len(), diffs)
    }

    fn check_overflow(key: &str) {
        let r = record();
        let cases = r[key].as_array().unwrap();
        let mut diffs = vec![];
        for c in cases {
            let text = c[0].as_str().unwrap();
            let want = c[1].as_bool().unwrap();
            if is_overflow(text) != want {
                diffs.push(format!("is_overflow({text:?}): {} vs {want}", !want));
            }
        }
        report(cases.len(), diffs)
    }

    #[test]
    fn reference_message_estimates() {
        let r = record();
        let cases = r["estimates"].as_array().unwrap();
        let mut diffs = vec![];
        for c in cases {
            let m: waing_host::contracts::Message =
                serde_json::from_value(c[0].clone()).unwrap();
            let got = estimate(&m) as u64;
            if got != c[1].as_u64().unwrap() {
                diffs.push(format!("estimate({}): {got} vs {}", c[0], c[1]));
            }
        }
        report(cases.len(), diffs)
    }

    #[test]
    fn reference_tail_split_and_retained_tool_pairs() {
        let r = record();
        let cases = r["splits"].as_array().unwrap();
        let mut diffs = vec![];
        for c in cases {
            let rows: Vec<(Kind, usize)> = c[0]
                .as_array()
                .unwrap()
                .iter()
                .zip(c[1].as_array().unwrap())
                .map(|(k, cost)| {
                    let kind = match k.as_str().unwrap() {
                        "user" => Kind::User,
                        "calls" => Kind::Calls,
                        "result" => Kind::Result,
                        "answer" => Kind::Answer,
                        _ => Kind::Other,
                    };
                    (kind, cost.as_u64().unwrap() as usize)
                })
                .collect();
            let (head, budget, protect) = (
                c[2].as_u64().unwrap() as usize,
                c[3].as_u64().unwrap() as usize,
                c[4].as_u64().unwrap() as usize,
            );
            let (deep, anchors) = (c[5].as_bool().unwrap(), c[6].as_bool().unwrap());
            let got = tail_start(&rows, head, budget, protect, deep, anchors);
            let want = c[7].as_u64().unwrap() as usize;
            // With a protected head the split can orphan a result in both engines; Python
            // repairs that later in _sanitize_tool_pairs. The native engine always splits
            // with head 0 (compaction.rs:32, context.rs:444), so there a split that starts
            // the tail at a tool result would leave it without its call.
            if head == 0
                && rows[0].0 != Kind::Calls
                && got < rows.len()
                && rows[got].0 == Kind::Result
            {
                diffs.push(format!(
                    "tail starts at an orphan tool result: {}",
                    json!(c)
                ));
            }
            if got != want {
                diffs.push(format!("tail_start({}, head={head}, budget={budget}, protect={protect}, deep={deep}, anchors={anchors}): {got} vs {want}", c[0]));
            }
        }
        report(cases.len(), diffs)
    }

    #[test]
    fn reference_prepared_tail_with_previous_summary() {
        use waing_host::compaction::{Entry, prepare};
        let r = record();
        let mut diffs = vec![];
        let mut total = 0;
        for case in r["preparations"].as_array().unwrap() {
            let rows: Vec<_> = case[0]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(index, m)| Entry {
                    id: index.to_string(),
                    message: serde_json::from_value(m.clone()).unwrap(),
                })
                .collect();
            for cut in case[1].as_array().unwrap() {
                total += 1;
                let budget = cut[0].as_u64().unwrap() as usize;
                let expected = cut[1].as_u64().unwrap() as usize;
                let prepared = prepare(&rows, budget, 3);
                assert_eq!(prepared.previous.as_deref(), Some("prior note"));
                if prepared.first_kept != expected.to_string()
                    || prepared.middle.len() != expected - 1
                {
                    diffs.push(format!(
                        "case {total} (budget {budget}): kept {} vs {expected}",
                        prepared.first_kept
                    ));
                }
            }
        }
        report(total, diffs)
    }
}

#[test]
fn projected_chat_reasoning_counts_with_visible_text() {
    for field in ["reasoning", "reasoning_text", "reasoning_content"] {
        let item = json!({"role":"assistant","content":"done",(field): "x".repeat(4096)});
        assert!(projected_tokens(&[item], &[]) > 1024, "{field}");
    }
}

#[test]
fn projected_tool_images_have_a_fixed_cost() {
    for size in [32, 50_000] {
        let image = json!({"type":"input_image","image_url":"x".repeat(size)});
        let item = json!({"type":"function_call_output","call_id":"call","output":[image]});
        assert_eq!(projected_tokens(&[item], &[]), 1201);
    }
}

#[test]
fn projected_bedrock_tool_images_have_a_fixed_cost() {
    for size in [32, 50_000] {
        let image = json!({"image":{"format":"png","source":{"bytes":"x".repeat(size)}}});
        let result = json!({"toolResult":{"toolUseId":"call","content":[image]}});
        let item = json!({"role":"user","content":[result]});
        assert_eq!(projected_tokens(&[item], &[]), 1201);
    }
}
