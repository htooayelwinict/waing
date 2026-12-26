//! The program owns these streams for one RPC run. Keep the shared stdin
//! buffer across session reopen and restore descriptor flags on return.
use super::{Run, Session, serve};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use std::{
    io::{self, Write},
    os::fd::AsFd,
    sync::atomic::{AtomicBool, Ordering::SeqCst},
};

struct Nonblocking<F: AsFd>(F, OFlags);
impl<F: AsFd> Nonblocking<F> {
    fn new(fd: F) -> io::Result<Self> {
        let flags = fcntl_getfl(&fd)?;
        fcntl_setfl(&fd, flags | OFlags::NONBLOCK)?;
        Ok(Self(fd, flags))
    }
}
impl<F: AsFd> Drop for Nonblocking<F> {
    fn drop(&mut self) {
        let _ = fcntl_setfl(&self.0, self.1);
    }
}

struct Writer<'a>(&'a io::Stdout, &'a AtomicBool);
impl Write for Writer<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        loop {
            match rustix::io::write(self.0, bytes) {
                // Still deliver terminal frames to a responsive reader.
                Err(rustix::io::Errno::AGAIN) if !self.1.load(SeqCst) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                result => return Ok(result?),
            }
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Serve RPC on the program's stdin and stdout until EOF, close or signal.
pub fn run_rpc_stdio(app: &impl Session) -> io::Result<i32> {
    let input = Nonblocking::new(io::stdin())?;
    let output = Nonblocking::new(io::stdout())?;
    let run = Run::default();
    let writer = io::BufWriter::new(Writer(&output.0, &run.ending));
    serve(app, input.0.lock(), writer, &run)
}
