mod support;
use waing_bots_transport::{Origin, PollError, Provider, Sent, google::Google};
use serde_json::{Value, json};
use std::time::Duration;
use support::{Fake, reply};

const ACCOUNT: &str = "a@x.com";
const ALLOWED: &[&str] = &["boss@gmail.com"];
const NOW: i64 = 1795348800; // Orca google-trigger-checker.test.ts, 2026-11-22T12:00:00Z
fn ok(v: Value) -> Option<String> {
    reply(200, "", &v.to_string())
}
fn profile() -> Option<String> {
    ok(json!({"emailAddress":ACCOUNT,"historyId":"10"}))
}
fn history() -> Option<String> {
    let item = json!({"message":{"id":"abc","threadId":"001"}});
    ok(json!({"historyId":"20","history":[{"messagesAdded":[item,item]}]}))
}
fn mail() -> Value {
    json!({"id":"abc","threadId":"001","internalDate":"1795348800123","labelIds":["INBOX"],
    "snippet":"hello","payload":{"headers":[
        {"name":"From","value":"Boss <boss@gmail.com>"},
        {"name":"Subject","value":"Reminder"},
        {"name":"Authentication-Results","value":"mx.google.com; dmarc=pass (p=none) header.from=gmail.com"}
    ]}})
}
fn gmail(fake: &Fake) -> Google {
    Google::gmail(ACCOUNT, "fixture", fake.origin(), NOW, ALLOWED).unwrap()
}
fn calendar(fake: &Fake) -> Google {
    Google::calendar(ACCOUNT, "fixture", fake.origin(), "primary", 10, ALLOWED).unwrap()
}

#[test]
fn fixed_origins_and_headers_only() {
    for origin in [
        Origin::Provider("evil.invalid"),
        Origin::Provider("gmail.googleapis.com@elsewhere.invalid"),
    ] {
        assert!(Google::gmail(ACCOUNT, "fixture", origin.clone(), NOW, ALLOWED).is_none());
        assert!(Google::calendar(ACCOUNT, "fixture", origin, "primary", 10, ALLOWED).is_none());
    }
    assert!(Google::gmail(ACCOUNT, "bad\r\n", Origin::Loopback(1), NOW, ALLOWED).is_none());
    assert!(Google::calendar(ACCOUNT, "fixture", Origin::Loopback(1), "..", 10, ALLOWED).is_none());
}

#[test]
fn gmail_advances_only_after_hand_off_and_a_repeat_has_the_same_key() {
    let fake = Fake::new(vec![
        profile(),
        history(),
        ok(mail()),
        history(),
        ok(mail()),
    ]);
    let mut p = gmail(&fake);
    assert_eq!(p.origin(), "gmail");
    assert_eq!(p.account(), ACCOUNT);
    assert!(p.poll_at(None, NOW).unwrap().is_empty());
    let req = fake.recv();
    assert!(req.starts_with("GET /gmail/v1/users/me/profile "));
    assert!(req.contains("Authorization: Bearer fixture\r\n"));
    let batch = p.poll_at(None, NOW).unwrap();
    assert_eq!(batch.len(), 1);
    let m = batch[0].message.as_ref().unwrap();
    assert_eq!(m.event, "gmail:a@x.com:abc");
    assert_eq!(m.sender.as_ref().unwrap().id, "boss@gmail.com");
    assert_eq!(m.thread, "gmail:a@x.com:thread:001");
    assert_eq!(m.text, "Subject: Reminder\nhello");
    assert_eq!(m.sent_at, NOW);
    assert!(fake.recv().contains("startHistoryId=10"));
    assert!(fake.recv().contains("/messages/abc?format=metadata"));
    assert_eq!(p.poll_at(None, NOW).unwrap(), batch);
    assert_eq!(p.cursor(), Some("10"));
    let repeated = p.poll_at(Some(batch[0].id), NOW).unwrap();
    assert_eq!(p.cursor(), Some("20"));
    assert!(fake.recv().contains("startHistoryId=20"));
    assert_eq!(repeated[0].message.as_ref().unwrap().event, m.event);
    assert!(repeated[0].id > batch[0].id);
    assert_eq!(p.send(&m.thread, "test"), Sent::Refused);
}

#[test]
fn stale_mail_wrong_sender_and_forged_authentication_never_trigger() {
    let mut impostor = mail();
    impostor["payload"]["headers"][0]["value"] = json!("\"boss@gmail.com\" <attacker@gmail.com>");
    let mut forged = mail();
    forged["payload"]["headers"].as_array_mut().unwrap().insert(0,json!({"name":"Authentication-Results","value":"mx.google.com; dmarc=fail header.from=gmail.com"}));
    let mut other = mail();
    other["payload"]["headers"][2]["value"] =
        json!("mx.google.com; dmarc=pass header.from=gmail.com.evil");
    let mut expired = mail();
    expired["internalDate"] = json!("10000");
    let mut trash = mail();
    trash["labelIds"] = json!(["TRASH"]);
    for message in [impostor, forged, other, expired, trash] {
        let fake = Fake::new(vec![profile(), history(), ok(message)]);
        let mut p = gmail(&fake);
        p.poll_at(None, NOW).unwrap();
        assert!(p.poll_at(None, NOW).unwrap().is_empty());
    }
}

