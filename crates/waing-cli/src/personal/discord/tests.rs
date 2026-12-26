use super::*;

#[test]
fn scoped_input_and_closed_output_never_forward_tokens_or_another_bot() {
    let bot = "a".repeat(32);
    let guild = "100000000000000001";
    assert!(parse(json!({"botId":bot,"action":"state","token":"fixture"})).is_err());
    assert!(parse(json!({"botId":bot,"action":"disconnect","guildId":"bad"})).is_err());
    let (_,request) = parse(json!({"botId":bot,"action":"guilds"})).unwrap();
    let mut data = json!({"guilds":[{"guildId":guild,"joined":true,"defaultBotId":bot}]});
    assert!(valid(&bot,&request,&data));
    data["guilds"][0]["defaultBotId"] = json!("b".repeat(32));
    assert!(!valid(&bot,&request,&data));
    data["guilds"][0]["token"] = json!("fixture");
    data["guilds"][0]["defaultBotId"] = Value::Null;
    assert!(!valid(&bot,&request,&data));
}
