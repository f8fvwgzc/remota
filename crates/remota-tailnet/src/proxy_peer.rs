//! Decides whether a loopback connection really comes from Tailscale's Serve proxy.
//!
//! Requests from the tailnet reach us over loopback, vouched for only by headers any local program
//! could forge. So the process at the other end of the socket must be a signed Tailscale build, or
//! root's `tailscaled`. Every doubt is answered with "no".

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::process::{self, Limits};
use crate::sockets;

/// What the kernel's TCP table says about the client end of a loopback connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SocketLookup {
    Unavailable,
    NotFound,
    /// Only our own sockets are listed (newer macOS hides the others), and our end is established.
    RestrictedServerEstablished,
    /// The user id that owns the client socket.
    Found(u32),
}

/// The questions asked about a connection, so the decision can be tested without one.
pub(crate) trait ProxyProbe {
    fn socket(&self) -> SocketLookup;
    /// The client process, when it runs as this user.
    fn same_user_pid(&self) -> Option<i32>;
    fn is_signed_tailscale(&self, pid: i32) -> bool;
    /// Signed Tailscale, or a root-owned `tailscaled` (Homebrew builds are not signed).
    fn is_trusted_tailscale(&self, pid: i32) -> bool;
    fn has_root_daemon(&self) -> bool;
    /// `None` when netstat cannot be used.
    fn netstat(&self) -> Option<String>;
}

pub(crate) fn evaluate(
    probe: &dyn ProxyProbe,
    client_port: u16,
    server_port: u16,
    current_uid: u32,
) -> bool {
    let same_user_is_tailscale = || {
        probe
            .same_user_pid()
            .map(|pid| probe.is_signed_tailscale(pid))
    };
    let netstat_is_tailscale = |output: &str| {
        netstat_client_pid(output, client_port, server_port)
            .is_some_and(|pid| probe.is_trusted_tailscale(pid))
    };
    match probe.socket() {
        SocketLookup::Found(0) => probe.has_root_daemon(),
        SocketLookup::Found(uid) if uid == current_uid => same_user_is_tailscale().unwrap_or(false),
        SocketLookup::Found(_) | SocketLookup::NotFound => false,
        SocketLookup::RestrictedServerEstablished => {
            if let Some(answer) = same_user_is_tailscale() {
                return answer;
            }
            if let Some(output) = probe.netstat() {
                return netstat_is_tailscale(&output);
            }
            // The client is another user's process we cannot name. Accept it only if a root
            // Tailscale daemon runs and the connection survived the checks, so its port cannot
            // have been taken over in between.
            let still_established = || probe.socket() == SocketLookup::RestrictedServerEstablished;
            if !probe.has_root_daemon() || !still_established() {
                return false;
            }
            same_user_is_tailscale().unwrap_or_else(still_established)
        }
        SocketLookup::Unavailable => same_user_is_tailscale().unwrap_or_else(|| {
            probe
                .netstat()
                .is_some_and(|output| netstat_is_tailscale(&output))
        }),
    }
}

struct SystemProbe {
    client_port: u16,
    server_port: u16,
}

impl ProxyProbe for SystemProbe {
    fn socket(&self) -> SocketLookup {
        sockets::lookup_loopback_client(self.client_port, self.server_port)
    }

    fn same_user_pid(&self) -> Option<i32> {
        sockets::same_user_client_pid(self.client_port, self.server_port)
    }

    fn is_signed_tailscale(&self, pid: i32) -> bool {
        sockets::is_signed_tailscale(pid)
    }

    fn is_trusted_tailscale(&self, pid: i32) -> bool {
        sockets::is_trusted_tailscale(pid)
    }

    fn has_root_daemon(&self) -> bool {
        sockets::has_root_tailscale_daemon()
    }

    fn netstat(&self) -> Option<String> {
        run_netstat()
    }
}

/// True only when the client at `client_port` of a loopback connection to `server_port` is
/// Tailscale itself.
pub fn is_trusted_loopback_proxy(client_ip: &str, client_port: u16, server_port: u16) -> bool {
    if client_port == 0 || server_port == 0 || !is_loopback_ip(client_ip) {
        return false;
    }
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    evaluate(
        &SystemProbe {
            client_port,
            server_port,
        },
        client_port,
        server_port,
        uid,
    )
}