#[test]
fn expired_gmail_history_reseeds_from_now_and_rate_limit_surfaces() {
    let fake = Fake::new(vec![
        profile(),
        reply(404, "", "{}"),
        profile(),
        reply(429, "Retry-After: 23\r\n", "{}"),
    ]);
    let mut p = gmail(&fake).with_cursor("2").unwrap();
    assert!(p.poll_at(None, NOW).unwrap().is_empty());
    assert_eq!(p.cursor(), Some("10"));
    fake.recv();
    assert!(fake.recv().contains("startHistoryId=2"));
    assert!(fake.recv().contains("/profile "));
    assert_eq!(
        p.poll(None, Duration::ZERO),
        Err(PollError::RateLimited(Duration::from_secs(23)))
    );
}

#[test]
fn wrong_oauth_account_is_refused_for_both_services() {
    let fake = Fake::new(vec![
        ok(json!({"emailAddress":"other@x.com","historyId":"1"})),
        ok(json!({"id":"other@x.com"})),
    ]);
    for mut p in [gmail(&fake), calendar(&fake)] {
        assert_eq!(p.poll(None, Duration::ZERO), Err(PollError::Unauthorized));
    }
}

#[test]
fn calendar_rebuilds_a_changed_schedule_after_a_failed_refresh() {
    // google-trigger-checker.test.ts:350
    let sync = ok(json!({"items":[{"id":"planning"}],"nextSyncToken":"changed"}));
    let meeting = json!({"id":"planning","start":{"dateTime":"2026-11-22T12:12:00Z"},
        "organizer":{"email":"boss@gmail.com"},"summary":"Planning"});
    let mut declined = meeting.clone();
    declined["id"] = json!("declined");
    declined["attendees"] = json!([{"self":true,"responseStatus":"declined"}]);
    let mut wrong = meeting.clone();
    wrong["id"] = json!("other");
    wrong["organizer"]["email"] = json!("stranger@x.com");
    let mut past = meeting.clone();
    past["id"] = json!("past");
    past["start"]["dateTime"] = json!("2026-11-22T12:05:00Z");
    let fake = Fake::new(vec![
        ok(json!({"id":ACCOUNT})),
        ok(json!({"nextSyncToken":"first"})),
        ok(json!({"items":[]})),
        sync,
        reply(503, "", "{}"),
        ok(json!({"nextSyncToken":"changed"})),
        ok(json!({"items":[meeting,declined,wrong,past]})),
        ok(json!({"nextSyncToken":"latest"})),
    ]);
    let mut p = calendar(&fake);
    assert!(p.poll_at(None, NOW).unwrap().is_empty());
    assert!(fake.recv().contains("/calendarList/primary "));
    assert!(fake.recv().contains("/calendars/primary/events?"));
    assert!(fake.recv().contains("timeMin=2026-11-22T12%3A00%3A00Z"));
    assert_eq!(p.poll_at(None, NOW + 60), Err(PollError::Unavailable));
    assert_eq!(p.cursor(), Some("first"));
    assert!(fake.recv().contains("syncToken=first"));
    assert!(!fake.recv().contains("syncToken"));
    let batch = p.poll_at(None, NOW + 360).unwrap();
    assert_eq!(batch.len(), 1);
    let m = batch[0].message.as_ref().unwrap();
    assert_eq!(
        m.event,
        "calendar:primary:event:planning:a@x.com:1795349520000:10"
    );
    assert_eq!(m.sender.as_ref().unwrap().id, "boss@gmail.com");
    assert_eq!(m.thread, "calendar:primary:event:planning");
    assert_eq!(m.text, "Planning\nStarts 2026-11-22T12:12:00Z");
    assert_eq!(m.sent_at, NOW + 120);
    assert_eq!(p.poll_at(None, NOW + 360).unwrap(), batch);
    assert!(p.poll_at(Some(batch[0].id), NOW + 420).unwrap().is_empty());
    assert_eq!(p.send(&m.thread, "test"), Sent::Refused);
}

