use super::super::{AtomicBool, Proxy};
use serde_json::{Value, json};

const SERVER: &str = r#"
while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            result='{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}' ;;
        *'"method":"tools/list"'*'"cursor":"next"'*|*'"cursor":"next"'*'"method":"tools/list"'*)
            printf '%s\n' next >> listed
            result="$2" ;;
        *'"method":"tools/list"'*)
            printf '%s\n' first >> listed
            result="$1" ;;
        *) continue ;;
    esac
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#;

fn configured(first: Value, second: Value) -> (tempfile::TempDir, Proxy) {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let config = home.join(".waing/agent/mcp.json");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let servers = json!({"mcpServers": {"local": {
        "command": "/bin/sh",
        "args": ["-c", SERVER, "catalog-test", first.to_string(), second.to_string()],
        "requestTimeoutMs": 3000,
    }}});
    std::fs::write(config, servers.to_string()).unwrap();
    let proxy = Proxy::new(
        &home,
        &home,
        false,
        Some("/usr/bin:/bin"),
        Box::new(|_| None),
    );
    (temp, proxy)
}

fn tool(name: &str, fields: Value) -> Value {
    let mut tool = json!({"name": name, "inputSchema": {"type": "object"}});
    tool.as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    tool
}

#[test]
fn configured_local_catalog_accepts_typed_optional_tool_metadata() {
    let (temp, mut proxy) = configured(
        json!({"tools": [tool("zeta", json!({
            "title": "Find this title",
            "description": " First   tool ",
            "inputSchema": {"type": "object", "properties": {"query": {"type": "string"}}},
            "outputSchema": {
                "type": "object", "properties": {"answer": {"type": "string"}, "allowed": true},
                "required": ["answer"], "additionalProperties": false
            },
            "annotations": {"title": "Hint title", "readOnlyHint": "YES", "destructiveHint": 0,
                "idempotentHint": true, "openWorldHint": null, "futureHint": []},
            "execution": {"taskSupport": "optional", "_meta": []},
            "icons": [{"src": "synthetic", "sizes": ["any"], "theme": "light"}],
            "_meta": {"custom": [1]},
        }))], "nextCursor": "next"}),
        json!({"tools": [tool("alpha", json!({"outputSchema": null, "annotations": null})),
            tool("beta", json!({"annotations": {}, "output_schema": false}))]}),
    );
    let still = AtomicBool::new(false);
    let listed = proxy.call(
        &json!({"server": "local", "operation": "tools.list"}),
        &still,
    );
    assert_eq!(
        (listed.text.as_str(), listed.is_error),
        (
            "MCP tools on \"local\" (3)\n- zeta: First tool\n- alpha: No description\n- beta: No description",
            false
        )
    );
    let searched = proxy.call(
        &json!({"server": "local", "operation": "tools.search", "query": "find this title"}),
        &still,
    );
    assert_eq!(
        (searched.text.as_str(), searched.is_error),
        (
            "MCP search on \"local\" for 'find this title' (1 matches)\n- zeta: First tool",
            false
        )
    );
    let described = proxy.call(
        &json!({"server": "local", "operation": "tools.describe", "name": "zeta"}),
        &still,
    );
    assert_eq!(
        (described.text.as_str(), described.is_error),
        (
            "MCP tool \"zeta\" on \"local\"\nFirst tool\nInput schema:\n{\n  \"properties\": {\n    \"query\": {\n      \"type\": \"string\"\n    }\n  },\n  \"type\": \"object\"\n}",
            false
        )
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("listed")).unwrap(),
        "first\nnext\n"
    );
}

#[test]
fn configured_local_catalog_rejects_malformed_optional_tool_metadata() {
    for bad_metadata in [
        json!({"outputSchema": []}),
        json!({"outputSchema": true}),
        json!({"outputSchema": {}}),
        json!({"outputSchema": {"type": "string"}}),
        json!({"outputSchema": {"type": "object", "$schema": 5}}),
        json!({"outputSchema": {"type": "object", "properties": {"answer": []}}}),
        json!({"outputSchema": {"type": "object", "required": [5]}}),
        json!({"annotations": []}),
        json!({"annotations": {"title": 17}}),
        json!({"annotations": {"readOnlyHint": " yes "}}),
        json!({"annotations": {"destructiveHint": []}}),
        json!({"annotations": {"idempotentHint": {}}}),
        json!({"annotations": {"openWorldHint": 2}}),
        json!({"description": 17}),
        json!({"execution": {"taskSupport": "never"}}),
        json!({"icons": [{"sizes": ["any"]}]}),
        json!({"icons": [{"src": "synthetic", "theme": "other"}]}),
        json!({"icons": [{"src": "synthetic", "sizes": [1]}]}),
        json!({"_meta": []}),
    ] {
        let (temp, mut proxy) = configured(
            json!({"tools": [tool("first", json!({}))], "nextCursor": "next"}),
            json!({"tools": [tool("bad", bad_metadata.clone())]}),
        );
        let still = AtomicBool::new(false);
        let answer = proxy.call(
            &json!({"server": "local", "operation": "tools.list"}),
            &still,
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("listed")).unwrap(),
            "first\nnext\n",
            "configured fixture did not return both pages for {bad_metadata}: {}",
            answer.text
        );
        assert_eq!(
            (answer.text.as_str(), answer.is_error),
            ("MCP server \"local\" list failed (ValidationError).", true),
            "malformed metadata was admitted: {bad_metadata}"
        );
        let status = proxy.call(&json!({}), &still);
        assert_eq!(
            status.text,
            "MCP adapter status\n- local: failed; automaticReconnect=off; lastError=ValidationError"
        );
        // A malformed second page must not leave even the first page cached.
        let described = proxy.call(
            &json!({"server": "local", "operation": "tools.describe", "name": "first"}),
            &still,
        );
        assert!(described.is_error, "stale catalog for {bad_metadata}");
        assert_eq!(
            std::fs::read_to_string(temp.path().join("listed")).unwrap(),
            "first\nnext\nfirst\nnext\n",
            "the next call must fetch both pages again for {bad_metadata}",
        );
    }
}
