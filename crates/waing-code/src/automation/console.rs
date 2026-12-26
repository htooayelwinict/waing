//! The interactive session on a raw terminal. One thread owns the screen, the
//! input and the draft. Each turn runs beside it and reports back by channel.
use super::{
    Binding, Cancellation, Reply, Session, SessionError, Turn, UNAVAILABLE, name_packages, outcome,
    perform, settings, terminal_text, text_of, view,
};
use crate::{
    interactive::{self, Action, Panel},
    runtime::{CloseTerminalInbox, Inbox},
    terminal::{self, Event, Screen, Signals},
};
use serde_json::Value;
use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Write},
    sync::{Arc, mpsc},
    thread::{Scope, ScopedJoinHandle},
    time::{Duration, Instant},
};

/// Signals and turn progress are noticed within one tick.
const TICK: Duration = Duration::from_millis(20);
const EDITOR_ROWS: usize = 8;
const INTERRUPT: &str = "\x03";
const ESCAPE: &str = "\x1b";

/// Run one interactive session on a duplex terminal and return its exit code.
/// The terminal is restored on every way out, before a stubborn turn is joined.
pub fn run_terminal(app: &impl Session, file: &File) -> io::Result<i32> {
    run_terminal_with(app, file, &terminal::Display::default())
}

/// The same session, drawn with a theme, a colour mode and, where the
/// terminal has a protocol for them, pictures.
pub fn run_terminal_with(
    app: &impl Session,
    file: &File,
    display: &terminal::Display,
) -> io::Result<i32> {
    app.bind("interactive", true);
    let _binding = Binding(app);
    let mut ui = view(app)?;
    for name in ["login", "logout"] {
        if ui.extensions.iter().any(|n| n == name) && !ui.supported.iter().any(|n| n == name) {
            ui.supported.push(name.to_owned());
        }
    }
    let history = app.history();
    let signals = Signals::catch();
    let watch = terminal::watch(file)?;
    std::thread::scope(|scope| {
        // The watch covers exactly the time in which the terminal may be raw.
        // Locals drop in reverse order, so unwinding cancels the turn, restores
        // the terminal, releases the watch, and only then does the scope wait.
        let (held, released) = mpsc::channel::<()>();
        scope.spawn(move || watch(released));
        let device = terminal::Session::start(file, || (&*file).write_all(b"\x1b[?25l"))?;
        let mut console = Console {
            size: device.size()?,
            device,
            signals,
            screen: Screen::default(),
            repaint: false,
            display:display.clone(),
            pictures: 0,
            log: vec![],
            rows: vec![],
            status: String::new(),
            drawn: Default::default(),
            events: VecDeque::new(),
            end: None,
        };
        for message in &history {
            console.recall(message);
        }
        // Declared first, dropped last: even when unwinding, the turn is
        // cancelled before a waiting call hears that nobody can answer.
        let desk = Desk::attach(app.approvals());
        let mut turn = None;
        let code = converse(app, &mut ui, &mut console, scope, &mut turn);
        if let Some(turn) = &turn {
            Running::cancel(turn);
        }
        // Nobody can answer now, so a turn still waiting is refused.
        drop(desk);
        let Console {
            device, signals, ..
        } = console;
        let restored = (&*file).write_all(b"\r\n").and_then(|()| device.finish());
        let ending = signals.ending();
        // The terminal is safe. The turn may settle in its own time, and any
        // further signal can end the process.
        drop(held);
        drop(signals);
        if let Some(turn) = turn {
            let _ = turn.finish();
        }
        if let Some(number) = ending {
            return Ok(128 + number);
        }
        match (code, restored) {
            (Ok(_), Err(e)) if !terminal::gone(&e) => Err(e),
            (Err(e), _) if terminal::gone(&e) => Ok(0),
            (code, _) => code,
        }
    })
}

/// Tool approvals are answered only while this terminal runs, and refused
/// once it ends, even by unwinding.
struct Desk<'a>(Option<&'a interactive::Approvals>);
impl<'a> Desk<'a> {
    fn attach(approvals: Option<&'a interactive::Approvals>) -> Self {
        if let Some(a) = approvals {
            a.attach();
        }
        Self(approvals)
    }
}
impl Drop for Desk<'_> {
    fn drop(&mut self) {
        if let Some(a) = self.0 {
            a.detach();
        }
    }
}

