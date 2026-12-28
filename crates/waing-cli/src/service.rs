//! Manage the user's separate Bots and run services. A service unit contains paths and
//! fixed launch arguments. It carries no provider settings or grants.
use std::{fs, io::{Read, Write}, os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf}, process::{Command, Stdio}, time::{Duration, Instant}};
use serde_json::{Value, json};
use waing_host::cli::Exit;

#[cfg(target_os = "macos")]
#[path = "service/macos.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "service/linux.rs"]
mod platform;

type Result<T> = std::result::Result<T, &'static str>;
const DENIED: &str = "service_ownership_unverified";
const UNAVAILABLE: &str = "service_manager_unavailable";

pub(crate) fn managed(args:&[&str])->Option<Exit>{
    if !matches!(args,["service"|"--waingd",..]){return None}
    #[cfg(feature="managed-runs")]
    let result=match args {
        ["--waingd",root]=>crate::waingd::serve(Path::new(root)).map(|_|Value::Null).map_err(|_|"managed_unavailable"),
        ["service",action @ ("status"|"logs")] | ["service",action @ ("start"|"stop"|"remove"),"--approve"]=>
            Service::resolve(true).and_then(|s|s.action(action)),
        _=>Err("invalid_request"),
    };
    #[cfg(not(feature="managed-runs"))]
    let result:Result<Value>=Err("managed_unavailable");
    Some(match result{
        Ok(data)=>Exit{code:0,stdout:if data.is_null(){String::new()}else{format!("{data}\n")},stderr:String::new()},
        Err(reason)=>Exit{code:1,stdout:String::new(),stderr:format!("{reason}\n")}
    })
}

struct Service {
    runs:bool,
    root: PathBuf,
    helper: PathBuf,
    unit: PathBuf,
    label: String,
    definition: String,
}

pub fn run(action: &str) -> Exit {
    match Service::resolve(false).and_then(|service| service.action(action)) {
        Ok(data) => Exit {code:0, stdout:format!("{data}\n"), stderr:String::new()},
        Err(code) => Exit {code:1, stdout:String::new(), stderr:format!("{code}\n")},
    }
}

fn trusted(path: &Path) -> Result<()> {
    let meta = path.symlink_metadata().map_err(|_| DENIED)?;
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o022 != 0 {
        return Err(DENIED);
    }
    Ok(())
}

impl Service {
    fn resolve(runs:bool) -> Result<Self> {
        let supplied = crate::compose::home().filter(|p| p.is_absolute()).ok_or(DENIED)?;
        // macOS may supply HOME beneath /var or /tmp. Resolve the existing
        // home itself before checking the service-owned descendants.
        let home = supplied.canonicalize().map_err(|_| DENIED)?;
        let configured = crate::compose::agent_dir().ok_or(DENIED)?;
        let root = configured.strip_prefix(&supplied)
            .map_or_else(|_| configured.clone(), |suffix| home.join(suffix));
        let helper = std::env::current_exe().map_err(|_| DENIED)?.with_file_name(if runs{"waing"}else{"waing-bots-host"});
        use sha2::{Digest, Sha256};
        let digest = format!("{:x}", Sha256::digest(root.as_os_str().as_encoded_bytes()));
        let label = format!("com.waing.{}.{}",if runs{"runs"}else{"bots"}, &digest[..16]);
        let unit = platform::unit(&home, &label);
        for path in [&root, &helper, &unit] {
            if !path.is_absolute() || path.to_str().is_none_or(|s| s.chars().any(char::is_control))
                || path.components().any(|part| matches!(part, std::path::Component::ParentDir))
                || path.ancestors().any(|p| p.is_symlink()) {
                return Err(DENIED);
            }
        }
        let definition = platform::definition(&helper, &root, &label);
        Ok(Self { runs,root, helper, unit, label, definition })
    }

