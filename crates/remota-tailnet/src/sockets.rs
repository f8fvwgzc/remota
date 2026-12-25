//! Kernel tables: which process owns a loopback TCP connection, and who that process is.
//!
//! The layouts are those of macOS's `struct xtcpcb64`, `struct socket_fdinfo` and `struct
//! kinfo_proc`, which `libc` does not declare. They are read as bytes with every access checked.

use std::ffi::{CStr, OsStr};
use std::mem::size_of;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;

use libc::{c_int, proc_fdinfo};

use crate::code_signature;
use crate::proxy_peer::SocketLookup;

fn field<const N: usize>(data: &[u8], offset: usize) -> Option<[u8; N]> {
    data.get(offset..)?.first_chunk().copied()
}

fn native_u32(data: &[u8], offset: usize) -> Option<u32> {
    field(data, offset).map(u32::from_ne_bytes)
}

fn port(data: &[u8], offset: usize) -> Option<u16> {
    field(data, offset).map(u16::from_be_bytes)
}

fn is_loopback_v4(data: &[u8], offset: usize) -> bool {
    field(data, offset) == Some([127, 0, 0, 1])
}

/// `::1` or `::ffff:127.0.0.1`.
fn is_loopback_v6(data: &[u8], offset: usize) -> bool {
    field(data, offset)
        .map(std::net::Ipv6Addr::from)
        .is_some_and(|address| {
            address.is_loopback() || address.to_ipv4_mapped() == Some(std::net::Ipv4Addr::LOCALHOST)
        })
}

/// Where one kind of record keeps the two addresses of a connection.
struct AddressLayout {
    version_flags: usize,
    local_v4: usize,
    foreign_v4: usize,
    local_v6: usize,
    foreign_v6: usize,
}

