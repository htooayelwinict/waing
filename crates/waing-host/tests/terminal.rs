use waing_host::terminal::*;

#[test]
fn width() {
    for (s, w) in [
        ("\t\x1b[31m界\x1b[0m", 5),
        ("🙂界", 4),
        ("a\x1b_waing:c\x07b", 2),
        ("á", 1),
        ("👩‍💻", 4),
    ] {
        assert_eq!(visible_width(s), w, "{s:?}");
    }
}

#[test]
fn clipping() {
    assert_eq!(truncate("🙂界abc", 4, "", false), "🙂界\x1b[0m");
    assert_eq!(truncate("a\t界", 4, "", false), "a\t\x1b[0m");
    assert_eq!(
        truncate("🙂界🙂界x", 8, "…", true),
        "🙂界🙂\x1b[0m…\x1b[0m "
    );
    assert_eq!(truncate("abcdef", 4, "…", false), "abc\x1b[0m…\x1b[0m");
}

#[test]
fn cursor() {
    for (s, c, w, glyph) in [
        ("áx", 1, 4, "á"),
        ("abá", 3, 2, "á"),
        ("👩‍💻x", 1, 8, "👩‍💻"),
        ("👩‍💻x", 1, 1, "?"),
        ("ab", 2, 2, " "),
        ("👩‍", 2, 2, " "),
    ] {
        let rows = editor_rows(s, c, w, 8);
        assert_eq!(rows.concat().matches("\x1b_waing:c\x07").count(), 1);
        assert!(rows.iter().all(|r| visible_width(r) <= w));
        assert!(
            rows.join("")
                .contains(&format!("\x1b_waing:c\x07\x1b[7m{glyph}\x1b[27m"))
        );
        if w == 2 {
            assert_eq!(rows.len(), 2)
        }
    }
    assert_eq!(
        editor_rows("old\n\n  áx", 8, 5, 2),
        ["", "  \x1b_waing:c\x07\x1b[7má\x1b[27mx"]
    );
}

#[test]
fn navigation() {
    assert_eq!(horizontal("👩‍💻x", 1, true), 3);
    assert_eq!(horizontal("👩‍💻x", 2, false), 0);
    let mut c = 0;
    for expected in [2, 3, 4, 7, 7] {
        c = horizontal("á\n\n👩‍💻", c, true);
        assert_eq!(c, expected);
    }
    assert_eq!(vertical("á\nxy", 1, 1, &mut None), 3);
}

#[test]
fn input() {
    let mut input = Input::default();
    let bytes = "👨‍💻\x1b[<35;15;10ma\x1b[200~hello \r\n世界\x1b[201~b\x1b[64u@";
    let events: Vec<_> = bytes
        .as_bytes()
        .chunks(1)
        .flat_map(|b| input.feed(b))
        .collect();
    assert_eq!(
        events,
        [
            Event::Key("👨".into()),
            Event::Key("\u{200d}".into()),
            Event::Key("💻".into()),
            Event::Key("\x1b[<35;15;10m".into()),
            Event::Key("a".into()),
            Event::Paste("hello \r\n世界".into()),
            Event::Key("b".into()),
            Event::Key("\x1b[64u".into())
        ]
    );
    assert!(input.feed(b"\x1b").is_empty());
    assert_eq!(input.timeout(), vec![Event::Key("\x1b".into())]);
}

#[test]
fn chords() {
    for (s, key) in [
        ("\x03", "ctrl+c"),
        ("\x1bb", "alt+b"),
        ("\x1b[A", "up"),
        ("\x1b[1;5D", "ctrl+left"),
        ("\x1b[97;5u", "ctrl+a"),
        ("\x1b[112;6u", "ctrl+shift+p"),
        ("\x1b[[5~", "pageUp"),
        ("\x1b[57422u", "pageDown"),
        ("\x1b[5$", "shift+pageUp"),
        ("\x1b[8^", "ctrl+end"),
        ("\x1bOH", "home"),
        ("\x1b[4~", "end"),
    ] {
        assert_eq!(chord(s).0, key);
    }
    assert_eq!(chord("\x1b[97;1:3u"), ("a".into(), 3));
    assert_eq!(chord("\x1b[97;1:2u"), ("a".into(), 2));
}

