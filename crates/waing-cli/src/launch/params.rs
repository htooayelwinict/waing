//! Per-chat parameters. Snapshot once per turn so retries and tool continuations
//! see the same choices. Persist only overrides, never startup defaults.
use super::*;
use waing_host::generation::GenerationParams;

const LEVELS:[&str;7]=["off","minimal","low","medium","high","xhigh","max"];

pub(super) struct Parameters {
    startup:GenerationParams,
    overrides:GenerationParams,
    pub thinking:String,
    pub edited_thinking:bool,
}

impl Parameters {
    pub fn load(options:&Options<'_>,file:Option<&sessions::Session>) -> Result<Self,Exit> {
        let mut startup=GenerationParams::default();
        for field in ["top_p","temperature","max_tokens","timeout_seconds","provider_sort","stop"] {
            let name=format!("--{}",field.replace('_',"-"));
            let Some(value)=flag(options,&name).map(str::trim) else { continue; };
            if value.is_empty() || value.eq_ignore_ascii_case("null") || value.eq_ignore_ascii_case("none") {
                continue;
            }
            startup.set(field,value).map_err(|e|failed("generation options",e))?;
        }
        let mut overrides=GenerationParams::default();
        let mut thinking=flag(options,"--thinking").unwrap_or("off").to_owned();
        if let Some(file)=file {
            let saved=file.generation_params().map_err(|e|failed("saved parameters",e))?;
            overrides=GenerationParams::from_storage(&saved).map_err(|e|failed("saved parameters",e))?;
            if flag(options,"--thinking").is_none() &&
                let Some(level)=file.saved_thinking_level().map_err(|e|failed("saved thinking level",e))? &&
                LEVELS.contains(&level.as_str()) { thinking=level; }
        }
        Ok(Self { startup,overrides,thinking,edited_thinking:false })
    }

    pub fn effective(&self)->GenerationParams {
        GenerationParams::merged(&self.startup,&self.overrides)
    }

    fn describe(&self,provider:&str,model:&str,name:Option<&str>)->String {
        let effective=self.effective();
        let message=match name {
            Some("thinking")=>format!("thinking={}",self.thinking),
            Some(key)=>effective.get(key).map(|v|format!("{key}={v}"))
                .unwrap_or_else(||format!("no generation parameter matching {key}")),
            None if effective.is_empty()=>format!("thinking={}",self.thinking),
            None=>format!("thinking={}, {}",self.thinking,effective.display()),
        };
        use waing_host::models::providers::{mode,serialize_generation};
        let mut description=format!("{provider}/{model}: {message}");
        if let Ok(payload)=serialize_generation(provider,mode(provider),&effective.storage(),true) {
            for warning in payload.details {
                if name.is_none_or(|key| key == warning.param.as_str()) {
                    description.push_str(&format!("\n{}: {} ({})",warning.param,warning.action,warning.reason));
                }
            }
        }
        description
    }
}

impl Chat<'_> {
    pub(super) fn change_thinking(&self, raw: &str) -> automation::Reply<String> {
        let level = raw.trim().to_ascii_lowercase();
        if !LEVELS.contains(&level.as_str()) {
            return Err(automation::SessionError);
        }
        // The panel returns display text on refusal. Only report a level
        // that was actually installed after the journal write.
        if self.parameters.lock().map_err(|_| automation::SessionError)?.thinking != level {
            self.parameters(Some("thinking"), Some(&level), false)?;
        }
        let params = self.parameters.lock().map_err(|_| automation::SessionError)?;
        (params.thinking == level).then_some(level).ok_or(automation::SessionError)
    }

    pub(super) fn parameters(&self,name:Option<&str>,raw:Option<&str>,reset:bool) -> automation::Reply<String> {
        let mut params=self.parameters.lock().map_err(|_|automation::SessionError)?;
        if raw.is_none() && !reset { return Ok(params.describe(self.provider,self.model,name)); }
        if !self.policy.current() || recovery::settled(self.handle)!=Ok(true) ||
            save(self.store,self.handle).is_err() {
            return Ok("Wait for the current response to finish before changing parameters.".into());
        }
        let mut changed=params.overrides.clone();
        let mut level=None;
        match (name,raw,reset) {
            (Some("thinking"),Some(raw),false)=>{
                let value=raw.trim().to_ascii_lowercase();
                if !LEVELS.contains(&value.as_str()) { return Ok(format!("Thinking levels: {}",LEVELS.join(", "))); }
                level=Some(value);
            }
            (Some("thinking"),_,true)=>return Ok("Use /params thinking <level> to change thinking.".into()),
            (None,_,true)=>{ changed.reset_all(); }
            (Some(key),_,true)=>if let Err(e)=changed.reset(key) { return Ok(e.to_string()); },
            (Some(key),Some(raw),false)=>if let Err(e)=changed.set(key,raw) { return Ok(e.to_string()); },
            _=>return Err(automation::SessionError),
        }
        let mut store=self.store.lock().map_err(|_|automation::SessionError)?;
        if let Some(file)=&mut store.0 {
            let published=if let Some(value)=&level {
                file.append_entry(serde_json::json!({"type":"thinking_level_change","thinkingLevel":value}))
            } else {
                file.replace_generation_params(&params.overrides.storage(),changed.storage())
            };
            if published.is_err() { return Ok("Parameters unchanged. Could not update the current chat.".into()); }
        }
        params.overrides=changed;
        if let Some(value)=level { params.thinking=value; params.edited_thinking=true; }
        Ok(format!("{}\nApplies to the next turn.",params.describe(self.provider,self.model,name)))
    }
}