impl AddressLayout {
    fn is_loopback(&self, record: &[u8]) -> bool {
        const IPV4: u8 = 0x1;
        const IPV6: u8 = 0x2;
        let Some([flags]) = field(record, self.version_flags) else {
            return false;
        };
        if flags & IPV4 != 0 {
            is_loopback_v4(record, self.local_v4) && is_loopback_v4(record, self.foreign_v4)
        } else {
            flags & IPV6 != 0
                && is_loopback_v6(record, self.local_v6)
                && is_loopback_v6(record, self.foreign_v6)
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The TCP connection table

const TCP_ESTABLISHED: u32 = 4;
const PCB_HEADER_MIN: usize = 24;
const PCB_RECORD_MIN: usize = 472;
const PCB_FOREIGN_PORT: usize = 20;
const PCB_LOCAL_PORT: usize = 22;
const PCB_OWNER: usize = 252;
const PCB_STATE: usize = 292;
const PCB_ADDRESSES: AddressLayout = AddressLayout {
    version_flags: 96,
    local_v4: 128,
    foreign_v4: 112,
    local_v6: 116,
    foreign_v6: 100,
};

pub(crate) fn lookup_loopback_client(client_port: u16, server_port: u16) -> SocketLookup {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    match read_table(c"net.inet.tcp.pcblist64") {
        Some(table) => find_loopback_client(&table, uid, client_port, server_port),
        None => SocketLookup::Unavailable,
    }
}

fn read_table(name: &CStr) -> Option<Vec<u8>> {
    let mut size = 0;
    // SAFETY: a null buffer asks only for the size, which is written to a live local.
    let sized = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            ptr::null_mut(),
            &mut size,
            ptr::null_mut(),
            0,
        )
    } == 0;
    if !sized || size <= 48 {
        return None;
    }
    let mut table = vec![0u8; size + size / 2];
    let mut len = table.len();
    // SAFETY: `table` is writable for `len` bytes, and `len` is updated to what was written.
    let read = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            table.as_mut_ptr().cast(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    } == 0;
    if !read || len <= 48 {
        return None;
    }
    table.truncate(len);
    Some(table)
}

fn find_loopback_client(
    table: &[u8],
    own_uid: u32,
    client_port: u16,
    server_port: u16,
) -> SocketLookup {
    let Some(header) = native_u32(table, 0).map(|len| len as usize) else {
        return SocketLookup::Unavailable;
    };
    if header < PCB_HEADER_MIN || header >= table.len() {
        return SocketLookup::Unavailable;
    }
    let mut rest = &table[header..];
    let mut server_established = false;
    let mut saw_other_user = false;
    while rest.len() >= PCB_HEADER_MIN {
        let Some(len) = native_u32(rest, 0).map(|len| len as usize) else {
            break;
        };
        // The table ends with a short trailer.
        if len <= PCB_HEADER_MIN || len > rest.len() {
            break;
        }
        let (record, next) = rest.split_at(len);
        rest = next;
        let (Some(owner), Some(state)) =
            (native_u32(record, PCB_OWNER), native_u32(record, PCB_STATE))
        else {
            continue;
        };
        if len < PCB_RECORD_MIN {
            continue;
        }
        saw_other_user |= owner != own_uid;
        if state != TCP_ESTABLISHED || !PCB_ADDRESSES.is_loopback(record) {
            continue;
        }
        let ports = (port(record, PCB_LOCAL_PORT), port(record, PCB_FOREIGN_PORT));
        if ports == (Some(client_port), Some(server_port)) {
            return SocketLookup::Found(owner);
        }
        server_established |= ports == (Some(server_port), Some(client_port));
    }
    // Seeing nobody else's sockets at all means the kernel is hiding them, not that there are none.
    if server_established && !saw_other_user {
        SocketLookup::RestrictedServerEstablished
    } else {
        SocketLookup::NotFound
    }
}

// ---------------------------------------------------------------------------------------------
// Open sockets per process

const PROC_PIDFDSOCKETINFO: c_int = 3;
const SOCKET_INFO_SIZE: usize = 792;
const SOCKET_KIND: usize = 256;
const SOCKET_KIND_TCP: u32 = 2;
const SOCKET_FOREIGN_PORT: usize = 264;
const SOCKET_LOCAL_PORT: usize = 268;
const SOCKET_STATE: usize = 344;
const SOCKET_ADDRESSES: AddressLayout = AddressLayout {
    version_flags: 288,
    local_v4: 324,
    foreign_v4: 308,
    local_v6: 312,
    foreign_v6: 296,
};

/// Only processes of this user can be inspected without privileges, hence the name.
pub(crate) fn same_user_client_pid(client_port: u16, server_port: u16) -> Option<i32> {
    all_pids().into_iter().filter(|pid| *pid > 0).find(|pid| {
        open_sockets(*pid).into_iter().any(|fd| {
            socket_info(*pid, fd)
                .is_some_and(|info| is_loopback_client(&info, client_port, server_port))
        })
    })
}

fn is_loopback_client(info: &[u8], client_port: u16, server_port: u16) -> bool {
    native_u32(info, SOCKET_KIND) == Some(SOCKET_KIND_TCP)
        && native_u32(info, SOCKET_STATE) == Some(TCP_ESTABLISHED)
        && port(info, SOCKET_LOCAL_PORT) == Some(client_port)
        && port(info, SOCKET_FOREIGN_PORT) == Some(server_port)
        && SOCKET_ADDRESSES.is_loopback(info)
}

fn byte_len<T>(items: &[T]) -> c_int {
    c_int::try_from(size_of_val(items)).unwrap_or(c_int::MAX)
}

fn all_pids() -> Vec<i32> {
    // SAFETY: a null buffer asks only for an estimate of the count.
    let estimate = unsafe { libc::proc_listallpids(ptr::null_mut(), 0) };
    let mut pids = vec![0i32; usize::try_from(estimate).unwrap_or(0) * 2];
    if pids.is_empty() {
        return pids;
    }
    // SAFETY: the buffer is writable for the byte length passed.
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), byte_len(&pids)) };
    pids.truncate(usize::try_from(count).unwrap_or(0));
    pids
}

fn open_sockets(pid: i32) -> Vec<i32> {
    // SAFETY: a null buffer asks only for the byte size needed.
    let needed = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, ptr::null_mut(), 0) };
    let count = usize::try_from(needed).unwrap_or(0) / size_of::<proc_fdinfo>();
    let mut fds = vec![
        proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0
        };
        count
    ];
    if fds.is_empty() {
        return vec![];
    }
    // SAFETY: the buffer is writable for the byte length passed, and any bytes are valid integers.
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast(),
            byte_len(&fds),
        )
    };
    fds.truncate(usize::try_from(read).unwrap_or(0) / size_of::<proc_fdinfo>());
    let is_socket =
        |fd: &proc_fdinfo| i64::from(fd.proc_fdtype) == i64::from(libc::PROX_FDTYPE_SOCKET);
    fds.iter()
        .filter(|fd| is_socket(fd))
        .map(|fd| fd.proc_fd)
        .collect()
}

