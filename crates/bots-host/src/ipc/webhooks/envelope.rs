//! Keep the same filtered view for matching, inspection and retained samples.
use super::{Value,Result,invalid,safe,json};

pub(super) fn headers(input:Option<&Value>)->Result<Value>{
    let mut out=json!({});
    let Some(input)=input else{return Ok(out)};
    let mut seen=std::collections::HashSet::new();
    for (key,value) in input.as_object().filter(|o|o.len()<=100).ok_or_else(invalid)?{
        let key=key.to_ascii_lowercase();
        if !(1..=128).contains(&key.len()) || !key.bytes().all(|c|c.is_ascii_alphanumeric()||c==b'-')
            || !seen.insert(key.clone()){return Err(invalid());}
        let v=value.as_str().filter(|v|v.encode_utf16().count()<=1024 && !v.chars().any(char::is_control))
            .ok_or_else(invalid)?;
        if ["authorization","auth","cookie","signatur","forwarded","proxy","token","secret",
            "key","credential","password","real-ip","client-ip","via","referer","baggage","traceparent"]
            .iter().any(|part|key.contains(*part)) || key.starts_with("cf-") || !safe(v){continue;}
        out[key]=value.clone();
    }
    Ok(out)
}

fn part(s:&str)->Result<String>{
    let mut bytes=s.bytes();
    let mut result=vec![];
    while let Some(b)=bytes.next(){
        result.push(match b {
            b'+'=>b' ',
            b'%'=>{
                let mut digit=||bytes.next().and_then(|b|(b as char).to_digit(16)).ok_or_else(invalid);
                (digit()?*16+digit()?) as u8
            }
            _=>b,
        });
    }
    String::from_utf8(result).map_err(|_|invalid())
}

pub(super) fn body(headers:&Value,bytes:&[u8])->Result<Value>{
    let media=headers["content-type"].as_str().unwrap_or("application/json")
        .split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if media=="application/json" || media.ends_with("+json"){
        return serde_json::from_slice(bytes).map_err(|_|invalid());
    }
    let text=std::str::from_utf8(bytes).map_err(|_|invalid())?;
    if media=="text/plain"{return Ok(Value::String(text.into()));}
    if media!="application/x-www-form-urlencoded"{return Err(invalid());}
    let mut form=serde_json::Map::new();
    for (i,field) in text.split('&').filter(|s|!s.is_empty()).enumerate(){
        if i>=10_000{return Err(invalid());}
        let (name,value)=field.split_once('=').unwrap_or((field,""));
        let key=part(name)?;
        let item=Value::String(part(value)?);
        match form.get_mut(&key){
            Some(Value::Array(values))=>values.push(item),
            Some(prev)=>*prev=Value::Array(vec![prev.take(),item]),
            None=>{form.insert(key,item);}
        }
    }
    Ok(Value::Object(form))
}
