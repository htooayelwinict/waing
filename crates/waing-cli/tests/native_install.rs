//! Package and discovery tests operate on disposable directories only.
use std::{fs, path::{Path, PathBuf}, process::{Command, Output}};
use tempfile::TempDir;

struct Package {
    root: TempDir,
    source: PathBuf,
    stage: PathBuf,
    prefix: PathBuf,
}

impl Package {
    fn new() -> Self {
        let root = tempfile::Builder::new().prefix("waing-").tempdir_in("/tmp").unwrap();
        let dir = root.path().canonicalize().unwrap();
        let source = dir.join("source");
        fs::create_dir(&source).unwrap();
        let cli = Path::new(env!("CARGO_BIN_EXE_waing"));
        for name in ["waing", "waing-bots-host", "waing-runner"] {
            fs::copy(cli.with_file_name(name), source.join(name)).unwrap();
        }
        if cfg!(feature = "bots-only") {
            fs::copy(cli.with_file_name("waing-bots"), source.join("waing-bots")).unwrap();
        }
        Self { root, source, stage: dir.join("stage"), prefix: dir.join("prefix") }
    }

    fn run(&self, action: &str, from: &Path, to: &Path) -> Output {
        Command::new("/bin/sh")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../../distribution/native/install-rust.sh"))
            .arg(action).arg(from).arg(to)
            .env_clear().env("HOME", self.root.path()).env("PATH", "/usr/bin:/bin")
            .current_dir(self.root.path()).output().unwrap()
    }

    fn stage(&self) {
        let out = self.run("stage", &self.source, &self.stage);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    fn install(&self) -> Output {
        self.run("install", &self.stage, &self.prefix)
    }
}

#[test]
fn installed_set_works_outside_the_checkout_and_removal_preserves_state() {
    let package = Package::new();
    package.stage();
    let out = package.install();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let bin = package.prefix.join("bin");
    let invoke = |args: &[&str]| {
        Command::new("/bin/sh").arg("-lc").arg("exec waing \"$@\"").arg("waing")
            .args(args).env_clear().env("HOME", package.root.path())
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .current_dir(package.root.path()).output().unwrap()
    };
    let out = invoke(&["--offline", "--tools", "echo", "proof"]);
    assert_eq!(out.stdout, b"proof\n");
    let out = invoke(&["bots", "--action", "list", "--json"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["bots"], serde_json::json!([]));
    let marker = package.root.path().join(".waing/keep");
    fs::write(&marker, "profile").unwrap();
    assert!(package.run("remove", &package.prefix, &package.prefix).status.success());
    assert!(!bin.exists());
    assert_eq!(fs::read_to_string(marker).unwrap(), "profile");
}

#[test]
fn mixed_helpers_and_foreign_files_cannot_replace_an_installed_set() {
    let package = Package::new();
    package.stage();
    assert!(package.install().status.success());
    let bin = package.prefix.join("bin");
    let before = fs::read(bin.join("waing")).unwrap();
    fs::copy(package.source.join("waing-runner"), package.stage.join("waing-bots-host")).unwrap();
    assert!(!package.install().status.success());
    assert_eq!(fs::read(bin.join("waing")).unwrap(), before);
    fs::write(bin.join("foreign"), "keep").unwrap();
    assert!(!package.run("remove", &package.prefix, &package.prefix).status.success());
    assert_eq!(fs::read_to_string(bin.join("foreign")).unwrap(), "keep");
}

#[test]
fn links_and_missing_helpers_fail_before_activation() {
    let package = Package::new();
    package.stage();
    let runner = package.stage.join("waing-runner");
    fs::remove_file(&runner).unwrap();
    assert!(!package.install().status.success());
    std::os::unix::fs::symlink(package.source.join("waing-runner"), runner).unwrap();
    assert!(!package.install().status.success());
    assert!(!package.prefix.join("bin/waing").exists());
}

#[test]
fn a_swapped_sibling_is_rejected_before_creating_a_profile() {
    let package = Package::new();
    package.stage();
    let host = package.stage.join("waing-bots-host");
    fs::remove_file(&host).unwrap();
    fs::copy(package.source.join("waing-runner"), host).unwrap();
    let out = Command::new(package.stage.join("waing"))
        .args(["bots", "--action", "list", "--json"])
        .env_clear().env("HOME", package.root.path()).env("PATH", "/usr/bin:/bin")
        .current_dir(package.root.path()).output().unwrap();
    assert!(!out.status.success());
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["error"], "host_unavailable");
    assert!(!package.root.path().join(".waing").exists());
}

#[test]
fn old_cargo_package_ownership_prevents_an_in_place_upgrade() {
    let package = Package::new();
    package.stage();
    fs::create_dir_all(package.prefix.join("bin")).unwrap();
    fs::write(package.prefix.join(".crates.toml"),
        "[v1]\n\"bots-host 0.1.0 (git+https://example.invalid/waing)\" = [\"waing-bots-host\", \"waing-runner\"]\n").unwrap();
    let out = package.install();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("bots-host"));
    assert!(!package.prefix.join("bin/waing").exists());
}

