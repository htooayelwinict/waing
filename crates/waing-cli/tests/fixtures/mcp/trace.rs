//! Shared by the configured proxy integration test and the private research
//! feature tests. Compare whole records so an extra field or send cannot hide.
use serde_json::{Value, json};
use std::ffi::OsString;
use waing_host::cli::{self, Exit, Request};

pub fn matches(expected: &Value, actual: &Value) -> bool {
    expected == actual
}

pub fn document(profile: &str, revision: &str, selected: &[&str], rows: &Value) -> Value {
    let mut cases = rows.as_array().unwrap().clone();
    for (index, row) in cases.iter_mut().enumerate() {
        let events = row["events"].as_array().unwrap();
        let count = |kind: &str| events.iter().filter(|e| e[0] == kind).count();
        let (pages, sends) = (count("list"), count("call"));
        assert_eq!(events.len(), pages + sends);
        row["case_id"] = json!(format!("{profile}-{index:02}"));
        row["pages"] = json!(pages);
        row["sends"] = json!(sends);
        // Both callers assert the returned content is exclusively plain text.
        row["output_kinds"] = json!(vec!["text"; row["text"].as_array().unwrap().len()]);
        row["terminal"] = json!(if row["marker"]["isError"].as_bool().unwrap() {
            "error"
        } else {
            "success"
        });
    }
    // Both fixtures are in-process. The caller checks cancellation before
    // first use and rejects any transport activity or published marker.
    json!({
        "version":2, "profile":profile, "source_revision":revision, "selected":selected,
        "transport":"in-memory", "live_children":0,
        "pre_cancelled":{"terminal":"cancelled", "events":[], "marker":null},
        "cases":cases
    })
}

pub fn inputs(
    required: Option<OsString>,
    path: Option<OsString>,
    revision: Option<OsString>,
) -> Result<Option<(OsString, String)>, &'static str> {
    if required.is_none() && path.is_none() && revision.is_none() {
        return Ok(None);
    }
    if required.is_some_and(|v| v != "1") {
        return Err("WAING_MCP_REQUIRE_TRACE must be 1 when set");
    }
    let path = path.filter(|p| !p.is_empty()).ok_or("missing Python reference trace")?;
    let revision = revision
        .and_then(|v| v.into_string().ok())
        .filter(|s| s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .ok_or("missing or invalid Python reference revision")?;
    Ok(Some((path, revision)))
}

pub fn compare(profile: &str, offered: &[&str], rows: &Value) {
    let frozen: Value = serde_json::from_str(include_str!("reference.json")).unwrap();
    assert_eq!(frozen["version"], 1);
    assert_eq!(rows, &frozen[profile]);

    let flag = match profile {
        "proxy" => "--mcp",
        "research" => "--research",
        _ => panic!("unexpected MCP profile"),
    };
    let mut selected = None;
    let exit = cli::main(&["--no-tools", flag], env!("CARGO_PKG_VERSION"), |request| {
        let Request::Launch(_, _, options) = request else { panic!("expected launch") };
        assert_eq!(options.additional.as_slice(), offered);
        selected = options.allowed;
        Exit { code: 0, stdout: String::new(), stderr: String::new() }
    });
    assert_eq!(exit.code, 0);
    let selected = selected.expect("an isolated profile requires an explicit tool set");
    assert_eq!(selected.as_slice(), offered);

    let Some((path, revision)) = inputs(
        std::env::var_os("WAING_MCP_REQUIRE_TRACE"),
        std::env::var_os("WAING_MCP_PYTHON_TRACE"),
        std::env::var_os("WAING_MCP_PYTHON_REVISION"),
    ).expect("invalid MCP comparison inputs") else {
        return;
    };
    let data = std::fs::read(path).unwrap();
    let expected: Value = serde_json::from_slice(&data).unwrap();
    assert_eq!(expected.as_object().unwrap().len(), 2);
    assert!(expected["proxy"].is_object() && expected["research"].is_object());
    let actual = document(profile, &revision, &selected, rows);
    assert!(matches(&expected[profile], &actual), "{profile} trace differs from Python");
}
