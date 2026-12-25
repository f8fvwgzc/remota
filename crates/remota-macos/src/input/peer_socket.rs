//! Tells whether a process opened its end of a Unix socket itself.
//!
//! `LOCAL_PEERTOKEN` names the process that used the other end last, not the one that opened it or
//! wrote what is waiting to be read. A program can connect, write, and then exec another one, or
//! hand the socket to it. A socket that outlived an exec cannot be close-on-exec, and Rust opens
//! every socket close-on-exec, so the descriptor itself shows whether it was inherited.

use std::ffi::c_int;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::process;

/// `socket_fdinfo`, as `proc_pidfdinfo` fills it in for a Unix socket.
#[repr(C)]
struct SocketInfo {
    open_flags: u32,
    status: u32,
    file_and_node: [u64; 19],
    /// Identifies the socket system-wide.
    socket: u64,
    protocol: [u64; 11],
    kind: c_int,
    reserved: u32,
    /// `socket` of the other end.
    peer: u64,
    rest: [u64; 65],
}

const SOCKET_INFO_SIZE: usize = 792;
const _: () = assert!(size_of::<SocketInfo>() == SOCKET_INFO_SIZE);

const PROC_PIDFDSOCKETINFO: c_int = 3;
const PROC_FP_CLEXEC: u32 = 2;
const SOCKINFO_UN: c_int = 3;

/// Whether process `pid` holds the other end of `stream`, and only through descriptors that it
/// did not inherit.
pub fn opened_by(stream: &UnixStream, pid: u32) -> bool {
    let Ok(pid) = c_int::try_from(pid) else {
        return false;
    };
    let Some(peer) = c_int::try_from(process::id())
        .ok()
        .and_then(|own| socket_info(own, stream.as_raw_fd()))
        .map(|info| info.peer)
        .filter(|&peer| peer != 0)
    else {
        return false;
    };
    let mut ends = sockets(pid)
        .into_iter()
        .filter_map(|fd| socket_info(pid, fd))
        .filter(|info| info.socket == peer)
        .peekable();
    ends.peek().is_some() && ends.all(|info| info.status & PROC_FP_CLEXEC != 0)
}

/// `None` for anything but a Unix socket.
fn socket_info(pid: c_int, fd: RawFd) -> Option<SocketInfo> {
    let size = SOCKET_INFO_SIZE as c_int;
    // SAFETY: the struct is plain integers, for which zero is valid.
    let mut info: SocketInfo = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is valid for `size` bytes.
    let filled = unsafe {
        libc::proc_pidfdinfo(pid, fd, PROC_PIDFDSOCKETINFO, (&raw mut info).cast(), size)
    };
    (filled == size && info.kind == SOCKINFO_UN).then_some(info)
}

/// Every socket descriptor of a process. Empty when it cannot be read.
fn sockets(pid: c_int) -> Vec<RawFd> {
    let mut capacity = 64;
    loop {
        let mut list = vec![
            libc::proc_fdinfo {
                proc_fd: 0,
                proc_fdtype: 0
            };
            capacity
        ];
        let Ok(size) = c_int::try_from(size_of_val(&*list)) else {
            return Vec::new();
        };
        // SAFETY: `list` is valid for `size` bytes.
        let filled = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                list.as_mut_ptr().cast(),
                size,
            )
        };
        // A full list may have been cut short.
        if filled == size {
            capacity *= 2;
            continue;
        }
        list.truncate(usize::try_from(filled).unwrap_or(0) / size_of::<libc::proc_fdinfo>());
        return list
            .iter()
            .filter(|entry| entry.proc_fdtype == libc::PROX_FDTYPE_SOCKET as u32)
            .map(|entry| entry.proc_fd)
            .collect();
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::{FromRawFd, OwnedFd};

    use super::*;

    #[test]
    fn every_descriptor_must_be_close_on_exec() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        assert!(opened_by(&ours, process::id()));
        assert!(!opened_by(&ours, 1), "another process");

        let copy = theirs.try_clone().unwrap();
        assert!(opened_by(&ours, process::id()));
        // SAFETY: `dup` returns a new descriptor that nothing else owns.
        let inheritable = unsafe { OwnedFd::from_raw_fd(libc::dup(theirs.as_raw_fd())) };
        assert!(!opened_by(&ours, process::id()));
        drop((copy, theirs));
        assert!(!opened_by(&ours, process::id()));
        drop(inheritable);
        assert!(!opened_by(&ours, process::id()), "closed");
    }

    #[test]
    fn long_descriptor_lists_are_read_completely() {
        let pairs: Vec<_> = (0..90).map(|_| UnixStream::pair().unwrap()).collect();
        for (ours, _theirs) in &pairs {
            assert!(opened_by(ours, process::id()));
        }
    }
}
