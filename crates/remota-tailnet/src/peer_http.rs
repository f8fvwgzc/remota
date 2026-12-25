//! HTTPS requests to other Remota hosts on the tailnet.

use std::io::ErrorKind;
use std::process::Command;
use std::time::Duration;

use remota_core::{PlatformError, Result, brand};

use crate::process::{self, Limits, error_text};

const MAX_REDIRECTS: &str = "20";
const MAX_BODY: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Post {
    /// Proves to the peer that the request comes from its own page or another host.
    pub origin: String,
    /// JSON, or empty for no body.
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerRequest {
    pub url: String,
    pub timeout: Duration,
    /// `None` sends a GET.
    pub post: Option<Post>,
}

impl PeerRequest {
    pub fn get(url: String, timeout: Duration) -> Self {
        Self {
            url,
            timeout,
            post: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerResponse {
    pub status: u16,
    pub body: Vec<u8>,
    /// Including name lookup, connecting and the TLS handshake.
    pub total: Duration,
    /// From sending the request on the ready connection to the end of the response.
    pub exchange: Duration,
}

/// Sends requests to peers. Tests replace it.
pub trait PeerTransport: Send + Sync {
    /// Any HTTP status is a success; an error means there was no usable response.
    fn send(&self, request: &PeerRequest) -> Result<PeerResponse>;
}

/// Uses the system's curl: it verifies certificates against the system trust store and resolves
/// MagicDNS names like every other program here.
pub struct Curl {
    protocols: &'static str,
}

impl Default for Curl {
    fn default() -> Self {
        Self {
            protocols: "=https",
        }
    }
}

impl Curl {
    /// Fixed apart from the timeout, the body, the origin and the URL, none of which can start an
    /// option or name a file.
    fn arguments(&self, request: &PeerRequest) -> Vec<String> {
        let timeout = format!("{:.3}", request.timeout.as_secs_f64());
        let agent = format!("{}/{}", brand::APP_NAME, brand::VERSION);
        let max_body = MAX_BODY.to_string();
        let mut arguments = vec![
            // Must come first: ignore the user's curl configuration.
            "-q",
            "--silent",
            "--globoff",
            "--noproxy",
            "*",
            "--proto",
            self.protocols,
            "--proto-redir",
            self.protocols,
            "--tlsv1.2",
            "--location",
            "--max-redirs",
            MAX_REDIRECTS,
            "--connect-timeout",
            &timeout,
            "--max-time",
            &timeout,
            "--max-filesize",
            &max_body,
            "--user-agent",
            &agent,
            "--write-out",
            "%{stderr}%{http_code} %{time_total} %{time_pretransfer}",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
        if let Some(post) = &request.post {
            // An empty body still sends `Content-Length: 0`, but no content type.
            let content_type = if post.body.is_empty() {
                "Content-Type:"
            } else {
                "Content-Type: application/json"
            };
            // Not through a pipe: curl reads that to its end before it starts, and a program that
            // happened to inherit our side would keep it from ending. A raw body is never a file.
            let body = String::from_utf8_lossy(&post.body);
            let origin = format!("Origin: {}", post.origin);
            arguments.extend(["--data-raw", &body, "--header", content_type].map(str::to_owned));
            arguments.extend(["--header".to_owned(), origin]);
        }
        arguments.extend(["--url".to_owned(), request.url.clone()]);
        arguments
    }
}

impl PeerTransport for Curl {
    fn send(&self, request: &PeerRequest) -> Result<PeerResponse> {
        // curl enforces the timeout itself; this only catches a curl that hangs.
        let limits = Limits {
            timeout: Some(request.timeout + Duration::from_secs(1)),
            max_output: MAX_BODY,
        };
        let mut command = Command::new("/usr/bin/curl");
        command.args(self.arguments(request)).env_clear();
        let output = process::run(&mut command, limits).map_err(|error| {
            PlatformError::internal(match error.kind() {
                ErrorKind::TimedOut => failure_text(28).to_owned(),
                _ => error_text(&error),
            })
        })?;
        if output.status != 0 {
            return Err(PlatformError::internal(failure_text(output.status)));
        }
        let (status, total, ready) = parse_summary(&output.stderr)
            .ok_or_else(|| PlatformError::internal("The peer sent an unreadable response."))?;
        Ok(PeerResponse {
            status,
            body: output.stdout,
            total,
            exchange: total.saturating_sub(ready),
        })
    }
}

fn parse_summary(summary: &[u8]) -> Option<(u16, Duration, Duration)> {
    let mut fields = std::str::from_utf8(summary).ok()?.split_ascii_whitespace();
    let status = fields.next()?.parse().ok()?;
    let mut seconds = || Duration::try_from_secs_f64(fields.next()?.parse().ok()?).ok();
    Some((status, seconds()?, seconds()?))
}

/// The texts macOS uses for the same failures.
fn failure_text(exit_code: i32) -> &'static str {
    match exit_code {
        6 => "A server with the specified hostname could not be found.",
        7 => "Could not connect to the server.",
        28 => "The request timed out.",
        35 => "An SSL error has occurred and a secure connection to the server cannot be made.",
        47 => "too many HTTP redirects",
        51 | 60 => "The certificate for this server is invalid.",
        63 => "The response is too large.",
        _ => "The network connection was lost.",
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::mpsc::{self, Receiver};
    use std::thread;

    use super::*;

    const PLAIN: Curl = Curl { protocols: "=http" };

    fn post(url: String, body: &[u8]) -> PeerRequest {
        let post = Post {
            origin: "https://peer.ts.net:7443".into(),
            body: body.to_vec(),
        };
        PeerRequest {
            url,
            timeout: Duration::from_secs(5),
            post: Some(post),
        }
    }

    fn get(url: String, timeout_ms: u64) -> PeerRequest {
        PeerRequest::get(url, Duration::from_millis(timeout_ms))
    }

    fn read_request(stream: &mut impl Read) -> String {
        let mut request = vec![];
        let mut chunk = [0u8; 4096];
        loop {
            let read = stream.read(&mut chunk).unwrap_or(0);
            request.extend(&chunk[..read]);
            let text = String::from_utf8_lossy(&request);
            let length = |head: &str| {
                let line = head
                    .lines()
                    .find_map(|l| l.strip_prefix("Content-Length: "))?;
                line.trim().parse::<usize>().ok()
            };
            let complete = text
                .split_once("\r\n\r\n")
                .is_some_and(|(head, body)| body.len() >= length(head).unwrap_or(0));
            if read == 0 || complete {
                return text.into_owned();
            }
        }
    }

    /// Answers one connection per canned response and reports the requests it saw.
    fn serve(responses: Vec<String>) -> (String, Receiver<String>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (sender, requests) = mpsc::channel();
        thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = sender.send(read_request(&mut stream));
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (url, requests)
    }

    fn response(status: &str, headers: &str, body: &str) -> String {
        let length = body.len();
        format!(
            "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {length}\r\n{headers}\r\n{body}"
        )
    }

    #[test]
    fn returns_any_status_with_its_body_and_timings() {
        let (url, requests) = serve(vec![response("404 Not Found", "", "{\"a\":1}")]);
        let answer = PLAIN.send(&get(format!("{url}/api/device"), 5000)).unwrap();
        assert_eq!(
            (answer.status, answer.body.as_slice()),
            (404, b"{\"a\":1}".as_slice())
        );
        assert!(answer.total >= answer.exchange && answer.total > Duration::ZERO);
        let request = requests.recv().unwrap();
        assert!(
            request.starts_with("GET /api/device HTTP/1.1\r\n"),
            "{request}"
        );
        assert!(!request.contains("Origin:"));
    }

    #[test]
    fn posts_json_with_an_origin_and_empty_bodies_without_a_type() {
        let (url, requests) = serve(vec![response("200 OK", "", ""), response("200 OK", "", "")]);
        PLAIN.send(&post(url.clone(), b"{\"mac\":\"x\"}")).unwrap();
        let request = requests.recv().unwrap();
        assert!(request.starts_with("POST / "), "{request}");
        assert!(request.contains("\r\nOrigin: https://peer.ts.net:7443\r\n"));
        assert!(request.contains("\r\nContent-Type: application/json\r\n"));
        assert!(request.ends_with("\r\n\r\n{\"mac\":\"x\"}"));

        PLAIN.send(&post(url, b"")).unwrap();
        let request = requests.recv().unwrap();
        assert!(
            request.starts_with("POST / ") && request.contains("Content-Length: 0\r\n"),
            "{request}"
        );
        assert!(!request.contains("Content-Type"));
    }

    #[test]
    fn a_body_is_sent_as_it_is_and_never_read_from_a_file() {
        let (url, requests) = serve(vec![response("200 OK", "", "")]);
        PLAIN.send(&post(url, b"@/etc/hosts\r\n")).unwrap();
        let request = requests.recv().unwrap();
        assert!(request.ends_with("\r\n\r\n@/etc/hosts\r\n"), "{request}");
    }

    #[test]
    fn redirects_are_followed_like_a_browser_does() {
        for (status, expected) in [
            ("302 Found", "GET /next"),
            ("307 Temporary Redirect", "POST /next"),
        ] {
            let redirect = response(status, "Location: /next\r\n", "");
            let (url, requests) = serve(vec![redirect, response("200 OK", "", "ok")]);
            assert_eq!(PLAIN.send(&post(url, b"{}")).unwrap().body, b"ok");
            assert!(requests.recv().unwrap().starts_with("POST / "));
            assert!(requests.recv().unwrap().starts_with(expected), "{status}");
        }
        let endless = vec![response("302 Found", "Location: /again\r\n", ""); 21];
        let (url, requests) = serve(endless);
        let error = PLAIN.send(&get(url, 10_000)).unwrap_err();
        assert_eq!(error.message, "too many HTTP redirects");
        assert_eq!(requests.iter().count(), 21);
    }

    #[test]
    fn slow_oversized_and_unreachable_peers_fail() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let started = std::time::Instant::now();
        let error = PLAIN.send(&get(url.clone(), 300)).unwrap_err();
        assert_eq!(
            (error.message.as_str(), error.status),
            ("The request timed out.", 500)
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(listener);
        assert_eq!(
            PLAIN.send(&get(url, 5000)).unwrap_err().message,
            "Could not connect to the server."
        );

        let (url, _requests) = serve(vec![response(
            "200 OK",
            "",
            &"x".repeat(MAX_BODY as usize + 1),
        )]);
        assert_eq!(
            PLAIN.send(&get(url, 5000)).unwrap_err().message,
            "The response is too large."
        );
    }

    #[test]
    fn the_real_client_speaks_only_https() {
        let (url, requests) = serve(vec![response("200 OK", "", "")]);
        assert!(Curl::default().send(&get(url, 1000)).is_err());
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn the_command_line_ignores_configuration_and_proxies() {
        let arguments = Curl::default().arguments(&get("https://a.ts.net:7443/x".into(), 1500));
        assert_eq!(arguments[0], "-q");
        let value = |name: &str| {
            arguments
                .iter()
                .position(|a| a == name)
                .map(|i| arguments[i + 1].as_str())
        };
        assert_eq!(
            (value("--noproxy"), value("--proto"), value("--proto-redir")),
            (Some("*"), Some("=https"), Some("=https"))
        );
        assert_eq!(
            (value("--max-time"), value("--url")),
            (Some("1.500"), Some("https://a.ts.net:7443/x"))
        );
        assert!(!arguments.iter().any(|a| a == "--insecure" || a == "-k"));
    }
}
