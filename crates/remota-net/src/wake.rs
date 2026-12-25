//! Lets another thread interrupt a thread that waits for a descriptor.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::net::UnixStream;

/// Blocks until `fd` has something to read (true), or the peer of `wake` is dropped (false).
pub fn wait_readable(fd: BorrowedFd<'_>, wake: &UnixStream) -> io::Result<bool> {
    let interest = |fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let mut fds = [interest(wake.as_raw_fd()), interest(fd.as_raw_fd())];
    loop {
        // SAFETY: `fds` is a valid array of the given length, and both descriptors are borrowed
        // for the whole call.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if ready >= 0 {
            return Ok(fds[0].revents == 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}
