//! Host-owned provider routing. A binding pins the compiled adapter and route
//! before the caller supplies history. No network or filesystem access here.
mod credentials;
use crate::{Message, Protocol, Response, catalog::Model, prepare, protocol, providers};
use credentials::check_cancel;
pub use credentials::{Credentials, Grant, GrantStore, MemoryStore, Snapshot};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, RwLock, atomic::AtomicBool},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Invalid,
    UnknownRoute,
    Unsupported,
    Isolation,
    MissingGrant,
    StaleGrant,
    Cancelled,
    Timeout,
    Provider(u16),
    /// A complete stream hit its output or context limit before visible output.
    GenerationLimit,
    Transport,
}

#[derive(Clone, Hash, PartialEq, Eq)]
pub struct Scope {
    pub provider: String,
    pub principal: String,
    pub account: String,
    pub destination: String,
}

/// Trusted compiled code only. Registration never loads code from configuration.
/// Authentication returns the value for the host transport, which owns framing.
///
/// A missing decoder must fail before a request can be sent.
/// ```compile_fail
/// struct Incomplete;
/// impl waing_ai::registry::Adapter for Incomplete {}
/// ```
pub trait Adapter: Send + Sync {
    fn encode(
        &self,
        _: &Binding,
        _: &[Message],
        _: &[Value],
        _: Option<u64>,
    ) -> Result<Value, Error> {
        Err(Error::Unsupported)
    }
    fn authenticate(&self, _: &Binding, secret: &str) -> Result<String, Error> {
        Ok(secret.into())
    }
    fn decode(
        &self,
        binding: &Binding,
        frames: &[Vec<u8>],
        abort: &AtomicBool,
    ) -> Result<Response, Error>;
    fn translate(&self, status: u16) -> Error {
        Error::Provider(status)
    }
}
struct Builtin(Protocol);
impl Adapter for Builtin {
    fn encode(
        &self,
        b: &Binding,
        history: &[Message],
        tools: &[Value],
        limit: Option<u64>,
    ) -> Result<Value, Error> {
        let model = b.metadata();
        let mut target = prepare::Target::new(self.0, &b.scope.provider, b.model());
        target.base_url = b.destination().into();
        target.images = model.input.iter().any(|s| s == "image");
        target.name = model.name.clone();
        target.reasoning = model
            .extra
            .get("reasoning")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        target.compat = model.extra.get("compat").cloned().unwrap_or_default();
        prepare::prepare_for(&target, history, tools, limit).map_err(|e| match e {
            prepare::Error::Unsupported => Error::Unsupported,
            prepare::Error::Invalid => Error::Invalid,
        })
    }
    fn decode(
        &self,
        b: &Binding,
        frames: &[Vec<u8>],
        abort: &AtomicBool,
    ) -> Result<Response, Error> {
        Ok(crate::decode(
            self.0,
            &b.scope.provider,
            b.model(),
            frames.iter().map(Vec::as_slice),
            abort,
            &mut |_| {},
        ))
    }
}

struct Route {
    generation: u64,
    destination: String,
    adapter: Arc<dyn Adapter>,
}
type Key = (String, String);
#[derive(Default)]
struct Routes {
    next: u64,
    // Keep the trust boundary even while a provider has no live adapters.
    destinations: HashMap<String, String>,
    stacks: HashMap<Key, Vec<Arc<Route>>>,
}

fn valid(s: &str) -> bool {
    !s.is_empty() && s.trim() == s && !s.chars().any(char::is_control)
}
fn key(provider: &str, selector: &str) -> Result<Key, Error> {
    if !valid(provider) || !valid(selector) {
        return Err(Error::Invalid);
    }
    Ok((
        providers::normalize(provider),
        protocol::canonical(selector).into(),
    ))
}

/// Accept concrete HTTPS endpoints only. Template providers require a host
/// registration with a resolved destination before they can be selected.
fn endpoint(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("https://") else {
        return false;
    };
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = match authority.split_once(':') {
        Some((host, port)) if port.parse::<u16>().is_ok_and(|n| n != 0) => host,
        Some(_) => return false,
        None => authority,
    };
    host.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
    }) && path
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || b"/._~-".contains(&c))
        && !path.split('/').any(|p| matches!(p, "." | ".."))
}

