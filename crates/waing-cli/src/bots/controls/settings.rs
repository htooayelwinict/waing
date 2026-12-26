use super::*;

#[test]
fn settings_pages_project_counts_and_keep_the_server_epoch_and_rule_revision(){
    let base=json!({"bot":"a".repeat(32),"roster":"b".repeat(32)});
    let q=json!({"base":base,"session":"c".repeat(32),"section":"permissions"});
    let page=project(&q,&json!({"hostMcpServers":false,"epoch":4,"servers":[{"config":"hidden"}]})).unwrap();
    assert!(!page.to_string().contains("hidden"));
    let action=&page["choices"][0]["request"];
    let change=change(action).unwrap();
    assert_eq!(change["request"]["expectedEpoch"],4);
    assert_eq!(change["request"]["enabled"],true);
    let q=json!({"base":base,"section":"schedules"});
    let page=project(&q,&json!({"automations":[{"id":"d".repeat(32),"name":"Daily",
        "revision":7,"enabled":true,"prompt":"hidden"}],"nextCursor":"3"})).unwrap();
    assert!(!page.to_string().contains("hidden"));
    let update=self::change(&page["choices"][0]["request"]).unwrap();
    assert_eq!(update["request"]["revision"],7);
    assert_eq!(update["request"]["updates"],json!({"enabled":false}));
    assert_eq!(page["choices"][1]["open"]["cursor"],"3");
    assert!(self::change(&json!({"action":"settingsControl","kind":"runNow","base":base})).is_none());
}

pub(crate) fn page(query:&Value)->Option<Value>{
    let base=&query["base"];
    let get=|panel:&str,request:Value|read(base,json!({"panel":panel,"request":request}));
    let value=match query["section"].as_str()?{
        "launch"=>get("identity",json!({"action":"read"}))?,
        "permissions" if id(&query["session"])=>get("tools",json!({"action":"context","sessionId":query["session"]}))?,
        "schedules"=>{
            let mut r=json!({"action":"list","limit":20});
            if let Some(cursor)=query.get("cursor"){r["cursor"]=cursor.clone();}
            get("schedules",r)?
        }
        "connectors"=>{
            let choices=[("GitHub","github"),("Linear","linear"),("Discord","discord"),("Google","google"),
                ("Telegram","telegram"),("Slack","slack"),("Lark / Feishu","lark"),
                ("Composio","composio"),("Webhooks","webhooks")].into_iter().map(|(label,key)|
                    json!({"label":label,"open":{"view":"settings","section":key,"base":base}})).collect::<Vec<_>>();
            return Some(json!({"title":"Connectors","body":"Select a local configuration to inspect.",
                "choices":choices}));
        }
        "slack"=>get("slack",json!({"action":"summary"}))?,
        kind @ ("github"|"linear"|"discord"|"telegram"|"lark")=>get(kind,json!({"action":"state"}))?,
        "google"=>get("google",json!({"action":"google.status"}))?,
        "composio"=>get("composio",json!({"action":"status"}))?,
        "webhooks"=>get("webhooks",json!({"action":"list"}))?,
        _=>return None,
    };
    project(query,&value)
}

