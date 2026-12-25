//! Decides who may ask for what, and answers with a file, a transfer or the host's API.

use std::sync::Arc;
use std::time::Instant;

use parking_lot::Mutex;
use remota_core::brand;
use remota_core::direct::{DirectNetworkConfig, constant_time_eq};
use remota_core::http::{HostHandler, HostRequest, HostResponse};
use remota_core::json;
use remota_core::traits::TransferHost;
use serde_json::json;

use crate::auth::{AuthFailures, cookie_token, expired_cookie, session_cookie};
use crate::connection::{BodyError, Request};
use crate::files;
use crate::server::ProxyVerifier;
use crate::target::encode_path;
use crate::web::{self, Asset};

const MAX_AUTH_BODY: usize = 4096;
const MAX_API_BODY: usize = 512 * 1024;
/// JSON can encode each clipboard byte as a six-byte Unicode escape.
const MAX_CLIPBOARD_BODY: usize = 12 * 1024 * 1024 + 4096;

const FUNNEL_HEADER: &str = "tailscale-funnel-request";

/// What changes while the server runs.
#[derive(Default)]
pub struct Access {
    /// `https://<name>.ts.net:7443`
    pub remote_origin: Option<String>,
    pub remote_available: bool,
    pub direct: DirectNetworkConfig,
    pub direct_port: Option<u16>,
    pub failures: AuthFailures,
}

enum Attempt {
    Accepted { token: String },
    Rejected,
    Limited { retry_after: u64 },
}

impl Access {
    /// Checks a typed or linked access code. Comparing and counting under one lock leaves no room
    /// for extra guesses sent in parallel.
    fn try_code(&mut self, peer: &str, code: &str) -> Attempt {
        let now = Instant::now();
        if let Some(retry_after) = self.failures.retry_after(peer, now) {
            return Attempt::Limited { retry_after };
        }
        if DirectNetworkConfig::token_matches(code, &self.direct.token) {
            self.failures.clear(peer);
            return Attempt::Accepted {
                token: self.direct.token.clone(),
            };
        }
        self.failures.record(peer, now);
        Attempt::Rejected
    }

    /// Checks a session cookie. Unlike a code, a valid one does not forgive earlier failures.
    fn try_cookie(&mut self, peer: &str, value: &str) -> CookieCheck {
        let now = Instant::now();
        if let Some(retry_after) = self.failures.retry_after(peer, now) {
            return CookieCheck::Limited {
                retry_after,
                stale: false,
            };
        }
        if constant_time_eq(value, &self.direct.token) {
            return CookieCheck::Valid;
        }
        self.failures.record(peer, now);
        match self.failures.retry_after(peer, now) {
            Some(retry_after) => CookieCheck::Limited {
                retry_after,
                stale: true,
            },
            None => CookieCheck::Stale,
        }
    }
}

enum CookieCheck {
    Valid,
    Stale,
    Limited { retry_after: u64, stale: bool },
}

/// Where an accepted request came from.
struct Caller {
    origin: String,
    host: String,
    client_ip: Option<String>,
    local: bool,
    /// The current access code, for requests on the LAN listener.
    direct_token: Option<String>,
}

impl Caller {
    fn host_request(&self, method: &str, path: &str) -> HostRequest {
        HostRequest {
            method: method.to_owned(),
            path: path.to_owned(),
            local: self.local,
            direct: self.direct_token.is_some(),
            direct_token: self.direct_token.clone(),
            client_ip: self.client_ip.clone(),
            host_header: Some(self.host.clone()),
            ..HostRequest::default()
        }
    }
}

pub struct Site {
    pub handler: Arc<dyn HostHandler>,
    pub transfer: Arc<dyn TransferHost>,
    pub verify_proxy: ProxyVerifier,
    pub local_key: String,
    pub assets: &'static [Asset],
    pub access: Mutex<Access>,
}

fn origin_matches(request: &Request<'_>, expected: &str) -> bool {
    request
        .header("origin")
        .is_some_and(|origin| origin.eq_ignore_ascii_case(expected))
}

fn wrong_origin() -> HostResponse {
    HostResponse::error(&format!("Open this action from {}.", brand::APP_NAME), 403)
}

fn rate_limited(retry_after: u64) -> HostResponse {
    let message = "Too many failed attempts. Try again in a minute.";
    HostResponse::error_with(message, 429, None, true)
        .with_header("retry-after", retry_after.to_string())
}

fn auth_error(message: &str, status: u16) -> HostResponse {
    HostResponse::error_with(message, status, None, true)
}

fn redirect(location: String) -> HostResponse {
    let mut response = HostResponse::new(302, "", Vec::new()).with_header("location", location);
    response.headers.remove("content-type");
    response
}

