//! Process death at each durable package boundary. A child reaches the cut and
//! exits without unwinding. The parent then reopens the profile.
use super::{LocalHost, PackageError, Profile, Scope, Service};
use std::{
    cell::RefCell,
    fs,
    path::Path,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};

const CUT: &str = "WAING_PARITY_CUT";
const ARGS: &str = "WAING_PARITY_ARGS";
const LIMIT: &str = "WAING_PARITY_LIMIT";
const REACHED: i32 = 86;

type Act = Box<dyn Fn(&str)>;
/// Called at production boundaries in test builds only.
pub(super) fn hit(point: &str) {
    MEDDLE.with_borrow(|act| {
        if let Some(act) = act {
            act(point)
        }
    });
    let Ok(cut) = std::env::var(CUT) else { return };
    let (name, nth) = cut.split_once('#').unwrap_or((&cut, "1"));
    if name == point && (SEEN.fetch_add(1, Relaxed) + 1).to_string() == nth {
        std::process::exit(REACHED)
    }
}
thread_local! { static MEDDLE: RefCell<Option<Act>> = const { RefCell::new(None) }; }
/// Let the system kill this process at its first write past a file offset.
pub(super) fn limit_writes() {
    unsafe extern "C" {
        fn setrlimit(resource: i32, limit: *const [u64; 2]) -> i32;
    }
    const FILE_SIZE: i32 = 1;
    if let Some(bytes) = std::env::var(LIMIT).ok().and_then(|n| n.parse().ok()) {
        assert_eq!(unsafe { setrlimit(FILE_SIZE, &[bytes; 2]) }, 0);
    }
}
static SEEN: AtomicUsize = AtomicUsize::new(0);
thread_local! { static COPIES: RefCell<Option<Vec<fs::File>>> = const { RefCell::new(None) }; }

struct Copies;
impl Copies {
    fn start() -> Self {
        COPIES.with_borrow_mut(|kept| {
            assert!(kept.is_none());
            *kept = Some(Vec::new());
        });
        Self
    }

    fn len(&self) -> usize {
        COPIES.with_borrow(|kept| kept.as_ref().unwrap().len())
    }

    fn discard_before(&self, index: usize) {
        COPIES.with_borrow_mut(|kept| drop(kept.as_mut().unwrap().drain(..index)));
    }
}
impl Drop for Copies {
    fn drop(&mut self) {
        drop(COPIES.take());
    }
}

/// A starting child process briefly owns a copy of every open handle.
pub(super) fn keep_copy(file: &fs::File) {
    COPIES.with_borrow_mut(|kept| {
        if let Some(kept) = kept {
            // Leave room for the operation under the Mac's 256-descriptor limit.
            assert!(kept.len() < 96, "too many live package lock copies");
            kept.push(file.try_clone().unwrap())
        }
    })
}
fn open(home: &Path, pin: &str) -> Service {
    open_as(Kind::Local, home, pin)
}
/// How the package under test is supplied.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Local,
    Pyproject,
    Git,
}
const KINDS: [Kind; 3] = [Kind::Local, Kind::Pyproject, Kind::Git];
impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Local => "local",
            Kind::Pyproject => "pyproject",
            Kind::Git => "git",
        }
    }
    fn named(name: &str) -> Self {
        *KINDS.iter().find(|k| k.name() == name).unwrap()
    }
    fn source(self, home: &Path) -> String {
        match self {
            Kind::Git => format!("git+file://{}@main", home.join("demo.git").display()),
            _ => "./demo".into(),
        }
    }
}
fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
/// Supply `version` of the package in the form `kind` reads.
fn put_as(kind: Kind, home: &Path, version: u32) {
    if kind == Kind::Git {
        // The package is the root of a work tree that pushes to demo.git.
        let base = home.join("demo-work");
        let work = base.join("project/demo");
        put(&base, version);
        fs::create_dir_all(home.join("project")).unwrap();
        if !work.join(".git").exists() {
            git(home, &["init", "-q", "--bare", "demo.git"]);
            git(&work, &["init", "-q"]);
        }
        let bare = home.join("demo.git");
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "--allow-empty", "-m", "v"]);
        git(
            &work,
            &[
                "push",
                "-q",
                "-f",
                bare.to_str().unwrap(),
                "HEAD:refs/heads/main",
            ],
        );
        return;
    }
    put(home, version);
    if kind == Kind::Pyproject {
        let dir = home.join("project/demo");
        fs::remove_file(dir.join("package.json")).unwrap();
        let text = format!("[project]\nname = \"demo\"\nversion = \"{version}\"\n");
        fs::write(dir.join("pyproject.toml"), text).unwrap();
    }
}
fn open_as(kind: Kind, home: &Path, pin: &str) -> Service {
    Service::open(
        Profile {
            agent: home.join("native"),
            cwd: home.join("project"),
            expected_profile: Some(pin.into()),
            trusted: true,
            offline: kind != Kind::Git,
        },
        Arc::new(LocalHost),
    )
    .unwrap()
}
fn put(home: &Path, version: u32) {
    let dir = home.join("project/demo");
    fs::create_dir_all(dir.join("prompts")).unwrap();
    for file in ["one.md", "two.md"] {
        fs::write(dir.join("prompts").join(file), version.to_string()).unwrap();
    }
    let manifest = format!(r#"{{"version":"{version}"}}"#);
    fs::write(dir.join("package.json"), manifest).unwrap();
}
fn hidden(root: &Path) -> Vec<String> {
    fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with('.') && n != ".package-owner")
        .collect()
}
fn versions(s: &Service, scope: Scope) -> Vec<String> {
    let rows = s.inventory(scope).unwrap();
    rows.into_iter().map(|r| r.version.unwrap()).collect()
}

