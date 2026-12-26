//! A read of a registered ID is authoritative, even if verification fails.
//! Only an unregistered name may continue to the workspace file executor.
use super::{Entry, Store, entries, hex};
use crate::files::{self, Output};
use serde_json::{Value, json};
use std::io;

const PAGE: usize = 50 * 1024;

impl Store {
    /// Whether `read_tool` answers a read of `path` for this session: a
    /// registered ID, or one whose registration cannot be checked. The host
    /// uses it to give byte arguments precedence before the call is
    /// validated as a file read (Python tools/read.py:115-139).
    pub fn claims(&self, session: &str, path: &str) -> bool {
        let args = json!({"path": path, "byte_offset": u64::MAX});
        self.read_tool(session, &args, None, &|| false).is_some()
    }
    /// The host supplies the opened session relative to the trusted catalog.
    /// Model arguments select only the exact artifact ID and byte window.
    pub fn read_tool(
        &self,
        session: &str,
        args: &Value,
        secret: Option<&str>,
        abort: &dyn Fn() -> bool,
    ) -> Option<Result<Output, String>> {
        let id = args["path"].as_str()?;
        if !hex(id.strip_prefix("artifact-")?, 32) {
            return None;
        }
        if abort() {
            return Some(Err("Operation aborted".into()));
        }
        let lookup = || {
            let guard = self.maintenance()?;
            let rows = entries(&self.manifest(session)?, true)?;
            Ok::<_, io::Error>((guard, rows.into_iter().find(|row| row.id == id)))
        };
        let Ok((_guard, row)) = lookup() else {
            return Some(Err(format!("Artifact {id} is unavailable (unavailable)")));
        };
        Some(self.read_page(&row?, args, secret, abort))
    }

    fn read_page(
        &self,
        row: &Entry,
        args: &Value,
        secret: Option<&str>,
        abort: &dyn Fn() -> bool,
    ) -> Result<Output, String> {
        let id = &row.id;
        let args = files::prepare("read", args.clone(), true);
        if args.get("offset").is_some() || args.get("limit").is_some() {
            return Err(format!(
                "Virtual artifacts require byte pagination. Retry read with path={id}, byte_offset=0, byte_limit={PAGE}; do not use offset/limit."
            ));
        }
        // Python tools/read.py:534-540 truncates numbers and ignores non-numbers.
        let offset = args["byte_offset"].as_f64().unwrap_or(0.).trunc();
        if offset < 0. {
            return Err("byte_offset must be non-negative".into());
        }
        let start = offset as u64;
        let limit = args["byte_limit"].as_f64().map_or(PAGE, |n| n as usize);
        if !(1..=PAGE).contains(&limit) {
            return Err(format!("byte_limit must be between 1 and {PAGE}"));
        }
        let unavailable = |e: io::Error| {
            let reason = match e.kind() {
                io::ErrorKind::NotFound => "missing_object",
                io::ErrorKind::InvalidData => "integrity_error",
                // A symlinked object (Python resource_refs.py:106-107).
                _ if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => {
                    "integrity_error"
                }
                _ => "unavailable",
            };
            format!("Artifact {id} is unavailable ({reason})")
        };
        if start > row.byte_size {
            // Python resource_refs.py:65-70,100-107 checks the object before
            // the range: a missing or changed object is reported as such.
            self.verify(&row.digest, row.byte_size, row.byte_size, 1)
                .map_err(unavailable)?;
            return Err(format!("Artifact {id} is unavailable (invalid_range)"));
        }

        // Match the file guard's visible-ASCII rule on the same bytes we hash.
        // Retain just enough overlap for a key crossing a chunk boundary.
        let visible = |b: &u8| (0x21..=0x7e).contains(b);
        let key: String = secret
            .unwrap_or_default()
            .bytes()
            .filter(visible)
            .map(char::from)
            .collect();
        let mut tail = String::new();
        let mut guarded = false;
        let page = self.verify_with(&row.digest, row.byte_size, start, limit, |chunk| {
            if abort() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if key.len() >= 8 {
                tail.extend(chunk.iter().copied().filter(visible).map(char::from));
                if tail.contains(&key) {
                    guarded = true;
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                tail.drain(..tail.len().saturating_sub(key.len() - 1));
            }
            Ok(())
        });
        if abort() {
            return Err("Operation aborted".into());
        }
        if guarded {
            return Err("Tool policy denied read (approval_required)".into());
        }
        let bytes = page.map_err(unavailable)?;
        render(&bytes, start, row.byte_size)
    }
}

// The store returns only the requested window. Keep absolute offsets, including
// at EOF, without allocating the prefix or the rest of a large object.
fn render(bytes: &[u8], start: u64, total: u64) -> Result<Output, String> {
    if start > 0 && matches!(bytes.first(), Some(0x80..=0xbf)) {
        return Err("byte_offset must align to a UTF-8 boundary".into());
    }
    let mut text = String::new();
    let mut consumed = bytes.len();
    // Python decodes with final=False: only a code point cut off by the end
    // of the page waits for the next one; any other bad byte is replaced.
    let mut chunks = bytes.utf8_chunks().peekable();
    while let Some(chunk) = chunks.next() {
        text.push_str(chunk.valid());
        let bad = chunk.invalid();
        if bad.is_empty() {
            continue;
        }
        let cut = std::str::from_utf8(bad).is_err_and(|e| e.error_len().is_none());
        if cut && chunks.peek().is_none() {
            consumed -= bad.len();
        } else {
            text.push(char::REPLACEMENT_CHARACTER);
        }
    }
    if consumed == 0 && start < total {
        return Err("byte_limit is too small to reach the next UTF-8 boundary".into());
    }
    let end = start + consumed as u64;
    let next = if end < total {
        format!("Use byte_offset={end} to continue.")
    } else {
        "End of file.".into()
    };
    Ok(Output {
        text: format!(
            "{text}\n\n[Showing bytes {start}-{} of {total}. {next}]",
            i128::from(end) - 1
        ),
        details: json!({"byteRange":{"start":start,"endExclusive":end,"totalBytes":total}}),
        image: None,
    })
}

#[cfg(test)]
mod tests {
    use super::super::{Limits, Producer, Store};
    use serde_json::json;
    use std::fs;

