use super::ArtifactStore;

#[test]
fn repeated_artifact_pages_share_one_verified_buffer_and_recheck_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let a = ArtifactStore::open(&root).unwrap();
    let record = a.publish(&vec![42; 65536]).unwrap();
    let id = record.get("id").unwrap().as_str().unwrap();
    let first = a.bytes(id).unwrap();
    let again = a.bytes(id).unwrap();
    assert_eq!(first.as_ptr(), again.as_ptr());
    std::fs::write(root.join(id), b"shorter").unwrap();
    assert_eq!(a.bytes(id).unwrap_err().reason(), "artifact_corrupt");
}
