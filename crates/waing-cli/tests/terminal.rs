#![cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
//! Drive the real program on a private pseudo-terminal.
use std::{
    fs::File,
    io::{Read, Write},
    os::fd::FromRawFd,
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

struct Terminal {
    child: Child,
    master: File,
    slave: File,
    before: libc::termios,
    seen: Arc<Mutex<Vec<u8>>>,
}
fn attrs(slave: &File) -> libc::termios {
    use std::os::fd::AsRawFd;
    // SAFETY: termios is plain data that tcgetattr fills on success.
    unsafe {
        let mut t = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(slave.as_raw_fd(), &mut t), 0);
        t
    }
}
impl Terminal {
    fn start(home: &Path, args: &[&str]) -> Self {
        Self::open(home, args, false, &[])
    }
    /// A terminal whose program sees these variables too.
    fn with(home: &Path, args: &[&str], env: &[(&str, &str)]) -> Self {
        Self::open(home, args, false, env)
    }
    /// `reading` gives the program an input it cannot write to.
    fn open(home: &Path, args: &[&str], reading: bool, env: &[(&str, &str)]) -> Self {
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: openpty returns two new descriptors owned by the files below.
        let (master, slave) = unsafe {
            let none = std::ptr::null_mut();
            assert_eq!(
                libc::openpty(&mut master, &mut slave, none, none.cast(), &mut size),
                0
            );
            for fd in [master, slave] {
                assert_eq!(libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC), 0);
            }
            (File::from_raw_fd(master), File::from_raw_fd(slave))
        };
        let before = attrs(&slave);
        let end = || Stdio::from(slave.try_clone().unwrap());
        let mut command = Command::new(env!("CARGO_BIN_EXE_waing"));
        command
            .args(args)
            .env_clear()
            .env("HOME", home)
            .env("TERM", "xterm-256color")
            .envs(env.iter().copied())
            .current_dir(home)
            .stdin(if reading {
                use std::os::fd::AsRawFd;
                // SAFETY: the name is a valid C string until the next call.
                let name = unsafe { std::ffi::CStr::from_ptr(libc::ptsname(master.as_raw_fd())) };
                Stdio::from(File::open(name.to_str().unwrap()).unwrap())
            } else {
                end()
            })
            .stdout(end())
            .stderr(end());
        let child = command.spawn().unwrap();
        let seen = Arc::new(Mutex::new(vec![]));
        let (mut reader, log) = (master.try_clone().unwrap(), seen.clone());
        std::thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                log.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        Self {
            child,
            master,
            slave,
            before,
            seen,
        }
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.seen.lock().unwrap()).into_owned()
    }
    fn wait(&self, what: &str, ready: impl Fn(&Self) -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !ready(self) {
            assert!(Instant::now() < end, "{what}: {:?}", self.text());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    fn raw(&self) -> bool {
        attrs(&self.slave).c_lflag & (libc::ICANON | libc::ECHO) == 0
    }
    fn resize(&self, columns: u16, rows: u16) {
        use std::os::fd::AsRawFd;
        let size = libc::winsize {
            ws_row: rows,
            ws_col: columns,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: the descriptor is open and the size outlives the call.
        assert_eq!(unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &size) }, 0);
    }
    fn press(&mut self, keys: &str) {
        self.master.write_all(keys.as_bytes()).unwrap();
    }
    /// The exit code, once the original settings are known to be back.
    fn finish(&mut self) -> Option<i32> {
        let end = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < end, "still running: {:?}", self.text());
            std::thread::sleep(Duration::from_millis(20));
        };
        let after = attrs(&self.slave);
        assert_eq!(
            (after.c_iflag, after.c_oflag, after.c_cflag, after.c_cc),
            (
                self.before.c_iflag,
                self.before.c_oflag,
                self.before.c_cflag,
                self.before.c_cc
            )
        );
        // The kernel may report pending input on its own.
        let own = !libc::PENDIN;
        assert_eq!(after.c_lflag & own, self.before.c_lflag & own);
        status.code()
    }
}
impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[path = "terminal/busy.rs"]
mod busy;

const SESSION: [&str; 5] = ["--offline", "--tools", "echo", "--session", "chat.jsonl"];

#[test]
fn arrow_keys_edit_a_turn_and_the_terminal_is_restored() {
    let home = tempfile::tempdir().unwrap();
    let mut t = Terminal::start(home.path(), &SESSION);
    t.wait("raw mode", Terminal::raw);
    // Left, then the missing letter.
    t.press("tuip\x1b[D\x1b[Dl\r");
    let saved = home.path().join("chat.jsonl");
    t.wait("saved turn", |_| {
        std::fs::read_to_string(&saved).is_ok_and(|s| s.contains("\"assistant\""))
    });
    assert!(std::fs::read_to_string(&saved).unwrap().contains("tulip"));
    t.wait("reply", |t| t.text().contains("tulip"));
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
}

