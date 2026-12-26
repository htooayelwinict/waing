//! Storage cases that need a second process or a Python-written profile.
use crate::credentials_support::*;
use crate::refresh::{auth_path, seed};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::Path,
    process::Command,
};
use waing_host::credentials::*;

fn temp_files(home: &Path) -> Vec<String> {
    fs::read_dir(home.join(".waing/agent"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".auth.json.") && n.ends_with(".tmp"))
        .collect()
}

#[test]
fn stale_temporary_files_are_removed_under_the_lock() {
    let home = tempfile::tempdir().unwrap();
    seed(home.path(), &json!({}));
    let dir = home.path().join(".waing/agent");
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("keep");
    fs::write(&target, "keep").unwrap();
    // A killed Rust writer, a killed Python writer, and a planted link.
    for name in [".auth.json.4242.0.tmp", ".auth.json.k3x9_q1z.tmp"] {
        fs::write(dir.join(name), format!("{{\"partial\":\"{MARK}")).unwrap();
        fs::set_permissions(dir.join(name), fs::Permissions::from_mode(0o600)).unwrap();
    }
    symlink(&target, dir.join(".auth.json.link.tmp")).unwrap();
    fs::write(dir.join("notes.tmp"), "other").unwrap();
    // A folder with a temporary name cannot be removed; it must not block use.
    fs::create_dir(dir.join(".auth.json.folder.tmp")).unwrap();
    // A read-only call is enough.
    assert_eq!(
        Store::new(home.path()).openai(None, None).unwrap_err(),
        Error::Missing
    );
    assert_eq!(temp_files(home.path()), vec![".auth.json.folder.tmp"]);
    Store::new(home.path())
        .set_key("openai", "fixture")
        .unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
    assert!(dir.join("notes.tmp").exists());
    assert!(dir.join("auth.json.lock").exists());
}

// Linux tmpfs can finish every rename between two timer ticks. Force the
// kernel to interrupt the writer at known offsets in its temporary file.
// On Darwin SIGXFSZ may be delivered to another harness thread, allowing
// cleanup before termination, so retain the external kill there.
#[cfg(target_os = "linux")]
#[test]
fn kill_during_write_never_leaves_a_partial_file() {
    use rustix::process::Signal;
    use std::os::unix::process::ExitStatusExt;

    let home = tempfile::tempdir().unwrap();
    let store = Store::new(home.path());
    let path = auth_path(home.path());
    for round in 1..=12 {
        store
            .set_key("p0", &format!("{}{round}", "a".repeat(250_000)))
            .unwrap();
        let committed = fs::read(&path).unwrap();
        let cut = round * 16_384_u64;
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "storage::child_writer",
                "--exact",
                "--ignored",
                "--test-threads=1",
            ])
            .env("CRED_CHILD_HOME", home.path())
            .env("CRED_WRITE_CUT", cut.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert_eq!(status.signal(), Some(Signal::XFSZ.as_raw()));
        let files = temp_files(home.path());
        assert_eq!(files.len(), 1);
        let partial = path.with_file_name(&files[0]);
        assert_eq!(fs::metadata(partial).unwrap().len(), cut);
        assert!(
            fs::read(&path).unwrap() == committed,
            "committed bytes changed"
        );
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        store.logout("absent").unwrap();
        assert!(temp_files(home.path()).is_empty());
    }
}

#[cfg(not(target_os = "linux"))]
#[test]
fn kill_during_write_never_leaves_a_partial_file() {
    let home = tempfile::tempdir().unwrap();
    let mut interrupted = 0;
    // At least 12 rounds, and until a kill has landed mid-write at least once.
    for round in 0..60u64 {
        if round >= 12 && interrupted > 0 {
            break;
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "storage::child_writer",
                "--exact",
                "--ignored",
                "--test-threads=1",
            ])
            .env("CRED_CHILD_HOME", home.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30 + round % 12 * 11));
        child.kill().unwrap();
        child.wait().unwrap();
        let p = auth_path(home.path());
        if !p.exists() {
            continue;
        }
        interrupted += !temp_files(home.path()).is_empty() as usize;
        let data: Value = serde_json::from_slice(&fs::read(&p).unwrap()).expect("whole file");
        for (_, record) in data.as_object().unwrap() {
            assert_eq!(record["type"], "api_key");
            assert!(record["key"].as_str().unwrap().len() > 200_000);
        }
        assert_eq!(fs::metadata(&p).unwrap().mode() & 0o777, 0o600);
        Store::new(home.path()).logout("absent").unwrap();
        assert!(temp_files(home.path()).is_empty());
    }
    println!("rounds with an interrupted temporary file: {interrupted}");
    assert!(interrupted > 0, "no kill landed during a write");
}

