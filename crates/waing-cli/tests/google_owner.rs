#![cfg(unix)]
use std::process::Command;

#[test]
fn status_is_passive_when_service_or_grant_is_missing() {
    let home = tempfile::tempdir().unwrap();
    let run = |args:&[&str]| Command::new(env!("CARGO_BIN_EXE_waing"))
        .args(args).env_clear().env("HOME",home.path()).current_dir(home.path()).output().unwrap();
    let status=run(&["google","status"]);
    let expected=if cfg!(feature="google-owner") { "service_offline" } else { "google_unavailable" };
    assert_eq!(String::from_utf8_lossy(&status.stderr).trim(),expected);
    for args in [vec!["google","connect"],vec!["bots","watch","enable"],vec!["bots","google","allow"]] {
        let output=run(&args);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
    assert_eq!(home.path().read_dir().unwrap().count(),0);
}

#[cfg(feature="google-owner")]
#[test]
fn durable_options_require_separate_approval() {
    let home = tempfile::tempdir().unwrap();
    for mut args in [
        vec!["google","connect","--account","one@example.org","--purpose","inbox-read","--setup","fixture","--remember"],
        vec!["bots","watch","enable","--watch","fixture","--unattended"]
    ] {
        for approved in [false,true] {
            if approved {args.push("--approve")}
            let out=Command::new(env!("CARGO_BIN_EXE_waing")).args(&args).env_clear()
                .env("HOME",home.path()).current_dir(home.path()).output().unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stderr).trim()=="service_offline",approved);
        }
    }
}
