//! Backend-specific prompt, steering, and cancellation frames.
use serde_json::{Value, json};
use super::registry::Backend;

pub enum Frame {
    Request(&'static str, Value),
    Notify(&'static str, Value),
    Message(Value),
}

const TEXT_LIMIT: usize = 128 * 1024;

fn valid_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 512 && !value.contains('\0')
        && value.bytes().all(|byte| byte.is_ascii_graphic())
}
fn valid_text(value: &str) -> bool { !value.is_empty() && value.len() <= TEXT_LIMIT && !value.contains('\0') }
fn request(backend: &Backend, session: &str, id: &str, text: &str, steer: Option<&str>) -> bool {
    valid_id(session) && valid_id(id) && valid_text(text) && steer.is_none_or(valid_id) && !matches!(backend, Backend::Waing)
}

pub fn prompt(backend: Backend, session: &str, id: &str, text: &str, steer: Option<&str>) -> Option<Frame> {
    request(&backend, session, id, text, steer).then(|| match backend {
        Backend::Codex => match steer {
            Some(turn) => Frame::Request("turn/steer", json!({"threadId":session,"expectedTurnId":turn,"clientUserMessageId":id,
                "input":[{"type":"text","text":text}]})),
            None => Frame::Request("turn/start", json!({"threadId":session,"clientUserMessageId":id,
                "input":[{"type":"text","text":text}]})),
        },
        Backend::Pi => Frame::Message(json!({"type":"prompt","message":text,"images":[],
            "streamingBehavior":(if steer.is_some(){"steer"}else{"followUp"})})),
        Backend::Claude => Frame::Message(json!({"type":"user","uuid":id,"message":{"role":"user",
            "content":[{"type":"text","text":text}]},"parent_tool_use_id":null,"session_id":session})),
        Backend::Acp => Frame::Request("session/prompt", json!({"sessionId":session,
            "prompt":[{"type":"text","text":text}]})),
        Backend::Waing => unreachable!(),
    })
}

pub fn cancel(backend: Backend, session: &str, turn: &str) -> Option<Frame> {
    if !valid_id(session) || !valid_id(turn) { return None; }
    Some(match backend {
        Backend::Codex => Frame::Request("turn/interrupt", json!({"threadId":session,"turnId":turn})),
        Backend::Pi => Frame::Message(json!({"type":"abort"})),
        Backend::Acp => Frame::Notify("session/cancel", json!({"sessionId":session})),
        Backend::Claude | Backend::Waing => return None,
    })
}

/// Route only screened inline bytes. No desktop file paths or remote URLs
/// are dereferenced on behalf of a paired client.
pub(super) fn attach(backend:Backend, mut frame:Frame, images:Vec<String>,
    max_bytes:usize, image_only:bool)->Option<Frame> {
    if images.is_empty() {return Some(frame);}
    if images.len()>20 || max_bytes==0 {return None;}
    let mut remaining=max_bytes.min(64*1024*1024);
    let mut parts=Vec::with_capacity(images.len());
    for data in images {
        if data.len()>remaining.div_ceil(3)*4+128 {return None;}
        let block=json!({"type":"image","data":data});
        let image=waing_core::media::Image::parse(&block,remaining.min(50*1024*1024))?;
        let mime=image.mime();
        let bytes=image.payload();
        if !matches!(mime,"image/png"|"image/jpeg"|"image/gif"|"image/webp") {return None;}
        let len=bytes.trim_end_matches('=').len();
        remaining=remaining.checked_sub(len-len.div_ceil(4))?;
        parts.push(match backend {
            Backend::Claude=>json!({"type":"image","source":{"type":"base64","media_type":mime,"data":bytes}}),
            Backend::Codex=>json!({"type":"image","url":format!("data:{mime};base64,{bytes}")}),
            Backend::Acp|Backend::Pi=>json!({"type":"image","mimeType":mime,"data":bytes}),
            Backend::Waing=>return None,
        });
    }
    match (backend,&mut frame) {
        (Backend::Claude,Frame::Message(v))=>{
            let content=v["message"]["content"].as_array_mut()?;
            if !image_only {parts.append(content);}
            *content=parts;
        }
        (Backend::Pi,Frame::Message(v))=>{
            if image_only {v["message"]=json!("");}
            v["images"]=Value::Array(parts);
        }
        (Backend::Codex,Frame::Request(_,v))|(Backend::Acp,Frame::Request(_,v))=>{
            let field=if backend==Backend::Acp {"prompt"} else {"input"};
            let array=v[field].as_array_mut()?;
            if image_only {array.clear();}
            array.append(&mut parts);
        }
        _=>return None,
    }
    Some(frame)
}

/// Encode one outbound line for an already attached provider peer. Only
/// adapter-generated methods are accepted. A line that exceeds a negotiated
/// limit fails as a whole, before the writer sees its first byte.
impl Frame {
    pub fn line(self, backend:Backend, request_id:&str, negotiated:usize)
        -> Result<Vec<u8>,waing_core::Error> {
        use waing_core::Error;
        if !valid_id(request_id) {return Err(Error::Invalid);}
        let body=match (backend,self) {
            (Backend::Acp,Frame::Request("session/prompt",params))=>
                json!({"jsonrpc":"2.0","id":request_id,"method":"session/prompt","params":params}),
            (Backend::Acp,Frame::Notify("session/cancel",params))=>
                json!({"jsonrpc":"2.0","method":"session/cancel","params":params}),
            (Backend::Codex,Frame::Request(method,params))
                if matches!(method,"turn/start"|"turn/steer"|"turn/interrupt")=>
                    json!({"id":request_id,"method":method,"params":params}),
            (Backend::Pi,Frame::Message(mut payload))
                if matches!(payload["type"].as_str(),Some("prompt"|"abort"))=>{
                    payload["id"]=json!(request_id);
                    payload
                }
            (Backend::Claude,Frame::Message(payload))
                if payload["type"]=="user" || (payload["type"]=="control_request" &&
                    payload["request"]["subtype"]=="interrupt")=>payload,
            _=>return Err(Error::Unsupported),
        };
        let limit=if backend==Backend::Acp {negotiated.min(31*1024*1024)} else {negotiated};
        let mut bytes=serde_json::to_vec(&body).map_err(|_|Error::Invalid)?;
        if bytes.len()>=limit {return Err(Error::FrameTooLarge);}
        bytes.push(b'\n');
        Ok(bytes)
    }
}
