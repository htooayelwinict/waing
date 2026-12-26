//! Signals end a print, JSON or RPC run the way an abort request ends a turn:
//! the running turn is cancelled and reports how it ended. The process then
//! exits with 128 plus the signal number, as the interactive console does.
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::SeqCst};

/// Run `body` while watching for SIGINT, SIGTERM and SIGHUP. The first one
/// calls `stop` with its number, once, after the previous dispositions are
/// back, so a second signal ends the process at once. Returns the number of
/// the signal that arrived, if any.
#[cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
pub(super) fn guard<T>(stop: &(dyn Fn(i32) + Sync), body: impl FnOnce() -> T) -> (T, Option<i32>) {
    const SIGINT: i32 = 2;
    let done = AtomicBool::new(false);
    let caught = AtomicI32::new(0);
    let result = std::thread::scope(|scope| {
        let signals = crate::terminal::Signals::catch();
        let (done, caught) = (&done, &caught);
        scope.spawn(move || {
            loop {
                let number = if signals.interrupted() {
                    Some(SIGINT)
                } else {
                    signals.ending()
                };
                if let Some(number) = number {
                    caught.store(number, SeqCst);
                    drop(signals);
                    stop(number);
                    return;
                }
                if done.load(SeqCst) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        });
        // Set even when `body` panics, so the watcher returns and the
        // scope can pass the panic on.
        struct Done<'a>(&'a AtomicBool);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.store(true, SeqCst)
            }
        }
        let _done = Done(done);
        body()
    });
    let number = caught.load(SeqCst);
    (result, (number != 0).then_some(number))
}

#[cfg(not(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
)))]
pub(super) fn guard<T>(_: &(dyn Fn(i32) + Sync), body: impl FnOnce() -> T) -> (T, Option<i32>) {
    (body(), None)
}
