use waing_host::models::{Model, resolve_cli, scope};
#[test]
fn qualified_vs_authenticated_gateway() {
    let m = [
        Model::new("zai", "glm-5"),
        Model::new("vercel-ai-gateway", "zai/glm-5"),
    ];
    let a = resolve_cli("zai/glm-5", None, None, &m, |x| {
        x.provider == "vercel-ai-gateway"
    })
    .unwrap()
    .unwrap();
    assert_eq!(a.model.provider, "vercel-ai-gateway");
    let b = resolve_cli("zai/glm-5", None, None, &m, |_| true)
        .unwrap()
        .unwrap();
    assert_eq!(b.model.provider, "zai");
    let c = resolve_cli("zai/glm-5", Some("zai"), None, &m, |_| false)
        .unwrap()
        .unwrap();
    assert_eq!(c.model.provider, "zai");
}
#[test]
fn aliases_custom_and_unknown() {
    let a = resolve_cli("step/step-3.7-flash:high", None, None, &[], |_| false)
        .unwrap()
        .unwrap();
    assert_eq!(a.model.provider, "stepfun");
    assert_eq!(a.model.id, "step-3.7-flash");
    assert_eq!(a.model.extra["api"], "openai-completions");
    assert_eq!(
        a.model.extra["baseUrl"],
        "https://api.stepfun.ai/step_plan/v1"
    );
    assert_eq!(a.model.extra["reasoning"], true);
    assert_eq!(a.thinking.as_deref(), Some("high"));
    assert_eq!(
        (a.model.context_window, a.model.max_tokens),
        (128_000, 8_192)
    );
    assert_eq!(a.model.cost(&Default::default()), Some(0.0));
    assert!(a.warning.is_some());
    assert!(resolve_cli("x", Some("bogus"), None, &[], |_| false).is_err());
    assert!(
        resolve_cli("", None, None, &[], |_| false)
            .unwrap()
            .is_none()
    );
}
#[test]
fn preserve_raw_slash_and_colon() {
    let m = [
        Model::new("openai", "gpt-4o"),
        Model::new("openrouter", "openai/gpt-4o:extended"),
    ];
    let x = resolve_cli("openai/gpt-4o:extended", None, None, &m, |_| true)
        .unwrap()
        .unwrap();
    assert_eq!(x.model.provider, "openrouter");
    assert_eq!(x.model.id, "openai/gpt-4o:extended");
}
#[test]
fn scope_glob_keeps_first_thinking() {
    let m = [
        Model::new("anthropic", "claude-sonnet"),
        Model::new("anthropic", "claude-sonnet-20250929"),
        Model::new("openrouter", "qwen/coder:exacto"),
    ];
    let (hits, warnings) = scope(
        &[
            "sonnet:high",
            "anthropic/*sonnet*:low",
            "openrouter/qwen/coder:exacto:medium",
            "missing-model",
        ],
        &m,
    );
    assert_eq!(
        hits.iter().map(|h| h.thinking).collect::<Vec<_>>(),
        vec![Some("high"), Some("low"), Some("medium")]
    );
    assert_eq!(warnings.len(), 1);
    assert_eq!(
        scope(&["ANTHROPIC/claude-sonnet-202509[2-3]?"], &m).0.len(),
        1
    );
}

#[test]
fn empty_custom_profile_uses_its_output_limit() {
    let selected = resolve_cli("probe", Some("custom"), None, &[], |_| false)
        .unwrap()
        .unwrap();
    assert_eq!(selected.model.provider, "custom");
    assert_eq!(selected.model.id, "probe");
    assert_eq!(
        (selected.model.context_window, selected.model.max_tokens),
        (128_000, 65_536)
    );
    assert_eq!(
        selected.warning.as_deref(),
        Some(r#"Model "probe" not found for provider "custom". Using custom model id."#)
    );
}