fn path_completion_workspace(home: &Path) -> std::path::PathBuf {
    let chat = home.join("chat-workspace");
    for (root, name) in [
        (home, "report-launch.md"),
        (chat.as_path(), "report-chat.md"),
    ] {
        std::fs::create_dir_all(root.join("files")).unwrap();
        std::fs::write(root.join("files").join(name), b"fixture").unwrap();
    }
    chat
}

fn assert_path_completion_in_chat(home: &Path, options: &[&str]) {
    use waing_host::contracts::sessions::Session;

    let mut args = SESSION.to_vec();
    args.extend_from_slice(options);
    let mut terminal = Terminal::start(home, &args);
    terminal.wait("raw mode", Terminal::raw);
    terminal.press("inspect files/rep\t\r");

    let saved = home.join("chat.jsonl");
    let history = || Session::open(&saved).and_then(|chat| chat.history());
    terminal.wait("completed turn saved", |_| {
        history().is_ok_and(|messages| messages.iter().any(|message| message.role == "assistant"))
    });
    let answer = history()
        .unwrap()
        .into_iter()
        .find(|message| message.role == "user")
        .unwrap()
        .text();
    terminal.press("/exit\r");
    assert_eq!(terminal.finish(), Some(0));
    assert_eq!(answer, "inspect files/report-chat.md");
}

#[test]
fn path_completion_uses_explicit_cli_working_directory() {
    let home = tempfile::tempdir().unwrap();
    let chat = path_completion_workspace(home.path());
    assert_path_completion_in_chat(home.path(), &["--cwd", chat.to_str().unwrap()]);
}

#[test]
fn path_completion_uses_saved_chat_working_directory() {
    let home = tempfile::tempdir().unwrap();
    let chat = path_completion_workspace(home.path()).canonicalize().unwrap();
    let header = serde_json::json!({
        "type": "session",
        "version": 3,
        "id": "path-completion",
        "cwd": chat,
    });
    std::fs::write(home.path().join("chat.jsonl"), format!("{header}\n")).unwrap();
    assert_path_completion_in_chat(home.path(), &[]);
}

#[test]
fn a_termination_signal_restores_the_terminal() {
    let home = tempfile::tempdir().unwrap();
    let mut t = Terminal::start(home.path(), &SESSION);
    t.wait("raw mode", Terminal::raw);
    // SAFETY: the child is ours and has not been waited for.
    assert_eq!(unsafe { libc::kill(t.child.id() as i32, libc::SIGTERM) }, 0);
    assert_eq!(t.finish(), Some(143));
}

#[test]
fn a_read_only_terminal_input_keeps_line_mode() {
    let home = tempfile::tempdir().unwrap();
    let mut t = Terminal::open(home.path(), &SESSION, true, &[]);
    t.press("tulip\n");
    let saved = home.path().join("chat.jsonl");
    t.wait("saved turn", |_| {
        std::fs::read_to_string(&saved).is_ok_and(|s| s.contains("\"assistant\""))
    });
    assert!(!t.raw());
    t.press("/exit\n");
    assert_eq!(t.finish(), Some(0));
}

/// A 1x1 PNG, the picture Python's image tests use.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/p9sAAAAASUVORK5CYII=";
const ASKED: &str = "> show the picture";

/// A saved chat whose answer is one picture and no text, and the settings.
fn saved(home: &Path, settings: Option<&str>) {
    saved_as(home, settings, "image/png")
}
fn saved_as(home: &Path, settings: Option<&str>, mime: &str) {
    let cwd = home.canonicalize().unwrap();
    let rows = [
        serde_json::json!({"type":"session","version":3,"id":"pictures","cwd":cwd}),
        serde_json::json!({"type":"message","id":"e0","parentId":null,
            "timestamp":"2026-12-18T00:00:00.000Z",
            "message":{"role":"user","content":[{"type":"text","text":"show the picture"}]}}),
        serde_json::json!({"type":"message","id":"e1","parentId":"e0",
            "timestamp":"2026-12-18T00:00:01.000Z",
            "message":{"role":"assistant","stopReason":"stop",
                "content":[{"type":"image","data":PNG,"mimeType":mime}]}}),
    ];
    let text: String = rows.iter().map(|row| format!("{row}\n")).collect();
    std::fs::write(home.join("chat.jsonl"), text).unwrap();
    if let Some(settings) = settings {
        let agent = home.join(".waing/agent");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(agent.join("settings.json"), settings).unwrap();
    }
}
/// Everything the program wrote once the saved chat is on the screen.
fn shown(settings: Option<&str>, env: &[(&str, &str)]) -> String {
    let home = tempfile::tempdir().unwrap();
    saved(home.path(), settings);
    let mut t = Terminal::with(home.path(), &SESSION, env);
    t.wait("the saved prompt", |t| t.text().contains("show the picture"));
    t.wait("raw mode", Terminal::raw);
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    t.text()
}

