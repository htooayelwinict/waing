use super::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

type Factory = dyn Fn() -> Result<Box<dyn Plugin>, Error> + Send + Sync;
pub(crate) struct Entry {
    pub id: String,
    pub version: String,
    pub tool: Tool,
    pub input: jsonschema::Validator,
    pub output: jsonschema::Validator,
}

pub(crate) struct Selected {
    pub entry: Arc<Entry>,
    pub plugin: Arc<dyn Plugin>,
}

#[derive(Default)]
pub struct Registry {
    reserved: BTreeSet<String>,
    plugins: BTreeMap<String, Box<Factory>>,
    tools: BTreeMap<String, Arc<Entry>>,
}

fn identifier(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.as_bytes()[0].is_ascii_lowercase()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn schema(value: &Value) -> Result<jsonschema::Validator, Error> {
    if !value.is_object()
        || value
            .get("$schema")
            .is_some_and(|v| v != "https://json-schema.org/draft/2020-12/schema")
        || serde_json::to_vec(value)
            .map_err(|_| Error::Manifest)?
            .len()
            > 65536
    {
        return Err(Error::Manifest);
    }
    jsonschema::draft202012::options()
        .offline()
        .should_validate_formats(false)
        .with_pattern_options(
            jsonschema::PatternOptions::fancy_regex()
                .backtrack_limit(1_000_000)
                .size_limit(10 * 1024 * 1024)
                .dfa_size_limit(2 * 1024 * 1024),
        )
        .build(value)
        .map_err(|_| Error::Manifest)
}

impl Registry {
    /// Include every built-in or compatibility name exposed by this host.
    pub fn new<'a>(reserved: impl IntoIterator<Item = &'a str>) -> Self {
        Self {
            reserved: reserved.into_iter().map(str::to_ascii_lowercase).collect(),
            ..Self::default()
        }
    }

    pub fn register(
        &mut self,
        manifest: Manifest,
        factory: impl Fn() -> Result<Box<dyn Plugin>, Error> + Send + Sync + 'static,
    ) -> Result<(), Error> {
        let Manifest {
            id,
            version,
            contract,
            tools,
        } = manifest;
        if contract != CONTRACT
            || !identifier(&id)
            || id.contains('_')
            || version.split('.').count() != 3
            || !version
                .split('.')
                .all(|s| s.parse::<u32>().is_ok_and(|n| n.to_string() == s))
            || tools.is_empty()
            || self.tools.len().saturating_add(tools.len()) > 128
        {
            return Err(Error::Manifest);
        }
        if self.plugins.contains_key(&id) {
            return Err(Error::Conflict);
        }
        let mut staged = BTreeMap::new();
        let prefix = format!("{id}_");
        for tool in tools {
            if !identifier(&tool.name)
                || !tool.name.strip_prefix(&prefix).is_some_and(identifier)
                || tool.description.trim().is_empty()
                || tool.description.len() > 1024
                || tool.input["type"] != "object"
                || !(1..=MAX_BYTES).contains(&tool.max_bytes)
                || !tool.capabilities.contains(&Capability::Compute)
                || tool.capabilities.iter().collect::<BTreeSet<_>>().len()
                    != tool.capabilities.len()
            {
                return Err(Error::Manifest);
            }
            if self.reserved.contains(&tool.name)
                || self.tools.contains_key(&tool.name)
                || staged.contains_key(&tool.name)
            {
                return Err(Error::Conflict);
            }
            staged.insert(
                tool.name.clone(),
                Arc::new(Entry {
                    id: id.clone(),
                    version: version.clone(),
                    input: schema(&tool.input)?,
                    output: schema(&tool.output)?,
                    tool,
                }),
            );
        }
        self.plugins.insert(id, Box::new(factory));
        self.tools.extend(staged);
        Ok(())
    }

    pub fn bind(
        &self,
        scope: Scope,
        names: &[&str],
        grants: &[Capability],
    ) -> Result<Binding, Error> {
        let valid =
            |s: &str| !s.trim().is_empty() && s.len() <= 256 && !s.contains(char::is_control);
        if !valid(&scope.principal)
            || !valid(&scope.session)
            || scope
                .bot_chat
                .as_ref()
                .is_some_and(|(bot, chat)| !valid(bot) || !valid(chat))
        {
            return Err(Error::Denied);
        }
        let mut entries = BTreeMap::new();
        for &name in names {
            let entry = self.tools.get(name).ok_or(Error::Denied)?;
            if !entry
                .tool
                .capabilities
                .iter()
                .all(|cap| grants.contains(cap))
                || entries.insert(name.to_owned(), entry.clone()).is_some()
            {
                return Err(Error::Denied);
            }
        }
        let mut instances = BTreeMap::<String, Arc<dyn Plugin>>::new();
        let mut selected = BTreeMap::new();
        for (name, entry) in entries {
            if !instances.contains_key(&entry.id) {
                let factory = &self.plugins[&entry.id];
                instances.insert(entry.id.clone(), Arc::from(factory()?));
            }
            let plugin = instances[&entry.id].clone();
            selected.insert(name, Selected { entry, plugin });
        }
        Ok(Binding::new(scope, selected))
    }
}