impl Site {
    /// Requests on the loopback port: this user's own app and CLI, and Tailscale Serve.
    pub fn serve_loopback(&self, request: &mut Request<'_>) -> HostResponse {
        // Serve passes the original authority. Never accept a public Funnel request.
        let host = match request.header("host") {
            Some(host) if request.header(FUNNEL_HEADER).is_none() => host.to_owned(),
            _ => return HostResponse::error("Private connection required.", 403),
        };
        let forwarded_for = request.header("x-forwarded-for");
        let has_local_key = request
            .header(&brand::LOCAL_KEY_HEADER.to_ascii_lowercase())
            .is_some_and(|key| constant_time_eq(key, &self.local_key));
        let local = has_local_key
            && forwarded_for.is_none()
            && host == format!("127.0.0.1:{}", request.server_port);
        let origin = format!("{}://{host}", if local { "http" } else { "https" });
        let (remote_origin, remote_available) = {
            let access = self.access.lock();
            (access.remote_origin.clone(), access.remote_available)
        };
        let is_remote = || {
            forwarded_for.is_some()
                && remote_origin.as_ref() == Some(&origin)
                && (self.verify_proxy)(&request.client_ip, request.client_port, request.server_port)
        };
        if !local && !is_remote() {
            return HostResponse::error("Unknown host.", 403);
        }
        if !local && !remote_available {
            let changes_state = request.path.starts_with("/api/") && request.method != "GET";
            if changes_state && !origin_matches(request, &origin) {
                return wrong_origin();
            }
            return HostResponse::error("Tailscale is reconnecting...", 503)
                .with_header("retry-after", "5");
        }
        let client_ip = forwarded_for
            .and_then(|list| list.split(',').rfind(|part| !part.is_empty()))
            .map(|ip| ip.trim().to_owned());
        self.respond(
            request,
            &Caller {
                origin,
                host,
                client_ip,
                local,
                direct_token: None,
            },
            true,
        )
    }

    /// Requests on the LAN port. It is plain HTTP that anyone on the network can reach, so no
    /// forwarding header is trusted.
    pub fn serve_direct(&self, request: &mut Request<'_>) -> HostResponse {
        let config = self.access.lock().direct.clone();
        if !config.enabled || config.token.is_empty() {
            return HostResponse::error("Direct Network is disabled.", 403);
        }
        let host = match request.header("host") {
            Some(host) if !host.is_empty() && request.header(FUNNEL_HEADER).is_none() => {
                host.to_owned()
            }
            _ => return HostResponse::error("Direct connection required.", 403),
        };
        let peer = request.client_ip.clone();
        let caller = Caller {
            origin: format!("http://{host}"),
            host,
            client_ip: Some(peer.clone()),
            local: false,
            direct_token: Some(config.token),
        };
        if let Some(response) = self.open_link(request, &caller, &peer) {
            return response;
        }
        if request.path == "/api/auth" && request.method == "POST" {
            if !origin_matches(request, &caller.origin) {
                return wrong_origin();
            }
            return self.sign_in(request, &peer);
        }

        let cookie = request.header("cookie").and_then(cookie_token);
        let check = cookie.map(|value| {
            let mut access = self.access.lock();
            let check = access.try_cookie(&peer, value);
            // Under the lock, so that it cannot come after the code was replaced.
            if matches!(check, CookieCheck::Valid) {
                request.mark_signed_in();
            }
            check
        });
        let authenticated = matches!(check, Some(CookieCheck::Valid));
        let stale = matches!(
            check,
            Some(CookieCheck::Stale | CookieCheck::Limited { stale: true, .. })
        );
        let response = if let Some(CookieCheck::Limited { retry_after, .. }) = check {
            rate_limited(retry_after)
        } else if request.path.starts_with("/api/") && !authenticated {
            auth_error("Authentication required.", 401)
        } else if request.path == "/api/peers" {
            HostResponse::error("Tailnet access required.", 403)
        } else {
            self.respond(request, &caller, authenticated)
        };
        if stale {
            response.with_header("set-cookie", expired_cookie())
        } else {
            response
        }
    }

    /// Signs in through a shared link, either `/t/<code>` or `/?token=<code>`, and takes the code
    /// out of the address bar. `None` when the request is not such a link.
    fn open_link(
        &self,
        request: &mut Request<'_>,
        caller: &Caller,
        peer: &str,
    ) -> Option<HostResponse> {
        if request.method != "GET" {
            return None;
        }
        let path = &request.path;
        let short = path
            .strip_prefix("/t/")
            .or_else(|| path.strip_prefix("/T/"));
        if let Some(code) = short.filter(|code| !code.is_empty() && !code.contains('/')) {
            return Some(match self.access.lock().try_code(peer, code) {
                Attempt::Accepted { token } => {
                    request.mark_signed_in();
                    redirect("/".into())
                        .with_header("referrer-policy", "no-referrer")
                        .with_header("set-cookie", session_cookie(&token))
                }
                Attempt::Rejected => redirect("/".into()),
                Attempt::Limited { retry_after } => rate_limited(retry_after),
            });
        }
        if path.starts_with("/api/") {
            return None;
        }
        let code = request.query.get("token").filter(|code| !code.is_empty())?;
        let attempt = self.access.lock().try_code(peer, code);
        match attempt {
            Attempt::Accepted { token } => {
                request.mark_signed_in();
                let page = self.respond(request, caller, true);
                Some(signed_in_page(page, &request.path, &token))
            }
            Attempt::Rejected => None,
            Attempt::Limited { retry_after } => Some(rate_limited(retry_after)),
        }
    }