/// Helper process: rewrites large records until killed.
#[test]
#[ignore = "helper process"]
fn child_writer() {
    let Ok(home) = std::env::var("CRED_CHILD_HOME") else {
        return;
    };
    let store = Store::new(Path::new(&home));
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{Resource, Rlimit, setrlimit};
        let cut = std::env::var("CRED_WRITE_CUT")
            .unwrap()
            .parse::<u64>()
            .unwrap();
        let limit = |bytes| Rlimit {
            current: Some(bytes),
            maximum: Some(bytes),
        };
        setrlimit(Resource::Core, limit(0)).unwrap();
        setrlimit(Resource::Fsize, limit(cut)).unwrap();
        store.set_key("p0", &"b".repeat(250_000)).unwrap();
        panic!("unexpectedly completed the interrupted write");
    }
    #[cfg(not(target_os = "linux"))]
    for i in 0u64..=u64::MAX {
        let key = format!("{}{i}", "k".repeat(250_000));
        store.set_key(&format!("p{}", i % 4), &key).unwrap();
    }
}

#[test]
fn empty_file_reads_as_no_credentials_like_python() {
    let home = tempfile::tempdir().unwrap();
    let p = auth_path(home.path());
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, "").unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
    let store = Store::new(home.path());
    assert_eq!(store.openai(None, None).unwrap_err(), Error::Missing);
    store.set_key("openai", "fixture").unwrap();
    assert_eq!(store.openai(None, None).unwrap().source(), Source::Stored);
}

#[test]
fn agent_folder_symlink_out_of_the_profile_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::create_dir_all(home.path().join(".waing")).unwrap();
    symlink(outside.path(), home.path().join(".waing/agent")).unwrap();
    assert_eq!(
        Store::new(home.path()).set_key("openai", "fixture"),
        Err(Error::Storage)
    );
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
}

#[test]
fn existing_python_profile_keeps_working() {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/credentials/python-auth.json");
    let home = tempfile::tempdir().unwrap();
    let p = auth_path(home.path());
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::copy(&fixture, &p).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
    let original: Value = serde_json::from_slice(&fs::read(&fixture).unwrap()).unwrap();
    let fake = Fake::start(|_, _| {
        (
            200,
            json!({"access_token":codex_jwt(Some("acct-python"),"renewed"),"refresh_token":format!("{MARK}-py-r2"),"expires_in":3600}).to_string(),
        )
    });
    let (http, clock, endpoints) = (Loopback::default(), FakeClock::new(), fake.endpoints());
    let net = Net {
        http: &http,
        clock: &clock,
        endpoints: &endpoints,
    };
    let store = Store::new(home.path());
    let get = |provider| {
        store.credential(
            Request {
                provider,
                ..Request::default()
            },
            &net,
        )
    };
    let key = |r: Result<Resolved, Error>| r.unwrap().secret().unwrap().expose().to_owned();
    assert!(key(store.openai(None, None)) == original["openai"]["key"]);
    assert!(key(get("anthropic")) == original["anthropic"]["access"]);
    assert!(key(get("github-copilot")) == original["github-copilot"]["access"]);
    let cf = Request {
        provider: "cloudflare-workers-ai",
        ..Request::default()
    };
    assert_eq!(get(cf.provider).unwrap().source(), Source::Stored);
    // The Codex sign-in expired; it renews and keeps its account.
    assert!(key(get("openai-codex")) == codex_jwt(Some("acct-python"), "renewed"));
    assert_eq!(fake.count("/oauth/token"), 1);
    let after: Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
    for provider in [
        "openai",
        "cloudflare-workers-ai",
        "anthropic",
        "github-copilot",
    ] {
        assert!(after[provider] == original[provider], "{provider} changed");
    }
    assert_eq!(after["openai-codex"]["accountId"], "acct-python");
    assert_eq!(after["openai-codex"]["expires"], NOW + 3_600_000);
}
