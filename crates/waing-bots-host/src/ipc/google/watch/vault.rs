//! Only random, profile-bound references go into the catalog. The credential
//! payload never passes through the public wire, environment or command line.
use super::*;
#[cfg(not(test))]
const SERVICE: &str = "org.waing.google.inbox.v1";

pub(super) struct Credential {
    pub client: DesktopClient,
    pub subject: String,
    pub refresh: String,
}

fn key(h: &Host, slot: &str) -> String {
    sha256(waing_bots_wire::canonical(&json!([h.roster_id, h.state, slot])).as_bytes())
}

pub(super) fn save(
    h: &Host,
    account: &str,
    client: &DesktopClient,
    subject: &str,
    refresh: &str,
) -> Result<String> {
    let slot = id()?;
    let mut bytes = Vec::new();
    client.export(&mut bytes).map_err(|_| held())?;
    let desktop: Value = serde_json::from_slice(&bytes).map_err(|_| held())?;
    let name = key(h, &slot);
    let body = json!([name, account, desktop, subject, refresh]).to_string();
    if body.len() > 16384 {
        return Err(held());
    }
    // An interrupted writer leaves only an opaque slot for the next owner.
    h.lifecycle(|t| {
        schema(t)?;
        renewal::tables(t)?;
        t.execute(
            "INSERT INTO inbox_staging VALUES(?,?)",
            params![slot, h.instance],
        )
        .map(drop)
        .map_err(db)
    })?;
    if native::put(&name, body.as_bytes()).is_err()
        || !native::get(&name).is_ok_and(|v| v == body.as_bytes())
    {
        let _ = abandon(h, &slot);
        return Err(held());
    }
    Ok(slot)
}

pub(super) fn load(h: &Host, account: &str, slot: &str) -> Result<Credential> {
    let name = key(h, slot);
    let bytes = native::get(&name)?;
    if bytes.len() > 16384 {
        return Err(held());
    }
    let (saved, email, desktop, subject, refresh): (String, String, Value, String, String) =
        serde_json::from_slice(&bytes).map_err(|_| held())?;
    if saved != name
        || email != account
        || refresh.is_empty()
        || refresh.len() > 4096
        || !refresh.bytes().all(|v| v.is_ascii_graphic())
    {
        return Err(held());
    }
    let client = DesktopClient::import(desktop.to_string().as_bytes()).map_err(|_| held())?;
    Ok(Credential {
        client,
        subject,
        refresh,
    })
}

pub(super) fn abandon(h: &Host, slot: &str) -> Result<()> {
    h.lifecycle(|t| {
        t.execute(
            "INSERT OR IGNORE INTO inbox_retired SELECT slot FROM inbox_staging WHERE slot=?",
            [slot],
        )
        .map_err(db)?;
        t.execute("DELETE FROM inbox_staging WHERE slot=?", [slot])
            .map(drop)
            .map_err(db)
    })
}

pub(super) fn remove(h: &Host, slot: &str) -> Result<()> {
    native::remove(&key(h, slot))
}

#[cfg(all(not(test), target_os = "macos"))]
mod native {
    use super::*;
    use security_framework::{os::macos::keychain::SecKeychain, passwords::*};
    // Keychain interaction policy is process-wide. Serialize the short native
    // calls and leave a previously noninteractive process unchanged.
    static KEYCHAIN: Mutex<()> = Mutex::new(());
    fn quiet<T>(operation: impl FnOnce() -> Result<T>) -> Result<T> {
        let _lock = keychain_gate(&KEYCHAIN, Duration::from_secs(2))?;
        let _guard = if SecKeychain::user_interaction_allowed().map_err(|_| held())? {
            Some(SecKeychain::disable_user_interaction().map_err(|_| held())?)
        } else {
            None
        };
        operation()
    }
    pub(super) fn get(key: &str) -> Result<Vec<u8>> {
        quiet(|| get_generic_password(SERVICE, key).map_err(|_| held()))
    }
    pub(super) fn put(key: &str, bytes: &[u8]) -> Result<()> {
        quiet(|| set_generic_password(SERVICE, key, bytes).map_err(|_| held()))
    }
    pub(super) fn remove(key: &str) -> Result<()> {
        quiet(|| match delete_generic_password(SERVICE, key) {
            Err(e) if e.code() != -25300 => Err(held()),
            _ => Ok(()),
        })
    }
}

