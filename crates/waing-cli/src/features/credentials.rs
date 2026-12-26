//! Authentication is a local console operation. Only fixed labels and
//! outcomes leave this module. Provider responses never reach the screen.
use crate::compose::{self, Context, Feature, Registered};
use std::{io, path::PathBuf};
use waing_host::{
    automation::AuthUi,
    credentials::{Endpoints, Net, Store, SystemClock},
};

use waing_host::openai::CredentialHttp;

pub(crate) mod model;
mod subscription;

/// Only the host process may opt in. Never read this from merged settings.
pub(crate) fn enabled(env: fn(&str) -> Option<String>) -> bool {
    env("WAING_SUBSCRIPTION_OAUTH").as_deref() == Some("1")
        && env("WAING_OFFLINE").is_none_or(|v| v.is_empty() || v == "0")
}

struct Credentials {
    home: Option<PathBuf>,
    agent: Option<PathBuf>,
    subscription: bool,
}

pub(crate) fn register(session: &Context<'_>) -> Registered {
    Ok(Some(Box::new(Credentials {
        home: compose::home(),
        agent: session.agent.map(PathBuf::from),
        subscription: !session.options.offline && enabled(session.env),
    })))
}

fn key_providers()->Vec<(&'static str,&'static str)>{
    // Preserve the two established terminal shortcuts. Remaining providers
    // use the bundled catalog's display names and authentication metadata.
    let mut choices=vec![("openai","OpenAI"),("anthropic","Anthropic")];
    let mut extra:Vec<_>=waing_host::models::providers::providers().iter()
        .filter(|p|(p.auth_type=="api_key" || p.id=="google-vertex") && !matches!(p.id,"openai"|"anthropic"))
        .map(|p|(p.id,p.name)).collect();
    extra.sort_by_cached_key(|(_,name)|name.to_lowercase());
    choices.extend(extra);
    choices
}

impl Feature for Credentials {
    fn commands(&self) -> Vec<&'static str> {
        vec!["login", "logout"]
    }

    fn auth(
        &self,
        name: &str,
        ui: &mut dyn AuthUi,
        protect: &dyn Fn(&str),
    ) -> io::Result<Option<String>> {
        let (Some(home), Some(agent)) = (&self.home, &self.agent) else {
            return Ok(Some("Credential storage unavailable".into()));
        };
        let store = Store::at_agent(home, agent);
        match name {
            "login" => {
                let endpoints = Endpoints::default();
                let http = CredentialHttp::new();
                let network = self.subscription.then_some(Net {
                    http: &http,
                    clock: &SystemClock,
                    endpoints: &endpoints,
                });
                login(&store, ui, network.as_ref(), protect).map(Some)
            }
            "logout" => logout(&store, ui).map(Some),
            _ => Ok(None),
        }
    }
}

fn login(
    store: &Store<'_>,
    ui: &mut dyn AuthUi,
    network: Option<&Net<'_>>,
    protect: &dyn Fn(&str),
) -> io::Result<String> {
    let choices = ["Use a subscription", "Use an API key"];
    let methods = if network.is_some() {
        &choices[..]
    } else {
        &choices[1..]
    };
    match (
        network,
        ui.choose("Select authentication method:", methods)?,
    ) {
        (Some(net), Some(0)) => return subscription::login(store, ui, net, protect),
        (Some(_), Some(1)) | (None, Some(0)) => {}
        _ => return Ok("Login cancelled".into()),
    }
    let providers=key_providers();
    let labels: Vec<_> = providers.iter().map(|p| p.1).collect();
    let choice = ui.choose("Select provider to configure:", &labels)?;
    let Some(&(provider, label)) = choice.and_then(|i| providers.get(i)) else {
        return Ok("Login cancelled".into());
    };
    let Some(key) = ui.secret("Enter API key")? else {
        return Ok(format!("{label}: cancelled"));
    };
    protect(key.trim());
    if key.trim().is_empty(){return Ok(format!("{label}: API key not saved"));}
    let result=if matches!(provider,"cloudflare-workers-ai"|"cloudflare-ai-gateway"){
        let Some(account)=ui.secret("Enter Cloudflare account ID")? else{return Ok(format!("{label}: cancelled"));};
        protect(account.trim());
        let gateway=if provider=="cloudflare-ai-gateway"{
            let Some(id)=ui.secret("Enter Cloudflare gateway ID")? else{return Ok(format!("{label}: cancelled"));};
            protect(id.trim());
            Some(id)
        }else{None};
        store.set_cloudflare_key(provider,key.trim(),account.trim(),gateway.as_deref().map(str::trim))
    }else{
        store.set_key(provider,key.trim())
    };
    let status = if result.is_ok() {
        "API key saved"
    } else {
        "API key not saved"
    };
    Ok(format!("{label}: {status}"))
}

fn logout(store: &Store<'_>, ui: &mut dyn AuthUi) -> io::Result<String> {
    let Ok(saved) = store.saved_providers() else {
        return Ok("Credential storage unavailable".into());
    };
    if saved.is_empty() {
        return Ok("No stored credentials to remove".into());
    }
    // Never echo an arbitrary key from a credentials file. Use the frozen
    // provider catalog, and give unknown entries distinct neutral labels.
    let catalog = waing_host::models::providers::providers();
    let mut other = 0;
    let mut entries: Vec<_> = saved
        .iter()
        .map(|id| {
            let label = match catalog.iter().find(|p| p.id == id) {
                Some(p) => p.name.to_owned(),
                None => {
                    other += 1;
                    format!("Other provider {other}")
                }
            };
            (label, id)
        })
        .collect();
    entries.sort_by_cached_key(|(label, _)| label.to_lowercase());
    let labels: Vec<_> = entries.iter().map(|p| p.0.as_str()).collect();
    let choice = ui.choose("Select provider to logout:", &labels)?;
    let Some((label, provider)) = choice.and_then(|i| entries.get(i)) else {
        return Ok("Logout cancelled".into());
    };
    let status = if store.logout(provider).is_ok() {
        "signed out"
    } else {
        "sign-out failed"
    };
    Ok(format!("{label}: {status}"))
}

#[cfg(test)]
#[path = "../../../waing-host/tests/credentials_support/mod.rs"]
mod test_provider;
#[cfg(test)]
mod tests;
