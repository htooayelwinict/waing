//! Only the local terminal can offer a trust decision. Saving it never
//! rebinds an existing tool lease or silently loads new project resources.
use super::{PolicySource,config,theme,workspace_identity};
use std::{fs,io,io::Read,os::unix::fs::OpenOptionsExt,path::PathBuf};
use serde_json::{Value,json};
use waing_host::interactive::Panel;

fn denied()->io::Error { io::ErrorKind::PermissionDenied.into() }

impl PolicySource {
    fn project_path(&self)->io::Result<PathBuf> {
        let path=fs::canonicalize(&self.cwd)?;
        if workspace_identity(&path)?!=self.workspace || !self.current() { return Err(denied()); }
        Ok(path)
    }

    fn choices(&self,doc:&Value)->io::Result<Panel> {
        let cwd=self.project_path()?;
        config::trusted(&cwd,doc).map_err(|_|denied())?;
        let mut saved="No saved decision".to_owned();
        for path in cwd.ancestors() {
            let key=path.to_str().ok_or_else(denied)?;
            if let Some(value)=doc.get(key).and_then(Value::as_bool) {
                let decision=if value { "trusted" } else { "untrusted" };
                saved=if path==cwd { format!("Saved for this folder: {decision}") }
                    else { format!("Inherited from {}: {decision}",key.escape_debug()) };
                break;
            }
        }
        let active=if self.approved { "trusted" } else { "untrusted" };
        let mut items=vec!["Trust this folder".into(),"Do not trust this folder".into()];
        if let Some(parent)=cwd.parent() {
            items.push(format!("Trust parent folder ({})",parent.to_str().ok_or_else(denied)?.escape_debug()));
        }
        items.push("Cancel".into());
        Ok(Panel { title:format!("Project trust ({active})"),
            body:format!("{}\n{saved}",cwd.to_str().ok_or_else(denied)?.escape_debug()),
            items,typed:true })
    }

    pub(crate) fn trust_panel(&self)->io::Result<Panel> {
        let path=self.agent.as_ref().ok_or_else(denied)?.join("trust.json");
        let file=fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW|libc::O_NONBLOCK).open(path);
        match file {
            Err(e) if e.kind()==io::ErrorKind::NotFound=>self.choices(&json!({})),
            Err(e)=>Err(e),
            Ok(file)=>{
                let meta=file.metadata()?;
                if !meta.is_file() || meta.len()>8<<20 { return Err(denied()); }
                let doc=serde_json::from_reader(file.take((8<<20)+1)).map_err(io::Error::other)?;
                self.choices(&doc)
            }
        }
    }

    pub(crate) fn save_trust(&self,shown:&Panel,index:usize)->io::Result<()> {
        let agent=self.agent.as_ref().ok_or_else(denied)?;
        theme::update(agent,"trust.json",|doc| {
            let current=self.choices(doc)?;
            if shown.title!=current.title || shown.body!=current.body || shown.items!=current.items {
                return Err(denied());
            }
            let cwd=self.project_path()?;
            let key=cwd.to_str().ok_or_else(denied)?;
            let map=doc.as_object_mut().ok_or_else(denied)?;
            match index {
                0|1=>{ map.insert(key.into(),Value::Bool(index==0)); }
                2=>{
                    let parent=cwd.parent().and_then(|path|path.to_str()).ok_or_else(denied)?;
                    map.remove(key);
                    map.insert(parent.into(),Value::Bool(true));
                }
                _=>return Err(denied()),
            }
            doc.sort_all_objects();
            Ok(())
        })
    }
}