#[test]
fn cut_child() {
    let Ok(args) = std::env::var(ARGS) else {
        return;
    };
    let args: Vec<&str> = args.split('|').collect();
    let [home, pin, scope, id, verb, kind] = args[..] else {
        panic!("{args:?}")
    };
    let scope = if scope == "global" {
        Scope::Global
    } else {
        Scope::Project
    };
    let (kind, home) = (Kind::named(kind), Path::new(home));
    let _ = open_as(kind, home, pin).execute(scope, id, verb, Some(&kind.source(home)));
}

struct Case {
    _temp: tempfile::TempDir,
    home: std::path::PathBuf,
    pin: String,
    scope: Scope,
    id: String,
    verb: &'static str,
    kind: Kind,
}
impl Case {
    /// Seed the old version, then interrupt `verb` at `cut` in a child.
    fn interrupted(scope: Scope, verb: &'static str, cut: &str) -> Self {
        Self::interrupted_as(Kind::Local, scope, verb, cut)
    }
    fn interrupted_as(kind: Kind, scope: Scope, verb: &'static str, cut: &str) -> Self {
        let case = Self::prepared(kind, scope, verb);
        let out = case.child(CUT, cut);
        assert_eq!(
            out.status.code(),
            Some(REACHED),
            "{verb} {cut}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        case
    }
    /// The old version is in place and an ID is reserved for `verb`.
    fn prepared(kind: Kind, scope: Scope, verb: &'static str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        put_as(kind, &home, 1);
        let pin = Service::initialize(&home.join("native"), Arc::new(LocalHost)).unwrap();
        let s = open_as(kind, &home, &pin);
        if scope == Scope::Project {
            s.enroll_project(&home.join("project")).unwrap();
        }
        if verb != "install" {
            let id = s.reserve(scope).unwrap();
            s.execute(scope, &id, "install", Some(&kind.source(&home)))
                .unwrap();
            put_as(kind, &home, 2);
        }
        let id = s.reserve(scope).unwrap();
        Self {
            _temp: temp,
            home,
            pin,
            scope,
            id,
            verb,
            kind,
        }
    }
    /// Run this case's operation in a child process.
    fn child(&self, key: &str, value: &str) -> std::process::Output {
        self.child_with(&[(key, value)])
    }
    fn child_with(&self, env: &[(&str, &str)]) -> std::process::Output {
        let name = if self.scope == Scope::Global {
            "global"
        } else {
            "project"
        };
        let home = self.home.to_str().unwrap();
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "packages::parity_packages::cut_child"])
            .envs(env.iter().copied())
            .env(
                ARGS,
                [home, &self.pin, name, &self.id, self.verb, self.kind.name()].join("|"),
            )
            .output()
            .unwrap()
    }
    fn open(&self) -> Service {
        open_as(self.kind, &self.home, &self.pin)
    }
    fn source(&self) -> String {
        self.kind.source(&self.home)
    }
    fn put(&self, version: u32) {
        put_as(self.kind, &self.home, version)
    }
    fn root(&self) -> std::path::PathBuf {
        let base = match self.scope {
            Scope::Global => self.home.join("native"),
            _ => self.home.join("project/.waing"),
        };
        base.join("packages")
    }
    fn before(&self) -> Vec<&str> {
        if self.verb == "install" {
            vec![]
        } else {
            vec!["1"]
        }
    }
    fn after(&self) -> Vec<&str> {
        match self.verb {
            "install" => vec!["1"],
            "update" => vec!["2"],
            _ => vec![],
        }
    }
}
/// Every kind of source at every cut. `fetched` exists only for Git.
fn cases(cuts: &[&str], verbs: &[&'static str], check: impl Fn(Case, &str)) {
    for kind in KINDS {
        for scope in [Scope::Global, Scope::Project] {
            for &verb in verbs {
                for cut in cuts
                    .iter()
                    .filter(|c| kind == Kind::Git || **c != "fetched")
                {
                    let label = format!("{kind:?} {} {verb} {cut}", scope as u8);
                    check(Case::interrupted_as(kind, scope, verb, cut), &label);
                }
            }
        }
    }
}

#[test]
fn interruption_before_the_decision_keeps_the_old_version() {
    cases(
        &["admitted", "named", "fetched", "staged", "sealed"],
        &["install", "update"],
        |case, label| {
            for _ in 0..2 {
                assert_eq!(versions(&case.open(), case.scope), case.before());
            }
            let s = case.open();
            let source = case.source();
            let run = || s.execute(case.scope, &case.id, case.verb, Some(&source));
            let receipt = run().unwrap();
            assert_eq!(receipt["applied"], 1, "{label}");
            assert_eq!(receipt, run().unwrap(), "{label}");
            assert_eq!(versions(&s, case.scope), case.after(), "{label}");
            assert_eq!(hidden(&case.root()).len(), 1, "{label}");
        },
    );
}

#[test]
fn abandoning_an_interrupted_stage_reclaims_it() {
    cases(
        &["named", "fetched", "staged", "sealed"],
        &["install", "update"],
        |case, label| {
            let s = case.open();
            assert_eq!(
                s.abandon(case.scope, &case.id).unwrap()["state"],
                "abandoned"
            );
            assert_eq!(versions(&s, case.scope), case.before(), "{label}");
            assert_eq!(hidden(&case.root()).len(), case.before().len(), "{label}");
        },
    );
}

#[test]
fn interruption_after_the_decision_completes_it() {
    let after = ["committed", "settings", "linked", "released"];
    let check = |case: Case, label: &str| {
        for _ in 0..2 {
            let s = case.open();
            assert_eq!(versions(&s, case.scope), case.after(), "{label}");
        }
        // The source may change again. A replay reports the recorded result.
        case.put(9);
        let s = case.open();
        let receipt = s
            .execute(case.scope, &case.id, case.verb, Some(&case.source()))
            .unwrap();
        assert_eq!(receipt["applied"], 1, "{label}");
        assert_eq!(versions(&s, case.scope), case.after(), "{label}");
        s.reserve(case.scope).unwrap();
        assert_eq!(hidden(&case.root()).len(), case.after().len(), "{label}");
    };
    cases(&after, &["install", "update", "remove"], check);
}

#[test]
fn only_generated_empty_stages_are_tidied() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    put(&home, 1);
    let pin = Service::initialize(&home.join("native"), Arc::new(LocalHost)).unwrap();
    let s = open(&home, &pin);
    let root = home.join("native/packages");
    // Only a version 4 UUID, as `Stage::create` makes, is ours (A39).
    let id = "0123456789ab4def8123456789abcdef";
    let kept = [
        ".stage-notes".into(),
        ".stage-0123456789abcdef0123456789abcdef".into(),
        ".stage-0123456789ab4def0123456789abcdef".into(),
        format!(".stage-{}", &id[1..]),
        format!(".stage-{id}0"),
        format!(".stage-{}", "ABCDEF0123456789".repeat(2)),
    ];
    for name in kept.iter().chain([&format!(".stage-{id}")]) {
        fs::create_dir(root.join(name)).unwrap();
    }
    let op = s.reserve(Scope::Global).unwrap();
    s.execute(Scope::Global, &op, "install", Some("./demo"))
        .unwrap();
    for name in &kept {
        assert!(root.join(name).is_dir(), "{name}");
    }
    assert!(!root.join(format!(".stage-{id}")).exists());
}