#[test]
fn colors() {
    assert_eq!(
        background("\x1b]11;rgb:0000/8000/ffff\x07"),
        Some([0, 128, 255])
    );
    assert_eq!(background("\x1b]11;#ffffff\x1b\\"), Some([255; 3]));
    assert_eq!(background("x\x1b]11;#ffffff\x07"), None);
}

#[test]
fn palettes() {
    assert_eq!(
        foreground("Signal Glass", "accent", "hi", "truecolor"),
        "\x1b[38;2;0;240;189mhi\x1b[39m"
    );
    assert_eq!(
        foreground("Black Ice", "accent", "hi", "256color"),
        "\x1b[38;5;45mhi\x1b[39m"
    );
    assert_eq!(foreground("Black Ice", "accent", "hi", "none"), "hi");
}

#[test]
fn images() {
    assert_eq!(
        kitty("AAAA", 2, 2, 42).unwrap(),
        "\x1b_Ga=T,f=100,q=2,C=1,c=2,r=2,i=42;AAAA\x1b\\"
    );
    let chunks = kitty(&"A".repeat(4100), 2, 2, 42).unwrap();
    assert!(chunks.contains(",m=1;") && chunks.ends_with("\x1b_Gm=0;AAAA\x1b\\"));
    assert_eq!(
        fallback("image/png", "pixel.png", 1, 1),
        "[Image: pixel.png [image/png] 1x1]"
    );
    let mut screen = Screen::default();
    screen.render(&[&chunks], 2, false);
    assert!(
        screen
            .render(&["text"], 2, true)
            .contains("\x1b_Ga=d,d=I,i=42,q=2\x1b\\")
    );
}

#[test]
fn history() {
    let mut screen = Screen::default();
    let lines = ["one", "two", "tri", "four"];
    let first = screen.render(&lines[..3], 2, false);
    assert!(first.starts_with("\x1b[?2026hone") && first.ends_with("\x1b[?2026l"));
    assert_eq!(first.matches("\r\n").count(), 2);
    assert_eq!(
        screen.render(&lines, 2, false),
        "\x1b[?2026h\r\n\x1b[2Kfour\x1b[0m\x1b]8;;\x07\x1b[?2026l"
    );
    assert!(screen.render(&lines, 2, false).is_empty());
    let repaint = screen.render(&lines, 2, true);
    assert!(repaint.starts_with("\x1b[?2026h\x1b[2J\x1b[Htri"));
    assert!(!repaint.contains("\x1b[3J"));
}

#[test]
fn image_chunks() {
    assert!(
        kitty(&"A".repeat(4100), 2, 2, 42)
            .unwrap()
            .contains("\x1b_Gm=0;AAAA\x1b\\")
    );
}

#[test]
fn image_fallback() {
    assert_eq!(
        fallback("image/png", "pixel.png", 1, 1),
        "[Image: pixel.png [image/png] 1x1]"
    );
}

#[test]
fn image_cleanup() {
    let mut screen = Screen::default();
    screen.render(
        &["\x1b_Ga=T,f=100,q=2,C=1,c=2,r=1,i=42;AAAA\x1b\\"],
        2,
        false,
    );
    assert!(
        screen
            .render(&["text"], 2, false)
            .contains("\x1b_Ga=d,d=I,i=42,q=2\x1b\\")
    );
}

#[test]
fn append() {
    let mut screen = Screen::default();
    screen.render(&["a", "b"], 1, false);
    assert_eq!(
        screen.render(&["a", "b", "c"], 1, false),
        "\x1b[?2026h\r\n\x1b[2Kc\x1b[0m\x1b]8;;\x07\x1b[?2026l"
    );
}