fn socket_info(pid: i32, fd: i32) -> Option<[u8; SOCKET_INFO_SIZE]> {
    let mut info = [0u8; SOCKET_INFO_SIZE];
    // SAFETY: the buffer is writable for the byte length passed.
    let read = unsafe {
        libc::proc_pidfdinfo(
            pid,
            fd,
            PROC_PIDFDSOCKETINFO,
            info.as_mut_ptr().cast(),
            byte_len(&info),
        )
    };
    (usize::try_from(read) == Ok(SOCKET_INFO_SIZE)).then_some(info)
}

// ---------------------------------------------------------------------------------------------
// Process identity

const PROCESS_RECORD_SIZE: usize = 648;
const PROCESS_PID: usize = 40;
const PROCESS_UID: usize = 420;

fn process_table(query: &[c_int]) -> Option<Vec<u8>> {
    let mut mib = [&[libc::CTL_KERN, libc::KERN_PROC], query].concat();
    let mib_len = mib.len() as u32;
    let mut size = 0;
    // SAFETY: `mib` holds `mib_len` integers; a null buffer asks only for the size.
    let sized = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib_len,
            ptr::null_mut(),
            &mut size,
            ptr::null_mut(),
            0,
        )
    } == 0;
    if !sized || size == 0 {
        return None;
    }
    // Processes may start between the two calls.
    let mut table = vec![0u8; size + 32 * PROCESS_RECORD_SIZE];
    let mut len = table.len();
    // SAFETY: as above, with `table` writable for `len` bytes.
    let read = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib_len,
            table.as_mut_ptr().cast(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    } == 0;
    table.truncate(len);
    read.then_some(table)
}

/// The effective user id of a running process.
fn process_uid(pid: i32) -> Option<u32> {
    let record = process_table(&[libc::KERN_PROC_PID, pid])?;
    (record.len() == PROCESS_RECORD_SIZE).then(|| native_u32(&record, PROCESS_UID))?
}

fn process_path(pid: i32) -> Option<PathBuf> {
    let mut path = vec![0u8; libc::MAXPATHLEN as usize * 4];
    // SAFETY: the buffer is writable for the length passed.
    let len = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    let path = path.get(..usize::try_from(len).ok().filter(|len| *len > 0)?)?;
    Some(OsStr::from_bytes(path).into())
}

fn file_name(path: &Path) -> &[u8] {
    path.file_name().unwrap_or_default().as_bytes()
}

fn is_signed_tailscale_at(pid: i32, path: &Path) -> bool {
    let name = file_name(path);
    let named_tailscale =
        name == b"tailscaled" || name == b"IPNExtension" || name.starts_with(b"io.tailscale.ipn");
    named_tailscale && code_signature::is_tailscale_process(pid)
}

pub(crate) fn is_signed_tailscale(pid: i32) -> bool {
    process_path(pid).is_some_and(|path| is_signed_tailscale_at(pid, &path))
}

pub(crate) fn is_trusted_tailscale(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let Some(path) = process_path(pid) else {
        return false;
    };
    is_signed_tailscale_at(pid, &path)
        || (file_name(&path) == b"tailscaled" && process_uid(pid) == Some(0))
}

