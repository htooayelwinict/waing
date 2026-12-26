use super::{Error, RefreshFailed, Request, Resolved, Source, key, validate};
use serde_json::Value;

fn expiry(record: &Value) -> Result<Option<u64>, Error> {
    let Some(raw) = record.get("expires").or_else(|| record.get("expires_at")) else {
        return Ok(None);
    };
    let value = raw
        .as_u64()
        .or_else(|| raw.as_str()?.parse().ok())
        .ok_or(Error::Malformed)?;
    Ok(Some(if value < 10_000_000_000 {
        value * 1000
    } else {
        value
    }))
}
fn verify(req: Request<'_>, record: &Value) -> Result<(), Error> {
    let id = record
        .get("accountId")
        .map(|v| {
            v.as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or(Error::Account)
        })
        .transpose()?;
    if req.account.is_some() && req.account != id || req.provider == "openai-codex" && id.is_none()
    {
        return Err(Error::Account);
    }
    let granted = record.get("scope").or_else(|| record.get("scopes"));
    for required in req.scopes {
        let contains = match granted {
            Some(Value::String(list)) => list.split_whitespace().any(|x| x == *required),
            Some(Value::Array(items)) => items.iter().any(|v| v.as_str() == Some(*required)),
            _ => false,
        };
        if !contains || required.is_empty() {
            return Err(Error::Scope);
        }
    }
    Ok(())
}
fn access(req: Request<'_>, record: &Value) -> Result<Resolved, Error> {
    let mut grant = key(
        Source::OAuth,
        record["access"].as_str().ok_or(Error::Malformed)?,
        req.offline,
    )?;
    grant.oauth_provider = Some(req.provider.to_owned());
    match req.provider {
        "openai-codex" => {
            let account = record["accountId"].as_str().ok_or(Error::Account)?;
            validate(account).map_err(|_| Error::Account)?;
            grant.account_id = Some(super::Secret(account.to_owned()));
        }
        "github-copilot" => {
            grant.enterprise_domain = super::flows::enterprise_domain(record)?.map(super::Secret);
        }
        "anthropic" => {}
        _ => return Err(Error::Unsupported),
    }
    Ok(grant)
}
pub(super) fn resolve(
    req: Request<'_>,
    record: &Value,
    clock: impl Fn() -> u64,
    refresh: impl FnOnce(&Value) -> Result<Value, RefreshFailed>,
) -> Result<(Resolved, Option<Value>), Error> {
    verify(req, record)?;
    if expiry(record)?.is_none_or(|end| end > clock()) {
        return Ok((access(req, record)?, None));
    }
    if req.offline {
        return Err(Error::Expired);
    }
    validate(record["refresh"].as_str().ok_or(Error::Malformed)?)?;
    let mut next = refresh(record).map_err(|_| Error::Refresh)?;
    let object = next.as_object_mut().ok_or(Error::Malformed)?;
    if object
        .entry("type")
        .or_insert(Value::from("oauth"))
        .as_str()
        != Some("oauth")
    {
        return Err(Error::Malformed);
    }
    verify(req, &next)?;
    if next.get("accountId") != record.get("accountId") {
        return Err(Error::Account);
    }
    let grant = check_new(req.provider, &next, clock())?;
    Ok((grant, Some(next)))
}
/// A new or renewed sign-in may be saved only if it is complete and unexpired.
pub(super) fn check_new(provider: &str, record: &Value, now: u64) -> Result<Resolved, Error> {
    if record["type"] != "oauth" {
        return Err(Error::Malformed);
    }
    let req = Request {
        provider,
        ..Request::default()
    };
    verify(req, record)?;
    if expiry(record)?.is_none_or(|end| end <= now) {
        return Err(Error::Expired);
    }
    validate(record["refresh"].as_str().ok_or(Error::Malformed)?)?;
    access(req, record)
}

#[cfg(test)]
mod model_tests {
    use super::*;
    use crate::credentials::{codec::base64url, flows::enterprise_domain};
    use serde_json::json;

    #[test]
    fn codex_account_must_match_the_access_claim_before_model_use() {
        let req = Request {
            provider: "openai-codex",
            ..Default::default()
        };
        let claims = br#"{"https://api.openai.com/auth":{"chatgpt_account_id":"expected"}}"#;
        let mut record = json!({"access":format!("header.{}.signature",base64url(claims)),"accountId":"another"});
        let read = |v: &Value| resolve(req, v, || 0, |_| unreachable!()).unwrap().0;
        assert!(read(&record).account_id().is_none());
        record["accountId"] = json!("expected");
        assert!(read(&record).account_id() == Some("expected"));
        record["access"] = json!("opaque");
        assert!(read(&record).account_id().is_none());
    }

    #[test]
    fn an_ambiguous_enterprise_cannot_receive_an_access_or_refresh_token() {
        let req = Request {
            provider: "github-copilot",
            ..Default::default()
        };
        for host in [
            "https://user@ghe.example",
            "http://ghe.example",
            "ghe.example:8443",
            "ghe.example/path",
            "ghe.example?query",
            "ghe.example#fragment",
            "ghe.example.",
            "ghe.exámple",
            "xn--ghe.example",
            "a.-b.example",
            "ghe.123",
            "127.0.0.1",
        ] {
            let record = json!({"access":"synthetic","enterpriseUrl":host});
            assert!(matches!(
                resolve(req, &record, || 0, |_| unreachable!()),
                Err(Error::Malformed)
            ));
            assert_eq!(enterprise_domain(&record), Err(Error::Malformed));
        }
        assert_eq!(
            enterprise_domain(&json!({"enterpriseUrl":"https://GHE.Example/"}))
                .unwrap()
                .as_deref(),
            Some("ghe.example")
        );
    }

    #[test]
    fn expired_enterprise_is_validated_before_the_refresh_exchange() {
        use crate::credentials::{
            Endpoints, Http, HttpRequest, HttpResponse, Net, SystemClock, TransportFailed, flows,
        };
        use std::cell::Cell;
        struct Fake(Cell<usize>);
        impl Http for Fake {
            fn send(&self, call: &HttpRequest) -> Result<HttpResponse, TransportFailed> {
                self.0.set(self.0.get() + 1);
                assert!(call.url.starts_with("http://127.0.0.1:8080/"));
                Ok(HttpResponse {
                    status: 403,
                    headers: vec![],
                    body: vec![],
                })
            }
        }
        let fake = Fake(Cell::new(0));
        let endpoints = Endpoints {
            github_api: Some("http://127.0.0.1:8080".into()),
            ..Default::default()
        };
        let net = Net {
            http: &fake,
            clock: &SystemClock,
            endpoints: &endpoints,
        };
        let req = Request {
            provider: "github-copilot",
            ..Default::default()
        };
        for (host, hits) in [("https://name@ghe.example/path", 0), ("ghe.example", 1)] {
            let old =
                json!({"access":"synthetic","refresh":"renew","expires":1,"enterpriseUrl":host});
            let result = resolve(
                req,
                &old,
                || 2000,
                |record| flows::refresh(req.provider, &net, record).map_err(|_| RefreshFailed),
            );
            assert!(matches!(result, Err(Error::Refresh)));
            assert_eq!(fake.0.get(), hits);
        }
    }
}