#[test]
fn repaint() {
    let mut screen = Screen::default();
    screen.render(&["a", "b"], 2, false);
    let out = screen.render(&["a", "b"], 1, true);
    assert_eq!(
        out,
        "\x1b[?2026h\x1b[2J\x1b[Hb\x1b[0m\x1b]8;;\x07\x1b[?2026l"
    );
}

#[test]
fn indexed_theme() {
    assert_eq!(
        foreground("Black Ice", "accent", "hi", "256color"),
        "\x1b[38;5;45mhi\x1b[39m"
    );
}

#[cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
mod pty {
    use super::*;
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    use std::ffi::{c_int, c_ulong, c_void};
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    #[cfg_attr(target_os = "linux", link(name = "util"))]
    unsafe extern "C" {
        fn openpty(
            master: *mut c_int,
            slave: *mut c_int,
            name: *mut u8,
            attrs: *const c_void,
            size: *const u16,
        ) -> c_int;
        fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
        fn tcgetattr(fd: c_int, attr: *mut c_void) -> c_int;
    }
    fn pair() -> (File, File) {
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: openpty initializes two new descriptors. No controlling terminal is assigned.
        unsafe {
            assert_eq!(
                openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    [2, 4, 0, 0].as_ptr()
                ),
                0
            );
            let pair = (File::from_raw_fd(master), File::from_raw_fd(slave));
            for f in [&pair.0, &pair.1] {
                fcntl_setfl(f, fcntl_getfl(f).unwrap() | OFlags::NONBLOCK).unwrap()
            }
            pair
        }
    }
    fn attrs(file: &File) -> [u64; 16] {
        let mut buf = [0; 16];
        // SAFETY: 128 aligned bytes exceed Darwin and Linux termios sizes.
        assert_eq!(
            unsafe { tcgetattr(file.as_raw_fd(), buf.as_mut_ptr().cast()) },
            0
        );
        buf
    }
    fn resize(slave: &File) {
        set_size(slave, 1, 2)
    }
    fn set_size(slave: &File, rows: u16, cols: u16) {
        let request = if cfg!(target_os = "macos") {
            0x80087467 as c_ulong
        } else {
            0x5414
        };
        // SAFETY: TIOCSWINSZ takes a four-ushort winsize on the private slave.
        assert_eq!(
            unsafe { ioctl(slave.as_raw_fd(), request, [rows, cols, 0, 0].as_ptr()) },
            0
        );
    }
    fn output(mut f: &File) -> String {
        let mut bytes = vec![];
        match f.read_to_end(&mut bytes) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
            other => {
                other.unwrap();
            }
        }
        String::from_utf8(bytes).unwrap()
    }
    #[test]
    fn private_pty() {
        let (mut master, slave) = pair();
        let before = attrs(&slave);
        {
            let mut session = Session::start(&slave, || Ok(())).unwrap();
            assert!(session.timeout().is_empty());
            assert_ne!(attrs(&slave), before);
            assert_eq!(output(&master), "\x1b[?2004h");
            let mut screen = Screen::default();
            let theme = foreground("Signal Glass", "accent", "界", "truecolor");
            let image = kitty("AAAA", 1, 1, 7).unwrap();
            session
                .draw(&mut screen, &["one", &theme, &image], false)
                .unwrap();
            let text = output(&master);
            assert!(text.contains(&theme) && text.contains(&image) && text.contains("one"));
            master
                .write_all("\x1b[200~é界\x1b[201~\x1b[1;5D".as_bytes())
                .unwrap();
            assert_eq!(
                session.read_events().unwrap(),
                [Event::Paste("é界".into()), Event::Key("\x1b[1;5D".into())]
            );
            resize(&slave);
            session
                .draw(&mut screen, &["one", "two", "界x"], true)
                .unwrap();
            let text = output(&master);
            assert!(
                text.contains("界\x1b[0m") && !text.contains("one") && !text.contains("\x1b[3J")
            );
        }
        assert_eq!(attrs(&slave), before);
        assert_eq!(output(&master), "\x1b[?2004l\x1b[?25h");
    }
    #[test]
    fn width_only() {
        let (master, slave) = pair();
        let mut session = Session::start(&slave, || Ok(())).unwrap();
        let mut screen = Screen::default();
        session.draw(&mut screen, &["a界"], false).unwrap();
        output(&master);
        set_size(&slave, 2, 3);
        session.draw(&mut screen, &["a界"], false).unwrap();
        assert!(output(&master).contains("\x1b[2J\x1b[Ha界"));
    }
    #[test]
    fn resize_private() {
        let (_master, slave) = pair();
        let session = Session::start(&slave, || Ok(())).unwrap();
        assert_eq!(session.size().unwrap(), (4, 2));
        resize(&slave);
        assert_eq!(session.size().unwrap(), (2, 1));
    }
    #[test]
    fn interrupted() {
        let (master, slave) = pair();
        let before = attrs(&slave);
        let result = Session::start(&slave, || Err(io::ErrorKind::Interrupted.into()));
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::Interrupted);
        assert_eq!(attrs(&slave), before);
        assert_eq!(output(&master), "\x1b[?2004h\x1b[?2004l\x1b[?25h");
    }
    #[test]
    fn unwind() {
        let (master, slave) = pair();
        let before = attrs(&slave);
        let result = std::panic::catch_unwind(|| {
            let _session = Session::start(&slave, || Ok(())).unwrap();
            panic!("synthetic interrupted render");
        });
        assert!(result.is_err());
        assert_eq!(attrs(&slave), before);
        assert!(output(&master).ends_with("\x1b[?2004l\x1b[?25h"));
    }
    // 26.18: scrollback in a real PTY. Rows that scroll off a two-row terminal
    // are appended with newlines, never repainted or cleared, so they stay in
    // the terminal's own scrollback; a forced repaint never erases scrollback.
    #[test]
    fn scrollback_keeps_rows_that_scroll_off_a_small_pty() {
        let (master, slave) = pair();
        let before = attrs(&slave);
        {
            let mut session = Session::start(&slave, || Ok(())).unwrap();
            let mut screen = Screen::default();
            output(&master);
            session.draw(&mut screen, &["one", "two"], false).unwrap();
            let first = output(&master);
            assert!(first.contains("one") && first.contains("two"), "{first:?}");
            session
                .draw(&mut screen, &["one", "two", "tri", "four"], false)
                .unwrap();
            let grown = output(&master);
            assert!(grown.contains("\r\n\x1b[2Ktri") && grown.contains("\r\n\x1b[2Kfour"), "{grown:?}");
            assert!(!grown.contains("one") && !grown.contains("two"), "{grown:?}");
            assert!(!grown.contains("\x1b[2J") && !grown.contains("\x1b[3J"), "{grown:?}");
            session
                .draw(&mut screen, &["one", "two", "tri", "four"], true)
                .unwrap();
            let repaint = output(&master);
            assert!(repaint.contains("\x1b[2J") && !repaint.contains("\x1b[3J"), "{repaint:?}");
        }
        assert_eq!(attrs(&slave), before);
    }
    // 26.18: images in a real PTY. Kitty and iTerm2 sequences reach the terminal
    // unchanged, a Kitty image is deleted when its row is repainted away, and a
    // payload that is not base64 is never written.
    #[test]
    fn images_reach_a_real_pty_and_are_cleaned_up() {
        let (master, slave) = pair();
        let before = attrs(&slave);
        {
            let mut session = Session::start(&slave, || Ok(())).unwrap();
            let mut screen = Screen::default();
            output(&master);
            let kitty_image = kitty("AAAA", 1, 1, 42).unwrap();
            let iterm_image = iterm("AAAA", 1, "pixel", false).unwrap();
            session
                .draw(&mut screen, &[&kitty_image, &iterm_image], false)
                .unwrap();
            let drawn = output(&master);
            assert!(drawn.contains(&kitty_image) && drawn.contains(&iterm_image), "{drawn:?}");
            session.draw(&mut screen, &["text"], true).unwrap();
            let cleaned = output(&master);
            assert!(cleaned.contains("\x1b_Ga=d,d=I,i=42,q=2\x1b\\"), "{cleaned:?}");
            assert!(kitty("not base64!", 1, 1, 7).is_none());
            assert!(iterm("not base64!", 1, "x", false).is_none());
        }
        assert_eq!(attrs(&slave), before);
    }
    #[test]
    fn restore_without_reader() {
        let (master, slave) = pair();
        let saved = attrs(&slave);
        let session = Session::start(&slave, || Ok(())).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            // Release a regressed blocking drain after a bounded wait.
            let completed = rx
                .recv_timeout(std::time::Duration::from_millis(500))
                .is_ok();
            (completed, output(&master), master)
        });
        session.finish().unwrap();
        let _ = tx.send(());
        let (completed, bytes, _master) = reader.join().unwrap();
        assert!(completed, "restore blocked waiting for a reader");
        assert_eq!(attrs(&slave), saved);
        assert!(bytes.ends_with("\x1b[?25h"));
    }
}