struct Running<'scope> {
    token: Arc<Cancellation>,
    inbox: Option<Inbox>,
    events: mpsc::Receiver<Value>,
    worker: Option<ScopedJoinHandle<'scope, Reply<Vec<Value>>>>,
}
impl<'scope> Running<'scope> {
    fn start<'env, S: Session>(
        scope: &'scope Scope<'scope, 'env>,
        app: &'env S,
        text: String,
        inbox: Option<Inbox>,
    ) -> Self {
        let token = Arc::new(Cancellation::default());
        let (tx, events) = mpsc::channel();
        let cancel = token.clone();
        let turn_inbox = inbox.clone();
        let worker = scope.spawn(move || {
            let _close = CloseTerminalInbox(turn_inbox.as_ref());
            let prompt = Turn::Prompt {
                text,
                images: vec![],
                rpc: false,
            };
            let send = &mut |event| {
                let _ = tx.send(event);
            };
            match &turn_inbox {
                Some(inbox) => app.turn_with_inbox(prompt, &cancel, send, Some(inbox)),
                None => app.turn(prompt, &cancel, send),
            }
        });
        Self {
            token,
            inbox,
            events,
            worker: Some(worker),
        }
    }
    fn cancel(&self) {
        if let Some(inbox) = &self.inbox {
            inbox.close();
        }
        self.token.cancel();
    }
    fn done(&self) -> bool {
        self.worker.as_ref().is_none_or(|w| w.is_finished())
    }
    /// A panicking turn is a failed turn. The session outlives both. Returns
    /// what to say and whether a panic message was printed over the screen.
    fn finish(mut self) -> (String, bool) {
        let result = self.worker.take().map(ScopedJoinHandle::join);
        let panicked = matches!(result, Some(Err(_)));
        let result = result.and_then(Result::ok).unwrap_or(Err(SessionError));
        (outcome(result, self.token.cancelled()), panicked)
    }
}
impl Drop for Running<'_> {
    fn drop(&mut self) {
        if self.worker.is_some() {
            self.cancel();
        }
    }
}

fn converse<'scope, 'env, S: Session>(
    app: &'env S,
    ui: &mut interactive::Session,
    console: &mut Console<'_>,
    scope: &'scope Scope<'scope, 'env>,
    turn: &mut Option<Running<'scope>>,
) -> io::Result<i32> {
    let mut queue = VecDeque::new();
    let mut carry = Vec::new();
    let mut rejected = Vec::new();
    let terminal_inbox = app.supports_terminal_inbox();
    let stop = || {
        if let Some(owner) = app.controls() {
            owner.interrupt();
        }
    };
    loop {
        if let Some(running) = turn.as_ref() {
            // Read completion first. Every event then precedes the outcome.
            let done = running.done();
            for event in running.events.try_iter() {
                console.progress(&event);
            }
            if !done
                && let Some(desk) = app.approvals()
                && let Some((ticket, request)) = desk.take()
            {
                // The panel takes the keys. Its answer goes back to the turn,
                // which runs nothing without an allow the SDK recorded.
                let status = std::mem::replace(&mut console.status, APPROVAL.into());
                let mut failed = None;
                let scope = ui.approve_tool(&request, console.size, |panel| {
                    console.choose(panel).unwrap_or_else(|e| {
                        failed = Some(e);
                        None
                    })
                });
                if console.end.is_some() || failed.is_some() {
                    // The terminal is gone. Stop the turn before it hears no.
                    running.cancel();
                }
                desk.answer(ticket, scope);
                console.status = status;
                if let Some(e) = failed {
                    return Err(e);
                }
                continue;
            }
            if done {
                let running = turn.take().unwrap();
                let inbox = running.inbox.clone();
                let (text, panicked) = running.finish();
                if let Some(inbox) = inbox {
                    let (steering, follow_up) = inbox.clear();
                    carry.extend(steering);
                    carry.extend(follow_up);
                    carry.append(&mut rejected);
                }
                console.say(&text);
                console.repaint |= panicked;
                console.status.clear();
                ui.settle();
            }
        }
        if turn.is_none()
            && let Some(text) = queue.pop_front()
        {
            ui.begin("turn");
            console.status = WORKING.into();
            let inbox = terminal_inbox.then(|| {
                let inbox = Inbox::terminal();
                for entry in carry.drain(..) {
                    inbox.try_steer(entry).expect("new terminal inbox is open");
                }
                inbox
            });
            *turn = Some(Running::start(scope, app, text, inbox));
        }
        let Some(event) = console.next(&|w, h| ui.rows(w, h))? else {
            if let Some(code) = console.end {
                return Ok(code);
            }
            continue;
        };
        let action = ui.input(event);
        if let Action::Local(text) = &action
            && matches!(text.as_str(), "/login" | "/logout")
            && let Some(owner) = app.extensions()
        {
            if turn.is_some() {
                console.say("Wait for the current response to finish before changing credentials.");
                continue;
            }
            if let Some(status) = owner.auth(&text[1..], console)? {
                console.say(&status);
                continue;
            }
        }
        if action == Action::Local("/trust".into()) {
            if turn.is_some() {
                console.say("Wait for the current response to finish before changing trust.");
                continue;
            }
            let Some(owner)=app.controls() else { console.say(UNAVAILABLE); continue };
            let Ok(panel)=owner.trust_panel() else {
                console.say("Could not read project trust.");
                continue;
            };
            let Some(index)=console.choose(&panel)? else {
                console.say("Project trust unchanged.");
                continue;
            };
            if index>=panel.items.len() || panel.items[index]=="Cancel" {
                console.say("Project trust unchanged.");
                continue;
            }
            let confirm=Panel { title:"Save this project trust decision?".into(),
                body:format!("{}\n{}",panel.body,panel.items[index]),
                items:vec!["Save".into(),"Cancel".into()],typed:true };
            if console.choose(&confirm)?!=Some(0) {
                console.say("Project trust unchanged.");
            } else if owner.save_trust(&panel,index).is_ok() {
                console.say("Project trust saved. Restart the chat to apply the new decision.");
            } else {
                console.say("Could not save project trust. Reopen the dialog to refresh it.");
            }
            continue;
        }
        if action == Action::Local("/bots".into()) {
            match console.aside(ui, turn.as_ref(), &|| {}, || (app.bots(), settings(app)))? {
                Some((Ok(names), choices)) => (ui.bots, ui.bot_settings) = (names, choices),
                _ => {
                    console.say("Bots unavailable");
                    continue;
                }
            }
        }
        let mut failed = None;
        let action = ui.resolve(action, |panel| {
            console.choose(panel).unwrap_or_else(|e| {
                failed = Some(e);
                None
            })
        });
        if let Some(e) = failed {
            return Err(e);
        }
        match action {
            Action::Exit => return Ok(0),
            Action::None => {}
            Action::Prompt(text) => {
                console.say_as(&format!("> {text}"), Some(PROMPT));
                queue.push_back(text);
            }
            Action::Cancel(_) => {
                if let Some(running) = turn.as_ref() {
                    console.stop(running);
                }
            }
            Action::Steer(_, text) if terminal_inbox => {
                let inbox = turn
                    .as_ref()
                    .and_then(|running| running.inbox.as_ref())
                    .expect("steering targets the running terminal turn");
                let echo = format!("> {text}");
                let receipt = match inbox.try_steer(text) {
                    Ok(()) => "Steering accepted for the current turn",
                    Err(text) => {
                        rejected.push(text);
                        "Input kept for the next prompt"
                    }
                };
                console.say(&format!("{echo}\n{receipt}"));
            }
            Action::Steer(_, text) | Action::Queue(_, text) => {
                console.say(&format!("> {text}\nQueued input for the next turn"));
                queue.push_back(text);
            }
            Action::Theme(Some(name)) => {
                let mut updated=console.display.clone();
                if !updated.select_theme(&name) {
                    console.say("Unknown theme.");
                    continue;
                }
                let changed=console.aside(ui,turn.as_ref(),&stop,|| {
                    app.controls().ok_or(SessionError)?.select_theme(&name)
                })?;
                if matches!(changed,Some(Ok(()))) {
                    console.display=updated;
                    console.rows=console.log.iter().flat_map(|said|
                        said.rows(console.size.0,&console.display)).collect();
                    console.repaint=true;
                    console.say(&format!("Theme selected: {name}"));
                } else {
                    console.say("Theme unchanged. Could not save personal settings.");
                }
            }
            Action::Notice(message) => console.say(&message),
            // Python: `_run_reload_command` waits for the response to finish.
            Action::Local(text)
                if text == "/reload" && turn.is_some() && app.extensions().is_some() =>
            {
                console.say("Wait for the current response to finish before reloading.")
            }
            action => {
                match console.aside(ui, turn.as_ref(), &stop, || perform(app, action))? {
                    Some(Ok(model)) => ui.model = model,
                    Some(Err(message)) => console.say(&message),
                    None => console.say(UNAVAILABLE),
                }
                name_packages(app, ui);
            }
        }
        // The owner opens the chosen chat in a new run, once this one ends.
        if turn.is_none() && app.controls().is_some_and(|c| c.reopening()) {
            console.status.clear();
            console.draw(&|_, _| vec![])?;
            return Ok(0);
        }
    }
}