    fn owned(&self) -> Result<bool> {
        if !self.unit.try_exists().map_err(|_| DENIED)? { return Ok(false); }
        trusted(&self.unit)?;
        if self.unit.metadata().map_err(|_| DENIED)?.len() > 8192
            || fs::read_to_string(&self.unit).map_err(|_| DENIED)? != self.definition {
            return Err(DENIED);
        }
        Ok(true)
    }

    fn host(&self, stop: Option<&str>) -> Result<Option<Value>> {
        #[cfg(feature="managed-runs")]
        if self.runs{return crate::waingd::inspect(&self.root,stop)}
        let socket = self.root.join("bots/host.sock");
        if !socket.try_exists().map_err(|_| DENIED)? { return Ok(None); }
        let helper = waing_bots_wire::native::sibling("waing-bots-host").map_err(|_| DENIED)?;
        let mut child = Command::new(helper);
        child.env_clear().arg(if stop.is_some() { "service-stop" } else { "service-status" })
            .arg(&self.root).args(stop).stdin(Stdio::null());
        let output = child.output().map_err(|_| DENIED)?;
        if stop.is_none() && output.status.code() == Some(5)
            && output.stdout.is_empty() && output.stderr == b"service_offline\n" {
            return Ok(None);
        }
        if stop.is_none() && output.status.code() == Some(5)
            && output.stdout.is_empty() && output.stderr == b"foreground_active\n" {
            return Err("foreground_active");
        }
        if !output.status.success() || output.stdout.len() > 1024 { return Err(DENIED); }
        let data: Value = serde_json::from_slice(&output.stdout).map_err(|_| DENIED)?;
        if !crate::bots::valid_id(&data["instance"]) || !data["ready"].is_boolean()
            || !data["grants"].is_u64() { return Err(DENIED); }
        Ok(Some(data))
    }

    fn status(&self) -> Result<Value> {
        let host = self.host(None)?;
        let state = match host.as_ref() {
            None => "offline",
            Some(data) if data["ready"] == true => "ready",
            Some(_) => "draining",
        };
        let manager = platform::status(&self.label);
        let enrolled = self.owned()?;
        let next = match (manager, state) {
            ("unknown", _) => "inspect_manager",
            (_, "draining") => "wait_for_stop",
            ("active", "ready") if enrolled => "none",
            ("active" | "activating", _) | (_, "ready") => "inspect_service",
            _ => "start",
        };
        Ok(json!({"manager":manager, "unit":self.label, "host":state,
            "grants":host.as_ref().and_then(|v|v["grants"].as_u64()).unwrap_or(0),
            "ageSeconds":host.as_ref().and_then(|v|v["ageSeconds"].as_u64()),
            "next":next, "enrolled":enrolled}))
    }

    fn action(&self, action: &str) -> Result<Value> {
        match action {
            "status" => return self.status(),
            "logs" => return self.logs(),
            "start" => self.start()?,
            "stop" | "remove" => {
                self.stop()?;
                if action == "remove" && self.owned()? {
                    fs::remove_file(&self.unit).map_err(|_| DENIED)?;
                    platform::reload()?;
                }
            }
            _ => return Err("invalid_request"),
        }
        self.status()
    }

