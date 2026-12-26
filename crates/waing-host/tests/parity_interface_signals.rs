#![cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
//! Signals are process-wide, so one test in its own binary owns them.
#[path = "parity_interface_support/mod.rs"]
mod support;
use std::{ffi::c_int, mem::MaybeUninit};
use support::*;

unsafe extern "C" {
    fn raise(signal: c_int) -> c_int;
    fn signal(signal: c_int, handler: usize) -> usize;
    fn sigaction(signal: c_int, new: *const Action, old: *mut Action) -> c_int;
}
const HUP: c_int = 1;
const INT: c_int = 2;
const TERM: c_int = 15;
fn send(signal: c_int) {
    // SAFETY: the session under test has installed a handler for this signal.
    assert_eq!(unsafe { raise(signal) }, 0);
}

// Darwin has a 32-bit mask. On Linux the kernel uses only 64 bits of
// libc's 1024-bit mask. The rest and the restorer may contain unspecified
// bytes, so keep them opaque even when copying a disposition back to libc.
#[repr(C)]
struct Action {
    handler: usize,
    #[cfg(target_os = "macos")]
    mask: u32,
    #[cfg(target_os = "linux")]
    mask: u64,
    #[cfg(target_os = "linux")]
    unused: [MaybeUninit<u64>; 15],
    flags: c_int,
    #[cfg(target_os = "linux")]
    restorer: MaybeUninit<usize>,
}

impl Action {
    fn effective(&self) -> (usize, u64, c_int) {
        (self.handler, self.mask.into(), self.flags)
    }
}

fn disposition(signal: c_int) -> Action {
    let mut action = MaybeUninit::<Action>::zeroed();
    // SAFETY: Action matches sigaction on the supported 64-bit platforms.
    // A successful query initializes the handler, mask bits and flags.
    unsafe {
        assert_eq!(sigaction(signal, std::ptr::null(), action.as_mut_ptr()), 0);
        action.assume_init()
    }
}
extern "C" fn host(_: c_int) {}

#[test]
fn signals_abort_or_end_the_session_and_always_restore() {
    // Ctrl-C during a turn aborts it. A later pair exits from the idle prompt.
    let end = session(|p, _, _, _| {
        p.press("hold\r");
        p.expect("Working");
        send(INT);
        p.expect("Operation aborted");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        send(INT);
        p.expect("Press Ctrl-C again to exit");
        send(INT);
    });
    assert_eq!(end.code.unwrap(), 0);
    assert!(end.restored);

    for (signal, code) in [(TERM, 143), (HUP, 129)] {
        let end = session(|p, _, _, _| {
            p.press("hold\r");
            p.expect("Working");
            send(signal);
        });
        assert_eq!(end.code.unwrap(), code);
        assert!(end.restored);
        assert!(end.app.log.lock().unwrap().contains(&"cancelled".into()));
    }

    // A panel dismissed by a signal does not swallow the request to end.
    let end = session(|p, _, _, _| {
        p.press("/bots\r");
        p.expect("> List");
        send(TERM);
    });
    assert_eq!(end.code.unwrap(), 143);

    // A signal that arrives while the session is already leaving still counts.
    let (mut app, _release) = App::new();
    app.lookup = Some(|_| {
        send(TERM);
        Err(waing_host::automation::SessionError)
    });
    let end = attend(app, |p, _, _| p.press("/bots\r/exit\r"));
    assert_eq!(end.code.unwrap(), 143);

    // A host's own handler comes back with the flags it was installed with.
    // SAFETY: the handler does nothing.
    unsafe { signal(TERM, host as *const () as usize) };
    let mut action = disposition(TERM);
    assert_eq!(action.handler, host as *const () as usize);
    action.mask |= 1 << (HUP - 1);
    const SA_NODEFER: c_int = if cfg!(target_os = "macos") {
        0x10
    } else {
        0x4000_0000
    };
    action.flags |= SA_NODEFER;
    // SAFETY: a valid disposition with HUP masked and one more flag.
    assert_eq!(unsafe { sigaction(TERM, &action, std::ptr::null_mut()) }, 0);
    let before = disposition(TERM).effective();
    assert_eq!(before, action.effective());
    let end = session(|p, _, _, _| p.press("/exit\r"));
    assert_eq!(end.code.unwrap(), 0);
    assert!(end.restored);
    assert_eq!(disposition(TERM).effective(), before);
    // SAFETY: puts the default action back.
    unsafe { signal(TERM, 0) };

    for n in [HUP, INT, TERM] {
        // SAFETY: reading the disposition by reinstalling the default.
        assert_eq!(unsafe { signal(n, 0) }, 0, "signal {n} was not restored");
    }
}
