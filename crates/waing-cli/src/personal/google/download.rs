//! Validation helpers for bounded Google download frames.
use serde_json::Value;

fn token(value:&Value)->bool { value.as_str().is_some_and(|value|value.len()==32&&value.bytes().all(|byte|byte.is_ascii_hexdigit()&&!byte.is_ascii_uppercase())) }

/// A normal response carries `data`; a framed response carries only a random
/// transfer reference and its exact base64 character count. Neither shape
/// permits a path, account, credential, or implicit follow-up request.
pub(super) fn initial(result:&Value)->bool {
    let data=result.get("data").is_some_and(Value::is_string);
    let frame=result.get("transfer").is_some_and(token) && result["total"].as_u64().is_some_and(|size|size>0);
    data != frame
}

/// The host returns one fixed base64 frame. Callers retain the operation ID
/// from the original panel decision when requesting the next frame.
pub(super) fn frame(value:&Value)->bool {
    value.as_object().is_some_and(|fields|fields.keys().all(|key|matches!(key.as_str(),"transfer"|"offset"|"total"|"data"|"next")))
        && value.get("transfer").is_some_and(token) && value["offset"].as_u64().is_some()
        && value["total"].as_u64().is_some() && value["data"].as_str().is_some_and(|data|data.is_ascii())
        && value.get("next").is_none_or(Value::is_u64)
}

/// Deliver a single result only after the last authenticated frame. A
/// disconnect, stale revision or conflicting offset discards the partial file.
pub(super) fn assemble(mut data:Value,
    mut next:impl FnMut(&str,usize)->Result<Value,&'static str>) -> Result<Value,&'static str> {
    let bad=super::owner::BAD;
    let result=&mut data["result"];
    if result.get("data").is_some() { return Err(bad); }
    let transfer=result["transfer"].as_str().ok_or(bad)?;
    let total=result["total"].as_u64().filter(|n| *n>0 && *n<=2_900_000u64.div_ceil(3)*4 && *n%4==0)
        .ok_or(bad)? as usize;
    let mut content=String::with_capacity(total);
    while content.len()<total {
        let offset=content.len();
        let reply=next(transfer,offset)?;
        if !frame(&reply) || reply["transfer"]!=transfer ||
            reply["offset"].as_u64()!=Some(offset as u64) || reply["total"].as_u64()!=Some(total as u64) {
            return Err(bad);
        }
        let part=reply["data"].as_str().ok_or(bad)?;
        let end=(offset+waing_bots_wire::PANEL_CHUNK).min(total);
        if part.len()!=end-offset || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
            || (end<total && reply["next"].as_u64()!=Some(end as u64))
            || (end==total && reply.get("next").is_some()) { return Err(bad); }
        content.push_str(part);
    }
    let fields=result.as_object_mut().ok_or(bad)?;
    fields.remove("transfer");
    fields.remove("total");
    fields.insert("data".to_owned(),Value::String(content));
    Ok(data)
}