    fn start(&self) -> Result<()> {
        let host = match self.host(None) {
            Err("foreground_active") => {
                // A foreground client can still own the profile during shutdown.
                // Wait on the profile lease instead of sending another frame.
                let directory = fs::OpenOptions::new().read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                    .open(self.root.join("bots")).map_err(|_| DENIED)?;
                let deadline = Instant::now() + Duration::from_secs(4);
                loop {
                    match directory.try_lock() {
                        Ok(()) => break,
                        Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline =>
                            std::thread::sleep(Duration::from_millis(100)),
                        Err(std::fs::TryLockError::WouldBlock) => return Err("foreground_active"),
                        Err(_) => return Err(DENIED),
                    }
                }
                drop(directory);
                self.host(None)?
            }
            result => result?,
        };
        let enrolled = self.owned()?;
        if let Some(data) = host {
            if !enrolled || platform::status(&self.label) != "active" {
                return Err("service_not_enrolled");
            }
            return if data["ready"] == true { Ok(()) } else { Err("host_busy") };
        }
        match platform::status(&self.label) {
            "unknown" => return Err(UNAVAILABLE),
            "active" | "activating" => return Err("host_busy"),
            _ => {}
        }
        trusted(&self.helper)?;
        waing_bots_wire::native::sibling(if self.runs{"waing"}else{"waing-bots-host"}).map_err(|_| DENIED)?;
        #[cfg(feature="managed-runs")]
        let startup = if self.runs {
            Some(crate::waingd::Startup::prepare(&self.root).map_err(|_| "managed_unavailable")?)
        } else {
            None
        };
        let created = !enrolled;
        if created {
            fs::create_dir_all(self.unit.parent().ok_or(DENIED)?).map_err(|_| DENIED)?;
            let mut file = fs::OpenOptions::new().create_new(true).write(true).mode(0o600)
                .open(&self.unit).map_err(|_| DENIED)?;
            if file.write_all(self.definition.as_bytes()).and_then(|_| file.sync_all()).is_err() {
                let _ = fs::remove_file(&self.unit);
                return Err(DENIED);
            }
        }
        let result = platform::start(&self.unit, &self.label).and_then(|()| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                #[cfg(feature="managed-runs")]
                let status = match &startup {
                    Some(probe) => probe.probe(deadline).map_err(|_| "managed_unavailable")?,
                    None => self.host(None)?,
                };
                #[cfg(not(feature="managed-runs"))]
                let status = self.host(None)?;
                if status.is_some_and(|v| v["ready"] == true)
                    && platform::status(&self.label) == "active" && self.owned()? {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())));
            }
            Err("host_unavailable")
        });
        if result.is_err() {
            let stopped = platform::stop(&self.unit, &self.label);
            if created && self.owned()? {
                fs::remove_file(&self.unit).map_err(|_| DENIED)?;
                platform::reload()?;
            }
            stopped.map_err(|_| "recovery_required")?;
        }
        result
    }

    fn stop(&self) -> Result<()> {
        let enrolled = self.owned()?;
        if let Some(data) = self.host(None)? {
            self.host(data["instance"].as_str())?.ok_or("recovery_required")?;
            let deadline = Instant::now() + Duration::from_secs(12);
            while self.root.join(if self.runs{"coordination/managed.sock"}else{"bots/host.sock"}).try_exists().map_err(|_| DENIED)? {
                if Instant::now() >= deadline { return Err("recovery_required"); }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        if enrolled { platform::stop(&self.unit, &self.label)?; }
        Ok(())
    }

    fn logs(&self) -> Result<Value> {
        let path = self.root.join(if self.runs{"coordination/service.log"}else{"bots/service.log"});
        if !path.try_exists().map_err(|_| DENIED)? { return Ok(json!({"events":[]})); }
        trusted(&path)?;
        let mut text = String::new();
        fs::File::open(path).map_err(|_| DENIED)?.take(8192).read_to_string(&mut text).map_err(|_| DENIED)?;
        let events: Vec<_> = text.lines().filter(|line| matches!(*line, "ready" | "draining" | "stopped" | "recovery_required"))
            .rev().take(32).collect();
        Ok(json!({"events":events}))
    }
}

fn manager(binary: &str, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new(binary);
    cmd.args(args).stdin(Stdio::null()).stderr(Stdio::null()).stdout(Stdio::piped());
    let result = cmd.output().map_err(|_| UNAVAILABLE)?;
    if !result.status.success() || result.stdout.len() > 65536 { return Err(UNAVAILABLE); }
    String::from_utf8(result.stdout).map_err(|_| UNAVAILABLE)
}