const WORKING: &str = "Working (Esc to cancel)";
const APPROVAL: &str = "Waiting for your approval";

struct Console<'a> {
    device: terminal::Session<'a>,
    signals: Signals,
    screen: Screen,
    size: (usize, usize),
    /// Something else wrote to the screen.
    repaint: bool,
    display: terminal::Display,
    /// Pictures shown so far. Each one's number names it to the terminal.
    pictures: u32,
    /// Everything said so far, laid out again whenever the width changes.
    log: Vec<Said>,
    rows: Vec<String>,
    status: String,
    /// Row count, status and focused rows of the last frame.
    drawn: (usize, String, Vec<String>),
    events: VecDeque<Event>,
    /// Exit code once a signal or hangup has ended the session.
    end: Option<i32>,
}
/// One thing said: text, in a theme role's colour if it has one, or a picture.
enum Said {
    Text(String, Option<&'static str>),
    Picture { data: String, mime: String, id: u32 },
}
impl Said {
    fn rows(&self, width: usize, display: &terminal::Display) -> Vec<String> {
        match self {
            Said::Text(text, None) => terminal::wrap(text, width),
            // Colour goes on after wrapping, one row at a time.
            Said::Text(text, Some(role)) => terminal::wrap(text, width)
                .iter()
                .map(|row| display.paint(role, row))
                .collect(),
            Said::Picture { data, mime, id } => display.picture(data, mime, width, *id),
        }
    }
}
/// The theme role of the person's own prompts (Python: `UserMessageComponent`).
const PROMPT: &str = "userMessageText";
impl Console<'_> {
    fn say(&mut self, text: &str) {
        self.say_as(text, None)
    }

    fn say_as(&mut self, text: &str, role: Option<&'static str>) {
        let text = terminal_text(text);
        if text.trim().is_empty() {
            return;
        }
        self.add(Said::Text(text, role));
    }

    fn add(&mut self, said: Said) {
        self.rows.extend(said.rows(self.size.0, &self.display));
        self.log.push(said);
    }

