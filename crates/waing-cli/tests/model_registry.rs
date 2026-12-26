use std::{fs, process::Command};
const CONFIG: &str = include_str!("model_registry/providers.jsonc");

fn listing(config: &str, flag: &str) -> String {
    let home = tempfile::tempdir().unwrap();
    let agent = home.path().join(".waing/agent");
    fs::create_dir_all(&agent).unwrap();
    fs::write(agent.join("models.json"), config).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_waing"))
        .env_clear()
        .env("HOME", home.path())
        .current_dir(home.path())
        .args(["--offline", flag, "--verbose-models"])
        .output()
        .unwrap();
    assert!(output.status.success());
    for bytes in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(bytes);
        assert!(!text.contains("DEMO_ENV") && !text.contains("X-Test"));
    }
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn user_registry_replaces_provider_models_and_overrides_builtins() {
    let out = listing(CONFIG, "--list-models");
    for line in [
        "cerebras/short-window context=32000 max_tokens=4096 reasoning=false input=text",
        "custom-demo/defaults context=128000 max_tokens=16384 reasoning=false input=text",
        "custom-demo/demo context=22222 max_tokens=3333 reasoning=true input=text,image",
        "openai/gpt-4o context=90123 max_tokens=99 reasoning=false input=text,image",
    ] {
        assert!(out.lines().any(|item| item == line), "missing {line}");
    }
    assert_eq!(
        out.lines().filter(|l| l.starts_with("cerebras/")).count(),
        1
    );
    assert!(
        listing(CONFIG, "--list-providers")
            .lines()
            .any(|s| s == "custom-demo")
    );
}

#[test]
fn malformed_provider_rejects_the_whole_overlay() {
    let broken = CONFIG.replace("\"openai\":", "\"bad\":{\"models\":false},\"openai\":");
    assert_eq!(
        listing(&broken, "--list-models"),
        listing("{}", "--list-models")
    );
}