fn is_loopback_ip(ip: &str) -> bool {
    let address = ip.split('%').find(|part| !part.is_empty()).unwrap_or(ip);
    matches!(address, "127.0.0.1" | "::1") || address.eq_ignore_ascii_case("::ffff:127.0.0.1")
}

fn run_netstat() -> Option<String> {
    /// macOS 27 lets an unprivileged netstat run but print nothing; once seen, stop asking.
    static PRINTS_NOTHING: AtomicBool = AtomicBool::new(false);
    if PRINTS_NOTHING.load(Ordering::Relaxed) {
        return None;
    }
    let mut command = std::process::Command::new("/usr/sbin/netstat");
    command.args(["-anv", "-p", "tcp"]);
    let limits = Limits {
        timeout: Some(Duration::from_secs(2)),
        ..Limits::NONE
    };
    let output = process::run(&mut command, limits)
        .ok()
        .filter(|output| output.status == 0)?;
    if output.stdout.is_empty() {
        PRINTS_NOTHING.store(true, Ordering::Relaxed);
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

/// Finds the process behind an established loopback connection in `netstat -anv -p tcp` output.
///
/// The process name may itself contain spaces, so the pid column is located from the right.
fn netstat_client_pid(output: &str, client_port: u16, server_port: u16) -> Option<i32> {
    if client_port == 0 || server_port == 0 {
        return None;
    }
    let mut lines = output
        .lines()
        .map(|line| line.split([' ', '\t']).filter(|c| !c.is_empty()).collect());
    let columns_after_pid = lines.by_ref().find_map(|header: Vec<&str>| {
        let pid = header
            .iter()
            .position(|c| matches!(*c, "process:pid" | "pid"))?;
        (header.first() == Some(&"Proto")).then(|| header.len() - 1 - pid)
    })?;
    lines.find_map(|columns| {
        let [proto, _, _, local, foreign, "ESTABLISHED", rest @ ..] = columns.as_slice() else {
            return None;
        };
        let matches = matches!(*proto, "tcp4" | "tcp6" | "tcp46")
            && is_loopback_endpoint(local, client_port)
            && is_loopback_endpoint(foreign, server_port);
        // Four traffic counters come between the state and the process.
        let process = rest
            .get(4..rest.len().checked_sub(columns_after_pid)?)?
            .last()?;
        if !matches { None } else { process_pid(process) }
    })
}

/// `127.0.0.1.17581`: netstat separates the port with a dot.
fn is_loopback_endpoint(endpoint: &str, port: u16) -> bool {
    endpoint.rsplit_once('.').is_some_and(|(host, text)| {
        text.parse() == Ok(port)
            && matches!(
                host.to_ascii_lowercase().as_str(),
                "127.0.0.1" | "::1" | "::ffff:127.0.0.1" | "::ffff:7f00:1"
            )
    })
}

/// The number at the end of `name:123`, or a bare `123`.
fn process_pid(column: &str) -> Option<i32> {
    let digits = column.rsplit(':').next()?;
    let pid = digits
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| digits.parse().ok())??;
    (pid > 0).then_some(pid)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::process::{Command, Stdio};

    use super::*;

    const SAMPLE: &str = "\
Active Internet connections (including servers)
Proto Recv-Q Send-Q  Local Address          Foreign Address        (state)          rxbytes      txbytes  rhiwat  shiwat          process:pid    state
tcp4       0      0  127.0.0.1.17581        127.0.0.1.62008        ESTABLISHED      1823038       677675  367618  171564           Remota:14408  00102
tcp4       0      0  127.0.0.1.62008        127.0.0.1.17581        ESTABLISHED      1490082       877927  296640  146988 io.tailscale.ipn:892    00182
tcp4       0      0  127.0.0.1.62009        127.0.0.1.17581        FIN_WAIT_2             0            0  131072  131072 io.tailscale.ipn:892    00182
tcp4       0      0  127.0.0.1.62010        127.0.0.1.17581        TIME_WAIT              0            0  131072  131072 io.tailscale.ipn:892    00182
tcp4       0      0  192.168.3.4.62011      127.0.0.1.17581        ESTABLISHED            0            0  131072  131072 io.tailscale.ipn:892    00182
tcp6       0      0  ::1.62012              ::1.17581              ESTABLISHED            0            0  131072  131072       tailscaled:901    00182
tcp4       0      0  127.0.0.1.62013        127.0.0.1.17581        ESTABLISHED            0            0  131072  131072              902          00182
tcp4       0      0  127.0.0.1.62014        127.0.0.1.17581        ESTABLISHED            0            0  131072  131072     bad:892 x:35722       00182
tcp4       0      0  127.0.0.1.62015        127.0.0.1.17581        ESTABLISHED            0            0  131072  131072     bad:892 x :35723      00182
";

    const MACOS_27_SAMPLE: &str = "\
Active Internet connections (including servers)
Proto Recv-Q Send-Q  Local Address          Foreign Address        (state)          rxbytes      txbytes  rhiwat  shiwat          process:pid    state  options           gencnt    flags   flags1 usecnt rtncnt fltrs
tcp4       0      0  127.0.0.1.62016        127.0.0.1.17581        ESTABLISHED          780           78  408000  146988       bad:892 x:35724  00102 00000104 000000000a104a43 00000081 01000800      2      0 000000
";

    #[test]
    fn netstat_yields_the_pid_of_established_loopback_clients_only() {
        let pid = |port| netstat_client_pid(SAMPLE, port, 17581);
        for (port, expected) in [
            (62008, 892),
            (62012, 901),
            (62013, 902),
            (62014, 35722),
            (62015, 35723),
        ] {
            assert_eq!(pid(port), Some(expected), "{port}");
        }
        for port in [62009, 62010, 62011, 62099, 0] {
            assert_eq!(pid(port), None, "{port}");
        }
        assert_eq!(
            netstat_client_pid(MACOS_27_SAMPLE, 62016, 17581),
            Some(35724)
        );
        assert_eq!(netstat_client_pid("", 62008, 17581), None);
        assert_eq!(
            netstat_client_pid("Proto pid\ntcp4 0 0 a b ESTABLISHED", 1, 2),
            None
        );
    }

    #[test]
    fn only_loopback_text_forms_count() {
        for ip in ["127.0.0.1", "::1", "::FFFF:127.0.0.1", "::1%lo0"] {
            assert!(is_loopback_ip(ip), "{ip}");
        }
        for ip in ["127.0.0.2", "localhost", "", "192.168.1.20", "100.64.0.1"] {
            assert!(!is_loopback_ip(ip), "{ip}");
        }
    }

    #[test]
    fn unowned_sockets_fail_closed() {
        assert!(!is_trusted_loopback_proxy("127.0.0.1", 65431, 65432));
        assert!(!is_trusted_loopback_proxy("192.168.1.20", 62008, 17581));
        assert!(!is_trusted_loopback_proxy("127.0.0.1", 0, 17581));
        assert!(!is_trusted_loopback_proxy("127.0.0.1", 62008, 0));
    }

    #[test]
    fn real_connections_from_this_user_are_refused_while_open_and_after() {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let server_port = server.local_addr().unwrap().port();
        let trusted = |port| is_trusted_loopback_proxy("127.0.0.1", port, server_port);

        let client = TcpStream::connect(server.local_addr().unwrap()).unwrap();
        let (_accepted, peer) = server.accept().unwrap();
        assert!(!trusted(peer.port()));
        // The lookups themselves work here: they name this very process as the client.
        let own_pid = std::process::id() as i32;
        assert_eq!(
            sockets::same_user_client_pid(peer.port(), server_port),
            Some(own_pid)
        );
        assert!(matches!(
            sockets::lookup_loopback_client(peer.port(), server_port),
            SocketLookup::Found(_) | SocketLookup::RestrictedServerEstablished
        ));
        drop(client);
        assert!(!trusted(peer.port()));

        let mut child = Command::new("/usr/bin/curl")
            .args([
                "-q",
                "-sS",
                "--max-time",
                "5",
                "--noproxy",
                "*",
                "-H",
                "X-Forwarded-For: 100.64.0.1",
            ])
            .arg(format!("http://127.0.0.1:{server_port}/"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let (accepted, peer) = server.accept().unwrap();
        assert_eq!(
            sockets::same_user_client_pid(peer.port(), server_port),
            Some(child.id() as i32)
        );
        assert!(!trusted(peer.port()));
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(
            sockets::lookup_loopback_client(peer.port(), server_port),
            SocketLookup::NotFound
        );
        assert!(!trusted(peer.port()));
        drop(accepted);
    }

    /// Answers every question from a script; pids 4242 and 4243 stand for Tailscale and a stranger.
    struct Fake {
        sockets: Vec<SocketLookup>,
        calls: Cell<usize>,
        same_user: Option<i32>,
        root_daemon: bool,
        netstat: Option<&'static str>,
        netstat_trusted: bool,
    }

    impl Fake {
        fn new(sockets: &[SocketLookup]) -> Self {
            Self {
                sockets: sockets.to_vec(),
                calls: Cell::new(0),
                same_user: None,
                root_daemon: false,
                netstat: None,
                netstat_trusted: false,
            }
        }

        fn trusted(&self) -> bool {
            evaluate(self, 62008, 17581, 501)
        }
    }

    impl ProxyProbe for Fake {
        fn socket(&self) -> SocketLookup {
            let call = self.calls.replace(self.calls.get() + 1);
            self.sockets[call.min(self.sockets.len() - 1)]
        }
        fn same_user_pid(&self) -> Option<i32> {
            self.same_user
        }
        fn is_signed_tailscale(&self, pid: i32) -> bool {
            pid == 4242
        }
        fn is_trusted_tailscale(&self, _: i32) -> bool {
            self.netstat_trusted
        }
        fn has_root_daemon(&self) -> bool {
            self.root_daemon
        }
        fn netstat(&self) -> Option<String> {
            self.netstat.map(str::to_owned)
        }
    }

    use SocketLookup::{Found, NotFound, RestrictedServerEstablished as Restricted, Unavailable};

    #[test]
    fn restricted_table_falls_back_safely() {
        assert!(
            Fake {
                same_user: Some(4242),
                ..Fake::new(&[Restricted])
            }
            .trusted()
        );
        // A stranger running as this user is refused even while a root daemon exists.
        let stranger = Fake {
            same_user: Some(4243),
            root_daemon: true,
            ..Fake::new(&[Restricted])
        };
        assert!(
            !Fake {
                netstat_trusted: true,
                ..stranger
            }
            .trusted()
        );
        assert!(
            Fake {
                root_daemon: true,
                ..Fake::new(&[Restricted])
            }
            .trusted()
        );
        assert!(!Fake::new(&[Restricted]).trusted());
        // The connection closed while we were looking.
        assert!(
            !Fake {
                root_daemon: true,
                ..Fake::new(&[Restricted, NotFound])
            }
            .trusted()
        );
        assert!(
            !Fake {
                root_daemon: true,
                ..Fake::new(&[Restricted, Restricted, NotFound])
            }
            .trusted()
        );
    }

    #[test]
    fn working_netstat_decides_over_the_root_daemon() {
        let with = |sockets: &[SocketLookup], netstat, netstat_trusted| {
            Fake {
                netstat: Some(netstat),
                netstat_trusted,
                root_daemon: true,
                ..Fake::new(sockets)
            }
            .trusted()
        };
        for sockets in [[Restricted], [Unavailable]] {
            assert!(with(&sockets, SAMPLE, true));
            assert!(!with(&sockets, SAMPLE, false));
            assert!(!with(&sockets, "Proto pid\n", true));
        }
        assert!(
            !Fake {
                root_daemon: true,
                ..Fake::new(&[Unavailable])
            }
            .trusted()
        );
    }

    #[test]
    fn known_owners_are_judged_by_who_they_are() {
        let with = |socket, same_user, root_daemon| {
            Fake {
                same_user,
                root_daemon,
                netstat_trusted: true,
                ..Fake::new(&[socket])
            }
            .trusted()
        };
        assert!(with(Found(0), None, true));
        assert!(!with(Found(0), None, false));
        assert!(with(Found(501), Some(4242), false));
        assert!(!with(Found(501), Some(4243), true));
        assert!(!with(Found(501), None, true));
        assert!(!with(Found(502), Some(4242), true));
        assert!(!with(NotFound, Some(4242), true));
    }
}