/// WP9-5. A saved answer that is a picture reaches a Kitty terminal as the
/// picture, sized as Python sizes it, and a repaint deletes the old one.
#[test]
fn a_saved_image_is_drawn_on_a_kitty_terminal_and_deleted_on_repaint() {
    let home = tempfile::tempdir().unwrap();
    saved(home.path(), None);
    let mut t = Terminal::with(home.path(), &SESSION, &[("KITTY_WINDOW_ID", "1")]);
    // 80 columns: at most 60 wide, and a 9x18 cell makes that 30 rows.
    let first = format!("\x1b_Ga=T,f=100,q=2,C=1,c=60,r=30,i=1;{PNG}\x1b\\");
    t.wait("the picture", |t| t.text().contains(&first));
    assert!(!t.text().contains("[Image"), "{:?}", t.text());
    t.resize(40, 24);
    let again = format!("\x1b_Ga=T,f=100,q=2,C=1,c=38,r=19,i=1;{PNG}\x1b\\");
    t.wait("the picture at the new width", |t| t.text().contains(&again));
    let text = t.text();
    let deleted = text.find("\x1b_Ga=d,d=I,i=1,q=2\x1b\\").expect("the old picture is deleted");
    assert!(text.find(&first).unwrap() < deleted && deleted < text.find(&again).unwrap());
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
}

/// WP9-5. The same answer on iTerm2 uses its inline-file sequence, drawn
/// from the top of the rows kept for it.
#[test]
fn a_saved_image_is_drawn_on_an_iterm_terminal() {
    let text = shown(None, &[("TERM_PROGRAM", "iTerm.app")]);
    let picture = format!("\x1b[29A\x1b]1337;File=inline=1;width=60;height=auto:{PNG}\x07");
    assert!(text.contains(&picture), "{text:?}");
    assert!(!text.contains("\x1b_G") && !text.contains("[Image"), "{text:?}");
}

/// WP9-5. A terminal that draws no pictures gets Python's one-line stand-in,
/// and never the picture's bytes.
#[test]
fn a_saved_image_falls_back_to_text_without_image_support() {
    for env in [&[][..], &[("KITTY_WINDOW_ID", "1"), ("TMUX", "/tmp/tmux-1/default,1,0")]] {
        let text = shown(None, env);
        assert!(text.contains("[Image: [image/png] 1x1]"), "{text:?}");
        assert!(!text.contains("\x1b_G") && !text.contains("1337;File"), "{text:?}");
        assert!(!text.contains(PNG), "{text:?}");
    }
}

/// R3-T1. The theme saved in settings and the terminal's colour mode decide
/// the colour of the same row, the person's own prompt.
#[test]
fn the_theme_in_settings_colours_the_same_row_in_each_colour_mode() {
    let black_ice = Some(r#"{"theme":"Black Ice"}"#);
    // Signal Glass is the theme when none is saved.
    let text = shown(None, &[("TERM", "xterm")]);
    assert!(text.contains(&format!("\x1b[38;2;232;255;249m{ASKED}\x1b[39m")), "{text:?}");
    let text = shown(black_ice, &[("TERM", "xterm")]);
    assert!(text.contains(&format!("\x1b[38;2;241;251;255m{ASKED}\x1b[39m")), "{text:?}");
    let text = shown(black_ice, &[("TERM", "xterm-256color")]);
    assert!(text.contains(&format!("\x1b[38;5;231m{ASKED}\x1b[39m")), "{text:?}");
    let text = shown(Some(r#"{"theme":"Signal Glass"}"#), &[("TERM", "xterm-256color")]);
    assert!(text.contains(&format!("\x1b[38;5;195m{ASKED}\x1b[39m")), "{text:?}");
    // A theme that does not exist is Signal Glass, as in Python.
    let text = shown(Some(r#"{"theme":"No Such Theme"}"#), &[("TERM", "xterm")]);
    assert!(text.contains(&format!("\x1b[38;2;232;255;249m{ASKED}\x1b[39m")), "{text:?}");
    for env in [&[("NO_COLOR", "1"), ("TERM", "xterm")][..], &[("TERM", "dumb")]] {
        let text = shown(black_ice, env);
        assert!(text.contains(ASKED), "{text:?}");
        assert!(!text.contains("\x1b[38;"), "{text:?}");
    }
}

/// R3-T1. A prompt typed in the chat takes the same colour as a saved one.
#[test]
fn a_typed_prompt_is_coloured_by_the_theme() {
    let home = tempfile::tempdir().unwrap();
    saved(home.path(), Some(r#"{"theme":"Black Ice"}"#));
    let mut t = Terminal::with(home.path(), &SESSION, &[("TERM", "xterm-256color")]);
    t.wait("raw mode", Terminal::raw);
    t.press("tulip\r");
    t.wait("the typed prompt", |t| t.text().contains("\x1b[38;5;231m> tulip\x1b[39m"));
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
}

/// Review R1. A saved mime type with a line end and an escape in it is shown
/// as plain text on one row.
#[test]
fn a_hostile_mime_type_never_moves_the_cursor() {
    let home = tempfile::tempdir().unwrap();
    saved_as(home.path(), None, "image/png\nINJECTED\x1b[2J");
    let mut t = Terminal::with(home.path(), &SESSION, &[]);
    t.wait("the stand-in", |t| t.text().contains("[Image: [image/pngINJECTED[2J] 800x600]"));
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
}
