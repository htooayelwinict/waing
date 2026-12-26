//! E14 and E17 exercise the Google SDK against a read-only in-memory tenant.
use serde_json::{Value, json};
use waing_connectors::google::{self, Error, Workspace};

const MAIL: [(&str, &str, bool, &str); 4] = [
    ("m01", "Cedar", true, "publish April schedule"),
    ("m02", "Cedar", false, "reserve room"),
    ("m03", "Birch", true, "renew parking"),
    ("m04", "Cedar", true, "confirm quantities"),
];
pub(super) const FILES: [(&str, &str, u64, &str); 2] = [
    (
        "test",
        "spec_000000000000007",
        3,
        "Export as JSON. Preserve order. Reject duplicate IDs.",
    ),
    ("archive", "arch_000000000000009", 1, "Use XML."),
];

pub(super) struct Tenant(pub u64);

impl Default for Tenant {
    fn default() -> Self {
        Self(FILES[0].2)
    }
}

fn metadata(folder: &str, id: &str, version: u64) -> Value {
    json!({"id":id,"name":"Spec","parents":[folder],"version":version.to_string(),"mimeType":"text/plain"})
}

impl Workspace for Tenant {
    fn request(
        &self,
        service: &'static str,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
    ) -> google::Result<Value> {
        if method != "GET" || body.is_some() {
            return Err(Error::Denied);
        }
        match service {
            "gmail" => {
                let matching = MAIL
                    .iter()
                    .filter(|(_, project, unread, _)| *project == "Cedar" && *unread);
                if path == "/gmail/v1/users/me/threads?q=is%3Aunread+subject%3ACedar&maxResults=20"
                {
                    let threads: Vec<_> = matching.map(|(id, ..)| json!({"id":id})).collect();
                    return Ok(json!({"threads":threads}));
                }
                for (id, project, _, action) in matching {
                    if path
                        == format!(
                            "/gmail/v1/users/me/threads/{id}?format=metadata&metadataHeaders=From&metadataHeaders=Subject&metadataHeaders=Date"
                        )
                    {
                        return Ok(json!({"id":id,"messages":[{
                            "id":id,"threadId":id,"labelIds":["UNREAD"],"snippet":action,
                            "payload":{"headers":[{"name":"Subject","value":project}]}
                        }]}));
                    }
                }
            }
            "drive" => {
                const FOLDER: &str = "mimeType+%3D+%27application%2Fvnd.google-apps.folder%27+and+name+%3D+%27test%27+and+trashed+%3D+false";
                const SEARCH: &str = "%28name+contains+%27Spec%27+or+fullText+contains+%27Spec%27%29+and+%27test%27+in+parents+and+trashed+%3D+false";
                const FIELDS: &str = "id%2Cname%2CmimeType%2Cversion%2CmodifiedTime%2Csize%2Cowners%28displayName%2CemailAddress%29%2CwebViewLink%2Cparents%2CshortcutDetails%28targetId%2CtargetResourceKey%29";
                if path
                    == format!(
                        "/drive/v3/files?supportsAllDrives=true&q={FOLDER}&fields=files(id%2Cname)%2CnextPageToken%2CincompleteSearch&pageSize=5&includeItemsFromAllDrives=true&corpora=allDrives"
                    )
                {
                    return Ok(json!({"files":[{"id":"test","name":"test"}]}));
                }
                if path
                    == format!(
                        "/drive/v3/files?supportsAllDrives=true&q={SEARCH}&fields=nextPageToken%2CincompleteSearch%2Cfiles%28{FIELDS}%29&pageSize=20&includeItemsFromAllDrives=true&corpora=allDrives"
                    )
                {
                    let files: Vec<_> = FILES
                        .iter()
                        .filter(|f| f.0 == "test")
                        .map(|&(folder, id, _, _)| metadata(folder, id, self.0))
                        .collect();
                    return Ok(json!({"files":files}));
                }
                if path
                    == format!(
                        "/drive/v3/files/spec_000000000000007?supportsAllDrives=true&fields={FIELDS}"
                    )
                {
                    let (folder, id, _, _) = FILES[0];
                    return Ok(metadata(folder, id, self.0));
                }
            }
            _ => {}
        }
        Err(Error::Denied)
    }

    fn drive_download(&self, path: &str, key: &str) -> google::Result<Vec<u8>> {
        if path != "/drive/v3/files/spec_000000000000007?alt=media" || !key.is_empty() {
            return Err(Error::Denied);
        }
        Ok(FILES[0].3.as_bytes().to_vec())
    }
}