pub(crate) fn has_root_tailscale_daemon() -> bool {
    let Some(table) = process_table(&[libc::KERN_PROC_ALL]) else {
        return false;
    };
    let (records, _) = table.as_chunks::<PROCESS_RECORD_SIZE>();
    records
        .iter()
        .filter(|record| native_u32(*record, PROCESS_UID) == Some(0))
        .filter_map(|record| native_u32(record, PROCESS_PID)?.try_into().ok())
        .any(is_trusted_tailscale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy)]
    struct Record {
        uid: u32,
        local: u16,
        foreign: u16,
        state: u32,
        address: [u8; 4],
    }

    const CLIENT: Record = Record {
        uid: 501,
        local: 62008,
        foreign: 17581,
        state: TCP_ESTABLISHED,
        address: [127, 0, 0, 1],
    };
    const SERVER: Record = Record {
        local: 17581,
        foreign: 62008,
        ..CLIENT
    };

    fn put(data: &mut [u8], offset: usize, bytes: &[u8]) {
        data[offset..offset + bytes.len()].copy_from_slice(bytes);
    }

    fn table(records: &[Record]) -> Vec<u8> {
        let mut table = vec![0u8; PCB_HEADER_MIN];
        put(&mut table, 0, &(PCB_HEADER_MIN as u32).to_ne_bytes());
        for record in records {
            let mut data = vec![0u8; PCB_RECORD_MIN];
            put(&mut data, 0, &(PCB_RECORD_MIN as u32).to_ne_bytes());
            put(&mut data, PCB_OWNER, &record.uid.to_ne_bytes());
            put(&mut data, PCB_STATE, &record.state.to_ne_bytes());
            put(&mut data, PCB_LOCAL_PORT, &record.local.to_be_bytes());
            put(&mut data, PCB_FOREIGN_PORT, &record.foreign.to_be_bytes());
            put(&mut data, PCB_ADDRESSES.version_flags, &[1]);
            put(&mut data, PCB_ADDRESSES.local_v4, &record.address);
            put(&mut data, PCB_ADDRESSES.foreign_v4, &[127, 0, 0, 1]);
            table.extend(data);
        }
        let trailer = table[..PCB_HEADER_MIN].to_vec();
        table.extend(trailer);
        table
    }

    fn find(records: &[Record]) -> SocketLookup {
        find_loopback_client(&table(records), 501, 62008, 17581)
    }

    #[test]
    fn finds_the_owner_of_the_client_end() {
        assert_eq!(find(&[SERVER, CLIENT]), SocketLookup::Found(501));
        assert_eq!(find(&[Record { uid: 0, ..CLIENT }]), SocketLookup::Found(0));
        for other in [
            Record { state: 5, ..CLIENT },
            Record {
                local: 62009,
                ..CLIENT
            },
            Record {
                address: [192, 168, 1, 2],
                ..CLIENT
            },
        ] {
            assert_eq!(find(&[other]), SocketLookup::NotFound);
        }
    }

    #[test]
    fn a_table_with_only_our_sockets_is_restricted() {
        assert_eq!(find(&[SERVER]), SocketLookup::RestrictedServerEstablished);
        let someone_else = Record {
            uid: 0,
            local: 22,
            foreign: 1,
            ..CLIENT
        };
        assert_eq!(find(&[SERVER, someone_else]), SocketLookup::NotFound);
        assert_eq!(find(&[]), SocketLookup::NotFound);
    }

    #[test]
    fn damaged_tables_never_panic() {
        let good = table(&[SERVER, CLIENT]);
        for len in 0..good.len() {
            let _ = find_loopback_client(&good[..len], 501, 62008, 17581);
        }
        for header in [0u32, 23, u32::MAX] {
            let mut bad = good.clone();
            put(&mut bad, 0, &header.to_ne_bytes());
            assert_eq!(
                find_loopback_client(&bad, 501, 62008, 17581),
                SocketLookup::Unavailable
            );
        }
        assert_eq!(
            find_loopback_client(&[], 501, 62008, 17581),
            SocketLookup::Unavailable
        );
    }

    #[test]
    fn ipv6_loopback_includes_the_mapped_form() {
        let mapped = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 127, 0, 0, 1];
        let mut one = [0u8; 16];
        one[15] = 1;
        assert!(is_loopback_v6(&mapped, 0) && is_loopback_v6(&one, 0));
        assert!(!is_loopback_v6(&[0; 16], 0) && !is_loopback_v6(&one, 1));
    }

    #[test]
    fn process_records_describe_this_process() {
        let pid = std::process::id() as i32;
        // SAFETY: geteuid has no preconditions and cannot fail.
        assert_eq!(process_uid(pid), Some(unsafe { libc::geteuid() }));
        assert_eq!(process_uid(1), Some(0));
        assert_eq!(process_uid(i32::MAX), None);
        assert_eq!(process_path(pid).unwrap(), std::env::current_exe().unwrap());
        assert!(all_pids().contains(&pid));
        assert!(
            !is_trusted_tailscale(pid) && !is_trusted_tailscale(0) && !is_trusted_tailscale(-5)
        );
        assert!(!is_trusted_tailscale(1));
    }
}