    // Captured from ArtifactRegistry.promote, reopened with a fresh registry,
    // and tools/read.py:115-139,185-233,476-509 on the Python reference.
    const ID: &str = "artifact-04196a94fd30442391622d25a1998568";
    const OBJECT: &str =
        "artifacts/objects/cb/cb9b054353136853b4dbe68f50e5510d325e2852c984478110eb50339ba9f1a5";
    const ROW: &str = r#"{"byteSize":6,"createdAtMs":1797609111053,"digest":"cb9b054353136853b4dbe68f50e5510d325e2852c984478110eb50339ba9f1a5","id":"artifact-04196a94fd30442391622d25a1998568","kind":"output","producer":{"sessionEntryId":null,"toolCallId":"test"},"retained":false,"type":"artifact"}"#;

    fn fixture() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let catalog = dir.path().join("sessions");
        fs::create_dir(&catalog).unwrap();
        fs::write(
            catalog.join("demo.jsonl.artifacts.jsonl"),
            format!("{ROW}\n"),
        )
        .unwrap();
        let object = dir.path().join(OBJECT);
        fs::create_dir_all(object.parent().unwrap()).unwrap();
        fs::write(object, "A🌿B").unwrap();
        let store = Store::new(dir.path(), &catalog, Limits::default()).unwrap();
        (dir, store)
    }