    fn recall(&mut self, message: &Value) {
        let text = match &message["content"] {
            Value::String(text) => text.clone(),
            _ => text_of(message),
        };
        match message["role"].as_str() {
            Some("user") => self.say_as(&format!("> {text}"), Some(PROMPT)),
            Some("assistant") => self.say(&text),
            _ => return,
        }
        // A picture in the message follows its text.
        for block in message["content"].as_array().into_iter().flatten() {
            if block["type"] != "image" {
                continue;
            }
            let Some(data) = block["data"].as_str() else {
                continue;
            };
            let mime = block["mimeType"].as_str().or(block["mime_type"].as_str());
            self.pictures += 1;
            self.add(Said::Picture {
                data: data.to_owned(),
                mime: terminal_text(mime.unwrap_or("image")),
                id: self.pictures,
            });
        }
    }

    fn progress(&mut self, event: &Value) {
        let n = |key: &str| event[key].as_u64().unwrap_or(0);
        match event["type"].as_str() {
            Some("auto_retry_start") => {
                self.status = format!(
                    "Retrying ({}/{}) in {}s",
                    n("attempt"),
                    n("maxAttempts"),
                    n("delayMs").div_ceil(1000)
                );
            }
            Some("auto_retry_end") => {
                self.status = WORKING.into();
                if event["success"] != true {
                    let error = event["finalError"].as_str().unwrap_or("Unknown error");
                    let attempt = n("attempt");
                    self.say(&format!("Retry failed after {attempt} attempts: {error}"));
                }
            }
            _ => {}
        }
    }

    /// Return the next input, drawing first when none is waiting. None marks a
    /// tick without input, or the end of the session.
    fn next(&mut self, focus: &dyn Fn(usize, usize) -> Vec<String>) -> io::Result<Option<Event>> {
        if self.end.is_some() {
            return Ok(None);
        }
        if let Some(event) = self.events.pop_front() {
            return Ok(Some(event));
        }
        self.poll(focus)?;
        Ok(None)
    }

    /// Draw, then collect input and signals for at most one tick.
    fn poll(&mut self, focus: &dyn Fn(usize, usize) -> Vec<String>) -> io::Result<()> {
        self.draw(focus)?;
        match self.device.wait(TICK)? {
            Some(events) => self.events.extend(events),
            None => self.end = Some(0),
        }
        if let Some(number) = self.signals.ending() {
            self.end = Some(128 + number);
        } else if self.signals.interrupted() {
            self.events.push_back(Event::Key(INTERRUPT.into()));
        }
        Ok(())
    }

    fn stop(&mut self, turn: &Running) {
        turn.cancel();
        self.status = "Cancelling".into();
    }

    /// Run a call into the session's owner beside the screen. It may be slow,
    /// so Escape and Ctrl-C still reach a turn, or else the call itself
    /// through `interrupt`. Other input waits its turn. None means that the
    /// call panicked.
    fn aside<T: Send>(
        &mut self,
        ui: &interactive::Session,
        turn: Option<&Running>,
        interrupt: &dyn Fn(),
        call: impl FnOnce() -> T + Send,
    ) -> io::Result<Option<T>> {
        std::thread::scope(|scope| {
            let worker = scope.spawn(call);
            let mut polled = Ok(());
            while polled.is_ok() && !worker.is_finished() && self.end.is_none() {
                let waiting = self.events.len();
                polled = self.poll(&|w, h| ui.rows(w, h));
                if turn.is_none() {
                    self.status = "Waiting (Esc to cancel)".into();
                }
                let mut new = self.events.split_off(waiting);
                let count = new.len();
                new.retain(|e| !matches!(e, Event::Key(k) if k == ESCAPE || k == INTERRUPT));
                if new.len() < count {
                    match turn {
                        Some(turn) => self.stop(turn),
                        None => interrupt(),
                    }
                }
                self.events.append(&mut new);
            }
            match turn {
                // The call may itself be waiting for the turn to end.
                Some(turn) if polled.is_err() || self.end.is_some() => turn.cancel(),
                Some(_) => {}
                // Nobody is left to wait for the call.
                None if polled.is_err() || self.end.is_some() => interrupt(),
                None => {}
            }
            if turn.is_none() {
                self.status.clear();
            }
            let result = worker.join().ok();
            self.repaint |= result.is_none();
            polled.map(|()| result)
        })
    }

    fn draw(&mut self, focus: &dyn Fn(usize, usize) -> Vec<String>) -> io::Result<()> {
        let size @ (width, height) = self.device.size()?;
        if self.size.0 != width {
            let (log, display) = (self.log.iter(), &self.display);
            self.rows = log.flat_map(|said| said.rows(width, display)).collect();
        }
        let focus = focus(width, EDITOR_ROWS.min(height.saturating_sub(1)).max(1));
        // A frame visits every row, so idle ticks must not build one.
        let frame = (self.rows.len(), self.status.clone(), focus);
        if size == self.size && frame == self.drawn && !self.repaint {
            return Ok(());
        }
        (self.size, self.drawn) = (size, frame);
        let mut lines: Vec<&str> = self.rows.iter().map(String::as_str).collect();
        lines.push(&self.status);
        lines.extend(self.drawn.2.iter().map(String::as_str));
        let repaint = std::mem::take(&mut self.repaint);
        self.device.draw(&mut self.screen, &lines, repaint)
    }