#[test]
fn a_replaced_stage_is_not_deleted() {
    let case = Case::interrupted(Scope::Global, "install", "sealed");
    let root = case.root();
    let name = hidden(&root).remove(0);
    fs::rename(root.join(&name), case.home.join("aside")).unwrap();
    fs::create_dir(root.join(&name)).unwrap();
    fs::write(root.join(&name).join("mine"), "keep").unwrap();
    let s = open(&case.home, &case.pin);
    s.abandon(case.scope, &case.id).unwrap();
    assert_eq!(fs::read(root.join(&name).join("mine")).unwrap(), b"keep");
    assert!(versions(&s, case.scope).is_empty());
}

#[test]
fn released_locks_are_free_while_a_child_still_copies_them() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    {
        let copies = Copies::start();
        let owner = super::binding::Lock::open(&home).unwrap();
        owner.take(true).unwrap();
        // A separate open conflicts with the owner even in this process.
        let contender = fs::File::open(&home).unwrap();
        assert!(
            matches!(contender.try_lock(), Err(fs::TryLockError::WouldBlock)),
            "the live owner must block another open"
        );
        drop(owner);
        contender
            .try_lock()
            .expect("owner drop must unlock its copy");
        assert_eq!(copies.len(), 1);
    }

    let copies = Copies::start();
    let mut discarded = 0;
    put(&home, 1);
    let pin = Service::initialize(&home.join("native"), Arc::new(LocalHost)).unwrap();
    let s = open(&home, &pin);
    s.enroll_project(&home.join("project")).unwrap();
    for scope in [Scope::Global, Scope::Project] {
        for verb in ["install", "update", "remove"] {
            let id = s.reserve(scope).unwrap();
            s.execute(scope, &id, verb, Some("./demo")).unwrap();
            drop(s.inventory(scope).unwrap());
            let before_selection = copies.len();
            drop(s.select(&[]).unwrap());
            assert!(copies.len() > before_selection);
            // Keep selection's handles live into the next reservation.
            copies.discard_before(before_selection);
            discarded += before_selection;
        }
        s.reserve(scope).unwrap();
    }
    assert!(hidden(&home.join("native/packages")).is_empty());
    assert!(hidden(&home.join("project/.waing/packages")).is_empty());
    assert!(discarded + copies.len() > 50);
}

