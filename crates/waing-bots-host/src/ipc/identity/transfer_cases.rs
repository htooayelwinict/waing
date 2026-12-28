use super::*;

#[test]
fn unfinished_parts_cannot_overwrite_a_new_look_or_continue_in_a_new_host() {
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let bot=h.roster_change("local",json!({"action":"bots.create","target":"local",
        "operation_id":"large-avatar","name":"Atlas"})).unwrap()["bot"]["id"].clone();
    let part=|host:&Host,id:&str,offset:usize|handle(host,&json!({"bot":bot,"request":{
        "action":"avatar.uploadPart","transfer":id,"offset":offset,"total":2*waing_bots_wire::PANEL_CHUNK,
        "png":"A".repeat(waing_bots_wire::PANEL_CHUNK)}}));
    let token="a".repeat(32);
    assert!(part(&h,&token,waing_bots_wire::PANEL_CHUNK).is_err());
    assert_eq!(part(&h,&token,0).unwrap()["data"]["next"],waing_bots_wire::PANEL_CHUNK);
    assert!(part(&h,&token,0).is_err());
    assert_eq!(part(&h,&"c".repeat(32),0).unwrap_err().code,"host_busy");
    let id=bot.as_str().unwrap();
    h.set_picture(id,Some("mascot:A1"),None,None,None).unwrap();
    assert_eq!(part(&h,&token,waing_bots_wire::PANEL_CHUNK).unwrap_err().code,"bot_avatar_changed");
    assert!(h.picture(id).unwrap().png.is_none());
    let other="b".repeat(32);
    part(&h,&other,0).unwrap();
    transfer::sweep(&h,std::time::Instant::now()+std::time::Duration::from_secs(61));
    assert!(h.avatar_uploads.lock().unwrap().is_empty());
    part(&h,&other,0).unwrap();
    drop(h);
    let reopened=crate::open(dir.path()).unwrap();
    assert!(part(&reopened,&other,waing_bots_wire::PANEL_CHUNK).is_err());
    assert_eq!(reopened.picture(id).unwrap().avatar.as_deref(),Some("mascot:A1"));
}
