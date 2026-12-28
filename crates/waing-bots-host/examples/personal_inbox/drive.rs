//! E17. Only the named synthetic folder, file and content are eligible.
use serde_json::{Value, json};
use waing_connectors::google::{self, Workspace};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    const FOLDER: &str = "folder_00000000000000";
    const FILE: &str = "spec_000000000000007";

    struct Tenant {
        fixture: Fixture,
        requests: AtomicUsize,
        drift: bool,
    }
    impl Workspace for Tenant {
        fn request(
            &self,
            service: &'static str,
            method: &'static str,
            path: &str,
            body: Option<&Value>,
        ) -> google::Result<Value> {
            assert!(self.fixture.permits(service, method, path, body));
            let n = self.requests.fetch_add(1, Ordering::SeqCst);
            let file = json!({"id": FILE, "mimeType":"text/plain", "name":"Spec",
                "version":if self.drift && n >= 2 {"4"} else {"3"}, "trashed":false, "parents":[FOLDER]});
            match n {
                0 => Ok(
                    json!({"id":FOLDER,"name":"test","mimeType":"application/vnd.google-apps.folder","trashed":false}),
                ),
                1 | 2 | 4 => Ok(file),
                _ => Err(google::Error::Denied),
            }
        }
        fn drive_download(&self, path: &str, key: &str) -> google::Result<Vec<u8>> {
            assert!(self.fixture.permits("drive", "GET", path, None));
            assert_eq!(key, "");
            assert_eq!(self.requests.fetch_add(1, Ordering::SeqCst), 3);
            Ok(TEXT.as_bytes().to_vec())
        }
    }

    #[test]
    fn exact_file_only_and_no_media_after_version_change() {
        assert!(Fixture::new(FOLDER, FOLDER).is_err());
        assert!(Fixture::new(FOLDER, "../spec_000000000000007").is_err());
        for drift in [false, true] {
            let fixture = Fixture::new(FOLDER, FILE).unwrap();
            assert!(!fixture.permits("drive", "GET", "/drive/v3/files/other?alt=media", None));
            for path in &fixture.paths {
                assert!(
                    path.starts_with(&format!("{ROOT}/{FOLDER}?"))
                        || path.starts_with(&format!("{ROOT}/{FILE}?"))
                );
                assert!(!fixture.permits("drive", "POST", path, None));
                assert!(!fixture.permits("drive", "GET", &format!("{path}&extra=1"), None));
                assert!(!fixture.permits("drive", "GET", path, Some(&Value::Null)));
            }
            let tenant = Tenant {
                fixture,
                requests: AtomicUsize::new(0),
                drift,
            };
            let result = tenant.fixture.check(&tenant, "fixture@gmail.com");
            if drift {
                assert!(result.is_err());
            } else {
                assert_eq!(result.unwrap(), "3");
            }
            assert_eq!(
                tenant.requests.load(Ordering::SeqCst),
                if drift { 3 } else { 5 }
            );
        }
    }
}

pub(super) const TEXT: &str = "Export as JSON. Preserve order. Reject duplicate IDs.";
const INVALID: &str = "Drive fixture unavailable or changed";
const FIELDS: &str = "id%2Cname%2CmimeType%2Cversion%2CmodifiedTime%2Csize%2Cowners%28displayName%2CemailAddress%29%2CwebViewLink%2Cparents%2CshortcutDetails%28targetId%2CtargetResourceKey%29";
const ROOT: &str = "/drive/v3/files";

#[derive(Clone)]
pub struct Fixture {
    folder: String,
    file: String,
    paths: [String; 4],
}

impl Fixture {
    pub(super) fn permits_search(&self, service: &str, method: &str, path: &str, body: Option<&Value>) -> bool {
        let folder = format!("{ROOT}/{}?supportsAllDrives=true&fields={FIELDS}", self.folder);
        let search = format!("{ROOT}?supportsAllDrives=true&q=%28name+contains+%27Spec%27+or+fullText+contains+%27Spec%27%29+and+%27{}%27+in+parents+and+trashed+%3D+false&fields=nextPageToken%2CincompleteSearch%2Cfiles%28{FIELDS}%29&pageSize=20&includeItemsFromAllDrives=true&corpora=allDrives", self.folder);
        service == "drive" && method == "GET" && body.is_none()
            && (path == folder || path == search || path == self.paths[2] || path == self.paths[3])
    }