fn proof(case: &Case) -> Vec<u8> {
    fs::read(case.root().with_file_name(".package-revision")).unwrap()
}
/// Catalog saves so far, from the revision in the proof file.
fn saves(root: &Path) -> i64 {
    let raw = fs::read(root.with_file_name(".package-revision")).unwrap();
    let value: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    value[0][2][1].as_i64().unwrap()
}

#[test]
fn cleanup_and_staging_add_no_catalog_saves() {
    // Every save has a moment that a killed process cannot recover from.
    for verb in ["install", "update", "remove"] {
        let case = Case::interrupted(Scope::Global, verb, "IntentFile#1");
        let s = open(&case.home, &case.pin);
        let before = saves(&case.root());
        s.execute(case.scope, &case.id, verb, Some("./demo"))
            .unwrap();
        assert_eq!(saves(&case.root()) - before, 3, "{verb}");
        assert_eq!(hidden(&case.root()).len(), case.after().len(), "{verb}");
    }
    // Updating everything: one admission, then two saves for each package.
    let case = Case::interrupted(Scope::Global, "update", "IntentFile#1");
    let s = open(&case.home, &case.pin);
    let other = case.home.join("project/other");
    fs::create_dir(&other).unwrap();
    let mut id = s.reserve(case.scope).unwrap();
    s.execute(case.scope, &id, "install", Some("./other"))
        .unwrap();
    id = s.reserve(case.scope).unwrap();
    let before = saves(&case.root());
    let receipt = s.execute(case.scope, &id, "update", None).unwrap();
    assert_eq!(receipt["applied"], 2);
    assert_eq!(saves(&case.root()) - before, 5);
    assert_eq!(hidden(&case.root()).len(), 2);
}

#[test]
fn death_before_an_intent_leaves_the_scope_usable() {
    cases(
        &["IntentFile#1", "IntentFile#2", "IntentFile#3"],
        &["install", "update", "remove"],
        |case, label| {
            let left = case
                .root()
                .with_file_name(".package-catalog.sqlite3-journal");
            assert!(left.exists(), "{label}");
            let kept = proof(&case);
            let s = case.open();
            let seen = versions(&s, case.scope);
            assert!(seen == case.before() || seen == case.after(), "{label}");
            if label.ends_with("#1") {
                // Reading never writes to the profile.
                assert!(left.exists() && proof(&case) == kept, "{label}");
            }
            s.execute(case.scope, &case.id, case.verb, Some(&case.source()))
                .unwrap();
            assert_eq!(versions(&s, case.scope), case.after(), "{label}");
            s.reserve(case.scope).unwrap();
            assert_eq!(hidden(&case.root()).len(), case.after().len(), "{label}");
        },
    );
}

#[test]
fn death_after_an_intent_stays_refused_and_unchanged() {
    cases(
        &["IntentRename#1", "Armed#1", "IntentRename#2", "Armed#2"],
        &["install"],
        |case, label| {
            let kept = proof(&case);
            for _ in 0..2 {
                let s = case.open();
                let refused = [
                    s.inventory(case.scope).err(),
                    s.select(&[]).err(),
                    s.execute(case.scope, &case.id, case.verb, Some(&case.source()))
                        .err(),
                ];
                for error in refused {
                    assert!(
                        matches!(error, Some(PackageError::Unknown)),
                        "{label} {error:?}"
                    );
                }
            }
            assert_eq!(proof(&case), kept, "{label}");
        },
    );
}

#[test]
fn selection_finishes_a_commit_whose_process_died() {
    cases(
        &["Committed#1", "Committed#2", "Committed#3"],
        &["install"],
        |case, label| {
            let s = case.open();
            s.select(&[]).unwrap_or_else(|e| panic!("{label} {e:?}"));
            s.execute(case.scope, &case.id, case.verb, Some(&case.source()))
                .unwrap();
            assert_eq!(versions(&s, case.scope), ["1"], "{label}");
        },
    );
}

