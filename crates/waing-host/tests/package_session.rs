#![cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
//! Installed packages in a running chat: their commands, the names the chat
//! accepts, and `/reload`. Reference: `waing/tui/interactive_extensions.py`
//! (`_run_reload_command`, `_run_reload_body`, `_finish_extension_command`).
#[path = "parity_interface_support/mod.rs"]
mod support;
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
        mpsc,
    },
    time::Duration,
};
use waing_host::{
    automation::{
        Cancellation, Controls, NativeSession, Packages, Reply, Session, SessionState, run_mode,
    },
    cli::{Mode, Options},
    contracts::{Config, Error, Handle, Owner, SessionId, SessionKey, SessionSpec, Turn},
    extensions::{Package, Registration},
    interactive,
    package_api::{Bridge, Loaded, LocalHost, Profile, Scope, Service},
};

type Log = Arc<Mutex<Vec<String>>>;

/// Run the body elsewhere, so that a session waiting for itself fails the test.
fn within<T: Send + 'static>(body: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, result) = mpsc::channel();
    let run = std::thread::spawn(move || drop(done.send(body())));
    match result.recv_timeout(Duration::from_secs(20)) {
        Ok(value) => value,
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("the session waited for itself"),
        Err(_) => std::panic::resume_unwind(run.join().unwrap_err()),
    }
}