#[test]
fn a_stranded_replacement_restores_the_verified_previous_bin() {
    let package = Package::new();
    package.stage();
    assert!(package.install().status.success());
    let lock = package.prefix.join(".waing-install.lock");
    fs::create_dir(&lock).unwrap();
    fs::write(lock.join("pid"), "99999999\n").unwrap();
    fs::rename(package.prefix.join("bin"), lock.join("previous")).unwrap();
    fs::rename(&package.stage, lock.join("bin")).unwrap();
    let recover = || package.run("recover", &package.prefix, &package.prefix);
    fs::write(lock.join("previous/foreign"), "keep").unwrap();
    assert!(!recover().status.success());
    assert!(!package.prefix.join("bin").exists());
    fs::remove_file(lock.join("previous/foreign")).unwrap();
    fs::write(lock.join("pid"), format!("{}\n", std::process::id())).unwrap();
    assert!(!recover().status.success());
    fs::write(lock.join("pid"), "99999999\n").unwrap();
    let restored = recover();
    assert!(restored.status.success(), "{restored:?}");
    assert!(!lock.exists());
    assert!(package.prefix.join("bin/waing").is_file());
}

#[test]
fn recovery_after_publication_preserves_the_new_bin_and_releases_the_lock() {
    let package = Package::new();
    package.stage();
    assert!(package.install().status.success());
    let lock = package.prefix.join(".waing-install.lock");
    fs::create_dir(&lock).unwrap();
    fs::write(lock.join("pid"), "99999999\n").unwrap();
    fs::rename(&package.stage, lock.join("previous")).unwrap();
    let target = package.prefix.join("bin/waing");
    let before = fs::read(&target).unwrap();
    let recover = || package.run("recover", &package.prefix, &package.prefix);
    fs::write(lock.join("previous/foreign"), "keep").unwrap();
    assert!(!recover().status.success());
    assert!(lock.join("previous/foreign").exists());
    fs::remove_file(lock.join("previous/foreign")).unwrap();
    let out = recover();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(fs::read(target).unwrap(), before);
    assert!(!lock.exists());
    assert!(package.run("remove", &package.prefix, &package.prefix).status.success());
}

#[test]
fn interrupted_partial_copy_keeps_the_valid_installed_package() {
    let package = Package::new();
    package.stage();
    assert!(package.install().status.success());
    let lock = package.prefix.join(".waing-install.lock");
    fs::create_dir_all(lock.join("bin")).unwrap();
    fs::write(lock.join("pid"), "99999999\n").unwrap();
    fs::write(lock.join("bin/waing"), "partial").unwrap();
    let recover = || package.run("recover", &package.prefix, &package.prefix);
    let target = package.prefix.join("bin/waing");
    let before = fs::read(&target).unwrap();
    fs::write(lock.join("bin/foreign"), "keep").unwrap();
    assert!(!recover().status.success());
    assert!(lock.join("bin/foreign").exists());
    fs::remove_file(lock.join("bin/foreign")).unwrap();
    let result = recover();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(fs::read(target).unwrap(), before);
    assert!(!lock.exists());
}