/// Every entry below `home` with its identity, mode, times and content.
fn fingerprint(home: &Path) -> Vec<String> {
    use std::os::unix::fs::MetadataExt;
    let mut out = vec![];
    let mut stack = vec![home.to_owned()];
    while let Some(path) = stack.pop() {
        let m = fs::symlink_metadata(&path).unwrap();
        let body = if m.is_file() {
            fs::read(&path).unwrap()
        } else {
            vec![]
        };
        out.push(format!(
            "{path:?} {} {:o} {:?} {:?} {body:?}",
            m.ino(),
            m.mode(),
            (m.mtime(), m.mtime_nsec()),
            (m.ctime(), m.ctime_nsec())
        ));
        if m.is_dir() {
            stack.extend(fs::read_dir(path).unwrap().map(|e| e.unwrap().path()));
        }
    }
    out.sort();
    out
}
const CATALOG: &str = "native/.package-catalog.sqlite3";
const JOURNAL: &str = "native/.package-catalog.sqlite3-journal";
/// A profile with one installed version and no journal.
fn settled() -> Case {
    let case = Case::interrupted(Scope::Global, "update", "IntentFile#1");
    open(&case.home, &case.pin).reserve(case.scope).unwrap();
    assert!(!case.home.join(JOURNAL).exists());
    case
}
/// The database and journal of a commit that died while writing pages.
fn torn(catalog: &Path) -> (Vec<u8>, Vec<u8>) {
    half_written(
        catalog,
        "WITH RECURSIVE n(i) AS (SELECT 1000 UNION ALL SELECT i+1 FROM n WHERE i<1400)
         INSERT INTO decisions SELECT i,i,i,hex(zeroblob(450)),'ok' FROM n;
         UPDATE installs SET version='torn';",
    )
}
/// The same with no page added, so replaying it never resizes the file.
fn bent(catalog: &Path) -> (Vec<u8>, Vec<u8>) {
    let found = half_written(
        catalog,
        "UPDATE meta SET catalog_uuid=replace(catalog_uuid,'-','+');
         UPDATE bindings SET id=replace(id,'-','+'), digest=replace(digest,'a','b');
         UPDATE installs SET digest=replace(digest,'a','b'), name=upper(name);
         UPDATE decisions SET request=replace(request,'e','E'), txid=replace(txid,'-','+');",
    );
    assert_eq!(found.0.len() as u64, catalog.metadata().unwrap().len());
    found
}
fn half_written(catalog: &Path, change: &str) -> (Vec<u8>, Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("db");
    fs::copy(catalog, &copy).unwrap();
    let db = rusqlite::Connection::open(&copy).unwrap();
    db.execute_batch("PRAGMA cache_size=1; PRAGMA cache_spill=1; BEGIN IMMEDIATE;")
        .unwrap();
    db.execute_batch(change).unwrap();
    let found = (
        fs::read(&copy).unwrap(),
        fs::read(dir.path().join("db-journal")).unwrap(),
    );
    assert_ne!(found.0, fs::read(catalog).unwrap());
    assert_eq!(found.1[..4], [0xd9, 0xd5, 0x05, 0xf9]);
    found
}

#[test]
fn reads_recover_a_leftover_journal_without_writing_to_the_profile() {
    let torn_case = settled();
    let (main, journal) = torn(&torn_case.home.join(CATALOG));
    fs::write(torn_case.home.join(CATALOG), main).unwrap();
    fs::write(torn_case.home.join(JOURNAL), journal).unwrap();
    let unsynced = Case::interrupted(Scope::Global, "update", "IntentFile#1");
    let staged = Case::interrupted(Scope::Global, "update", "IntentFile#2");
    for case in [torn_case, unsynced, staged] {
        let s = open(&case.home, &case.pin);
        let before = fingerprint(&case.home);
        assert_eq!(versions(&s, case.scope), ["1"]);
        assert_eq!(s.config(case.scope).unwrap(), ["./demo"]);
        s.lookup(case.scope, &case.id).unwrap();
        s.select(&[]).unwrap();
        assert!(
            before == fingerprint(&case.home),
            "a read changed the profile"
        );
        // Enrollment is a write and recovers the same catalog.
        fs::create_dir(case.home.join("second")).unwrap();
        s.enroll_project(&case.home.join("second")).unwrap();
        assert!(!case.home.join(JOURNAL).exists());
        assert_eq!(versions(&s, case.scope), ["1"]);
    }
}

#[test]
fn ambiguous_journals_are_refused_and_nothing_changes() {
    type Spoil = fn(&Case);
    let spoilers: [(&str, Spoil); 6] = [
        ("older journal over a newer catalog", |case| {
            let (_, journal) = torn(&case.home.join(CATALOG));
            open(&case.home, &case.pin).reserve(case.scope).unwrap();
            fs::write(case.home.join(JOURNAL), journal).unwrap();
        }),
        ("journal of another profile", |case| {
            let (_, journal) = torn(&settled().home.join(CATALOG));
            fs::write(case.home.join(JOURNAL), journal).unwrap();
        }),
        ("linked journal", |case| {
            let (main, journal) = torn(&case.home.join(CATALOG));
            fs::write(case.home.join(CATALOG), main).unwrap();
            fs::write(case.home.join("real"), journal).unwrap();
            std::os::unix::fs::symlink(case.home.join("real"), case.home.join(JOURNAL)).unwrap();
        }),
        ("journal beside a live log", |case| {
            fs::write(case.home.join(JOURNAL), [0; 512]).unwrap();
            fs::write(case.home.join(format!("{CATALOG}-wal")), [1; 64]).unwrap();
        }),
        ("short header", |case| {
            fs::write(case.home.join(JOURNAL), [0; 12]).unwrap();
        }),
        ("unknown header", |case| {
            fs::write(case.home.join(JOURNAL), [7; 512]).unwrap();
        }),
    ];
    for (name, spoil) in spoilers {
        let case = settled();
        let s = open(&case.home, &case.pin);
        spoil(&case);
        let before = fingerprint(&case.home);
        assert!(s.inventory(case.scope).is_err(), "{name}");
        assert!(s.select(&[]).is_err(), "{name}");
        assert!(s.reserve(case.scope).is_err(), "{name}");
        assert!(
            before == fingerprint(&case.home),
            "{name} changed the profile"
        );
    }
}

