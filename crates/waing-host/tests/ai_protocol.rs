use waing_ai::Protocol as Ai;
use waing_host::{Error, models, openai::providers::Protocol as Legacy};

#[test]
fn existing_routes_keep_identity() {
    assert_eq!(Ai::parse("chat_completions"), Some(Ai::Chat));
    assert_eq!(Ai::parse("openai-completions"), Some(Ai::Chat));
    assert_eq!(
        Ai::parse("bedrock_converse").unwrap().api(),
        "bedrock-converse-stream"
    );
    assert_eq!(Ai::parse("unknown"), None);
    assert!(matches!(Legacy::new("unknown"), Err(Error::Unsupported)));

    for provider in models::providers::providers() {
        let mode = Ai::parse(provider.mode).unwrap();
        assert_eq!(Some(mode), Ai::parse(provider.api));
        assert_eq!(mode.api(), provider.api);
        assert_eq!(Legacy::new(provider.mode).unwrap().api(), mode.api());
    }
}
