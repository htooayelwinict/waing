use super::*;
use serde_json::json;

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let mut config: Value = serde_json::from_str(include_str!(
        "../../../tests/model_registry/provider_headers.json"
    )).unwrap();
    let rows = &mut config["providers"]["fixture-demo"]["models"];
    rows[1]["name"] = json!("Second model");
    rows.as_array_mut().unwrap().extend([
        json!({"id":"nested/third","name":"Third"}),
        json!({"id":"other-path","baseUrl":"https://example.invalid/v2"}),
        json!({"id":"different-api","api":"openai-responses"}),
        json!({"id":"claude-disabled"}),
    ]);
    std::fs::write(dir.path().join("models.json"), config.to_string()).unwrap();
    dir
}

fn load(o: &Options<'_>, agent: &Path) -> Result<Choices, Exit> {
    let route = Route::select(Some(agent), flag(o,"--provider"), flag(o,"--model").unwrap_or(""))
        .map_err(error)?.map(Arc::new);
    Choices::load(o, Some(agent), route)
}

#[test]
fn scope_only_startup_uses_first_match_and_keeps_names_and_levels_in_pattern_order() {
    let dir = fixture();
    let mut o = Options {
        flags: vec![("--provider", Some("fixture-demo")),
            ("--models", Some(" Second model:high, nested/*:low, sibling:off, primary "))],
        trust: Some(true), ..Options::default()
    };
    let choices = load(&o, dir.path()).unwrap();
    assert_eq!(choices.ids, ["sibling","nested/third","primary"]);
    let startup = choices.options(&o, None);
    assert_eq!(flag(&startup,"--model"), Some("sibling"));
    assert_eq!(flag(&startup,"--thinking"), Some("high"));
    assert_eq!(flag(&choices.options(&o,Some("nested/third")),"--thinking"), Some("low"));
    assert_eq!(choices.names[0], ("fixture-demo/sibling".into(),"Second model".into()));
    o.flags.push(("--model",Some("fixture-demo/primary")));
    o.flags.push(("--thinking",Some("medium")));
    let explicit = load(&o, dir.path()).unwrap();
    assert_eq!(flag(&explicit.options(&o,None),"--model"), Some("fixture-demo/primary"));
    assert_eq!(flag(&explicit.options(&o,Some("nested/third")),"--thinking"), Some("medium"));
    let mut ui = interactive::Session::new("chat");
    ui.model = "fixture-demo/primary".into();
    ui.models.push(ui.model.clone());
    explicit.configure(&mut ui);
    assert!(ui.help().contains("/models"));
    assert_eq!(ui.run("/model next", |_| None),
        interactive::Action::Model("fixture-demo/sibling".into()));
    assert_eq!(ui.run("/model Second model", |_| None),
        interactive::Action::Model("fixture-demo/sibling".into()));
    assert_eq!(ui.run("/model previous", |_| None),
        interactive::Action::Model("fixture-demo/nested/third".into()));
}

#[test]
fn configured_switch_and_compaction_keep_the_original_endpoint_and_headers() {
    let dir = fixture();
    let o = Options {
        flags: vec![("--provider",Some("fixture-demo")),("--model",Some("primary")),
            ("--models",Some("fixture-demo/*"))],
        trust: Some(true), ..Options::default()
    };
    let choices = load(&o,dir.path()).unwrap();
    assert_eq!(choices.ids, ["primary","sibling","nested/third"]);
    std::fs::write(dir.path().join("models.json"), "{}").unwrap();
    let route = choices.route_for(&o,Some("sibling")).unwrap().unwrap();
    assert_eq!(route.primary().id,"sibling");
    assert_eq!(route.host,"example.invalid");
    assert!(route.headers(route.primary(),&mut vec![]).unwrap()
        .contains(&("X-Stage".into(),"True".into())));
    for blocked in ["other-path","different-api","claude-disabled","missing"] {
        assert!(choices.route_for(&o,Some(blocked)).is_err());
    }
    assert_eq!(choices.route_for(&o,None).unwrap().unwrap().primary().id,"primary");
}

#[test]
fn model_patterns_cannot_create_approval_or_offer_another_provider() {
    let dir = fixture();
    let mut o = Options {
        flags: vec![("--models",Some("fixture-demo/*,openai/gpt-5.4"))],
        trust: Some(true), ..Options::default()
    };
    assert!(load(&o,dir.path()).unwrap().ids.is_empty());
    o.flags.push(("--provider",Some("openai")));
    let choices=load(&o,dir.path()).unwrap();
    assert_eq!(choices.ids,["gpt-5.4"]);
    o.offline=true;
    assert!(load(&o,dir.path()).unwrap().ids.is_empty());
    o.offline=false;
    o.trust=None;
    assert!(load(&o,dir.path()).unwrap().ids.is_empty());
}

#[test]
fn a_saved_branch_cannot_choose_a_configured_destination_or_escape_startup_scope() {
    let dir = fixture();
    let path = dir.path().join("chat.jsonl");
    let mut file = sessions::Session::create(&path, "/work", "chat").unwrap();
    started_with(&mut file,true,"fixture-demo","sibling","off").unwrap();
    let mut o = Options {
        flags: vec![("--provider",Some("fixture-demo"))],
        trust: Some(true), ..Options::default()
    };
    let first = load(&o,dir.path()).unwrap();
    assert!(initial_model(&o,Some(&path),&first).is_none());
    o.flags.push(("--models",Some("primary,sibling")));
    let scoped = load(&o,dir.path()).unwrap();
    assert!(initial_model(&o,Some(&path),&scoped).is_none());
    assert_eq!(flag(&scoped.options(&o,None),"--model"),Some("primary"));
    // Resuming from inside the approved chat may restore an offered sibling.
    assert_eq!(branch_model(&file,"fixture-demo",&scoped.ids).as_deref(),Some("sibling"));
    started_with(&mut file,true,"fixture-demo","other-path","off").unwrap();
    assert!(branch_model(&file,"fixture-demo",&scoped.ids).is_none());
}

#[test]
fn an_explicit_current_id_remains_reachable_outside_the_cycle_scope() {
    let dir = fixture();
    let o = Options {
        flags: vec![("--provider",Some("openai")),("--model",Some("private-deployment")),
            ("--models",Some("gpt-5.4,gpt-4o,gpt-5.4"))],
        trust: Some(true), ..Options::default()
    };
    let choices = load(&o,dir.path()).unwrap();
    assert_eq!(choices.ids,["gpt-5.4","gpt-4o","private-deployment"]);
    assert_eq!(choices.names.last().unwrap().0,"openai/private-deployment");
    assert!(choices.route_for(&o,Some("not-in-scope")).is_err());
}