#[test]
fn only_an_enrolled_catalog_may_recover_a_journal() {
    use super::snapshot::Snapshot;
    let case = settled();
    let catalog = case.home.join(CATALOG);
    assert!(Snapshot::capture(&catalog).is_ok());
    for bytes in [vec![], vec![0; 512], torn(&catalog).1] {
        fs::write(case.home.join(JOURNAL), bytes).unwrap();
        // This form has no proof to judge the result, as for a new store.
        assert!(Snapshot::capture(&catalog).is_err());
    }
}

#[test]
fn a_journal_is_never_consulted_after_an_intent() {
    let case = Case::interrupted(Scope::Global, "install", "Armed#1");
    // Whatever this journal holds, the outcome is already unknown.
    fs::write(case.home.join(JOURNAL), [7; 512]).unwrap();
    let before = fingerprint(&case.home);
    let s = open(&case.home, &case.pin);
    let refused = [
        s.inventory(case.scope).err(),
        s.reserve(case.scope).err(),
        s.abandon(case.scope, &case.id).err(),
    ];
    for error in refused {
        assert!(matches!(error, Some(PackageError::Unknown)), "{error:?}");
    }
    assert!(before == fingerprint(&case.home));
}

/// A deletion killed at any step is finished by the next operation, which
/// neither leaves the old tree behind nor touches the served one.
#[test]
fn an_interrupted_deletion_is_finished_by_the_next_operation() {
    for cut in ["trashed", "condemned", "retiring"] {
        for scope in [Scope::Global, Scope::Project] {
            for verb in ["update", "remove"] {
                let label = format!("{cut} {} {verb}", scope as u8);
                let case = Case::interrupted(scope, verb, cut);
                let root = case.root();
                let s = case.open();
                assert_eq!(versions(&s, scope), case.after(), "{label}");
                s.reserve(scope).unwrap();
                assert_eq!(hidden(&root).len(), case.after().len(), "{label}");
                assert_eq!(versions(&s, scope), case.after(), "{label}");
                fs::create_dir(case.home.join("project/other")).unwrap();
                for (verb, source) in [
                    ("install", "./other"),
                    ("install", "./demo"),
                    ("update", "./demo"),
                    ("remove", "./demo"),
                    ("remove", "./other"),
                ] {
                    let id = s.reserve(scope).unwrap();
                    s.execute(scope, &id, verb, Some(source)).unwrap();
                }
                assert!(versions(&s, scope).is_empty(), "{label}");
                assert!(hidden(&root).is_empty(), "{label}");
            }
        }
    }
}

/// Cleanup killed at any step is finished by the next command: a stage
/// refused after copying, and a Git export after its copy.
#[test]
fn an_interrupted_stage_cleanup_is_finished_later() {
    for kind in [Kind::Local, Kind::Git] {
        for cut in ["trashed", "condemned", "retiring"] {
            // The export is deleted inside its private stage.
            if kind == Kind::Git && cut != "retiring" {
                continue;
            }
            let label = format!("{kind:?} {cut}");
            let case = Case::prepared(kind, Scope::Global, "install");
            if kind == Kind::Local {
                fs::write(case.home.join("project/demo/package.json"), "{").unwrap();
            }
            let out = case.child(CUT, cut);
            assert_eq!(out.status.code(), Some(REACHED), "{label}");
            case.put(1);
            let s = case.open();
            let source = case.source();
            let receipt = s
                .execute(case.scope, &case.id, "install", Some(&source))
                .unwrap();
            assert_eq!(receipt["applied"], 1, "{label}");
            assert_eq!(versions(&s, case.scope), ["1"], "{label}");
            assert_eq!(hidden(&case.root()).len(), 1, "{label}");
        }
    }
}

/// A command run by another process while a stage is being cleaned up,
/// which also cleans up, breaks neither.
#[test]
fn a_command_during_stage_cleanup_breaks_neither() {
    for point in ["fetched", "retiring"] {
        let case = Case::prepared(Kind::Git, Scope::Global, "install");
        let other = case.open();
        let scope = case.scope;
        let fired = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen = fired.clone();
        MEDDLE.set(Some(Box::new(move |at| {
            if at == point && !seen.replace(true) {
                other.reserve(scope).unwrap();
            }
        })));
        let s = case.open();
        let result = s.execute(scope, &case.id, "install", Some(&case.source()));
        MEDDLE.set(None);
        assert!(fired.get(), "{point}");
        assert_eq!(
            result.map(|r| r["applied"].clone()).ok(),
            Some(1.into()),
            "{point}"
        );
        s.reserve(scope).unwrap();
        assert_eq!(versions(&s, scope), ["1"], "{point}");
        assert_eq!(hidden(&case.root()).len(), 1, "{point}");
    }
}