#[test]
fn calendar_reseeds_expired_sync_and_pages_the_schedule() {
    let fake = Fake::new(vec![
        ok(json!({"id":ACCOUNT})),
        reply(410, "", "{}"),
        ok(json!({"nextPageToken":"a+b"})),
        ok(json!({"nextSyncToken":"new"})),
        ok(json!({"nextPageToken":"p/2"})),
        ok(json!({"items":[]})),
    ]);
    let mut p = calendar(&fake).with_cursor("old").unwrap();
    assert!(p.poll_at(None, NOW).unwrap().is_empty());
    assert_eq!(p.cursor(), Some("new"));
    fake.recv();
    assert!(fake.recv().contains("syncToken=old"));
    assert!(!fake.recv().contains("syncToken"));
    assert!(fake.recv().contains("pageToken=a%2Bb"));
    fake.recv();
    assert!(fake.recv().contains("pageToken=p%2F2"));
}

#[test]
fn unacknowledged_calendar_reminder_expires_when_meeting_starts() {
    let fake = Fake::new(vec![
        ok(json!({"id":ACCOUNT})),
        ok(json!({"nextSyncToken":"a"})),
        ok(json!({"items":[
            {"id":"standup","start":{"dateTime":"2026-11-22T12:01:00Z"},"organizer":{"email":"boss@gmail.com"}}
        ]})),
        ok(json!({"nextSyncToken":"b"})),
    ]);
    let mut p = calendar(&fake);
    assert_eq!(p.poll_at(None, NOW).unwrap().len(), 1);
    assert!(p.poll_at(None, NOW + 60).unwrap().is_empty());
}

#[test]
fn review_no_silent_history_gap() {
    let items: Vec<_> = (0..51)
        .map(|i| json!({"message":{"id":format!("m{i}")}}))
        .collect();
    let mut answers = vec![
        profile(),
        ok(json!({"historyId":"20","history":[{"messagesAdded":items}]})),
    ];
    answers.extend((1..=50).map(|i| ok(json!({"id":format!("m{i}"),"labelIds":["TRASH"]}))));
    let fake = Fake::new(answers);
    let mut p = gmail(&fake).with_cursor("10").unwrap();
    assert_eq!(p.poll_at(None, NOW), Err(PollError::Unavailable));
    assert_eq!(p.cursor(), Some("10"));
}

#[test]
fn review_zero_lead_cannot_fire() {
    assert!(
        Google::calendar(
            ACCOUNT,
            "fixture",
            Origin::Loopback(1),
            "primary",
            0,
            ALLOWED
        )
        .is_none()
    );
}

#[test]
fn review_expiry_does_not_ack_before_failed_refresh() {
    let fake = Fake::new(vec![
        ok(json!({"id":ACCOUNT})),
        ok(json!({"nextSyncToken":"new"})),
        ok(
            json!({"items":[{"id":"meeting","start":{"dateTime":"2026-11-22T12:01:00Z"},"organizer":{"email":"boss@gmail.com"}}]}),
        ),
        reply(503, "", "{}"),
    ]);
    let mut p = calendar(&fake).with_cursor("old").unwrap();
    assert_eq!(p.poll_at(None, NOW).unwrap().len(), 1);
    assert_eq!(p.poll_at(None, NOW + 60), Err(PollError::Unavailable));
    assert_eq!(p.cursor(), Some("old"));
}

#[test]
fn review_checkpoint_only_completed_history_records() {
    let records:Vec<_>=(0..51).map(|i|json!({"id":(100+i).to_string(),"messagesAdded":[{"message":{"id":format!("m{i}")}}]})).collect();
    let mut answers = vec![profile(), ok(json!({"historyId":"200","history":records}))];
    answers.extend((0..50).map(|i| ok(json!({"id":format!("m{i}"),"labelIds":["TRASH"]}))));
    let fake = Fake::new(answers);
    let mut p = gmail(&fake).with_cursor("10").unwrap();
    assert!(p.poll_at(None, NOW).unwrap().is_empty());
    assert_eq!(p.cursor(), Some("149"));
}

#[test]
fn inbox_watch_does_not_admit_archived_or_unlabelled_mail() {
    for labels in [json!(["IMPORTANT"]),json!([]),json!(["INBOX","SPAM"])] {
        let mut item=mail();
        item["labelIds"]=labels;
        let fake=Fake::new(vec![profile(),history(),ok(item)]);
        let mut source=gmail(&fake);
        assert!(source.poll_at(None,NOW).unwrap().is_empty());
        let batch=source.poll_at(None,NOW+60).unwrap();
        assert!(batch.iter().all(|entry|entry.message.is_none()));
    }
}