    pub fn new(folder: &str, file: &str) -> Result<Self, &'static str> {
        if folder == file
            || [folder, file].iter().any(|s| {
                !(19..=256).contains(&s.len())
                    || !s
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
            })
        {
            return Err("Expected two distinct Drive IDs");
        }
        Ok(Self {
            folder: folder.into(),
            file: file.into(),
            paths: [
                format!("{ROOT}/{folder}?fields=id%2Cname%2CmimeType%2Ctrashed"),
                format!("{ROOT}/{file}?fields=id%2Cname%2CmimeType%2Cparents%2Cversion%2Ctrashed"),
                format!("{ROOT}/{file}?supportsAllDrives=true&fields={FIELDS}"),
                format!("{ROOT}/{file}?alt=media"),
            ],
        })
    }

    pub fn permits(&self, service: &str, method: &str, path: &str, body: Option<&Value>) -> bool {
        service == "drive"
            && method == "GET"
            && body.is_none()
            && self.paths.iter().any(|p| p == path)
    }

    pub fn check(&self, workspace: &dyn Workspace, account: &str) -> Result<String, &'static str> {
        let get = |path: &str| {
            workspace
                .request("drive", "GET", path, None)
                .map_err(|_| INVALID)
        };
        let folder = get(&self.paths[0])?;
        if folder["id"] != self.folder
            || folder["name"] != "test"
            || folder["mimeType"] != "application/vnd.google-apps.folder"
            || folder["trashed"] != false
        {
            return Err(INVALID);
        }
        let file = get(&self.paths[1])?;
        if file["parents"] != json!([self.folder])
            || file["trashed"] != false
            || file["name"] != "Spec"
            || file["id"] != self.file
            || file["mimeType"] != "text/plain"
            || !file["version"].is_string()
        {
            return Err(INVALID);
        }
        let pinned = Pinned {
            workspace,
            fixture: self,
            version: &file["version"],
        };
        let result = google::run(
            &pinned,
            account,
            "google.drive.read",
            &json!({"ref":file["id"]}),
        )
        .map_err(|_| INVALID)?;
        if result["file"]["id"] != self.file
            || result["file"]["version"] != file["version"]
            || result["text"].as_str().map(str::trim_end) != Some(TEXT)
            || result.get("nextOffset").is_some()
        {
            return Err(INVALID);
        }
        let version = file["version"].as_str().ok_or(INVALID)?;
        let number = version.parse::<u64>().map_err(|_| INVALID)?;
        if number == 0 || number.to_string() != version {
            return Err(INVALID);
        }
        Ok(version.to_owned())
    }
}

struct Pinned<'a> {
    workspace: &'a dyn Workspace,
    fixture: &'a Fixture,
    version: &'a Value,
}
impl Workspace for Pinned<'_> {
    fn permits_action(&self, account: &str, action: &str) -> bool {
        action == "google.drive.read" && self.workspace.permits_action(account, action)
    }
    fn request(
        &self,
        service: &'static str,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
    ) -> google::Result<Value> {
        if path != self.fixture.paths[2] || !self.fixture.permits(service, method, path, body) {
            return Err(google::Error::Denied);
        }
        let info = self.workspace.request(service, method, path, body)?;
        if info["id"] != self.fixture.file
            || info["name"] != "Spec"
            || info["mimeType"] != "text/plain"
            || info["parents"] != json!([self.fixture.folder])
            || info["version"] != *self.version
        {
            return Err(google::Error::Unavailable);
        }
        Ok(info)
    }
    fn drive_download(&self, path: &str, key: &str) -> google::Result<Vec<u8>> {
        if path != self.fixture.paths[3] || !key.is_empty() {
            return Err(google::Error::Denied);
        }
        self.workspace.drive_download(path, key)
    }
}