pub struct Models {
    routes: RwLock<Routes>,
    catalog: HashMap<(String, String, String), Arc<Model>>,
    credentials: Arc<Credentials>,
}
impl Default for Models {
    fn default() -> Self {
        Self::with_catalog(Vec::new())
    }
}
impl Models {
    /// The catalog is static metadata, never an authority to add a destination.
    pub fn with_catalog(models: Vec<Model>) -> Self {
        let mut routes = Routes::default();
        let mut catalog = HashMap::new();
        for p in providers::providers() {
            if !endpoint(p.base_url) {
                continue;
            }
            let Some(protocol) = Protocol::parse(p.api) else {
                continue;
            };
            routes.destinations.insert(p.id.into(), p.base_url.into());
            routes.stacks.insert(
                (p.id.into(), protocol.api().into()),
                vec![Arc::new(Route {
                    generation: 0,
                    destination: p.base_url.into(),
                    adapter: Arc::new(Builtin(protocol)),
                })],
            );
        }
        for model in models {
            let Some(api) = model.extra.get("api").and_then(Value::as_str) else {
                continue;
            };
            let Ok((provider, selector)) = key(&model.provider, api) else {
                continue;
            };
            catalog.insert((provider, selector, model.id.clone()), Arc::new(model));
        }
        Self {
            routes: RwLock::new(routes),
            catalog,
            credentials: Arc::new(Credentials::default()),
        }
    }
    pub fn set_credentials(&mut self, credentials: Arc<Credentials>) {
        self.credentials = credentials
    }
    /// Push one approved adapter. Changing a trust boundary needs a new provider identity.
    pub fn register(
        &self,
        provider: &str,
        selector: &str,
        destination: &str,
        adapter: Arc<dyn Adapter>,
    ) -> Result<u64, Error> {
        let key = key(provider, selector)?;
        if !endpoint(destination) {
            return Err(Error::Invalid);
        }
        let mut routes = self.routes.write().map_err(|_| Error::Isolation)?;
        if routes
            .destinations
            .get(&key.0)
            .is_some_and(|d| d != destination)
        {
            return Err(Error::Isolation);
        }
        let generation = routes.next.checked_add(1).ok_or(Error::Isolation)?;
        routes
            .destinations
            .entry(key.0.clone())
            .or_insert_with(|| destination.into());
        routes.next = generation;
        routes.stacks.entry(key).or_default().push(Arc::new(Route {
            generation,
            destination: destination.into(),
            adapter,
        }));
        Ok(generation)
    }
    pub fn remove(&self, generation: u64) -> bool {
        if generation == 0 {
            return false;
        }
        let Ok(mut routes) = self.routes.write() else {
            return false;
        };
        for stack in routes.stacks.values_mut() {
            if let Some(i) = stack.iter().position(|r| r.generation == generation) {
                let old = stack.remove(i);
                drop(routes);
                drop(old);
                return true;
            }
        }
        false
    }
    pub fn bind(
        &self,
        provider: &str,
        selector: &str,
        model: &str,
        principal: &str,
        account: &str,
    ) -> Result<Binding, Error> {
        let k = key(provider, selector)?;
        if !valid(model) || !valid(principal) || !valid(account) {
            return Err(Error::Invalid);
        }
        let route = self
            .routes
            .read()
            .map_err(|_| Error::Isolation)?
            .stacks
            .get(&k)
            .and_then(|stack| stack.last())
            .cloned()
            .ok_or(Error::UnknownRoute)?;
        let metadata = self
            .catalog
            .get(&(k.0.clone(), k.1.clone(), model.into()))
            .cloned()
            .unwrap_or_else(|| Arc::new(Model::new(&k.0, model)));
        Ok(Binding {
            scope: Scope {
                provider: k.0,
                principal: principal.into(),
                account: account.into(),
                destination: route.destination.clone(),
            },
            selector: k.1,
            metadata,
            route,
            credentials: self.credentials.clone(),
        })
    }
}

#[derive(Clone)]
pub struct Binding {
    scope: Scope,
    selector: String,
    metadata: Arc<Model>,
    route: Arc<Route>,
    credentials: Arc<Credentials>,
}
impl Binding {
    pub fn generation(&self) -> u64 {
        self.route.generation
    }
    pub fn model(&self) -> &str {
        &self.metadata.id
    }
    pub fn metadata(&self) -> &Model {
        &self.metadata
    }
    pub fn destination(&self) -> &str {
        &self.scope.destination
    }
    pub fn account(&self) -> &str {
        &self.scope.account
    }
    pub fn scope(&self) -> &Scope {
        &self.scope
    }
    pub fn selector(&self) -> &str {
        &self.selector
    }
    pub fn encode(
        &self,
        history: &[Message],
        tools: &[Value],
        limit: Option<u64>,
    ) -> Result<Value, Error> {
        self.route.adapter.encode(self, history, tools, limit)
    }

    /// The trusted host sends once to this binding's destination. No retries.
    pub fn dispatch(
        &self,
        history: &[Message],
        tools: &[Value],
        limit: Option<u64>,
        abort: &AtomicBool,
        send: impl FnOnce(&Value, &str) -> Result<Vec<Vec<u8>>, u16>,
    ) -> Result<Response, Error> {
        self.dispatch_checked(history, tools, limit, abort, |body, auth| {
            let frames = send(body, auth).map_err(|status| self.route.adapter.translate(status))?;
            check_cancel(abort)?;
            self.route.adapter.decode(self, &frames, abort)
        })
    }

    /// Run a trusted host transport with its own incremental decoder.
    /// Hosts must not expose untrusted response bodies through errors.
    pub fn dispatch_checked(
        &self,
        history: &[Message],
        tools: &[Value],
        limit: Option<u64>,
        abort: &AtomicBool,
        send: impl FnOnce(&Value, &str) -> Result<Response, Error>,
    ) -> Result<Response, Error> {
        self.with_request(history, tools, limit, abort, send)
    }

    pub(crate) fn with_request<T>(
        &self,
        history: &[Message],
        tools: &[Value],
        limit: Option<u64>,
        abort: &AtomicBool,
        send: impl FnOnce(&Value, &str) -> Result<T, Error>,
    ) -> Result<T, Error> {
        check_cancel(abort)?;
        let body = self.encode(history, tools, limit)?;
        let grant = self.credentials.acquire(&self.scope, abort)?;
        let adapter = &self.route.adapter;
        let auth = adapter.authenticate(self, grant.grant.expose())?;
        self.credentials.validate(&self.scope, &grant)?;
        check_cancel(abort)?;
        let response = send(&body, &auth);
        check_cancel(abort)?;
        response
    }
}
