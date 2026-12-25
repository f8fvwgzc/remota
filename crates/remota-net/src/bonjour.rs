//! Advertises this host on the local network, so that other devices can list it.

use std::ffi::{CStr, CString, c_char, c_void};
use std::io;
use std::os::fd::BorrowedFd;
use std::os::unix::net::UnixStream;
use std::ptr;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::Duration;

use remota_core::brand;

use crate::interfaces;
use crate::wake::wait_readable;

const DOMAIN: &CStr = c"local.";
const FALLBACK_NAME: &str = "Mac";
/// How long to wait for the system service, which normally answers at once.
const SERVICE_TIMEOUT: Duration = Duration::from_secs(2);
/// A DNS label holds 63 bytes, a TXT string 255.
const MAX_NAME_BYTES: usize = 63;
const MAX_TXT_BYTES: usize = 255;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Advertisement {
    pub name: String,
    pub port: u16,
    pub txt: Vec<(&'static str, String)>,
}

impl Advertisement {
    /// The tailnet address if there is one, else the LAN port, else nothing.
    pub fn choose(name: &str, remote_url: Option<&str>, direct_port: Option<u16>) -> Option<Self> {
        if let Some(url) = remote_url.map(str::trim)
            && let Some(port) = https_port(url)
        {
            return Some(Self::for_url(name, port, url));
        }
        let port = direct_port?;
        let host = interfaces::interfaces()
            .into_iter()
            .next()
            .map(|item| item.address);
        Some(Self::for_port(name, port, host.as_deref()))
    }

    fn for_url(name: &str, port: u16, url: &str) -> Self {
        Self::new(name, port, vec![("url", url.to_owned())])
    }

    fn for_port(name: &str, port: u16, host: Option<&str>) -> Self {
        let mut txt = vec![("port", port.to_string()), ("scheme", "http".to_owned())];
        txt.extend(host.map(|host| ("host", host.to_owned())));
        Self::new(name, port, txt)
    }

    fn new(name: &str, port: u16, mut txt: Vec<(&'static str, String)>) -> Self {
        let name = match name.trim() {
            "" => FALLBACK_NAME,
            name => name,
        };
        txt.extend([("name", name.to_owned()), ("os", "macOS".to_owned())]);
        Self {
            name: name.to_owned(),
            port,
            txt,
        }
    }

    /// Length-prefixed `key=value` strings (RFC 6763). One that is too long is left out.
    fn txt_record(&self) -> Vec<u8> {
        let mut record = Vec::new();
        for entry in self.txt.iter().map(|(key, value)| format!("{key}={value}")) {
            match u8::try_from(entry.len()) {
                Ok(length) => {
                    record.push(length);
                    record.extend(entry.into_bytes());
                }
                Err(_) => log::warn!("Bonjour: left out a value over {MAX_TXT_BYTES} bytes"),
            }
        }
        record
    }
}

/// The port of an `https` URL that names a host, or `None` for anything else.
fn https_port(url: &str) -> Option<u16> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let (host, port) = authority.rsplit_once(':').unwrap_or((authority, ""));
    let valid = scheme.eq_ignore_ascii_case("https") && !host.is_empty();
    valid.then(|| {
        port.parse()
            .ok()
            .filter(|port| *port != 0)
            .unwrap_or(brand::REMOTE_PORT)
    })
}

/// Withdraws the service when dropped.
pub trait Publication: Send {
    fn is_active(&self) -> bool;
}

/// Makes an [`Advertisement`] visible to other devices.
pub type Publisher = Box<dyn Fn(&Advertisement) -> io::Result<Box<dyn Publication>> + Send + Sync>;

pub struct Advertiser {
    publish: Publisher,
    current: Option<(Advertisement, Box<dyn Publication>)>,
}

impl Advertiser {
    pub fn new(publish: Publisher) -> Self {
        Self {
            publish,
            current: None,
        }
    }

    pub fn sync(&mut self, wanted: Option<Advertisement>) {
        let unchanged = match (&self.current, &wanted) {
            (Some((current, publication)), Some(wanted)) => {
                current == wanted && publication.is_active()
            }
            (None, None) => true,
            _ => false,
        };
        if unchanged {
            return;
        }
        self.current = None;
        let Some(wanted) = wanted else { return };
        match (self.publish)(&wanted) {
            Ok(publication) => self.current = Some((wanted, publication)),
            Err(error) => log::warn!("Bonjour: failed to publish: {error}"),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The system's dns_sd API

type ServiceRef = *mut c_void;
type RegisterReply = unsafe extern "C" fn(
    ServiceRef,
    u32,
    i32,
    *const c_char,
    *const c_char,
    *const c_char,
    *mut c_void,
);

unsafe extern "C" {
    fn DNSServiceRegister(
        service: *mut ServiceRef,
        flags: u32,
        interface_index: u32,
        name: *const c_char,
        service_type: *const c_char,
        domain: *const c_char,
        host: *const c_char,
        port_network_order: u16,
        txt_length: u16,
        txt_record: *const c_void,
        reply: Option<RegisterReply>,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceRefSockFD(service: ServiceRef) -> libc::c_int;
    fn DNSServiceProcessResult(service: ServiceRef) -> i32;
    fn DNSServiceRefDeallocate(service: ServiceRef);
}

fn check(code: i32) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!("dns_sd error {code}")))
    }
}

unsafe extern "C" fn on_reply(
    _service: ServiceRef,
    _flags: u32,
    code: i32,
    _name: *const c_char,
    _service_type: *const c_char,
    _domain: *const c_char,
    _context: *mut c_void,
) {
    if let Err(error) = check(code) {
        log::warn!("Bonjour: failed to publish: {error}");
    }
}

/// A live registration. Not `Send`, so it stays on the thread that made it.
struct Registration(ServiceRef);

impl Registration {
    fn new(ad: &Advertisement) -> io::Result<Self> {
        let end = ad.name.floor_char_boundary(MAX_NAME_BYTES);
        let name = CString::new(&ad.name[..end])?;
        let service_type = CString::new(brand::BONJOUR_SERVICE_TYPE)?;
        let txt = ad.txt_record();
        let txt_length = u16::try_from(txt.len()).map_err(io::Error::other)?;
        let mut service = ptr::null_mut();
        // SAFETY: every pointer is valid for the call, which copies what it needs; the lengths
        // match, and the reply uses no context.
        check(unsafe {
            DNSServiceRegister(
                &mut service,
                0,
                0,
                name.as_ptr(),
                service_type.as_ptr(),
                DOMAIN.as_ptr(),
                ptr::null(),
                ad.port.to_be(),
                txt_length,
                txt.as_ptr().cast(),
                Some(on_reply),
                ptr::null_mut(),
            )
        })?;
        Ok(Self(service))
    }

    /// Handles replies until `wake`'s peer is dropped or the system service goes away.
    fn run(&self, wake: &UnixStream) -> io::Result<()> {
        // SAFETY: the reference stays valid until `self` is dropped.
        let fd = unsafe { DNSServiceRefSockFD(self.0) };
        if fd < 0 {
            return Err(io::Error::other("no connection to the system service"));
        }
        // SAFETY: the descriptor belongs to the reference, so it is open as long as `self` lives.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) };
        while wait_readable(fd, wake)? {
            // SAFETY: as above, and only this thread uses the reference.
            check(unsafe { DNSServiceProcessResult(self.0) })?;
        }
        Ok(())
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: the reference came from a successful registration and is not used again.
        unsafe { DNSServiceRefDeallocate(self.0) };
    }
}

struct SystemPublication {
    wake: Option<UnixStream>,
    thread: thread::JoinHandle<()>,
    /// Closed once the service is withdrawn.
    withdrawn: Receiver<()>,
}

impl Publication for SystemPublication {
    fn is_active(&self) -> bool {
        !self.thread.is_finished()
    }
}

impl Drop for SystemPublication {
    fn drop(&mut self) {
        drop(self.wake.take());
        // Publishing the same name again before this one is gone would rename it.
        let _ = self.withdrawn.recv_timeout(SERVICE_TIMEOUT);
    }
}

fn advertise(ad: &Advertisement, wake: &UnixStream, registered: &Sender<io::Result<()>>) {
    let registration = match Registration::new(ad) {
        Ok(registration) => registration,
        Err(error) => return drop(registered.send(Err(error))),
    };
    let _ = registered.send(Ok(()));
    if let Err(error) = registration.run(wake) {
        log::warn!("Bonjour: stopped advertising: {error}");
    }
}

/// Publishes through the system's mDNS service.
pub fn publish_with_system(ad: &Advertisement) -> io::Result<Box<dyn Publication>> {
    let (wake, woken) = UnixStream::pair()?;
    let (registered, registration) = channel();
    let (still_published, withdrawn) = channel::<()>();
    let ad = ad.clone();
    let thread = thread::Builder::new()
        .name("remota-bonjour".into())
        .spawn(move || {
            advertise(&ad, &woken, &registered);
            drop(still_published);
        })?;
    let publication = SystemPublication {
        wake: Some(wake),
        thread,
        withdrawn,
    };
    match registration.recv_timeout(SERVICE_TIMEOUT) {
        Ok(result) => result?,
        Err(_) => log::warn!("Bonjour: the system service is slow to answer"),
    }
    Ok(Box::new(publication))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn txt(ad: &Advertisement) -> BTreeMap<String, String> {
        let record = ad.txt_record();
        let mut rest = record.as_slice();
        let mut fields = BTreeMap::new();
        while let [length, tail @ ..] = rest {
            let (entry, tail) = tail.split_at(usize::from(*length));
            let (key, value) = std::str::from_utf8(entry).unwrap().split_once('=').unwrap();
            fields.insert(key.to_owned(), value.to_owned());
            rest = tail;
        }
        fields
    }

    fn fields<const N: usize>(pairs: [(&str, &str); N]) -> BTreeMap<String, String> {
        pairs
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .into()
    }

    #[test]
    fn lan_record_holds_exactly_the_address_and_no_secrets() {
        let ad = Advertisement::for_port(" Studio Mac\n", 7444, Some("192.168.1.42"));
        assert_eq!((ad.name.as_str(), ad.port), ("Studio Mac", 7444));
        assert_eq!(
            txt(&ad),
            fields([
                ("name", "Studio Mac"),
                ("os", "macOS"),
                ("host", "192.168.1.42"),
                ("port", "7444"),
                ("scheme", "http"),
            ])
        );
    }

    #[test]
    fn tailnet_record_holds_the_url_and_no_lan_fields() {
        let url = "https://studio-mac.tail1234.ts.net:7443";
        let ad = Advertisement::choose("Studio Mac", Some(url), Some(7444)).unwrap();
        assert_eq!(ad.port, 7443);
        assert_eq!(
            txt(&ad),
            fields([("name", "Studio Mac"), ("os", "macOS"), ("url", url)])
        );
    }

    #[test]
    fn falls_back_to_the_lan_port_and_then_to_nothing() {
        for url in [
            None,
            Some(""),
            Some("http://mac.ts.net"),
            Some("https://"),
            Some("https://:1"),
        ] {
            assert_eq!(
                Advertisement::choose("", url, Some(7444)).unwrap().port,
                7444,
                "{url:?}"
            );
            assert_eq!(Advertisement::choose("", url, None), None, "{url:?}");
        }
        assert_eq!(
            Advertisement::choose(" ", None, Some(7444)).unwrap().name,
            "Mac"
        );
    }

    #[test]
    fn https_ports() {
        for (url, port) in [
            ("https://a.ts.net:8443", Some(8443)),
            ("HTTPS://a.ts.net/x:1", Some(7443)),
            ("https://a.ts.net", Some(7443)),
            ("https://a.ts.net:99999", Some(7443)),
            ("a.ts.net:8443", None),
        ] {
            assert_eq!(https_port(url), port, "{url}");
        }
    }

    #[test]
    fn oversized_values_are_left_out_of_the_record() {
        let ad = Advertisement::for_url(&"n".repeat(300), 7443, "https://a");
        assert_eq!(txt(&ad), fields([("url", "https://a"), ("os", "macOS")]));
    }
}
