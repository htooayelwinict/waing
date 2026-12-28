use super::*;
use waing_bots_transport::discord::OFFICIAL;

const APP: &str = "300000000000000001";
const GUILD: &str = "100000000000000001";
const OTHER: &str = "100000000000000002";
const CHANNEL: &str = "400000000000000001";
const THREAD: &str = "400000000000000002";
const USER: &str = "200000000000000001";

fn fixture() -> (tempfile::TempDir, Host, String) {
    let dir = crate::test_profile();
    let host = crate::open(dir.path()).unwrap();
    let bot = host.roster_change("local",json!({"action":"bots.create","target":"local",
        "operation_id":"create","name":"Atlas"})).unwrap()["bot"]["id"].as_str().unwrap().to_owned();
    (dir,host,bot)
}

fn connect(h: &Host, bot: &str, guild: Option<&str>, channel: &str, member: &str) -> Result<String> {
    let mut config = json!({"kind":"discord","bot_id":APP,"token":"fixture","channel":channel});
    if let Some(id) = guild { config["guild"] = json!(id); }
    configure(h,bot,&config)?;
    let mut p = Discord::new("fixture",APP,guild,channel,&[USER],OFFICIAL).unwrap();
    bind(h,bot,&mut p,&[(USER.into(),member.into())])?;
    Ok(p.installation().to_owned())
}

fn call(h: &Host, bot: &str, r: Value) -> Result<Value> {
    let q = json!({"panel":"discord","bot":bot,"roster":h.roster_id,"request":r});
    crate::ipc::panel(h,&q,None,&crate::ipc::telegram::State::default()).map(|v| v["data"].clone())
}

#[test]
fn revocation_blocks_the_running_turn_and_rejoining_cannot_release_its_outbox() {
    let (dir,h,bot) = fixture();
    let first = connect(&h,&bot,Some(GUILD),CHANNEL,"member").unwrap();
    let thread = connect(&h,&bot,Some(GUILD),THREAD,"member").unwrap();
    let second = connect(&h,&bot,Some(OTHER),"400000000000000003","member").unwrap();
    assert!(connect(&h,&bot,Some(OTHER),CHANNEL,"member").is_err());
    require(&h,&bot,&first).unwrap();
    let state = call(&h,&bot,json!({"action":"state"})).unwrap();
    assert_eq!(state["installations"].as_array().unwrap().len(),3);
    assert!(!state.to_string().contains("fixture"));
    assert!(!state.to_string().contains("member"));
    call(&h,&bot,json!({"action":"disconnect","guildId":GUILD})).unwrap();
    assert!(require(&h,&bot,&first).is_err());
    assert!(require(&h,&bot,&thread).is_err());
    require(&h,&bot,&second).unwrap();
    drop(h);
    let h = crate::open(dir.path()).unwrap();
    assert!(connect(&h,&bot,Some(GUILD),CHANNEL,"member").is_err());
    call(&h,&bot,json!({"action":"join","guildId":GUILD})).unwrap();
    let next = connect(&h,&bot,Some(GUILD),CHANNEL,"member").unwrap();
    assert_ne!(first,next);
    assert!(require(&h,&bot,&first).is_err());
    require(&h,&bot,&next).unwrap();
    let changed = connect(&h,&bot,Some(GUILD),CHANNEL,"new-member").unwrap();
    assert_ne!(changed,next);
    assert!(require(&h,&bot,&next).is_err());
    require(&h,&bot,&changed).unwrap();
    h.set_team_blocked(true).unwrap();
    assert!(require(&h,&bot,&changed).is_err());
}

