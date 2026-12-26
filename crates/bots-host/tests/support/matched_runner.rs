use std::path::PathBuf;

/// The runner named by WAING_TEST_RUNNER, refused at setup unless it is the
/// waing-runner built beside this test and answers the native identity
/// (as `identify` in native_recovery.rs).
pub fn runner() -> PathBuf {
    let path = std::env::var_os("WAING_TEST_RUNNER")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.is_file())
        .expect("missing runner: set WAING_TEST_RUNNER to an absolute waing-runner path");
    let exe = std::env::current_exe().unwrap();
    let profile = exe
        .ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "debug" || n == "release"))
        .expect("test profile");
    let bundled = std::fs::read(profile.join("waing-runner")).expect("build waing-runner first");
    assert!(std::fs::read(&path).unwrap() == bundled, "unexpected executable: {}", path.display());
    let proof = std::process::Command::new(&path)
        .arg("--identity")
        .env_clear()
        .output()
        .expect("runner startup");
    assert!(
        proof.status.success() && proof.stdout == b"waing-runner engine-v1 rust-v1 1048576\n",
        "unexpected protocol"
    );
    path
}