#[test]
fn narrow_ellipsis() {
    assert_eq!(truncate("abc", 1, "界", false), "");
}

#[test]
fn initial_force() {
    assert_eq!(
        Screen::default().render(&["a", "b"], 1, true),
        "\x1b[?2026h\x1b[2J\x1b[Hb\x1b[0m\x1b]8;;\x07\x1b[?2026l"
    );
}

#[test]
fn cursor_position() {
    let mut screen = Screen::default();
    let out = screen.render(&["a\x1b_waing:c\x07界"], 1, false);
    assert!(out.contains("a界"));
    assert_eq!(screen.cursor, Some((0, 1)));
}

#[test]
fn iterm_inline() {
    assert_eq!(
        iterm("AAAA", 2, "pixel", false).unwrap(),
        "\x1b]1337;File=inline=1;width=2;height=auto;name=cGl4ZWw=;preserveAspectRatio=0:AAAA\x07"
    );
}

#[test]
fn constrained_image() {
    assert_eq!(image_size((20, 40), (10, 20), (2, 1)), (1, 1));
}

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/p9sAAAAASUVORK5CYII=";
const GIF: &str = "R0lGODlhLAHIAAAAAA==";
const JPEG: &str = "/9j/4AAQSkpKSkpKSkpKSkpKSkr/wAARCAHgAoADAAAAAAAAAAAAAAAA";

