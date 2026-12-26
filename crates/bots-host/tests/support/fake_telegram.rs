//! A deterministic fake Telegram Bot API on 127.0.0.1, after Orca's
//! `src/main/telegram/__tests__/fake-telegram-server.ts` and `fake-telegram-updates.ts`:
//! `getUpdates` drops updates below `offset`, waits briefly when empty, and every call
//! is recorded. Nothing here can reach the network.
#![allow(dead_code)]
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub const TOKEN: &str = "4242:fake-token-0123456789abcdefABCDEF";

/// What the fake does with the next sendMessage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnSend {
    Post,
    /// 429 without posting.
    Throttle,
    /// Post it, then close the connection without an answer.
    PostAndHangUp,
}
#[derive(Default)]
pub struct State {
    pub account_token: Option<String>,
    pub get_me_retry: Option<i64>,
    pub bot_id: Option<i64>,
    pub queue: Vec<Value>,
    /// Every call: method, token seen in the path, body.
    pub calls: Vec<(String, String, Value)>,
    /// Posted messages: chat id, text.
    pub posted: Vec<(i64, String)>,
    pub on_send: VecDeque<OnSend>,
    /// Offer these updates once more, ignoring the offset, as a misbehaving relay would.
    pub replay: Vec<Value>,
    /// Called with each posted message before the answer is written.
    pub after_post: Option<Box<dyn FnMut() + Send>>,
    next_message: i64,
}
pub struct Fake {
    pub port: u16,
    pub state: Arc<(Mutex<State>, Condvar)>,
}
impl Fake {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state: Arc<(Mutex<State>, Condvar)> = Arc::default();
        let shared = state.clone();
        std::thread::spawn(move || {
            for socket in listener.incoming().flatten() {
                let shared = shared.clone();
                std::thread::spawn(move || serve(socket, &shared));
            }
        });
        Self { port, state }
    }
    pub fn push(&self, update: Value) {
        let (lock, wake) = &*self.state;
        lock.lock().unwrap().queue.push(update);
        wake.notify_all();
    }
    pub fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        f(&mut self.state.0.lock().unwrap())
    }
    pub fn posted(&self) -> Vec<(i64, String)> {
        self.with(|s| s.posted.clone())
    }
    pub fn count(&self, method: &str) -> usize {
        self.with(|s| s.calls.iter().filter(|c| c.0 == method).count())
    }
    /// Wait until `f` holds, up to `limit`.
    pub fn wait_for(&self, limit: Duration, f: impl Fn(&State) -> bool) -> bool {
        let end = std::time::Instant::now() + limit;
        let (lock, wake) = &*self.state;
        let mut state = lock.lock().unwrap();
        while !f(&state) {
            let left = end.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return false;
            }
            state = wake.wait_timeout(state, left).unwrap().0;
        }
        true
    }
}
/// A private text message from `user` in their chat with the bot.
pub fn dm(update: i64, message: i64, user: i64, text: &str, date: i64) -> Value {
    json!({"update_id": update, "message": {"message_id": message, "date": date,
        "chat": {"id": user, "type": "private"},
        "from": {"id": user, "is_bot": false, "first_name": "P"}, "text": text}})
}
fn serve(socket: TcpStream, shared: &Arc<(Mutex<State>, Condvar)>) {
    let mut reader = BufReader::new(socket.try_clone().unwrap());
    let mut socket = socket;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
        let mut length = 0;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or(0) == 0 {
                return;
            }
            if header == "\r\n" {
                break;
            }
            if let Some(v) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                length = v.trim().parse().unwrap_or(0);
            }
        }
        let mut body = vec![0; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let (token, method) = path
            .strip_prefix("/bot")
            .and_then(|p| p.split_once('/'))
            .map(|(t, m)| (t.to_owned(), m.to_owned()))
            .unwrap_or_default();
        let (lock, wake) = &**shared;
        let mut state = lock.lock().unwrap();
        state
            .calls
            .push((method.clone(), token.clone(), body.clone()));
        wake.notify_all();
        let answer = if token != state.account_token.as_deref().unwrap_or(TOKEN) {
            Some((
                401,
                json!({"ok": false, "error_code": 401, "description": "Unauthorized"}),
            ))
        } else if method == "getMe" && state.get_me_retry.is_some() {
            Some((429,json!({"ok":false,"parameters":{"retry_after":state.get_me_retry}})))
        } else if method == "getMe" {
            Some((200, json!({"ok":true,"result":{"is_bot":true,"id":state.bot_id.unwrap_or(4242),"username":"ScoutBot"}})))
        } else if method == "getUpdates" {
            let offset = body["offset"].as_i64().unwrap_or(0);
            state
                .queue
                .retain(|u| u["update_id"].as_i64().unwrap() >= offset);
            let wait = body["timeout"].as_u64().unwrap_or(0).min(1);
            if state.queue.is_empty() && state.replay.is_empty() && wait > 0 {
                state = wake
                    .wait_timeout(state, Duration::from_millis(300))
                    .unwrap()
                    .0;
            }
            let mut result: Vec<Value> = std::mem::take(&mut state.replay);
            result.extend(state.queue.iter().cloned());
            Some((200, json!({"ok": true, "result": result})))
        } else if method == "sendMessage" {
            match state.on_send.pop_front().unwrap_or(OnSend::Post) {
                OnSend::Throttle => Some((
                    429,
                    json!({"ok": false, "error_code": 429, "description": "Too Many Requests",
                        "parameters": {"retry_after": 1}}),
                )),
                how => {
                    state.next_message += 1;
                    let id = state.next_message;
                    let chat = body["chat_id"].as_i64().unwrap_or(0);
                    state
                        .posted
                        .push((chat, body["text"].as_str().unwrap_or("").into()));
                    wake.notify_all();
                    if let Some(hook) = state.after_post.as_mut() {
                        hook();
                    }
                    (how == OnSend::Post).then(|| {
                        (
                            200,
                            json!({"ok": true, "result": {"message_id": id, "chat": {"id": chat}}}),
                        )
                    })
                }
            }
        } else {
            Some((
                404,
                json!({"ok": false, "error_code": 404, "description": "Not Found"}),
            ))
        };
        drop(state);
        let Some((status, value)) = answer else {
            let _ = socket.shutdown(std::net::Shutdown::Both);
            return;
        };
        let text = value.to_string();
        let _ = write!(
            socket,
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",
            text.len()
        );
    }
}
