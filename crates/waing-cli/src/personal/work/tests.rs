use super::*;

#[test]
fn work_results_bind_ids_generations_and_page_size() {
    let chat = "a".repeat(32);
    let req = json!({"action":"list","limit":1});
    let row = json!({"kind":"link","chatId":chat,"generation":2,"current":false,"state":"unknown"});
    assert!(valid(&req, &json!({"work":[row],"more":2})));
    assert!(!valid(&req, &json!({"work":[row,row],"more":0})));
    let mut hidden = row.clone();
    hidden["dispatch"] = json!("private");
    assert!(!valid(&req, &json!({"work":[hidden],"more":0})));
    let retry = json!({"action":"sendRunAgain","sessionId":chat});
    assert!(valid(&retry, &json!({"sessionId":chat})));
    assert!(!valid(&retry, &json!({"sessionId":"b".repeat(32)})));
    let show = json!({"action":"inspect","workId":1,"generation":3});
    let mut reservation = json!({"kind":"reservation","chatId":chat,"workId":1,"generation":3,
        "itemId":"item","state":"unknown","report":null});
    assert!(valid(&show, &reservation));
    reservation["generation"] = json!(4);
    assert!(!valid(&show, &reservation));
}

#[test]
fn caller_rejects_unapproved_work_controls_and_workspace_details() {
    let chat="a".repeat(32);
    let operation="b".repeat(32);
    let base="c".repeat(40);
    assert!(allowed(&json!({"action":"list","limit":100,"offset":0})));
    assert!(allowed(&json!({"action":"sendRunAgain","sessionId":chat,"runId":"run-1"})));
    assert!(allowed(&json!({"action":"chooseBase","workId":1,"generation":2,
        "operationId":operation,"base":base})));
    for request in [
        json!({"action":"stop","workId":1,"generation":2,"operationId":operation,"approved":true}),
        json!({"action":"steer","workId":1,"generation":2,"operationId":operation,"text":"\u{0000}"}),
        json!({"action":"takeOver","workId":1,"generation":2,"operationId":operation,"chat":"other"}),
        json!({"action":"chooseBase","workId":1,"generation":2,"operationId":operation,"base":"C".repeat(40)}),
    ] { assert!(!allowed(&request)); }
    let inspect=json!({"action":"inspect","workId":1,"generation":2});
    let private=json!({"kind":"reservation","chatId":chat,"workId":1,"generation":2,
        "itemId":"item","state":"unknown","report":null,
        "workspace":{"branch":"private","checks":"passed","pullRequest":"#42"}});
    assert!(!valid(&inspect,&private));
}