#[cfg(all(not(test), target_os = "linux"))]
mod native {
    use super::*;
    use std::{
        io::{Read, Write},
        process::{Command, Stdio},
    };
    fn run(op: &str, key: &str, input: Option<&[u8]>) -> Result<Vec<u8>> {
        let uid = nix::unistd::geteuid().as_raw();
        let mut cmd = Command::new("/usr/bin/secret-tool");
        cmd.env_clear()
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path=/run/user/{uid}/bus"),
            )
            .arg(op);
        if input.is_some() {
            cmd.arg("--label=Waing Gmail read-only");
        }
        let mut child = cmd
            .args(["service", SERVICE, "slot", key])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| held())?;
        let mut stdin = child.stdin.take().ok_or_else(held)?;
        let mut stdout = child.stdout.take().ok_or_else(held)?;
        let start = Instant::now();
        std::thread::scope(|scope| {
            let io = scope.spawn(move || -> std::io::Result<Vec<u8>> {
                if let Some(bytes) = input {
                    stdin.write_all(bytes)?;
                }
                drop(stdin);
                let mut bytes = Vec::new();
                (&mut stdout).take(16385).read_to_end(&mut bytes)?;
                Ok(bytes)
            });
            loop {
                match child.try_wait() {
                    Ok(Some(status)) if status.success() => break,
                    Ok(None) if start.elapsed() < Duration::from_secs(8) => {
                        std::thread::sleep(Duration::from_millis(30))
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(held());
                    }
                }
            }
            io.join().map_err(|_| held())?.map_err(|_| held())
        })
    }
    pub(super) fn get(key: &str) -> Result<Vec<u8>> {
        run("lookup", key, None)
    }
    pub(super) fn put(key: &str, bytes: &[u8]) -> Result<()> {
        run("store", key, Some(bytes)).map(drop)
    }
    pub(super) fn remove(key: &str) -> Result<()> {
        run("clear", key, None).map(drop)
    }
}

#[cfg(test)]
mod native {
    use super::*;
    static STORE: std::sync::LazyLock<Mutex<HashMap<String, Vec<u8>>>> =
        std::sync::LazyLock::new(Default::default);
    pub(super) fn get(key: &str) -> Result<Vec<u8>> {
        STORE.lock().unwrap().get(key).cloned().ok_or_else(held)
    }
    pub(super) fn put(key: &str, bytes: &[u8]) -> Result<()> {
        STORE.lock().unwrap().insert(key.into(), bytes.into());
        Ok(())
    }
    pub(super) fn remove(key: &str) -> Result<()> {
        STORE.lock().unwrap().remove(key);
        Ok(())
    }
}

#[test]
fn credential_is_bound_to_profile_and_account() {
    let a = crate::test_profile();
    let b = crate::test_profile();
    let first = crate::open(a.path()).unwrap();
    let second = crate::open(b.path()).unwrap();
    let client=DesktopClient::import(br#"{"installed":{"client_id":"test.apps.googleusercontent.com","client_secret":"fixture"}}"#).unwrap();
    let slot = save(&first, "one@example.org", &client, "sub", "fixture").unwrap();
    assert!(
        first
            .connection()
            .unwrap()
            .query_row("SELECT 1 FROM inbox_staging WHERE slot=?", [&slot], |_| Ok(
                ()
            ))
            .is_ok()
    );
    assert!(load(&second, "one@example.org", &slot).is_err());
    assert!(load(&first, "two@example.org", &slot).is_err());
    assert!(
        load(&first, "one@example.org", &slot)
            .is_ok_and(|v| v.client.id() == client.id() && v.subject == "sub")
    );
    remove(&first, &slot).unwrap();
    assert!(load(&first, "one@example.org", &slot).is_err());
}

#[cfg(target_os = "macos")]
fn keychain_gate(lock: &Mutex<()>, limit: Duration) -> Result<std::sync::MutexGuard<'_, ()>> {
    let start = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(std::sync::TryLockError::WouldBlock) if start.elapsed() < limit => {
                std::thread::sleep(Duration::from_millis(5))
            }
            _ => return Err(held()),
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn keychain_waits_for_short_contention_and_bounds_a_stall() {
    let lock = Mutex::new(());
    std::thread::scope(|scope| {
        let held = lock.lock().unwrap();
        let waiter = scope.spawn(|| keychain_gate(&lock, Duration::from_secs(2)).is_ok());
        std::thread::sleep(Duration::from_millis(30));
        drop(held);
        assert!(waiter.join().unwrap());
    });
    let _held = lock.lock().unwrap();
    assert!(keychain_gate(&lock, Duration::from_millis(20)).is_err());
}
