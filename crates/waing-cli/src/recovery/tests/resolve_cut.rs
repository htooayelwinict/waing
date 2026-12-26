use super::*;

// R1A-15. A retry acknowledges the same operation. Each durable record keeps
// the note from the call that actually wrote it.
#[test]
fn retry_after_chat_resolution_keeps_the_first_note_and_settles_once() {
    const FIRST: &str = "first inspection";
    const RETRY: &str = "checked again";
    if let Some(path) = std::env::var_os(CUT) {
        resolve(Path::new(&path), FIRST).unwrap();
        panic!("resolution did not stop between chat and journal");
    }

    let (_root, path, dead) = cut_in_dispatch();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "recovery::tests::resolve_cut::retry_after_chat_resolution_keeps_the_first_note_and_settles_once"])
        .env_clear()
        .env(CUT, &path)
        .env(FOLDER_CUT, "resolution-written")
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(72));

    let before = fs::read(&path).unwrap();
    assert_eq!(rows(&path, INTERRUPTED).len(), 1);
    let said = rows(&path, RESOLVED);
    assert_eq!(said.len(), 1);
    assert_eq!(said[0]["data"], json!({"operation":"op","note":FIRST}));
    let pinned = checkpoint(&dead);
    assert_eq!(pinned["version"], 2);
    let attempt = &pinned["sessions"][0][1]["operations"]["op"];
    assert_eq!(attempt["state"], "Uncertain");
    assert_eq!(attempt["receipt"]["operation"], "op");

    // Block retirement so the committed journal can be read after the retry.
    let mut taken = dead.clone().into_os_string();
    taken.push(RETIRED);
    fs::create_dir(&taken).unwrap();
    let retry = resolve(&path, RETRY).unwrap();
    assert_eq!((retry.resolved, retry.waiting), (1, false), "{retry:?}");
    let saved = checkpoint(&dead);
    assert_eq!(saved["version"], 1);
    let timeline = &saved["sessions"][0][1];
    let settled = &timeline["operations"]["op"];
    assert_eq!(settled["receipt"], attempt["receipt"]);
    let result = settled["state"]["Terminal"]["result"].as_str().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(result).unwrap(),
        json!({"transcript":[],"resolved":{"by":"user","note":RETRY}})
    );
    for kind in ["Accepted", "Running", "Settled"] {
        let count = timeline["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["operation"] == "op" && e["kind"] == kind)
            .count();
        assert_eq!(count, 1, "{kind}");
    }
    assert_eq!(fs::read(&path).unwrap(), before);

    fs::remove_dir(&taken).unwrap();
    assert_eq!(resolve(&path, "drain").unwrap(), Resolution::default());
    assert_eq!(journals(&path), 0);
    assert_eq!(resolve(&path, "again").unwrap(), Resolution::default());
    assert_eq!(fs::read(&path).unwrap(), before);
    assert!(texts(&path).is_empty());
}