#[test]
fn people_defaults_and_unlink_remain_scoped_to_public_ids() {
    let (_dir,h,bot) = fixture();
    let direct = connect(&h,&bot,None,CHANNEL,"member").unwrap();
    let guild = connect(&h,&bot,Some(GUILD),THREAD,"member").unwrap();
    let run = |r| call(&h,&bot,r);
    let people = run(json!({"action":"people","guildId":GUILD,"query":"2000"})).unwrap();
    assert_eq!(people["people"],json!([USER]));
    assert_eq!(people["complete"],false);
    assert!(run(json!({"action":"people","guildId":OTHER})).is_err());
    assert!(run(json!({"action":"state","token":"fixture"})).is_err());
    assert!(run(json!({"action":"setDefaultBot","guildId":GUILD,"defaultBotId":"a".repeat(32)})).is_err());
    run(json!({"action":"setDefaultBot","guildId":GUILD,"defaultBotId":bot})).unwrap();
    assert_eq!(run(json!({"action":"guilds"})).unwrap()["guilds"][0]["defaultBotId"],bot);
    run(json!({"action":"unlink","userId":USER})).unwrap();
    assert!(require(&h,&bot,&direct).is_err());
    require(&h,&bot,&guild).unwrap();
}

#[test]
fn no_eighth_guild_or_unrecognized_configuration_can_install() {
    let (_dir,h,bot) = fixture();
    for n in 1..=8 {
        let guild = format!("10000000000000000{n}");
        let channel = format!("40000000000000000{n}");
        assert_eq!(connect(&h,&bot,Some(&guild),&channel,"member").is_ok(),n<=7);
    }
    for value in [json!(null),json!("bad"),json!("000000000000000001")] {
        let p = json!({"kind":"discord","token":"fixture","bot_id":APP,"guild":value,"channel":CHANNEL});
        assert!(configure(&h,&bot,&p).is_err());
    }
}

#[test]
fn gateway_revocation_is_scoped_to_the_current_installation_and_survives_restart() {
    let (dir,h,bot) = fixture();
    let guild = connect(&h,&bot,Some(GUILD),CHANNEL,"member").unwrap();
    let thread = connect(&h,&bot,Some(GUILD),THREAD,"member").unwrap();
    let other = connect(&h,&bot,Some(OTHER),"400000000000000003","member").unwrap();
    let dm = connect(&h,&bot,None,"400000000000000004","member").unwrap();
    withdraw(&h,&bot,&thread,Revocation::Channel).unwrap();
    assert!(require(&h,&bot,&thread).is_err());
    require(&h,&bot,&guild).unwrap();
    withdraw(&h,&bot,&guild,Revocation::Guild).unwrap();
    assert!(require(&h,&bot,&guild).is_err());
    require(&h,&bot,&other).unwrap();
    require(&h,&bot,&dm).unwrap();
    drop(h);
    let h = crate::open(dir.path()).unwrap();
    assert!(connect(&h,&bot,Some(GUILD),CHANNEL,"member").is_err());
    call(&h,&bot,json!({"action":"join","guildId":GUILD})).unwrap();
    let renewed = connect(&h,&bot,Some(GUILD),CHANNEL,"member").unwrap();
    assert_ne!(renewed,guild);
    assert!(withdraw(&h,&bot,&guild,Revocation::Guild).is_err());
    require(&h,&bot,&renewed).unwrap();
    assert!(require(&h,&bot,&thread).is_err());
    assert!(withdraw(&h,&bot,&dm,Revocation::Guild).is_err());
    require(&h,&bot,&dm).unwrap();
}

#[test]
fn a_dm_cannot_switch_recipients_or_relink_an_unlinked_user_on_another_channel() {
    let (dir,h,bot) = fixture();
    let dm = connect(&h,&bot,None,CHANNEL,"member").unwrap();
    let other = "200000000000000002";
    let mut switched = Discord::new("fixture",APP,None,CHANNEL,&[other],OFFICIAL).unwrap();
    assert!(bind(&h,&bot,&mut switched,&[(other.into(),"local".into())]).is_err());
    require(&h,&bot,&dm).unwrap();
    call(&h,&bot,json!({"action":"unlink","userId":USER})).unwrap();
    drop(h);
    let h = crate::open(dir.path()).unwrap();
    assert!(connect(&h,&bot,None,THREAD,"member").is_err());
    let state = call(&h,&bot,json!({"action":"state"})).unwrap();
    assert!(state["installations"].as_array().unwrap().iter().all(|r|r["active"]==false));
    let guild = connect(&h,&bot,Some(GUILD),"400000000000000003","member").unwrap();
    require(&h,&bot,&guild).unwrap();
    assert!(require(&h,&bot,&dm).is_err());
}
