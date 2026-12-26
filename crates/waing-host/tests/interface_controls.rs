use serde_json::{Value, json};
use std::sync::Mutex;
use waing_host::{
    automation::*,
    cli::{Mode, Options},
    contracts::{Config, Owner, SessionId, SessionKey, SessionSpec},
    interactive,
};
#[derive(Default)]
struct Settings(Mutex<Vec<String>>);
impl Controls for Settings {
    fn bind(&self, mode: &str, has_ui: bool) {
        self.0.lock().unwrap().push(format!("{mode} {has_ui}"));
    }
    fn dispose(&self) {
        self.0.lock().unwrap().push("dispose".into());
    }
    fn configure(&self, ui: &mut interactive::Session) {
        ui.models.push("local/second".into());
    }
    fn set_model(&self, p: &str, id: &str) -> Reply<bool> {
        Ok(p == "local" && id == "second")
    }
    fn set_thinking(&self, level: &str) -> Reply<String> {
        Ok(level.to_lowercase())
    }
    fn compact(&self, focus: Option<&str>, deep: bool) -> Reply<Value> {
        Ok(json!({"focus":focus,"is_deep":deep}))
    }
    fn action(&self, action: interactive::Action) -> Reply<String> {
        match action {
            interactive::Action::Local(cmd) if cmd == "/memory status" => Ok("Memory ready".into()),
            _ => Err(SessionError),
        }
    }
}
fn drive(mode: Mode, input: &str) -> (String, Vec<String>) {
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "test".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let handle = owner
        .session(SessionSpec::Create(SessionKey {
            id: SessionId::new("chat").unwrap(),
            generation: 1,
        }))
        .unwrap();
    let settings = Settings::default();
    let app = NativeSession::new(
        SessionState {
            session_id: "chat".into(),
            cwd: "/fixture".into(),
            provider: "local".into(),
            model: "first".into(),
            thinking: "off".into(),
            count: 0,
        },
        &handle,
        |_| panic!("local controls must not start a turn"),
    )
    .with_controls(&settings);
    let mut out = vec![];
    assert_eq!(
        run_mode(
            &app,
            mode,
            "",
            &Options::default(),
            input.as_bytes(),
            &mut out
        )
        .unwrap(),
        0
    );
    drop(app);
    (
        String::from_utf8(out).unwrap(),
        settings.0.into_inner().unwrap(),
    )
}
#[test]
fn rpc_controls_update_only_after_acceptance() {
    let (out, log) = drive(
        Mode::Rpc,
        r#"{"id":0,"method":"set_model","params":{"provider":"local","id":"second"}}
{"id":1,"method":"set_model","params":{"provider":"other","id":"denied"}}
{"id":2,"method":"set_thinking","params":{"level":"HIGH"}}
{"id":3,"method":"compact","params":{"focus":"chapter","deep":true}}
{"id":4,"method":"get_state"}"#,
    );
    let frames: Vec<Value> = out
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(frames[1]["error"]["code"], "invalid_params");
    assert_eq!(
        frames[3]["result"]["compaction"],
        json!({"focus":"chapter","isDeep":true})
    );
    assert_eq!(frames[4]["result"]["model"]["id"], "second");
    assert_eq!(frames[4]["result"]["thinkingLevel"], "high");
    assert_eq!(log, ["rpc false", "dispose"]);
}
#[test]
fn interactive_authorized_actions() {
    let (out, log) = drive(
        Mode::Interactive,
        "/model second\n/session\n/memory status\n/exit\n",
    );
    assert!(
        out.contains("Model: local/second") && out.contains("Memory ready"),
        "{out}"
    );
    assert_eq!(log, ["interactive true", "dispose"]);
}