    /// `POST /api/auth`: exchanges a typed access code for a session cookie.
    fn sign_in(&self, request: &mut Request<'_>, peer: &str) -> HostResponse {
        const MISSING_CODE: &str = "Enter the passcode to connect.";
        let limited = self
            .access
            .lock()
            .failures
            .retry_after(peer, Instant::now());
        if let Some(retry_after) = limited {
            return rate_limited(retry_after);
        }
        let body = match request.read_body(MAX_AUTH_BODY) {
            Ok(body) => body,
            Err(BodyError::TooLarge) => return auth_error("Request body too large.", 413),
            Err(_) => return auth_error(MISSING_CODE, 400),
        };
        let mut access = self.access.lock();
        if !access.direct.enabled {
            return auth_error("Direct access has expired.", 401);
        }
        let fields = json::decode(&body).unwrap_or_default();
        let Some(code) = json::string(&fields, "token") else {
            return auth_error(MISSING_CODE, 400);
        };
        // Foundation counts the zero-width space as whitespace, `char::is_whitespace` does not.
        let code = code.trim_matches(|c: char| c.is_whitespace() || c == '\u{200b}');
        match access.try_code(peer, code) {
            Attempt::Accepted { token } => {
                request.mark_signed_in();
                HostResponse::json(&json!({ "ok": true }))
                    .with_header("set-cookie", session_cookie(&token))
            }
            Attempt::Rejected => auth_error("Incorrect passcode.", 401),
            Attempt::Limited { retry_after } => rate_limited(retry_after),
        }
    }

    // -----------------------------------------------------------------------------------------
    // Requests from an accepted caller

    fn respond(
        &self,
        request: &mut Request<'_>,
        caller: &Caller,
        inline_status: bool,
    ) -> HostResponse {
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/files/download") => files::download(request, &*self.transfer),
            (method, path) if path.starts_with("/api/") => {
                if method != "GET" && !origin_matches(request, &caller.origin) {
                    wrong_origin()
                } else if (method, path) == ("POST", "/api/files/upload") {
                    files::upload(request, &*self.transfer)
                } else {
                    self.call_api(request, caller)
                }
            }
            ("GET" | "HEAD", _) => self.static_file(request, caller, inline_status),
            _ => HostResponse::error("Method not supported.", 405),
        }
    }

    fn call_api(&self, request: &mut Request<'_>, caller: &Caller) -> HostResponse {
        let max = if request.path == "/api/clipboard" {
            MAX_CLIPBOARD_BODY
        } else {
            MAX_API_BODY
        };
        let body = match request.read_body(max) {
            Ok(body) => body,
            Err(error) => return remota_core::PlatformError::from(error).into(),
        };
        self.handler.handle(HostRequest {
            body,
            query: std::mem::take(&mut request.query),
            ..caller.host_request(&request.method, &request.path)
        })
    }

    fn static_file(
        &self,
        request: &Request<'_>,
        caller: &Caller,
        inline_status: bool,
    ) -> HostResponse {
        let Some((file, mime)) = web::resolve(&request.path) else {
            return HostResponse::error("Not found.", 404);
        };
        let Some(asset) = self.assets.iter().find(|asset| asset.path == file) else {
            return HostResponse::error("Web resource not found.", 404);
        };
        let page = (file == "index.html" && request.method == "GET" && inline_status)
            .then(|| {
                self.handler
                    .handle(caller.host_request("GET", "/api/status"))
            })
            .filter(|status| status.status == 200)
            .and_then(|status| web::inline_status(asset.body, &status.body));
        let response = HostResponse::new(200, mime, page.unwrap_or_else(|| asset.body.to_vec()));
        if file == "icon-180.png" {
            return response.with_header("cache-control", "public, max-age=86400");
        }
        response
    }
}

/// Adds the session cookie to a page, or sends the browser to the same path without the code.
fn signed_in_page(page: HostResponse, path: &str, token: &str) -> HostResponse {
    let is_html = page
        .headers
        .get("content-type")
        .is_some_and(|mime| mime.starts_with("text/html"));
    if page.status == 200 && is_html {
        return page
            .with_header("cache-control", "no-store")
            .with_header("set-cookie", session_cookie(token))
            .with_header("referrer-policy", "no-referrer");
    }
    // `//host` would lead to another site.
    let is_own_path =
        path.starts_with('/') && !path.starts_with("//") && !path.contains(['\r', '\n']);
    redirect(if is_own_path {
        encode_path(path)
    } else {
        "/".into()
    })
    .with_header("set-cookie", session_cookie(token))
}
