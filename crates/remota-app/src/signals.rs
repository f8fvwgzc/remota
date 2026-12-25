//! Turns Control-C and polite kill requests into a call on an ordinary thread.

use std::io::{self, PipeReader, Read};
use std::os::fd::{IntoRawFd, RawFd};
use std::sync::atomic::{AtomicI32, Ordering};

static PIPE: AtomicI32 = AtomicI32::new(-1);

/// Only async-signal-safe calls are allowed in here.
extern "C" fn forward(_: libc::c_int) {
    let pipe: RawFd = PIPE.load(Ordering::Relaxed);
    // SAFETY: writes one byte from a valid buffer; a bad descriptor only makes the call fail.
    unsafe { libc::write(pipe, [1_u8].as_ptr().cast(), 1) };
}

/// Runs `quit` once, on its own thread, when the process is asked to stop. Signals the parent
/// chose to ignore, as `nohup` does with SIGHUP, stay ignored.
pub fn on_quit(quit: impl FnOnce() + Send + 'static) -> io::Result<()> {
    let (reader, writer) = io::pipe()?;
    PIPE.store(writer.into_raw_fd(), Ordering::Relaxed);
    std::thread::Builder::new().spawn(move || wait(reader, quit))?;
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the structures are plain data, valid when zeroed, and `forward` is
        // async-signal-safe.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            libc::sigaction(signal, std::ptr::null(), &raw mut old);
            if old.sa_sigaction == libc::SIG_IGN {
                continue;
            }
            let mut new: libc::sigaction = std::mem::zeroed();
            new.sa_sigaction = forward as extern "C" fn(libc::c_int) as libc::sighandler_t;
            new.sa_flags = libc::SA_RESTART;
            if libc::sigaction(signal, &raw const new, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

fn wait(mut reader: PipeReader, quit: impl FnOnce()) {
    if reader.read_exact(&mut [0]).is_ok() {
        quit();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn a_kill_request_runs_the_callback() {
        let (sender, quit) = mpsc::channel();
        super::on_quit(move || sender.send(()).unwrap()).unwrap();
        // SAFETY: sends this process a signal that `on_quit` now handles.
        unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
        quit.recv_timeout(Duration::from_secs(5)).unwrap();
    }
}