    fn choose(&mut self, panel: &Panel) -> io::Result<Option<usize>> {
        // Nothing sent before the panel was visible may answer it. A read that
        // completes no key does not mean that the input has ended, so wait for
        // the terminal itself to fall quiet.
        const QUIET: Duration = Duration::from_millis(100);
        let mut selected = 0usize;
        let mut entry = Entry::default();
        self.draw(&|w, h| panel_rows(panel, selected, &entry.shown(), w, h))?;
        let shown = Instant::now();
        while self.end.is_none() && !self.device.quiet(shown, QUIET)? {
            self.poll(&|w, h| panel_rows(panel, selected, &entry.shown(), w, h))?;
        }
        self.events.clear();
        let last = panel.items.len().saturating_sub(1);
        while self.end.is_none() {
            let key = match self.next(&|w, h| panel_rows(panel, selected, &entry.shown(), w, h))? {
                Some(Event::Key(key)) => key,
                // Pasted text is part of the entry, as in Python's input.
                Some(Event::Paste(text)) if panel.typed => {
                    entry.push(panel, &text);
                    continue;
                }
                _ => continue,
            };
            let (chord, kind) = terminal::chord(&key);
            let enter = matches!(key.as_str(), "\r" | "\n");
            match chord.as_str() {
                _ if kind == 3 => {}
                _ if matches!(key.as_str(), ESCAPE | INTERRUPT) => return Ok(None),
                // Enter alone, or after text that names no item, refuses.
                _ if panel.typed && enter => return Ok(entry.names(panel)),
                "backspace" if panel.typed => {
                    entry.backspace();
                }
                // Scroll numbered choices without editing or confirming the entry.
                "up" if panel.typed => selected=selected.saturating_sub(1),
                "down" if panel.typed => selected=(selected+1).min(last),
                _ if panel.typed => {
                    if !key.chars().any(char::is_control) {
                        entry.push(panel, &key);
                    }
                }
                "up" => selected = selected.checked_sub(1).unwrap_or(last),
                "down" => selected = if selected == last { 0 } else { selected + 1 },
                _ if enter => return Ok(Some(selected)),
                _ => {}
            }
        }
        Ok(None)
    }
}

impl super::AuthUi for Console<'_> {
    fn waiting(&mut self, instructions: &str) -> io::Result<bool> {
        self.poll(&|width, _| terminal::wrap(instructions, width))?;
        let cancelled = self.events.drain(..).any(|event| {
            matches!(event, Event::Key(key) if matches!(key.as_str(), ESCAPE | INTERRUPT))
        });
        Ok(!cancelled && self.end.is_none())
    }

    fn choose(&mut self, title: &str, choices: &[&str]) -> io::Result<Option<usize>> {
        self.choose(&Panel::typed(title, choices))
    }

    fn secret(&mut self, prompt: &str) -> io::Result<Option<String>> {
        // Keep these bytes out of Session, its undo/kill buffers and Said.
        // Render a fixed mask, including while redrawing a resized screen.
        let mut value = String::new();
        let mut accepted = false;
        while self.end.is_none() {
            let mask = if value.is_empty() { "" } else { "********" };
            let event = self.next(&|_, _| vec![format!("{prompt} {mask}")])?;
            match event {
                Some(Event::Key(key)) => {
                    let (chord, kind) = terminal::chord(&key);
                    if kind == 3 {
                        continue;
                    }
                    match key.as_str() {
                        ESCAPE | INTERRUPT => break,
                        "\r" | "\n" => {
                            accepted = true;
                            break;
                        }
                        _ if chord == "backspace" => {
                            value.pop();
                        }
                        _ if !key.chars().any(char::is_control) => value.push_str(&key),
                        _ => {}
                    }
                }
                Some(Event::Paste(text)) => value.push_str(&text),
                _ => {}
            }
            if value.len() > 4096 {
                break;
            }
        }
        // A paste or burst may extend beyond Enter or Escape. Discard it
        // before the editor regains control, including partial paste frames.
        let end = Instant::now();
        while self.end.is_none() && !self.device.quiet(end, Duration::from_millis(100))? {
            self.events.clear();
            self.poll(&|_, _| vec![])?;
        }
        self.events.clear();
        Ok(accepted.then_some(value))
    }
}

/// What the person has typed at a typed panel.
#[derive(Default)]
struct Entry {
    text: String,
    /// Characters typed past the longest possible answer: counted, not kept.
    extra: usize,
}

impl Entry {
    /// The longest number worth reading. A longer one names no item.
    const DIGITS: usize = 20;

    /// A longer entry than every item names none, so a large paste costs
    /// nothing to hold or to draw.
    fn push(&mut self, panel: &Panel, text: &str) {
        let longest = panel.items.iter().map(|item| item.chars().count()).max();
        let limit = longest.unwrap_or(0).max(Self::DIGITS);
        let mut kept = self.text.chars().count();
        for c in text.chars() {
            if self.extra == 0 && kept < limit {
                self.text.push(c);
                kept += 1;
            } else {
                self.extra += 1;
            }
        }
    }