fn display(theme: Option<&str>, env: &[(&str, &str)]) -> Display {
    Display::detect(theme, &|name| {
        let found = env.iter().find(|(key, _)| *key == name);
        found.map(|(_, value)| (*value).to_owned())
    })
}

// Expected values are Python's: `get_image_dimensions` on the same bytes.
#[test]
fn image_pixels_are_read_as_python_reads_them() {
    assert_eq!(image_pixels(PNG, "image/png"), Some((1, 1)));
    assert_eq!(image_pixels(GIF, "image/gif"), Some((300, 200)));
    assert_eq!(image_pixels(JPEG, "image/jpeg"), Some((640, 480)));
    for (data, size) in [
        ("UklGRgAAAABXRUJQVlA4WAAAAAAAAAAAYwAAMQAAAAAAAA==", (100, 50)),
        ("UklGRgAAAABXRUJQVlA4TAAAAAAAd8ATAAAAAAAAAAAA", (120, 80)),
        ("UklGRgAAAABXRUJQVlA4IAAAAAAAAAAAAABAACAAAAAAAA==", (64, 32)),
    ] {
        assert_eq!(image_pixels(data, "image/webp"), Some(size), "{data}");
    }
    assert_eq!(image_pixels("AAAA", "image/png"), None);
    assert_eq!(image_pixels(PNG, "image/bmp"), None);
    assert_eq!(image_pixels("not base64!", "image/png"), None);
    assert_eq!(image_pixels(PNG, "image/gif"), None);
}