#[derive(Clone)]
struct Lab {
    _temp: Arc<tempfile::TempDir>,
    home: PathBuf,
    pin: String,
    log: Log,
    /// The extensions whose set was released, in order.
    released: Log,
    /// The session, once a test lets its packages reach back into it.
    shared: Arc<Mutex<Option<Arc<Loaded>>>>,
}
impl Lab {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        fs::create_dir(home.join("project")).unwrap();
        let pin = Service::initialize(&home.join("native"), Arc::new(LocalHost)).unwrap();
        Self {
            _temp: Arc::new(temp),
            home,
            pin,
            log: Log::default(),
            released: Log::default(),
            shared: Arc::default(),
        }
    }
    fn open(&self) -> Service {
        let profile = Profile {
            agent: self.home.join("native"),
            cwd: self.home.join("project"),
            expected_profile: Some(self.pin.clone()),
            trusted: true,
            offline: true,
        };
        Service::open(profile, Arc::new(LocalHost)).unwrap()
    }
    /// Create or replace a source package: one extension, one prompt, one skill.
    fn bundle(&self, name: &str, extension: &str, prompt: &str) {
        let dir = self.home.join("project").join(name);
        let files = [
            (
                "package.json".to_owned(),
                format!(r#"{{"version":"{extension}"}}"#),
            ),
            ("extensions/index.py".to_owned(), extension.to_owned()),
            (format!("prompts/{prompt}.md"), "Say hello.".to_owned()),
            (
                format!("skills/{prompt}-skill/SKILL.md"),
                "Help.".to_owned(),
            ),
        ];
        let _ = fs::remove_dir_all(&dir);
        for (file, body) in files {
            let path = dir.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
    }
    fn package(&self, verb: &str, source: &str) {
        let s = self.open();
        s.execute(
            Scope::Global,
            &s.reserve(Scope::Global).unwrap(),
            verb,
            Some(source),
        )
        .unwrap();
    }
    /// The installed packages, as a session holds them.
    fn loaded(&self) -> Loaded {
        let (service, bridge) = (self.open(), self.bridge());
        service
            .session(json!("model"), vec![], Some(bridge))
            .unwrap()
    }
    /// What a package does when it uses the session that loads or releases it.
    fn reach(&self) {
        let session = self.shared.lock().unwrap().clone();
        if let Some(session) = session {
            drop(session.host());
        }
    }
    /// A command named after the extension file's text. "bad" does not load,
    /// and "boom" loads a command that fails.
    fn bridge(&self) -> Bridge {
        let lab = self.clone();
        Box::new(move |path: &str, r: &mut Registration| {
            let body = fs::read_to_string(path).map_err(|e| e.to_string())?;
            if body == "bad" {
                return Err("bad candidate".into());
            }
            lab.reach();
            let (held, name) = (lab.clone(), body.clone());
            r.cleanup(move || {
                held.reach();
                held.released.lock().unwrap().push(name);
            });
            let (log, name) = (lab.log.clone(), body.clone());
            r.command(&body, move |args, _| {
                log.lock().unwrap().push(format!("{name}({args})"));
                if name == "boom" {
                    return Err("inside".into());
                }
                Ok(json!([]))
            });
            Ok(())
        })
    }
    /// Type `input` into a chat that uses the installed packages. `change`
    /// runs when the person types `/change`. Returns what the chat printed
    /// and the prompts that reached the model.
    fn chat(
        &self,
        input: &str,
        change: impl Fn() + Send + Sync + 'static,
    ) -> (String, Vec<String>) {
        let change = Arc::new(change);
        let fixture = Package::native("fixture", move |r| {
            let change = change.clone();
            r.command("change", move |_, _| {
                change();
                Ok(json!([]))
            });
            Ok(())
        });
        let packages = self
            .open()
            .session(json!("model"), vec![fixture], Some(self.bridge()))
            .unwrap();
        let (handle, state) = session();
        let prompts = Mutex::new(vec![]);
        let app = NativeSession::new(state, &handle, |request| {
            if let Turn::Prompt { text, .. } = request.turn {
                prompts.lock().unwrap().push(text);
            }
            Err(Error::Closed)
        })
        .with_extensions(&packages);
        let out = lines(&app, input);
        drop(app);
        (out, prompts.into_inner().unwrap())
    }
}

fn session() -> (Handle, SessionState) {
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "test".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let key = SessionKey {
        id: SessionId::new("chat").unwrap(),
        generation: 1,
    };
    let state = SessionState {
        session_id: "chat".into(),
        cwd: "/fixture".into(),
        provider: "local".into(),
        model: "first".into(),
        thinking: "off".into(),
        count: 0,
    };
    (owner.session(SessionSpec::Create(key)).unwrap(), state)
}

fn lines(app: &NativeSession, input: &str) -> String {
    let (mut out, options) = (vec![], Options::default());
    let code = run_mode(
        app,
        Mode::Interactive,
        "",
        &options,
        input.as_bytes(),
        &mut out,
    );
    assert_eq!(code.unwrap(), 0);
    String::from_utf8(out).unwrap()
}

const RELOADED: &str = "Extensions reloaded (extensions: 0; skills: 0; prompts: 0; themes: 0)";

#[test]
fn a_chat_runs_an_installed_packages_command() {
    let lab = Lab::new();
    lab.bundle("demo", "greet", "hello");
    lab.package("install", "./demo");
    let (out, prompts) = lab.chat("/greet now\n/exit\n", || {});
    assert_eq!(*lab.log.lock().unwrap(), ["greet(now)"]);
    let (quiet, _) = lab.chat("/exit\n", || {});
    assert_eq!(out, quiet, "a command that works prints nothing");
    assert!(prompts.is_empty(), "{prompts:?}");
}

#[test]
fn the_chats_own_commands_come_before_a_packages() {
    for typed in ["/memory status", "/operations", "/export"] {
        let name = typed[1..].split(' ').next().unwrap();
        let lab = Lab::new();
        lab.bundle("demo", name, "hello");
        lab.package("install", "./demo");
        let (out, _) = lab.chat(&format!("{typed}\n/exit\n"), || {});
        assert!(lab.log.lock().unwrap().is_empty(), "a package took {typed}");
        assert!(out.contains("Command unavailable in this session"), "{out}");
        // Nor is it offered a second time beside the chat's own name.
        let mut ui = interactive::Session::new("chat");
        Packages::configure(&lab.loaded(), &mut ui);
        assert!(ui.extensions.is_empty(), "{:?}", ui.extensions);
    }
}

#[test]
fn help_lists_reload_in_a_chat_with_packages() {
    let (out, _) = Lab::new().chat("/help\n/exit\n", || {});
    assert!(out.contains("/reload - Reload extensions"), "{out}");
}

#[test]
fn a_chat_accepts_an_installed_prompt_and_skill_by_name() {
    let lab = Lab::new();
    lab.bundle("demo", "greet", "hello");
    lab.package("install", "./demo");
    let typed = "/hello there\n/skill:hello-skill\n/absent\n/exit\n";
    let (out, prompts) = lab.chat(typed, || {});
    assert_eq!(prompts, ["/hello there", "/skill:hello-skill"]);
    assert_eq!(out.matches("Unknown command").count(), 1, "{out}");
    assert!(out.contains("Unknown command: /absent."), "{out}");
}

#[test]
fn a_failing_command_names_its_package() {
    let lab = Lab::new();
    lab.bundle("demo", "boom", "hello");
    lab.package("install", "./demo");
    let (out, _) = lab.chat("/boom\n/exit\n", || {});
    let said = out.lines().find(|l| l.contains("/boom")).unwrap_or(&out);
    assert!(
        said.starts_with("Extension command /boom failed ("),
        "{out}"
    );
    assert!(said.ends_with("index.py): inside"), "{out}");
}

#[test]
fn reload_brings_in_a_package_installed_after_the_chat_started() {
    let lab = Lab::new();
    lab.bundle("demo", "greet", "hello");
    let later = lab.clone();
    let typed = "/greet\n/change\n/greet\n/reload\n/greet again\n/hello\n/exit\n";
    let (out, prompts) = lab.chat(typed, move || later.package("install", "./demo"));
    // Installed, but not in this chat until it reloads.
    assert_eq!(out.matches("Unknown command: /greet.").count(), 2, "{out}");
    assert!(out.contains(RELOADED), "{out}");
    assert_eq!(*lab.log.lock().unwrap(), ["greet(again)"]);
    assert_eq!(prompts, ["/hello"]);
}

#[test]
fn a_failed_reload_keeps_the_commands_and_names_in_use() {
    let lab = Lab::new();
    lab.bundle("demo", "greet", "hello");
    lab.package("install", "./demo");
    let later = lab.clone();
    let typed = "/change\n/reload\n/greet\n/hello\n/other\n/exit\n";
    let (out, prompts) = lab.chat(typed, move || {
        later.bundle("demo", "bad", "other");
        later.package("update", "./demo");
    });
    let said = out.lines().find(|l| l.contains("reload")).unwrap_or(&out);
    assert!(said.starts_with("Extension reload failed: "), "{out}");
    assert!(said.ends_with("bad candidate"), "{out}");
    assert!(!out.contains("Extensions reloaded"), "{out}");
    assert_eq!(*lab.log.lock().unwrap(), ["greet()"]);
    assert_eq!(prompts, ["/hello"]);
    assert!(out.contains("Unknown command: /other."), "{out}");
}

#[test]
fn a_good_reload_follows_a_failed_one() {
    let lab = Lab::new();
    lab.bundle("demo", "greet", "hello");
    lab.package("install", "./demo");
    let (later, round) = (lab.clone(), AtomicUsize::new(0));
    let typed = "/change\n/reload\n/change\n/reload\n/wave\n/greet\n/exit\n";
    let (out, _) = lab.chat(typed, move || {
        later.bundle("demo", ["bad", "wave"][round.fetch_add(1, SeqCst)], "hello");
        later.package("update", "./demo");
    });
    assert_eq!(out.matches("Extension reload failed: ").count(), 1, "{out}");
    assert!(out.contains(RELOADED), "{out}");
    assert_eq!(*lab.log.lock().unwrap(), ["wave()"]);
    assert!(out.contains("Unknown command: /greet."), "{out}");
}

#[test]
fn reload_drops_a_package_removed_after_the_chat_started() {
    let lab = Lab::new();
    lab.bundle("demo", "greet", "hello");
    lab.package("install", "./demo");
    let later = lab.clone();
    let typed = "/change\n/greet\n/reload\n/greet\n/hello\n/skill:hello-skill\n/exit\n";
    let (out, prompts) = lab.chat(typed, move || later.package("remove", "./demo"));
    assert_eq!(*lab.log.lock().unwrap(), ["greet()"]);
    assert!(out.contains(RELOADED), "{out}");
    for name in ["greet", "hello", "skill:hello-skill"] {
        assert!(out.contains(&format!("Unknown command: /{name}.")), "{out}");
    }
    assert!(prompts.is_empty(), "{prompts:?}");
}

#[test]
fn reload_names_a_package_that_cannot_be_used() {
    let lab = Lab::new();
    lab.bundle("gone", "greet", "hello");
    let service = lab.open();
    service.attach("./gone").unwrap();
    fs::rename(lab.home.join("project/gone"), lab.home.join("moved")).unwrap();
    let packages = service.session(json!("model"), vec![], Some(lab.bridge()));
    let said = Packages::reload(&packages.unwrap()).unwrap();
    let problem = "package: ./gone: Package or its manifest cannot be used";
    assert_eq!(said, format!("{RELOADED}\n{problem}"));
}

#[test]
fn a_package_uses_the_session_while_it_loads_and_when_it_is_released() {
    let lab = Lab::new();
    lab.bundle("demo", "greet", "hello");
    lab.package("install", "./demo");
    let packages = Arc::new(lab.loaded());
    *lab.shared.lock().unwrap() = Some(packages.clone());
    let reloaded = within(move || packages.reload().is_ok());
    assert!(reloaded);
    assert_eq!(*lab.released.lock().unwrap(), ["greet"]);
    let session = lab.shared.lock().unwrap().take();
    drop(session);
}

#[test]
fn a_lease_keeps_its_set_through_a_session_reload() {
    let lab = Lab::new();
    lab.bundle("demo", "greet", "hello");
    lab.package("install", "./demo");
    let packages = lab.loaded();
    let lease = packages.host();
    lab.bundle("demo", "wave", "hello");
    lab.package("update", "./demo");
    packages.reload().unwrap();
    assert!(lease.execute("/greet").unwrap().is_some());
    assert!(packages.host().execute("/greet").unwrap().is_none());
    assert!(packages.host().execute("/wave").unwrap().is_some());
    assert!(
        lab.released.lock().unwrap().is_empty(),
        "the old set is in use"
    );
    drop(lease);
    assert_eq!(*lab.released.lock().unwrap(), ["greet"]);
}

#[test]
fn reload_reports_a_package_that_was_already_broken() {
    let lab = Lab::new();
    lab.bundle("demo", "bad", "hello");
    lab.package("install", "./demo");
    let (out, prompts) = lab.chat("/reload\n/hello\n/exit\n", || {});
    let count = "Extensions reloaded (extensions: 1; skills: 0; prompts: 0; themes: 0)";
    assert!(out.contains(count), "{out}");
    let said = out.lines().find(|l| l.starts_with("extension: "));
    assert!(
        said.is_some_and(|l| l.ends_with("index.py: bad candidate")),
        "{out}"
    );
    assert_eq!(prompts, ["/hello"]);
}

#[test]
fn a_chat_without_packages_leaves_reload_to_its_owner() {
    let (handle, state) = session();
    let app = NativeSession::new(state, &handle, |_| Err(Error::Closed));
    let out = lines(&app, "/help\n/reload\n/exit\n");
    assert!(out.contains("Command unavailable in this session"), "{out}");
    assert!(!out.contains("/reload - "), "{out}");
}

/// Packages that name one prompt after the number of reloads so far, and
/// have one command, which fails.
#[derive(Default)]
struct Counted(Mutex<usize>);
impl Packages for Counted {
    fn configure(&self, ui: &mut interactive::Session) {
        ui.templates = vec![format!("v{}", self.0.lock().unwrap())];
        ui.extensions = vec!["ping".into()];
    }
    fn reload(&self) -> Result<String, String> {
        *self.0.lock().unwrap() += 1;
        Ok("Extensions reloaded".into())
    }
    fn run(&self, text: &str) -> Option<Result<(), String>> {
        (text == "/ping").then(|| Err("ping failed".into()))
    }
}

/// The scripted terminal session, with packages.
struct Scripted(support::App, Counted);
impl Session for Scripted {
    fn extensions(&self) -> Option<&dyn Packages> {
        Some(&self.1)
    }
    fn controls(&self) -> Option<&dyn Controls> {
        self.0.controls()
    }
    fn bind(&self, mode: &str, ui: bool) {
        self.0.bind(mode, ui)
    }
    fn dispose(&self) {
        self.0.dispose()
    }
    fn state(&self) -> Reply<SessionState> {
        self.0.state()
    }
    fn history(&self) -> Vec<Value> {
        vec![]
    }
    fn turn(
        &self,
        t: waing_host::automation::Turn,
        c: &Cancellation,
        e: &mut dyn FnMut(Value),
    ) -> Reply<Vec<Value>> {
        self.0.turn(t, c, e)
    }
    fn set_model(&self, provider: &str, id: &str) -> Reply<bool> {
        self.0.set_model(provider, id)
    }
    fn set_thinking(&self, level: &str) -> Reply<String> {
        self.0.set_thinking(level)
    }
    fn compact(&self, focus: Option<&str>, deep: bool) -> Reply<Value> {
        self.0.compact(focus, deep)
    }
}

#[test]
fn a_terminal_reloads_between_turns_and_then_knows_the_new_names() {
    let (app, release) = support::App::new();
    let end = support::attend(Scripted(app, Counted::default()), |p, _, _| {
        p.press("hold\r");
        p.expect("Working");
        p.press("/reload\r");
        p.expect("Wait for the current response to finish before reloading.");
        release.send(()).unwrap();
        p.expect("released");
        p.press("/v1\r");
        p.expect("Unknown command: /v1.");
        p.press("/reload\r");
        p.expect("Extensions reloaded");
        p.press("/v1\r");
        p.expect("</v1>");
        p.press("/ping\r");
        p.expect("ping failed");
        p.press("/exit\r");
    });
    assert_eq!(end.code.unwrap(), 0);
    assert_eq!(*end.app.1.0.lock().unwrap(), 1, "the refused reload ran");
}

#[test]
fn a_terminal_without_packages_leaves_reload_to_its_owner_during_a_turn() {
    let (app, release) = support::App::new();
    let end = support::attend(app, |p, _, _| {
        p.press("hold\r");
        p.expect("Working");
        p.press("/reload\r");
        p.expect("Command unavailable in this session");
        release.send(()).unwrap();
        p.expect("released");
        p.press("/exit\r");
    });
    assert_eq!(end.code.unwrap(), 0);
}