    fn backspace(&mut self) {
        if self.extra > 0 {
            self.extra -= 1;
        } else {
            self.text.pop();
        }
    }

    fn names(&self, panel: &Panel) -> Option<usize> {
        if self.extra > 0 {
            return None;
        }
        named(panel, &self.text)
    }

    fn shown(&self) -> std::borrow::Cow<'_, str> {
        if self.extra > 0 {
            format!("{}…", self.text).into()
        } else {
            self.text.as_str().into()
        }
    }
}

/// The item a typed entry names: its number, counted from one, or its exact
/// text. Python's `_resolve_extension_select_choice`, without the trimming:
/// a draft that ends in a space and a number is not an answer.
fn named(panel: &Panel, entry: &str) -> Option<usize> {
    if entry.is_empty() {
        return None;
    }
    if !entry.is_empty() && entry.bytes().all(|b| b.is_ascii_digit()) {
        let number = entry.parse::<usize>().ok()?;
        if (1..=panel.items.len()).contains(&number) {
            return Some(number - 1);
        }
    }
    panel.items.iter().position(|item| item == entry)
}

/// The rows of a panel. A list shows a window of items that always contains
/// the selection. A typed panel numbers every item and shows the entry.
fn panel_rows(
    panel: &Panel,
    selected: usize,
    entry: &str,
    width: usize,
    height: usize,
) -> Vec<String> {
    let mut rows = terminal::wrap(&terminal_text(&panel.title), width);
    if !panel.body.is_empty() {
        rows.extend(terminal::wrap(&terminal_text(&panel.body), width));
    }
    // A long title or body never hides the usual choices. A typed panel
    // keeps the original numbering while the provider list scrolls.
    let room = height.saturating_sub(rows.len()).max(panel.items.len().min(3)).max(1);
    let scroll=panel.typed && panel.items.len()>10;
    let room = if scroll {room.saturating_sub(1).max(1)}
        else if panel.typed { panel.items.len() } else { room };
    let first = if scroll {selected.min(panel.items.len().saturating_sub(room))}
        else {(selected + 1).saturating_sub(room)};
    let shown = panel.items.iter().enumerate().skip(first).take(room);
    rows.extend(shown.map(|(i, item)| {
        let item = terminal_text(item).replace('\n', " ");
        if panel.typed {
            format!("{}. {item}", i + 1)
        } else {
            format!("{} {item}", if i == selected { ">" } else { " " })
        }
    }));
    if panel.typed {
        let count = panel.items.len();
        // The longest hint that leaves room for a number and the cursor.
        let hints = [
            if scroll {format!("Up/Down to scroll. Type 1-{count}, then Enter: ")}
            else {format!("Type 1-{count}, then Enter (Enter alone cancels): ")},
            format!("Type 1-{count}, then Enter: "),
            format!("1-{count}: "),
        ];
        let needed = count.to_string().len() + 2;
        let ask = hints.iter().find(|hint| hint.len() + needed <= width);
        let ask = ask.unwrap_or(&hints[2]);
        // The end of a long entry is what the person is typing.
        let entry = terminal_text(entry).replace('\n', " ");
        let mut room = width.saturating_sub(ask.len());
        let mut start = entry.len();
        for (at, c) in entry.char_indices().rev() {
            let cells = terminal::visible_width(c.encode_utf8(&mut [0; 4]));
            if cells > room {
                break;
            }
            room -= cells;
            start = at;
        }
        rows.push(format!("{ask}{}", &entry[start..]));
    }
    rows
}

#[cfg(test)]
mod parity_interface {
    use super::*;
    use crate::contracts::{
        Config, Decision, DecisionId, Observation, OperationId, Owner, SessionId, SessionKey,
        SessionSpec, TurnRequest,
    };
    use std::{ffi::c_int, io::Read, os::fd::FromRawFd};

    #[cfg_attr(target_os = "linux", link(name = "util"))]
    unsafe extern "C" {
        fn openpty(
            master: *mut c_int,
            slave: *mut c_int,
            name: *mut u8,
            attrs: *const u8,
            size: *const u16,
        ) -> c_int;
    }

    /// Put a real pending tool approval on the screen, with input already
    /// waiting, then answer it.
    fn approve(early: &str, answer: &str) -> interactive::Scope {
        let tool = interactive::Review::Tool {
            tool: "write".into(),
            effects: vec!["file".into()],
            context: "safe.txt".into(),
            task: false,
            guarded: false,
            child: None,
        };
        review(&tool, early, &[answer])
    }

