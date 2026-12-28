use super::{manager, Path, PathBuf, Result, UNAVAILABLE};

const LAUNCHCTL: &str = "/bin/launchctl";

pub(super) fn unit(home: &Path, label: &str) -> PathBuf {
    home.join("Library/LaunchAgents").join(format!("{label}.plist"))
}

pub(super) fn definition(helper: &Path, root: &Path, label: &str) -> String {
    let mode=if label.starts_with("com.waing.runs."){"--waingd"}else{"serve-managed"};
    let xml = |path: &Path| path.display().to_string().replace('&', "&amp;")
        .replace('<', "&lt;").replace('>', "&gt;");
    format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\n<key>Label</key><string>{label}</string>\n<key>ProgramArguments</key><array><string>{}</string><string>{mode}</string><string>{}</string></array>\n<key>RunAtLoad</key><true/>\n<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>\n</dict></plist>\n", xml(helper), xml(root))
}

fn domain() -> String {
    format!("gui/{}", unsafe { libc::geteuid() })
}

fn service(label: &str) -> String {
    format!("{}/{label}",domain())
}

pub(super) fn status(label: &str) -> &'static str {
    match manager(LAUNCHCTL, &["print",&service(label)]) {
        Ok(text) if text.lines().any(|s| s.trim() == "state = running") => "active",
        Ok(_) => "inactive",
        Err(_) if manager(LAUNCHCTL, &["print-disabled",&domain()]).is_ok() => "inactive",
        Err(_) => "unknown",
    }
}

pub(super) fn reload() -> Result<()> { Ok(()) }

pub(super) fn start(path: &Path, label: &str) -> Result<()> {
    let unit = path.to_str().ok_or(UNAVAILABLE)?;
    manager(LAUNCHCTL, &["enable",&service(label)])?;
    manager(LAUNCHCTL, &["bootstrap",&domain(),unit]).map(|_| ())
}

pub(super) fn stop(_: &Path, label: &str) -> Result<()> {
    if status(label) == "unknown" { return Err(UNAVAILABLE); }
    manager(LAUNCHCTL, &["disable",&service(label)])?;
    if manager(LAUNCHCTL, &["print",&service(label)]).is_ok() {
        manager(LAUNCHCTL, &["bootout",&service(label)])?;
    }
    Ok(())
}
