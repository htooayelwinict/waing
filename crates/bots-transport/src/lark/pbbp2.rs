//! Lark's small pbbp2 protobuf subset. Keep the original envelope for the
//! acknowledgement, including 64-bit IDs, without parsing IDs through JSON.
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

const MAX_BODY: usize = 1 << 20;

fn varint(data: &mut &[u8]) -> Option<u64> {
    let mut n = 0;
    for shift in (0..64).step_by(7) {
        let (b, rest) = data.split_first()?;
        *data = rest;
        if shift == 63 && *b > 1 {
            return None;
        }
        n |= u64::from(b & 127) << shift;
        if b & 128 == 0 {
            return Some(n);
        }
    }
    None
}

enum Field<'a> {
    Number(u64),
    Bytes(&'a [u8]),
    Fixed,
}
fn field<'a>(data: &mut &'a [u8]) -> Option<(u64, Field<'a>)> {
    let tag = varint(data)?;
    if !(8..=u32::MAX as u64).contains(&tag) {
        return None;
    }
    let value = match tag & 7 {
        0 => Field::Number(varint(data)?),
        2 => {
            let size = usize::try_from(varint(data)?).ok()?;
            let (bytes, rest) = data.split_at_checked(size)?;
            *data = rest;
            Field::Bytes(bytes)
        }
        wire @ (1 | 5) => {
            *data = data.get(if wire == 1 { 8 } else { 4 }..)?;
            Field::Fixed
        }
        _ => return None,
    };
    Some((tag >> 3, value))
}
fn header(mut bytes: &[u8]) -> Option<(&str, &str)> {
    if bytes.len() > 4096 {
        return None;
    }
    let mut parts = [None, None];
    while !bytes.is_empty() {
        let (k, v) = field(&mut bytes)?;
        if let 1 | 2 = k {
            let Field::Bytes(b) = v else { return None };
            if parts[k as usize - 1]
                .replace(std::str::from_utf8(b).ok()?)
                .is_some()
            {
                return None;
            }
        }
    }
    Some((parts[0]?, parts[1]?))
}

pub(super) struct Packet<'a> {
    method: u64,
    headers: HashMap<&'a str, &'a str>,
    payload: &'a [u8],
    envelope: Vec<u8>,
}

impl<'a> Packet<'a> {
    pub(super) fn decode(mut data: &'a [u8], service: u32) -> Option<Self> {
        if data.len() > MAX_BODY {
            return None;
        }
        let mut required = [None; 4];
        let mut headers = HashMap::new();
        let mut payload = None;
        let mut envelope = Vec::new();
        while !data.is_empty() {
            let start = data;
            let (tag, value) = field(&mut data)?;
            match (tag, value) {
                (1..=4, Field::Number(n)) => {
                    if required[tag as usize - 1].replace(n).is_some() {
                        return None;
                    }
                }
                (5, Field::Bytes(b)) => {
                    let (k, v) = header(b)?;
                    if headers.len() >= 64 || k == "biz_rt" || headers.insert(k, v).is_some() {
                        return None;
                    }
                }
                (6 | 7 | 9, Field::Bytes(_)) => (),
                (8, Field::Bytes(b)) => {
                    if payload.replace(b).is_some() {
                        return None;
                    }
                    continue;
                }
                (1..=9, _) => return None,
                _ => continue,
            }
            envelope.extend_from_slice(&start[..start.len() - data.len()]);
            if envelope.len() > 65536 {
                return None;
            }
        }
        if required.iter().any(Option::is_none) || required[2]? != u64::from(service) {
            return None;
        }
        Some(Self {
            method: required[3]?,
            headers,
            payload: payload.unwrap_or_default(),
            envelope,
        })
    }

    pub(super) fn pong(&self) -> Option<&[u8]> {
        (self.method == 0 && self.headers.get("type") == Some(&"pong")).then_some(self.payload)
    }

    pub(super) fn ack(mut self, elapsed: Duration) -> Vec<u8> {
        let millis = elapsed.as_millis().to_string();
        self.envelope
            .extend_from_slice(&[42, 10 + millis.len() as u8]);
        self.envelope.extend_from_slice(b"\x0a\x06biz_rt\x12");
        self.envelope.push(millis.len() as u8);
        self.envelope.extend_from_slice(millis.as_bytes());
        self.envelope.extend_from_slice(b"\x42\x0c{\"code\":200}");
        self.envelope
    }
}

pub(super) fn ping(mut service: u32) -> Vec<u8> {
    let mut out = vec![8, 0, 16, 0, 24];
    while service >= 128 {
        out.push(service as u8 | 128);
        service >>= 7;
    }
    out.push(service as u8);
    out.extend_from_slice(b"\x20\0*\x0c\x0a\x04type\x12\x04ping");
    out
}

struct Parts {
    start: Instant,
    chunks: Vec<Option<Vec<u8>>>,
    bytes: usize,
}

/// Connection-local. A complete JSON event is at most 1 MiB and the combined
/// cache is at most 4 MiB plus metadata for 64 messages of at most 1024 pieces.
#[derive(Default)]
pub(super) struct Fragments(HashMap<String, Parts>);
impl Fragments {
    pub(super) fn assemble(&mut self, p: &Packet) -> Option<Vec<u8>> {
        if p.method != 1 || p.headers.get("type") != Some(&"event") {
            return None;
        }
        let id = *p.headers.get("message_id")?;
        let sum = p.headers.get("sum")?.parse::<usize>().ok()?;
        let seq = p.headers.get("seq")?.parse::<usize>().ok()?;
        if !(1..=256).contains(&id.len()) || !(1..=1024).contains(&sum) || seq >= sum {
            return None;
        }
        self.0
            .retain(|_, parts| parts.start.elapsed() <= Duration::from_secs(10));
        if !self.0.contains_key(id) {
            if sum == 1 {
                return Some(p.payload.to_vec());
            }
            if self.0.len() >= 64 {
                return None;
            }
            self.0.insert(
                id.into(),
                Parts {
                    start: Instant::now(),
                    chunks: vec![None; sum],
                    bytes: 0,
                },
            );
        }
        let total = self.0.values().map(|parts| parts.bytes).sum::<usize>();
        let parts = self.0.get_mut(id)?;
        if parts.chunks.len() != sum
            || parts.bytes + p.payload.len() > MAX_BODY
            || total + p.payload.len() > 4 * MAX_BODY
        {
            self.0.remove(id);
            return None;
        }
        if let Some(old) = &parts.chunks[seq] {
            if old.as_slice() != p.payload {
                self.0.remove(id);
            }
            return None;
        }
        parts.chunks[seq] = Some(p.payload.to_vec());
        parts.bytes += p.payload.len();
        if parts.chunks.iter().any(Option::is_none) {
            return None;
        }
        let complete = self.0.remove(id)?;
        let mut out = Vec::with_capacity(complete.bytes);
        for chunk in complete.chunks {
            out.extend_from_slice(&chunk?)
        }
        Some(out)
    }
}