/// A file that lands in a retired version after its check and before its
/// move is found by the check after the move, and the version is put back.
#[test]
fn a_file_added_to_a_retired_version_is_kept() {
    let case = Case::prepared(Kind::Local, Scope::Global, "update");
    let root = case.root();
    let s = case.open();
    let old = s
        .inventory(case.scope)
        .unwrap()
        .remove(0)
        .payload()
        .to_owned();
    let added = old.join("added");
    MEDDLE.set(Some(Box::new(move |point| {
        if point == "leaving" && added.parent().unwrap().is_dir() {
            fs::write(&added, "keep").unwrap();
        }
    })));
    let result = s.execute(case.scope, &case.id, "update", Some(&case.source()));
    MEDDLE.set(None);
    result.unwrap();
    assert_eq!(versions(&s, case.scope), ["2"]);
    assert_eq!(fs::read(old.join("added")).unwrap(), b"keep");
    // It stays recorded and is not moved again while it differs.
    s.reserve(case.scope).unwrap();
    assert_eq!(fs::read(old.join("added")).unwrap(), b"keep");
    assert_eq!(hidden(&root).len(), 2);
}

/// A version that changed while a killed process had it moved aside goes
/// back under its name when the next process checks it.
#[test]
fn a_moved_version_that_changed_is_put_back() {
    let case = Case::interrupted(Scope::Global, "update", "trashed");
    let root = case.root();
    let leaving = hidden(&root)
        .into_iter()
        .find(|n| n.starts_with(".leaving."))
        .unwrap();
    fs::write(root.join(&leaving).join("payload/added"), "keep").unwrap();
    let s = case.open();
    s.reserve(case.scope).unwrap();
    let name = leaving.strip_prefix(".leaving").unwrap();
    assert_eq!(
        fs::read(root.join(name).join("payload/added")).unwrap(),
        b"keep"
    );
    assert_eq!(versions(&s, case.scope), ["2"]);
    assert_eq!(hidden(&root).len(), 2);
}

/// Only the recorded tree is deleted. Another directory now under its
/// condemned name stays.
#[test]
fn only_the_recorded_tree_is_deleted() {
    let case = Case::interrupted(Scope::Global, "update", "condemned");
    let root = case.root();
    let condemned = hidden(&root)
        .into_iter()
        .find(|n| n.starts_with(".condemned."))
        .unwrap();
    let path = root.join(&condemned);
    fs::rename(&path, case.home.join("aside")).unwrap();
    fs::create_dir(&path).unwrap();
    fs::write(path.join("mine"), "keep").unwrap();
    let s = case.open();
    s.reserve(case.scope).unwrap();
    assert_eq!(fs::read(path.join("mine")).unwrap(), b"keep");
    assert_eq!(versions(&s, case.scope), ["2"]);
}

#[test]
fn enrollment_waits_for_a_pending_operation() {
    let case = Case::interrupted(Scope::Global, "update", "IntentFile#3");
    tear(&case);
    let next = case.home.join("next");
    fs::create_dir(&next).unwrap();
    let s = open(&case.home, &case.pin);
    let before = fingerprint(&case.home);
    let refused = s.enroll_project(&next).unwrap_err();
    assert!(
        before == fingerprint(&case.home),
        "enrollment wrote something"
    );
    assert!(matches!(&refused, PackageError::InProgress(id) if *id == case.id));
    let advice = refused.advice().unwrap();
    assert!(advice.contains("Finish it first") && advice.contains(&case.id));
    // Any ordinary package command finishes it.
    assert_eq!(versions(&s, case.scope), ["2"]);
    s.enroll_project(&next).unwrap();
}

/// A leftover journal SQLite must replay, over a half-written catalog.
fn tear(case: &Case) -> (Vec<u8>, Vec<u8>) {
    let (main, journal) = torn(&case.home.join(CATALOG));
    fs::write(case.home.join(CATALOG), &main).unwrap();
    fs::write(case.home.join(JOURNAL), &journal).unwrap();
    (main, journal)
}

#[test]
fn the_live_rollback_is_synced_in_full() {
    let case = settled();
    tear(&case);
    let out = case.child(CUT, "fullfsync#1");
    assert_eq!(out.status.code(), Some(REACHED));
    // The stronger sync was on before SQLite replayed and removed this.
    assert!(case.home.join(JOURNAL).exists());
}

#[test]
fn a_kill_during_the_live_rollback_is_recovered_once() {
    use std::os::unix::process::ExitStatusExt;
    // An operation that has not started, and one waiting for its last save.
    for (cut, seen, saved) in [("IntentFile#1", "1", 3), ("IntentFile#3", "2", 1)] {
        let mut midway = 0;
        for page in 1..40 {
            let case = Case::interrupted(Scope::Global, "update", cut);
            let before = saves(&case.root());
            let (main, journal) = bent(&case.home.join(CATALOG));
            fs::write(case.home.join(CATALOG), &main).unwrap();
            fs::write(case.home.join(JOURNAL), &journal).unwrap();
            let out = case.child(LIMIT, &(page * 4096).to_string());
            if fs::read(case.home.join(JOURNAL)).ok().as_ref() != Some(&journal) {
                // The rollback finished, so a later write was stopped.
                break;
            }
            assert!(out.status.signal().is_some(), "{out:?}");
            midway += usize::from(fs::read(case.home.join(CATALOG)).unwrap() != main);
            assert_eq!(saves(&case.root()), before, "{cut} {page}");
            let s = open(&case.home, &case.pin);
            assert_eq!(versions(&s, case.scope), [seen], "{cut} {page}");
            let run = || s.execute(case.scope, &case.id, "update", Some("./demo"));
            let receipt = run().unwrap();
            assert_eq!(receipt["applied"], 1);
            assert_eq!(receipt, run().unwrap());
            assert_eq!(versions(&s, case.scope), ["2"]);
            assert_eq!(saves(&case.root()) - before, saved, "{cut} {page}");
        }
        assert!(midway > 0, "{cut}: no kill landed between two page writes");
    }
}

