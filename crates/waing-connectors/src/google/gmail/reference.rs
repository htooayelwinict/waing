//! Gmail API references and web links. Browser slots never select an account.
use super::{Error, Result};

const TOKEN: &str = "BCDFGHJKLMNPQRSTVWXZbcdfghjklmnpqrstvwxz";
const BASE64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const PREFIX: &str = "https://mail.google.com/";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind { Thread, Message }
pub(super) struct Reference { pub kind: Kind, pub id: String }
enum Hint { Named(String), Slot, None }

fn hex_id(value: &str) -> bool { value.len()==16 && value.bytes().all(|b|b.is_ascii_hexdigit()) }
fn api_id(value: &str) -> bool { (1..=256).contains(&value.len()) && value.bytes().all(|b|b.is_ascii_alphanumeric()) }

/// Convert Gmail's consonant base-40 view token back to the short base64
/// payload. The result is bounded before parsing and accepts no padding.
fn view_token(token: &str) -> Option<Reference> {
    if !(20..=200).contains(&token.len()) { return None; }
    let mut value: Vec<u8> = token.bytes().map(|byte| TOKEN.bytes().position(|v|v==byte).map(|v|v as u8)).collect::<Option<_>>()?;
    let mut out=Vec::new();
    while value.iter().any(|digit|*digit!=0) {
        let mut carry=0u16; let mut next=Vec::new();
        for digit in value { let total=carry*40+u16::from(digit); let quotient=total/64; carry=total%64; if !next.is_empty()||quotient!=0 {next.push(quotient as u8);} }
        out.push(BASE64[carry as usize]); value=next;
    }
    out.reverse();
    let mut bytes=Vec::new(); let mut bits=0u32; let mut held=0;
    for byte in out { let n=BASE64.iter().position(|v|*v==byte)? as u32; bits=(bits<<6)|n; held+=6; if held>=8 {held-=8;bytes.push((bits>>held)as u8);bits&=(1<<held)-1;} }
    if bits!=0 { return None; }
    let value=std::str::from_utf8(&bytes).ok()?;
    let (kind,decimal)=if let Some(value)=value.strip_prefix("msg-f:"){(Kind::Message,value)}else if let Some(value)=value.strip_prefix("f:").or_else(||value.strip_prefix("thread-f:")){(Kind::Thread,value)}else{return None};
    if !(1..=20).contains(&decimal.len()) || !decimal.bytes().all(|b|b.is_ascii_digit()) {return None;}
    let id=u64::from_str_radix(decimal,10).ok().map(|n|format!("{n:x}"))?;
    (id.len()<=16).then_some(Reference{kind,id})
}

fn hash_last(url:&str) -> Option<&str> {
    let hash=url.split_once('#')?.1.split_once('?').map_or_else(||url.split_once('#').unwrap().1,|(value,_)|value);
    hash.rsplit('/').next().filter(|value|!value.is_empty())
}
fn unescape(value:&str)->Option<String>{
    let mut out=String::new();let mut bytes=value.bytes();while let Some(byte)=bytes.next(){if byte==b'%' {let a=bytes.next()?;let b=bytes.next()?;let hex=|b|match b{b'0'..=b'9'=>Some(b-b'0'),b'a'..=b'f'=>Some(b-b'a'+10),b'A'..=b'F'=>Some(b-b'A'+10),_=>None};out.push((hex(a)?*16+hex(b)?)as char)}else{out.push(byte as char)}}Some(out)
}
fn hint(reference:&str)->Hint {
    let value=reference.trim();if !value.starts_with(PREFIX){return Hint::None;}
    let path=value.strip_prefix("https://mail.google.com").unwrap_or_default();
    let path=path.split('?').next().unwrap_or(path).split('#').next().unwrap_or(path);
    let user=path.strip_prefix("/mail/u/").and_then(|path|path.split('/').next());
    let query=value.split_once('?').map(|(_,query)|query.split('#').next().unwrap_or(query));
    let auth=query.and_then(|query|query.split('&').find_map(|part|part.strip_prefix("authuser="))).and_then(unescape);
    let named=auth.or_else(||user.and_then(unescape)).filter(|value|value.contains('@')).map(|value|value.to_ascii_lowercase());
    named.map_or_else(||if user.is_some()||query.is_some_and(|query|query.split('&').any(|part|part.starts_with("authuser="))){Hint::Slot}else{Hint::None},Hint::Named)
}

pub(super) fn parse(reference:&str, account:&str) -> Result<Reference> {
    let raw=reference.trim();if account.trim().is_empty(){return Err(Error::Invalid);}
    if let Hint::Named(named)=hint(raw) { if !named.eq_ignore_ascii_case(account) {return Err(Error::Denied);} }
    if raw.starts_with(PREFIX) { let last=hash_last(raw).ok_or(Error::Invalid)?; if hex_id(last){return Ok(Reference{kind:Kind::Thread,id:last.to_ascii_lowercase()});} return view_token(last).ok_or(Error::Invalid); }
    if let Some((kind,id))=raw.strip_prefix("gmail:").and_then(|value|value.split_once(':')) { let kind=match kind {"thread"=>Kind::Thread,"msg"=>Kind::Message,_=>return Err(Error::Invalid)};return api_id(id).then_some(Reference{kind,id:id.to_owned()}).ok_or(Error::Invalid); }
    hex_id(raw).then_some(Reference{kind:Kind::Thread,id:raw.to_ascii_lowercase()}).ok_or(Error::Invalid)
}