    /// Show one review. Each answer is typed half a second after the one
    /// before, so that it reaches the panel the earlier answer opened.
    fn review(review: &interactive::Review, early: &str, answers: &[&str]) -> interactive::Scope {
        let (mut master, mut slave) = (-1, -1);
        let (null, size) = (std::ptr::null_mut(), [24, 80, 0, 0]);
        // SAFETY: openpty initializes two new descriptors, neither controlling.
        let (master, slave) = unsafe {
            let made = openpty(&mut master, &mut slave, null, null, size.as_ptr());
            assert_eq!(made, 0);
            (File::from_raw_fd(master), File::from_raw_fd(slave))
        };
        let device = terminal::Session::start(&slave, || Ok(())).unwrap();
        let (done, finished) = mpsc::channel::<()>();
        let (mut keys, mut output) = (master.try_clone().unwrap(), master);
        std::thread::spawn(move || while output.read(&mut [0; 4096]).is_ok_and(|n| n > 0) {});
        let early = early.to_owned();
        let answers: Vec<String> = answers.iter().map(|a| (*a).to_owned()).collect();
        std::thread::spawn(move || {
            keys.write_all(early.as_bytes()).unwrap();
            for answer in answers {
                std::thread::sleep(Duration::from_millis(500));
                keys.write_all(answer.as_bytes()).unwrap();
            }
            if finished.recv_timeout(Duration::from_secs(5)) == Err(mpsc::RecvTimeoutError::Timeout)
            {
                eprintln!("the approval never took the answer");
                std::process::exit(1);
            }
        });
        std::thread::sleep(Duration::from_millis(50));

        let owner = Owner::open(Config {
            version: (1, 0),
            principal: "fixture".into(),
            policy_revision: 1,
            required: vec![],
        })
        .unwrap();
        let key = SessionKey {
            id: SessionId::new("s").unwrap(),
            generation: 1,
        };
        let handle = owner.session(SessionSpec::Create(key.clone())).unwrap();
        let operation = OperationId::new("t").unwrap();
        let turn = crate::contracts::Turn::Prompt {
            text: "hello".into(),
            images: vec![],
        };
        let request = TurnRequest {
            operation: operation.clone(),
            turn,
        };
        handle.submit(request).unwrap();
        owner
            .observe(&key, 1, &operation, Observation::Running)
            .unwrap();
        let decision = Decision {
            id: DecisionId::new("d").unwrap(),
            operation: operation.clone(),
            arguments_digest: [0xaa; 32],
            policy_revision: 1,
            allow: false,
        };
        let digest = decision.arguments_digest;
        owner
            .request_decision(&key, 1, decision.id.clone(), operation, digest, 100)
            .unwrap();
        let mut ui = interactive::Session::resume(&owner, key).unwrap();
        let mut console = Console {
            size: device.size().unwrap(),
            device,
            signals: Signals::catch(),
            screen: Screen::default(),
            repaint: false,
            display: terminal::Display::default(),
            pictures: 0,
            log: vec![],
            rows: vec![],
            status: String::new(),
            drawn: Default::default(),
            events: VecDeque::new(),
            end: None,
        };
        let scope = ui.review(&decision, review, (80, 24), |panel| {
            console.choose(panel).unwrap()
        });
        drop(done);
        scope
    }

    /// Each early input would approve if it reached the panel: only the
    /// input drain keeps it out.
    #[test]
    fn a_tool_approval_ignores_earlier_input() {
        assert_eq!(approve("1\r", "\x1b"), interactive::Scope::Deny);
        assert_eq!(approve("\x1b[200~1\x1b[201~\r", "\x1b"), interactive::Scope::Deny);
        // A paste that takes many reads does not end the drain early.
        let paste = format!("\x1b[200~{}\x1b[201~", "x".repeat(6000));
        let erase = "\x7f".repeat(6000);
        assert_eq!(approve(&format!("{paste}{erase}1\r"), "\x1b"), interactive::Scope::Deny);
    }

    const UP: &str = "\x1b[A";
    const DOWN: &str = "\x1b[B";
    use interactive::{Review, Scope};
    fn send() -> Review {
        Review::Send(vec!["exact text".into()])
    }
    /// A handoff preview of two pages on this 24-row screen.
    fn two_pages() -> Review {
        Review::Start((0..13).map(|i| format!("line {i}")).collect())
    }

    /// UI-19. Enter alone refuses, as a blank entry does in Python's panel
    /// (`interactive_view.py` `prompt_extension_select`).
    #[test]
    fn enter_alone_never_approves() {
        assert_eq!(approve("", "\r"), Scope::Deny);
        for review in [
            send(),
            Review::Stop(vec!["end".into()]),
            Review::Start(vec!["first".into()]),
            two_pages(),
        ] {
            assert_eq!(self::review(&review, "", &["\r"]), Scope::Deny);
        }
        assert_eq!(review(&two_pages(), "", &["1\r", "\r"]), Scope::Deny);
    }

    /// Up then Enter sends the last prompt again in the editor, and Down
    /// walks back through earlier ones. Typed without looking at a panel,
    /// none of that may approve.
    #[test]
    fn the_editors_own_keys_never_approve() {
        for keys in [
            format!("{UP}\r"),
            format!("{UP}{UP}\r"),
            format!("{DOWN}\r"),
            format!("{UP}{UP}{DOWN}\r"),
            "\x1bOA\r".to_owned(),
            "\t\r".to_owned(),
        ] {
            assert_eq!(approve("", &keys), Scope::Deny, "{keys:?}");
            assert_eq!(review(&send(), "", &[&keys]), Scope::Deny, "{keys:?}");
        }
    }