#[test]
fn a_picture_without_a_name_has_none_in_its_fallback() {
    assert_eq!(fallback("image/png", "", 1, 1), "[Image: [image/png] 1x1]");
}

// Python: `_terminal_color_mode`, `select_persisted` and `resolve_builtin_theme`.
#[test]
fn the_theme_and_colour_mode_follow_the_settings_and_the_environment() {
    let paint = |theme, env: &[(&str, &str)]| display(theme, env).paint("userMessageText", "x");
    assert_eq!(paint(None, &[]), "\x1b[38;2;232;255;249mx\x1b[39m");
    assert_eq!(paint(Some("Signal Glass"), &[("TERM", "xterm")]), "\x1b[38;2;232;255;249mx\x1b[39m");
    assert_eq!(paint(Some("Black Ice"), &[("TERM", "xterm")]), "\x1b[38;2;241;251;255mx\x1b[39m");
    assert_eq!(paint(Some("Black Ice"), &[("TERM", "XTERM-256COLOR")]), "\x1b[38;5;231mx\x1b[39m");
    assert_eq!(paint(Some("Signal Glass"), &[("TERM", "tmux-256color")]), "\x1b[38;5;195mx\x1b[39m");
    assert_eq!(paint(Some("No Such Theme"), &[]), paint(None, &[]));
    assert_eq!(paint(Some("black ice"), &[]), paint(None, &[]));
    assert_eq!(paint(Some("Black Ice"), &[("NO_COLOR", "")]), "x");
    assert_eq!(paint(Some("Black Ice"), &[("NO_COLOR", "1"), ("TERM", "xterm-256color")]), "x");
    assert_eq!(paint(Some("Black Ice"), &[("TERM", "Dumb")]), "x");
    assert_eq!(Display::default().paint("userMessageText", "x"), "x");
}

// Python: `detect_capabilities`, the `images` answer.
#[test]
fn the_picture_protocol_follows_the_environment() {
    let images = |env: &[(&str, &str)]| display(None, env).images;
    assert_eq!(images(&[]), None);
    assert_eq!(images(&[("TERM", "xterm-256color")]), None);
    for env in [
        &[("KITTY_WINDOW_ID", "1")][..],
        &[("TERM_PROGRAM", "Kitty")],
        &[("TERM_PROGRAM", "ghostty")],
        &[("TERM", "xterm-ghostty")],
        &[("GHOSTTY_RESOURCES_DIR", "/g")],
        &[("WEZTERM_PANE", "0")],
        &[("TERM_PROGRAM", "WezTerm")],
    ] {
        assert_eq!(images(env), Some(Images::Kitty), "{env:?}");
    }
    assert_eq!(images(&[("ITERM_SESSION_ID", "w0")]), Some(Images::Iterm));
    assert_eq!(images(&[("TERM_PROGRAM", "iTerm.app")]), Some(Images::Iterm));
    // Kitty comes before iTerm2, and a multiplexer shows no pictures.
    assert_eq!(images(&[("KITTY_WINDOW_ID", "1"), ("ITERM_SESSION_ID", "w0")]), Some(Images::Kitty));
    assert_eq!(images(&[("KITTY_WINDOW_ID", "1"), ("TMUX", "/tmp/t,1,0")]), None);
    assert_eq!(images(&[("KITTY_WINDOW_ID", "1"), ("TERM", "tmux-256color")]), None);
    assert_eq!(images(&[("ITERM_SESSION_ID", "w0"), ("TERM", "screen")]), None);
    assert_eq!(images(&[("KITTY_WINDOW_ID", ""), ("TERM_PROGRAM", "vscode")]), None);
    assert_eq!(Display::default().images, None);
}