#[test]
fn large_history_record_resumes_after_reopening_without_repeating_the_prefix() {
    let items: Vec<_> = (0..51)
        .map(|i| json!({"message":{"id":format!("m{i}")}}))
        .collect();
    let page=json!({"historyId":"20","history":[{"id":"15","messagesAdded":items},
        {"id":"16","messagesAdded":[{"message":{"id":"last"}}]}]});
    let metadata=|name:&str|{
        let mut item=mail();
        item["id"]=json!(name);
        ok(item)
    };
    let mut answers=vec![profile(),ok(page.clone())];
    answers.extend((0..50).map(|i|metadata(&format!("m{i}"))));
    answers.extend([profile(),ok(page),metadata("m50"),metadata("last")]);
    let fake=Fake::new(answers);
    let mut first=gmail(&fake).with_cursor("10").unwrap();
    let batch=first.poll_at(None,NOW).unwrap();
    assert_eq!(batch.len(),50);
    assert_eq!(first.cursor_after(49),Some("10"));
    let checkpoint=first.cursor_after(50).unwrap().to_owned();
    let mut next=gmail(&fake).with_cursor(&checkpoint).unwrap();
    let rest=next.poll_at(Some(50),NOW+60).unwrap();
    assert_eq!(rest.len(),2);
    assert!(rest[0].message.as_ref().unwrap().event.ends_with(":m50"));
    assert!(rest[1].message.as_ref().unwrap().event.ends_with(":last"));
    assert_eq!(next.cursor_after(52),Some("20"));
    let requests=(0..56).map(|_|fake.recv()).collect::<Vec<_>>();
    assert!(requests[53].contains("startHistoryId=10&"));
}

#[test]
fn history_gap_is_distinct_from_empty_batch() {
    let fake=Fake::new(vec![profile(),reply(404,"","{}")]);
    let mut source=gmail(&fake).with_cursor("2").unwrap();
    assert!(matches!(source.poll_watch(None,NOW),Ok(waing_bots_transport::google::WatchBatch::Gap)));
    assert_eq!(source.cursor(),Some("2"));
}

#[test]
fn watch_reopens_twice_for_101_additions_and_skips_missing_metadata() {
    use waing_bots_transport::google::WatchBatch;
    let items=(0..101).map(|i|json!({"message":{"id":format!("m{i}")}})).collect::<Vec<_>>();
    let page=json!({"historyId":"22","history":[{"id":"15","messagesAdded":items}]});
    let mut answers=vec![profile()];
    for i in 0..101 {
        if i%50==0 {answers.extend([profile(),ok(page.clone())]);}
        let mut message=mail();
        message["id"]=json!(format!("m{i}"));
        answers.push(if i==1{reply(404,"","{}")}else{ok(message)});
    }
    let fake=Fake::new(answers);
    let mut source=gmail(&fake);
    assert!(matches!(source.poll_watch(None,NOW),Ok(WatchBatch::Seeded)));
    let mut cursor=source.cursor().unwrap().to_owned();
    let mut after=0;
    for count in [49,50,1] {
        let mut next=gmail(&fake).with_cursor(&cursor).unwrap();
        let WatchBatch::Changes(batch)=next.poll_watch(Some(after),NOW+60).unwrap() else{panic!()};
        assert_eq!(batch.len(),count);
        after=batch.last().unwrap().id;
        cursor=next.cursor_after(after).unwrap().to_owned();
    }
    assert_eq!(after,100);
    assert_eq!(cursor,"22");
}

#[test]
fn filtered_history_crosses_page_limit() {
    use waing_bots_transport::google::WatchBatch;
    let mut answers=vec![profile()];
    for n in 1..=6 {
        if n == 6 { answers.push(profile()); }
        answers.push(ok(json!({"historyId":"20","nextPageToken":format!("p{n}"),
            "history":[{"id":format!("{}",n+2),"messagesAdded":[
                {"message":{"id":format!("m{n}"),"labelIds":["SENT"]}}]}]})));
    }
    answers.extend([history(),ok(mail())]);
    let fake=Fake::new(answers);
    let mut source=gmail(&fake).with_cursor("2").unwrap();
    assert!(matches!(source.poll_watch(None,NOW),Ok(WatchBatch::Changes(rows)) if rows.is_empty()));
    assert_eq!(source.cursor(),Some("7"));
    let mut resumed=gmail(&fake).with_cursor("7").unwrap();
    assert!(matches!(resumed.poll_watch(None,NOW+60),Ok(WatchBatch::Changes(rows)) if rows.len()==1));
    assert_eq!(resumed.cursor_after(1),Some("20"));
    let requests=(0..10).map(|_|fake.recv()).collect::<Vec<_>>();
    assert!(requests[7].contains("startHistoryId=7&"));
}

#[test]
fn uncheckpointable_history_returns_a_gap() {
    let mut replies=vec![profile()];
    for n in 1..=5 {
        replies.push(ok(json!({"historyId":"20","nextPageToken":format!("p{n}"),"history":[]})));
    }
    let fake=Fake::new(replies);
    let mut source=gmail(&fake).with_cursor("2").unwrap();
    assert!(matches!(source.poll_watch(None,NOW), Ok(waing_bots_transport::google::WatchBatch::Gap)));
    assert_eq!(source.cursor(),Some("2"));
}