    #[test]
    fn registered_read_matches_python_pages_and_byte_precedence() {
        let (_dir, store) = fixture();
        let read = |args| {
            store
                .read_tool("demo.jsonl", &args, None, &|| false)
                .unwrap()
        };
        assert_eq!(
            read(json!({"path": ID})).unwrap().text,
            "A🌿B\n\n[Showing bytes 0-5 of 6. End of file.]"
        );
        let page = read(json!({"path": ID, "limit": 1, "byte_limit": 2})).unwrap();
        assert_eq!(
            page.text,
            "A\n\n[Showing bytes 0-0 of 6. Use byte_offset=1 to continue.]"
        );
        assert_eq!(
            page.details,
            json!({"byteRange":{"start":0,"endExclusive":1,"totalBytes":6}})
        );
        assert_eq!(
            read(json!({"path": ID, "byte_offset": 1, "byte_limit": 4}))
                .unwrap()
                .text,
            "🌿\n\n[Showing bytes 1-4 of 6. Use byte_offset=5 to continue.]"
        );
        assert_eq!(
            read(json!({"path": ID, "byte_offset": 6})).unwrap().text,
            "\n\n[Showing bytes 6-5 of 6. End of file.]"
        );
        assert_eq!(
            read(json!({"path": ID, "byte_offset": 2})).unwrap_err(),
            "byte_offset must align to a UTF-8 boundary"
        );
        assert!(
            read(json!({"path": ID, "limit": 1}))
                .unwrap_err()
                .contains("require byte pagination")
        );
        assert!(
            read(json!({"path": ID, "byte_offset": 7}))
                .unwrap_err()
                .ends_with("(invalid_range)")
        );
        assert!(read(json!({"path": ID, "byte_limit": 51201})).is_err());
    }

    #[test]
    fn malformed_interior_bytes_are_consumed_but_incomplete_tail_is_deferred() {
        let (_dir, store) = fixture();
        let id = store
            .promote(
                "demo.jsonl",
                b"A\xe2B\xf0\x9f",
                "output",
                Producer::default(),
                false,
                1,
            )
            .unwrap();
        let page = store
            .read_tool("demo.jsonl", &json!({"path":id}), None, &|| false)
            .unwrap()
            .unwrap();
        assert_eq!(
            page.text,
            "A�B\n\n[Showing bytes 0-2 of 5. Use byte_offset=3 to continue.]"
        );
    }

    #[test]
    fn only_registered_ids_claim_a_read_and_corruption_never_falls_back() {
        let (dir, store) = fixture();
        let args = json!({"path": ID, "byte_limit": 1});
        assert!(
            store
                .read_tool("other.jsonl", &args, None, &|| false)
                .is_none()
        );
        assert!(store.claims("demo.jsonl", ID));
        assert!(!store.claims("other.jsonl", ID));
        assert!(!store.claims("demo.jsonl", "artifact-notes.md"));
        assert!(
            store
                .read_tool(
                    "demo.jsonl",
                    &json!({"path":format!("./{ID}")}),
                    None,
                    &|| false
                )
                .is_none()
        );
        assert!(
            store
                .read_tool("demo.jsonl", &args, None, &|| true)
                .unwrap()
                .is_err()
        );
        // The object is checked before the range, as in Python.
        let beyond = json!({"path": ID, "byte_offset": 7});
        let read = |args: &serde_json::Value| {
            let result = store.read_tool("demo.jsonl", args, None, &|| false);
            result.unwrap().unwrap_err()
        };
        assert!(read(&beyond).ends_with("(invalid_range)"));
        fs::write(dir.path().join(OBJECT), "A🌿C").unwrap();
        assert!(read(&beyond).ends_with("(integrity_error)"));
        assert!(read(&args).ends_with("(integrity_error)"));
        fs::remove_file(dir.path().join(OBJECT)).unwrap();
        assert!(read(&beyond).ends_with("(missing_object)"));
        assert!(read(&args).ends_with("(missing_object)"));
        fs::write(dir.path().join(OBJECT), "A🌿C").unwrap();
        assert!(
            store
                .read_tool("demo.jsonl", &args, None, &|| false)
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn partial_read_guards_the_whole_object_including_chunk_boundaries() {
        let (_dir, store) = fixture();
        let content = format!("{}test-\nfixture", "x".repeat(16382));
        let id = store
            .promote(
                "demo.jsonl",
                content.as_bytes(),
                "output",
                Producer::default(),
                false,
                1,
            )
            .unwrap();
        let args = json!({"path":id,"byte_limit":3});
        let read = |key| {
            store
                .read_tool("demo.jsonl", &args, Some(key), &|| false)
                .unwrap()
        };
        assert!(read("test-fixture").is_err());
        assert!(read("other-fixture").unwrap().text.starts_with("xxx\n"));
    }
}