    /// Python's rule: the entry is an item's number or its name.
    #[test]
    fn a_typed_number_or_name_is_the_answer() {
        assert_eq!(approve("", "1\r"), Scope::Once);
        assert_eq!(approve("", "2\r"), Scope::Session);
        assert_eq!(approve("", "3\r"), Scope::Deny);
        assert_eq!(approve("", "allow once\r"), Scope::Once);
        // The entry can be corrected before Enter, and arrows do not change it.
        assert_eq!(approve("", "x\x7f1\r"), Scope::Once);
        assert_eq!(approve("", &format!("2{UP}\r")), Scope::Session);
        assert_eq!(review(&send(), "", &["1\r"]), Scope::Once);
        assert_eq!(review(&Review::Stop(vec!["end".into()]), "", &["1\r"]), Scope::Once);
        assert_eq!(review(&two_pages(), "", &["1\r", "1\r"]), Scope::Once);
    }

    /// A draft's text is not an answer, even when it ends in a number.
    #[test]
    fn an_entry_that_names_no_choice_refuses() {
        for keys in [
            "draft text\r",
            "step 1\r",
            " 1\r",
            "1 \r",
            "12\r",
            "0\r",
            "4\r",
            "allow\r",
            "\x1b[200~use option 1\x1b[201~\r",
        ] {
            assert_eq!(approve("", keys), Scope::Deny, "{keys:?}");
        }
    }

    fn typed(items: Vec<String>) -> Panel {
        Panel {
            title: "Pick".into(),
            body: String::new(),
            items,
            typed: true,
        }
    }

    /// Python returns nothing for a blank entry before it compares names.
    #[test]
    fn a_blank_entry_names_nothing() {
        let panel = typed(vec![String::new(), "b".into()]);
        let entry = |text: &str| {
            let mut entry = Entry::default();
            entry.push(&panel, text);
            entry.names(&panel)
        };
        assert_eq!(entry(""), None);
        assert_eq!(entry("2"), Some(1));
        assert_eq!(entry("02"), Some(1), "as Python's int() reads it");
        assert_eq!(entry("b"), Some(1));
        assert_eq!(entry("3"), None);
        assert_eq!(entry(" 2"), None);
    }

    /// An entry longer than every item names none, and is not kept whole:
    /// a large paste costs nothing. Erasing it still takes as many keys.
    #[test]
    fn a_long_entry_is_counted_but_not_kept() {
        let panel = typed(vec!["allow once".into(), "deny".into()]);
        let mut entry = Entry::default();
        entry.push(&panel, &"x".repeat(100_000));
        assert!(entry.text.len() < 100, "{}", entry.text.len());
        entry.push(&panel, "1");
        assert_eq!(entry.names(&panel), None);
        for _ in 0..100_000 {
            entry.backspace();
        }
        assert_eq!(entry.names(&panel), None, "one character is left: {}", entry.text);
        entry.backspace();
        entry.push(&panel, "1");
        assert_eq!(entry.names(&panel), Some(0));
    }

    #[test]
    fn long_provider_menu_scrolls_without_changing_answer_numbers(){
        let panel=typed((1..=39).map(|i| format!("choice {i}")).collect());
        let first=panel_rows(&panel,0,"",80,EDITOR_ROWS);
        assert!(first.len()<=EDITOR_ROWS);
        assert!(first.contains(&"1. choice 1".into()));
        let last=panel_rows(&panel,38,"39",80,EDITOR_ROWS);
        assert!(last.contains(&"39. choice 39".into()));
        assert!(last.last().unwrap().ends_with("39"));
    }

    #[test]
    fn a_typed_panel_shows_every_item_and_the_end_of_the_entry() {
        let panel = typed((1..=10).map(|i| format!("choice {i}")).collect());
        let rows = panel_rows(&panel, 0, "", 80, EDITOR_ROWS);
        assert!(rows.contains(&"10. choice 10".to_owned()), "{rows:?}");
        // A narrow screen still says how to answer and shows what is typed.
        let rows = panel_rows(&panel, 0, "12", 30, EDITOR_ROWS);
        let last = rows.last().unwrap();
        assert!(terminal::visible_width(last) <= 30, "{last}");
        assert!(last.contains("Enter") && last.ends_with(": 12"), "{last}");
        // A long entry shows its end, measured in screen cells.
        let rows = panel_rows(&panel, 0, &"雪".repeat(60), 30, EDITOR_ROWS);
        let last = rows.last().unwrap();
        assert!(terminal::visible_width(last) <= 30, "{last}");
        assert!(last.ends_with('雪'), "{last}");
    }

    #[test]
    fn a_long_panel_still_shows_every_choice() {
        let panel = Panel {
            title: "Tool approval: bash\nEffects: execute\nContext: x\nFingerprint: 0".into(),
            body: "y".repeat(80 * 6),
            items: vec!["allow once".into(), "allow for session".into(), "deny".into()],
            typed: false,
        };
        let rows = panel_rows(&panel, 0, "", 80, EDITOR_ROWS);
        assert_eq!(&rows[rows.len() - 3..], ["> allow once", "  allow for session", "  deny"]);
        // A typed panel numbers them and shows what has been typed so far.
        let panel = Panel {
            typed: true,
            ..panel
        };
        let rows = panel_rows(&panel, 0, "2", 80, EDITOR_ROWS);
        assert_eq!(
            &rows[rows.len() - 4..],
            [
                "1. allow once",
                "2. allow for session",
                "3. deny",
                "Type 1-3, then Enter (Enter alone cancels): 2"
            ]
        );
    }
}