// Expected rows are Python's `Image(...).render(width)` with a 9x18 cell.
#[test]
fn a_picture_is_laid_out_as_python_lays_it_out() {
    let kitty_terminal = display(None, &[("KITTY_WINDOW_ID", "1")]);
    let rows = kitty_terminal.picture(PNG, "image/png", 80, 7);
    assert_eq!(rows.len(), 30);
    assert_eq!(rows[0], format!("\x1b_Ga=T,f=100,q=2,C=1,c=60,r=30,i=7;{PNG}\x1b\\"));
    assert!(rows[1..].iter().all(String::is_empty));
    let rows = kitty_terminal.picture(GIF, "image/gif", 20, 7);
    assert_eq!(rows.len(), 6);
    assert_eq!(rows[0], format!("\x1b_Ga=T,f=100,q=2,C=1,c=18,r=6,i=7;{GIF}\x1b\\"));
    // A size that cannot be read is 800x600.
    let rows = kitty_terminal.picture("AAAA", "image/png", 80, 7);
    assert_eq!((rows.len(), rows[0].as_str()), (23, "\x1b_Ga=T,f=100,q=2,C=1,c=60,r=23,i=7;AAAA\x1b\\"));
    assert_eq!(
        kitty_terminal.picture(JPEG, "image/jpeg", 3, 7),
        [format!("\x1b_Ga=T,f=100,q=2,C=1,c=1,r=1,i=7;{JPEG}\x1b\\")]
    );

    let iterm_terminal = display(None, &[("TERM_PROGRAM", "iTerm.app")]);
    let rows = iterm_terminal.picture(GIF, "image/gif", 80, 7);
    assert_eq!(rows.len(), 20);
    assert!(rows[..19].iter().all(String::is_empty));
    assert_eq!(rows[19], format!("\x1b[19A\x1b]1337;File=inline=1;width=60;height=auto:{GIF}\x07"));
    assert_eq!(
        iterm_terminal.picture(JPEG, "image/jpeg", 3, 7),
        [format!("\x1b]1337;File=inline=1;width=1;height=auto:{JPEG}\x07")]
    );

    let plain = display(None, &[]);
    assert_eq!(plain.picture(PNG, "image/png", 80, 7), ["[Image: [image/png] 1x1]"]);
    assert_eq!(plain.picture(GIF, "image/gif", 20, 7), ["[Image: [image/gif] 300x200]"]);
    assert_eq!(plain.picture("AAAA", "image/png", 80, 7), ["[Image: [image/png] 800x600]"]);
    // Bytes that are not base64 never reach the terminal.
    for terminal in [&kitty_terminal, &iterm_terminal] {
        assert_eq!(
            terminal.picture("\x1b]0;x\x07", "image/png", 80, 7),
            ["[Image: [image/png] 800x600]"]
        );
    }
}

// Review R1. A message's own words for its picture never move the cursor.
#[test]
fn a_hostile_mime_type_stays_on_one_plain_row() {
    for terminal in [display(None, &[]), display(None, &[("KITTY_WINDOW_ID", "1")])] {
        let rows = terminal.picture("not base64!", "image/png\nINJECTED\t\x1b[2J\u{9b}", 80, 7);
        assert_eq!(rows, ["[Image: [image/pngINJECTED[2J] 800x600]"]);
    }
}

// Review R3. Python's decoder skips line ends inside base64.
#[test]
fn wrapped_base64_still_states_its_size() {
    let wrapped = format!("{}\n{}\r\n", &PNG[..20], &PNG[20..]);
    assert_eq!(image_pixels(&wrapped, "image/png"), Some((1, 1)));
    // It is still not a payload either encoder will send.
    assert_eq!(
        display(None, &[("KITTY_WINDOW_ID", "1")]).picture(&wrapped, "image/png", 80, 7),
        ["[Image: [image/png] 1x1]"]
    );
}

#[test]
fn an_iterm_picture_after_a_cursor_move_is_written_unchanged() {
    let rows = display(None, &[("TERM_PROGRAM", "iTerm.app")]).picture(GIF, "image/gif", 80, 7);
    let rows: Vec<&str> = rows.iter().map(String::as_str).collect();
    let out = Screen::default().render(&rows, 24, false);
    assert!(out.contains(&format!("{}\x1b[?2026l", rows[19])), "{out:?}");
}