fn project(q:&Value,data:&Value)->Option<Value>{
    let mut choices=vec![];
    let base=&q["base"];
    let count=|key:&str|data[key].as_array().map(Vec::len);
    let watches=||Some(format!("{}{}",count("watches")?,if data["more"]==true{"+"}else{""}));
    let state=|yes:bool|if yes {"on"} else {"off"};
    let (title,body)=match q["section"].as_str()?{
        "launch"=>{
            let v=&data["launch"];
            let value=|key:&str|v[key].as_str().unwrap_or("default");
            ("Agent and launch defaults",format!("Agent · {}\nModel · {}\nEffort · {}\nSkills · {}\nProjects · {}",
                value("agent"),value("model"),value("effort"),v["skills"].as_array()?.len(),v["projects"].as_array()?.len()))
        }
        "permissions"=>{
            let enabled=data["hostMcpServers"].as_bool()?;
            let epoch=data["epoch"].as_i64()?;
            let label=if enabled{"Stop sharing host servers"}else{"Allow approved host servers"};
            choices.push(json!({"label":label,"confirm":format!("{label} for this Bot?"),
                "request":{"action":"settingsControl","kind":"servers","base":base,
                    "enabled":!enabled,"session":q["session"],"epoch":epoch}}));
            ("Permissions and abilities",format!("Host servers · {}\nVisible remote servers · {}",state(enabled),count("servers")?))
        }
        "schedules"=>{
            for item in data["automations"].as_array()? {
                let enabled=item["enabled"].as_bool()?;
                let label=format!("{} · {}",if enabled{"Pause"}else{"Enable"},item["name"].as_str()?);
                choices.push(json!({"label":label,"confirm":format!("{label}?"),
                    "request":{"action":"settingsControl","kind":"schedule","base":base,
                        "enabled":!enabled,"id":item["id"],"revision":item["revision"]}}));
            }
            if let Some(cursor)=data["nextCursor"].as_str(){
                let mut next=q.clone();
                next["cursor"]=json!(cursor);
                choices.push(json!({"label":"Older schedules","open":next}));
            }
            ("Schedules and automations",if choices.is_empty(){"No schedules saved."}else{"Select a schedule to change its status."}.into())
        }
        "github"=>("GitHub",format!("Repository watches · {}",watches()?)),
        "linear"=>("Linear",format!("Issue watches · {}",watches()?)),
        "slack"=>("Slack",format!("Active installations · {}",data["installations"].as_u64()?)),
        "telegram"=>("Telegram",format!("Configured bots · {}",count("bots")?)),
        "lark"=>("Lark / Feishu",format!("Saved apps · {}",count("apps")?)),
        "discord"=>("Discord",format!("Saved routes · {}",count("installations")?)),
        "google"=>("Google",format!("Bot access · {}\nVisible accounts · {}",state(data["on"].as_bool()?),count("visible")?)),
        "composio"=>("Composio",format!("Project configured · {}",state(data["configured"].as_bool()?))),
        "webhooks"=>("Webhooks",format!("Saved hooks · {}",count("hooks")?)),
        _=>return None,
    };
    Some(json!({"title":title,"body":body,"choices":choices}))
}

fn change(q:&Value)->Option<Value>{
    let base=&q["base"];
    if !id(&base["bot"]) || !id(&base["roster"]){return None;}
    let enabled=q["enabled"].as_bool()?;
    let (panel,request)=match q["kind"].as_str()?{
        "servers" if id(&q["session"])=>("tools",json!({"action":"setHostServers",
            "sessionId":q["session"],"enabled":enabled,"expectedEpoch":q["epoch"].as_u64()?})),
        "schedule" if id(&q["id"])=>("schedules",json!({"action":"update","id":q["id"],
            "revision":q["revision"].as_u64()?,"updates":{"enabled":enabled}})),
        _=>return None,
    };
    Some(json!({"panel":panel,"bot":base["bot"],"roster":base["roster"],"request":request}))
}

pub(crate) fn act(q:&Value)->String{
    let failed="Settings change unconfirmed. Reopen Bots to check the saved state.";
    let Some(command)=change(q) else{return failed.into()};
    let Some(mut client)=client(&q["base"]) else{return failed.into()};
    let Ok(result)=client.panel(&command) else{return failed.into()};
    match q["kind"].as_str(){
        Some("servers") if result["hostMcpServers"]==q["enabled"]=>"Updated host server access".into(),
        Some("schedule") if result["automation"]["id"]==q["id"] && result["automation"]["enabled"]==q["enabled"]
            =>"Updated schedule".into(),
        _=>failed.into(),
    }
}

#[test]
fn chat_connector_summaries_do_not_echo_accounts(){
    for (section,data) in [
        ("telegram",json!({"bots":[{"name":"hidden"}]})),
        ("lark",json!({"apps":[{"appId":"hidden"}]})),
        ("slack",json!({"installations":1})),
    ]{
        let page=project(&json!({"section":section}),&data).unwrap();
        assert!(page["body"].as_str().unwrap().contains('1'));
        assert!(!page.to_string().contains("hidden"));
    }
}

#[test]
fn incomplete_tracker_counts_are_marked(){
    let page=project(&json!({"section":"linear"}),&json!({"watches":[{}],"more":true})).unwrap();
    assert!(page["body"].as_str().unwrap().contains("1+"));
}

#[test]
fn connector_choices_keep_their_order_and_open_only_local_settings() {
    let base = json!({"bot":"a".repeat(32),"roster":"b".repeat(32)});
    let menu = page(&json!({"section":"connectors","base":base})).unwrap();
    let choices = menu["choices"].as_array().unwrap();
    let expected = [
        ("GitHub", "github"), ("Linear", "linear"), ("Discord", "discord"),
        ("Google", "google"), ("Telegram", "telegram"), ("Slack", "slack"),
        ("Lark / Feishu", "lark"), ("Composio", "composio"), ("Webhooks", "webhooks"),
    ];
    assert_eq!(choices.len(), expected.len());
    for (choice, (label, section)) in choices.iter().zip(expected) {
        assert_eq!(choice, &json!({
            "label": label, "open": {"view":"settings","section":section,"base":base}
        }));
    }
}
