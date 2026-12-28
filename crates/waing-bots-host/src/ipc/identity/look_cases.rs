use super::*;

fn profile(h: &Host) -> String {
    h.roster_change("local", json!({"action":"bots.create","target":"local",
        "operation_id":"create-avatar","name":"Atlas"})).unwrap()["bot"]["id"]
        .as_str().unwrap().to_owned()
}

fn call(h: &Host, bot: &str, request: Value) -> Result<Value> {
    handle(h, &json!({"bot":bot,"request":request})).map(|v| v["data"].clone())
}

fn png(side: u32) -> Vec<u8> {
    [b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".as_slice(), &side.to_be_bytes(), &side.to_be_bytes()].concat()
}

#[test]
fn look_reclaims_a_mascot_only_after_the_matching_automatic_replacement() {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let bot = profile(&h);
    let request = |q| call(&h,&bot,q).unwrap();
    let mascot = request(json!({"action":"look","avatar":"mascot:A1","outfit":"tie","color":"#ffffff"}));
    let generated = |anchor: &Value| request(json!({"action":"avatar.upload","png":encode_png(&png(512)),
        "expectedAvatarRevision":anchor["avatarRevision"],"expectedAvatarEpoch":anchor["avatarEpoch"]}));
    let clear = |anchor: &Value| request(json!({"action":"look","outfit":null,
        "lookAtRevision":anchor["avatarRevision"],"lookAtEpoch":anchor["avatarEpoch"]}));
    generated(&mascot);
    let restored = clear(&mascot);
    assert_eq!(restored["avatar"],"mascot:A1");
    assert!(restored["outfit"].is_null());
    assert_eq!(restored["color"],"#ffffff");
    assert!(request(json!({"action":"avatar.read"}))["png"].is_null());

    generated(&restored);
    let manual = request(json!({"action":"avatar.upload","png":encode_png(&png(600))}));
    assert_eq!(clear(&restored)["avatar"],manual["avatar"]);
    assert_eq!(request(json!({"action":"avatar.read"}))["png"],encode_png(&png(600)));
    let cleared = request(json!({"action":"look","color":null}));
    assert!(cleared["color"].is_null());
    assert_eq!(cleared["avatar"],manual["avatar"]);
}

#[test]
fn look_requires_a_complete_stamp_and_an_edit_and_checks_the_epoch() {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let bot = profile(&h);
    let first = h.repair_picture(&bot,Some("mascot:A1")).unwrap();
    let current = h.repair_picture(&bot,Some("mascot:B1")).unwrap();
    assert_eq!(first.stamp.revision,current.stamp.revision);
    assert_ne!(first.stamp.epoch,current.stamp.epoch);
    let saved = h.upload_picture(&bot,Some(&current.stamp),&png(512)).unwrap();
    for q in [
        json!({"action":"look","outfit":"tie","lookAtRevision":1}),
        json!({"action":"look","outfit":"tie","lookAtEpoch":current.stamp.epoch}),
        json!({"action":"look","lookAtRevision":1,"lookAtEpoch":current.stamp.epoch}),
        json!({"action":"look","avatar":null}),
    ] {
        assert_eq!(call(&h,&bot,q).unwrap_err().code,"invalid_request");
        assert_eq!(h.picture(&bot).unwrap(),saved);
    }
    let changed = call(&h,&bot,json!({"action":"look","outfit":"tie",
        "lookAtRevision":first.stamp.revision,"lookAtEpoch":first.stamp.epoch})).unwrap();
    assert_eq!(changed["avatar"].as_str(),saved.avatar.as_deref());
    assert_eq!(changed["outfit"],"tie");
}
