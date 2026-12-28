//! Scoped client for the approved local managed owner. A replacement
//! process must be explicitly selected before any mutation can proceed.
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::{fs::MetadataExt, net::UnixStream},
    path::{Path, PathBuf},
};
use waing_host::orchestration::{Error, Reservation, Result, RunOwner, Supervisor};

fn lost() -> Error {
    Error::Conflict("owner_unavailable".into())
}
fn read(stream: &UnixStream) -> Result<Value> {
    let mut line = String::new();
    BufReader::new(stream.take(1048577))
        .read_line(&mut line)
        .map_err(|_| lost())?;
    if line.len() > 1048576 || !line.ends_with('\n') {
        return Err(lost());
    }
    serde_json::from_str(&line).map_err(|_| lost())
}

pub struct ManagedRun {
    root: PathBuf,
    run: String,
    instance: String,
}

impl ManagedRun {
    fn connect(root: &Path) -> Result<(UnixStream, String)> {
        let m = root.symlink_metadata().map_err(|_| lost())?;
        if !m.is_dir()
            || m.uid() != nix::unistd::geteuid().as_raw()
            || m.mode() & 0o077 != 0
            || root.canonicalize()? != root
        {
            return Err(lost());
        }
        let stream = UnixStream::connect(root.join("managed.sock")).map_err(|_| lost())?;
        super::verify(&stream).map_err(|_| lost())?;
        let hello = read(&stream)?;
        if hello["waingd"] != 1 || hello["build"] != waing_host::VERSION {
            return Err(lost());
        }
        Ok((
            stream,
            hello["instance"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(lost)?
                .into(),
        ))
    }

    pub fn attach(coordination: &Path, run: &str) -> Result<Self> {
        if run.trim().is_empty() {
            return Err(lost());
        }
        let (_, instance) = Self::connect(coordination)?;
        Ok(Self {
            root: coordination.into(),
            run: run.into(),
            instance,
        })
    }

    fn call(&self, binding: Value) -> Result<Value> {
        let (mut stream, instance) = Self::connect(&self.root)?;
        if self.instance != instance {
            return Err(lost());
        }
        let id = Supervisor::request_id()?;
        let body = json!({"instance":instance,"waingd":1,"request":{"run":self.run,"action":"assignment","request-id":id,"binding":binding}});
        writeln!(stream, "{body}").map_err(|_| lost())?;
        let response = read(&stream)?;
        if response["version"] != 1 || response["request_id"] != id {
            return Err(lost());
        }
        if response["ok"] != true {
            return if response["error"]["code"] == "receipt_unavailable" {
                Err(Error::Value("receipt_unavailable".into()))
            } else {
                Err(lost())
            };
        }
        Ok(response["result"].clone())
    }
}

impl RunOwner for ManagedRun {
    fn id(&self) -> &str {
        &self.run
    }
    fn task_record(&self, task: &str) -> Result<Value> {
        self.call(json!({"operation":"task","task":task}))
    }
    fn reserve(
        &self,
        task: &str,
        root: &Path,
        request: &str,
        intent: &Value,
    ) -> Result<Reservation> {
        let v=self.call(json!({"operation":"reserve","task":task,"root":root,"request":request,"intent":intent}))?;
        let id = |key: &str| {
            v[key]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(String::from)
                .ok_or_else(lost)
        };
        Ok(Reservation {
            attempt_id: id("attempt")?,
            worker_id: id("worker")?,
            delivery_id: id("delivery")?,
        })
    }
    fn receipt(&self, request: &str) -> Result<Value> {
        self.call(json!({"operation":"receipt","request":request}))
    }
    fn cancel(&self, worker: &str, request: &str) -> Result<()> {
        self.call(json!({"operation":"cancel","worker":worker,"request":request}))
            .map(drop)
    }
    fn accepted_output(&self, report: &str) -> Result<(String, String, String)> {
        serde_json::from_value(self.call(json!({"operation":"accepted","report":report}))?)
            .map_err(|_| lost())
    }
}
