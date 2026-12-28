use super::{manager, Path, PathBuf, Result, UNAVAILABLE};

const SYSTEMCTL: &str = "/usr/bin/systemctl";

pub(super) fn unit(home: &Path, label: &str) -> PathBuf {
    home.join(".config/systemd/user").join(format!("{label}.service"))
}

pub(super) fn definition(helper: &Path, root: &Path, label: &str) -> String {
    let (mode,name)=if label.starts_with("com.waing.runs."){("--waingd","Run Owner")}else{("serve-managed","Personal Bots")};
    let quote = |path: &Path| path.display().to_string().replace('\\', "\\\\")
        .replace('"', "\\\"").replace('%', "%%").replace('$', "$$");
    format!("[Unit]\nDescription=Waing {name}\n[Service]\nType=simple\nExecStart=\"{}\" {mode} \"{}\"\nUMask=0077\nRestart=on-failure\n[Install]\nWantedBy=default.target\n", quote(helper), quote(root))
}

pub(super) fn status(label: &str) -> &'static str {
    match manager(SYSTEMCTL, &["--user","show",&format!("{label}.service"),"--property=ActiveState","--value"]).as_deref().map(str::trim) {
        Ok("active") => "active",
        Ok("inactive") => "inactive",
        Ok("failed") => "failed",
        Ok("activating") => "activating",
        _ => "unknown",
    }
}

pub(super) fn reload() -> Result<()> {
    manager(SYSTEMCTL, &["--user","daemon-reload"]).map(|_| ())
}

pub(super) fn start(_: &Path, label: &str) -> Result<()> {
    reload()?;
    manager(SYSTEMCTL, &["--user","enable","--now",&format!("{label}.service")]).map(|_| ())
}

pub(super) fn stop(_: &Path, label: &str) -> Result<()> {
    if status(label) == "unknown" { return Err(UNAVAILABLE); }
    manager(SYSTEMCTL, &["--user","disable","--now",&format!("{label}.service")]).map(|_| ())
}