#[test]
fn a_changed_destination_stops_the_closing_save() {
    type Change = fn(&Case);
    let changes: [Change; 2] = [
        |case| fs::write(case.home.join("native/settings.json"), "{\"mine\":1}").unwrap(),
        |case| {
            let root = case.root();
            let link = fs::read_dir(&root)
                .unwrap()
                .map(|e| e.unwrap().path())
                .find(|p| p.is_symlink())
                .unwrap();
            fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink("elsewhere", &link).unwrap();
        },
    ];
    for change in changes {
        let case = Case::interrupted(Scope::Global, "update", "IntentFile#3");
        tear(&case);
        change(&case);
        let before = fingerprint(&case.home);
        let s = open(&case.home, &case.pin);
        assert!(s.inventory(case.scope).is_err());
        assert!(s.reserve(case.scope).is_err());
        let again = s.execute(case.scope, &case.id, "update", Some("./demo"));
        assert!(again.is_err());
        assert!(before == fingerprint(&case.home));
    }
}

#[test]
fn every_destination_is_checked_again_before_the_closing_save() {
    let case = Case::interrupted(Scope::Global, "remove", "IntentFile#1");
    let s = open(&case.home, &case.pin);
    let root = case.root();
    let link = s.inventory(case.scope).unwrap().remove(0).path;
    let path = link.clone();
    MEDDLE.set(Some(Box::new(move |point| {
        if point == "linked" {
            std::os::unix::fs::symlink("elsewhere", &path).unwrap();
        }
    })));
    let result = s.execute(case.scope, &case.id, "remove", Some("./demo"));
    MEDDLE.set(None);
    assert!(result.is_err(), "{result:?}");
    fs::remove_file(link).unwrap();
    assert!(versions(&s, case.scope).is_empty());
    s.reserve(case.scope).unwrap();
    assert!(hidden(&root).is_empty());
}

#[test]
fn a_recovered_closing_save_only_records_completion() {
    let case = Case::interrupted(Scope::Global, "update", "IntentFile#3");
    let versions_kept = hidden(&case.root()).len();
    let s = open(&case.home, &case.pin);
    assert_eq!(versions(&s, case.scope), ["2"]);
    // Deleting the old version is a later decision of its own.
    assert_eq!(hidden(&case.root()).len(), versions_kept);
    s.reserve(case.scope).unwrap();
    assert_eq!(hidden(&case.root()).len(), 1);
}

#[test]
fn a_journal_cannot_name_another_file_for_sqlite_to_delete() {
    let case = settled();
    let victim = case.home.join("victim");
    fs::write(&victim, "keep").unwrap();
    let name = victim.to_str().unwrap().as_bytes();
    // Too short to restore a page, so only the trailing name has an effect.
    let mut journal = vec![0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
    journal.resize(28, 0);
    journal.extend(name);
    journal.extend((name.len() as u32).to_be_bytes());
    let sum: u32 = name.iter().map(|c| u32::from(*c)).sum();
    journal.extend(sum.to_be_bytes());
    journal.extend([0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7]);
    assert!(journal.len() < 512);
    fs::write(case.home.join(JOURNAL), journal).unwrap();
    let before = fingerprint(&case.home);
    let s = open(&case.home, &case.pin);
    let refused = s.inventory(case.scope).is_err() && s.reserve(case.scope).is_err();
    assert!(
        victim.exists(),
        "SQLite deleted a file named by the journal"
    );
    assert!(refused && before == fingerprint(&case.home));
}

#[test]
fn a_git_program_left_running_keeps_the_scope_busy() {
    let case = Case::prepared(Kind::Git, Scope::Global, "install");
    // A git that leaves a helper running after it exits, as git may.
    let bin = case.home.join("bin");
    fs::create_dir(&bin).unwrap();
    let real = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let done = case.home.join("helper-done");
    let script = format!(
        "#!/bin/sh\ncase \"$*\" in *checkout-index*) (sleep 2; touch '{}') </dev/null >/dev/null & ;; esac\nexec {} \"$@\"\n",
        done.display(),
        real.trim()
    );
    fs::write(bin.join("git"), script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let out = case.child_with(&[(CUT, "fetched"), ("PATH", &path)]);
    assert_eq!(out.status.code(), Some(REACHED));
    // The host died, but the helper it started is still running.
    assert!(!done.exists());
    let s = case.open();
    assert!(matches!(
        s.abandon(case.scope, &case.id),
        Err(PackageError::Busy)
    ));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !done.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert_eq!(
        s.abandon(case.scope, &case.id).unwrap()["state"],
        "abandoned"
    );
    assert!(hidden(&case.root()).is_empty());
}
