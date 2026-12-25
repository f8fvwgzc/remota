//! Finds, trusts and runs the `tailscale` command.

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use parking_lot::Mutex;
use remota_core::brand;
use remota_core::json;
use remota_core::peers::{TailAccess, TailNode};

use crate::access::{
    AccessError, AccessResult, ServeRoute, TailscaleStatus, authority, evaluate_serve_config,
    validate_status,
};
use crate::code_signature;
use crate::process::{self, CommandOutput, Limits};

pub const DEFAULT_CANDIDATES: [&str; 4] = [
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    "/Applications/Tailscale.localized/Tailscale.app/Contents/MacOS/Tailscale",
    "/opt/homebrew/bin/tailscale",
    "/usr/local/bin/tailscale",
];

/// Installs that must carry Tailscale's own signature, on top of the file checks.
const SIGNED_APP_PREFIXES: [&str; 2] = [
    "/Applications/Tailscale.app/",
    "/Applications/Tailscale.localized/Tailscale.app/",
];

const ADMIN_GROUP: u32 = 80;

/// Runs a trusted executable. Tests replace it.
pub trait CommandRunner: Send + Sync {
    fn run(&self, executable: &str, arguments: &[&str]) -> io::Result<CommandOutput>;
}

pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(&self, executable: &str, arguments: &[&str]) -> io::Result<CommandOutput> {
        // Tailscale.app uses TERM to select its CLI when invoked by a GUI app.
        process::run(
            Command::new(executable).args(arguments).env("TERM", "dumb"),
            Limits::NONE,
        )
    }
}

pub struct TailscaleCli {
    candidates: Vec<String>,
    runner: Arc<dyn CommandRunner>,
    /// The candidate that last answered, forgotten as soon as it fails.
    resolved: Mutex<Option<String>>,
}

impl Default for TailscaleCli {
    fn default() -> Self {
        Self::new(
            DEFAULT_CANDIDATES.map(str::to_owned).to_vec(),
            Arc::new(SystemRunner),
        )
    }
}

impl TailscaleCli {
    pub fn new(candidates: Vec<String>, runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            candidates,
            runner,
            resolved: Mutex::new(None),
        }
    }

    fn usable_candidates(&self) -> impl Iterator<Item = &String> {
        self.candidates.iter().filter(|path| is_usable(path))
    }

    pub fn is_installed(&self) -> bool {
        self.usable_candidates().next().is_some()
    }

    /// The first trusted candidate that actually runs; a stale wrapper script does not.
    fn resolve(&self) -> AccessResult<String> {
        self.usable_candidates()
            .find(|path| self.run(path, &["--version"], true).is_ok())
            .cloned()
            .ok_or_else(|| AccessError::new("Connect Tailscale to continue."))
    }

    fn executable(&self) -> AccessResult<String> {
        let cached = self.resolved.lock().clone();
        // Trust is checked on every use: the file may have been replaced since.
        if let Some(cached) = cached.filter(|path| is_usable(path)) {
            return Ok(cached);
        }
        let found = self.resolve()?;
        *self.resolved.lock() = Some(found.clone());
        Ok(found)
    }

    fn forget(&self, executable: &str) {
        self.resolved.lock().take_if(|cached| cached == executable);
    }

    fn run(
        &self,
        executable: &str,
        arguments: &[&str],
        keeps_origin: bool,
    ) -> AccessResult<Vec<u8>> {
        let output = self.runner.run(executable, arguments).map_err(|error| {
            self.forget(executable);
            AccessError::new(format!(
                "Could not run Tailscale: {}",
                process::error_text(&error)
            ))
        })?;
        if output.status == 0 {
            return Ok(output.stdout);
        }
        self.forget(executable);
        let detail = [output.stderr, output.stdout].concat();
        let detail = String::from_utf8_lossy(&detail);
        let message = match detail.trim() {
            "" => format!("Tailscale exited with code {}.", output.status),
            text => text.to_owned(),
        };
        Err(AccessError::transient(message, keeps_origin))
    }

    pub(crate) fn status(&self) -> AccessResult<TailscaleStatus> {
        let status =
            TailscaleStatus::parse(&self.run(&self.executable()?, &["status", "--json"], true)?)?;
        status.require_running()?;
        Ok(status)
    }

    pub fn peers(&self) -> AccessResult<Vec<TailNode>> {
        Ok(self.status()?.peers)
    }

    /// Makes sure our private HTTPS route exists and returns where this host is reachable.
    pub fn connect(&self) -> AccessResult<TailAccess> {
        self.configure(&self.executable()?)
    }

    fn configure(&self, executable: &str) -> AccessResult<TailAccess> {
        let access = validate_status(&self.run(executable, &["status", "--json"], true)?, true)?;
        let config = json::decode(&self.run(executable, &["serve", "status", "--json"], true)?)?;
        if evaluate_serve_config(&config, authority(&access))? == ServeRoute::NeedsConfigure {
            if !access.online {
                return Err(AccessError::reconnecting_unconfigured());
            }
            let port = format!("--https={}", brand::REMOTE_PORT);
            let target = format!("http://127.0.0.1:{}", brand::LOCAL_PORT);
            self.run(executable, &["serve", "--bg", &port, &target], false)?;
        }
        Ok(access)
    }
}

fn is_usable(path: &str) -> bool {
    is_executable(path) && is_trusted_executable(path)
}

fn is_executable(path: &str) -> bool {
    let Ok(path) = CString::new(path) else {
        return false;
    };
    // SAFETY: `path` is a valid NUL-terminated string for the duration of the call.
    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
}

/// Nobody but root and this user can have written the file or anything leading to it, and an app
/// bundle carries Tailscale's signature.
fn is_trusted_executable(path: &str) -> bool {
    if !path.starts_with('/') {
        return false;
    }
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let Ok(resolved) = fs::canonicalize(path) else {
        return false;
    };
    if !has_trusted_parents(Path::new(path), uid) {
        return false;
    }
    let trusted_file = fs::symlink_metadata(&resolved).is_ok_and(|meta| {
        meta.is_file()
            && (meta.uid() == 0 || meta.uid() == uid)
            && meta.mode() & 0o111 != 0
            && meta.mode() & 0o022 == 0
    });
    if !trusted_file || !has_trusted_parents(&resolved, uid) {
        return false;
    }
    let is_app = SIGNED_APP_PREFIXES
        .iter()
        .any(|prefix| path.starts_with(prefix));
    !is_app || code_signature::is_tailscale_app(&resolved)
}

fn has_trusted_parents(path: &Path, uid: u32) -> bool {
    let Some(Ok(folder)) = path.parent().map(fs::canonicalize) else {
        return false;
    };
    folder.ancestors().all(|folder| {
        fs::symlink_metadata(folder).is_ok_and(|meta| {
            let group_can_write = meta.mode() & 0o020 != 0;
            meta.is_dir()
                && (meta.uid() == 0 || meta.uid() == uid)
                && meta.mode() & 0o002 == 0
                && (!group_can_write || meta.gid() == 0 || meta.gid() == ADMIN_GROUP)
        })
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;

    use super::*;
    use crate::testing::TempDir;

    fn script(dir: &TempDir, name: &str, body: &str) -> String {
        write_mode(&dir.path().join(name), body, 0o755)
    }

    fn write_mode(path: &PathBuf, body: &str, mode: u32) -> String {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        path.to_str().unwrap().to_owned()
    }

    fn cli(candidates: &[&str]) -> TailscaleCli {
        TailscaleCli::new(
            candidates.iter().map(|c| (*c).to_owned()).collect(),
            Arc::new(SystemRunner),
        )
    }

    fn status_json(backend: &str, tun: bool, online: bool, dns: &str, certs: &str) -> String {
        format!(
            r#"{{"BackendState":"{backend}","TUN":{tun},"Self":{{"ID":"self-1","DNSName":"{dns}","OS":"macOS",
                "Online":{online},"TailscaleIPs":["100.64.0.1"]}},"Peer":{{"peer-key":{{"ID":"peer-1",
                "DNSName":"iphone.tail12345.ts.net.","OS":"iOS","Online":true,"TailscaleIPs":["100.64.0.2"]}}}},
                "CertDomains":[{certs}]}}"#
        )
    }

    fn serve_json(host: &str, proxy_port: u16) -> String {
        format!(
            r#"{{"TCP":{{"7443":{{"HTTPS":true}}}},"Web":{{"{host}:7443":{{"Handlers":
                {{"/":{{"Proxy":"http://127.0.0.1:{proxy_port}"}}}}}}}}}}"#
        )
    }

    /// A scripted `tailscale` that logs how it was called.
    struct Mock {
        dir: TempDir,
        path: String,
    }

    impl Mock {
        fn new(status: &str, serve: &str, status_exit: i32, configure_exit: i32) -> Self {
            let dir = TempDir::new();
            fs::write(dir.path().join("status.json"), status).unwrap();
            fs::write(dir.path().join("serve.json"), serve).unwrap();
            let root = dir.path().display();
            let body = format!(
                r#"printf '%s\n' "$*" >> "{root}/calls.log"
                case "$1 $2" in
                "status --json")
                    [ {status_exit} -ne 0 ] && echo "daemon unavailable" >&2 && exit {status_exit}
                    cat "{root}/status.json" ;;
                "serve status") cat "{root}/serve.json" ;;
                "serve --bg")
                    [ {configure_exit} -ne 0 ] && echo "serve configure failed" >&2 && exit {configure_exit}
                    exit 0 ;;
                "--version "*) echo 1.98.1 ;;
                *) exit 1 ;;
                esac"#
            );
            let path = script(&dir, "mock-tailscale", &body);
            Self { dir, path }
        }

        fn connect(&self) -> AccessResult<TailAccess> {
            cli(&[&self.path]).configure(&self.path)
        }

        fn calls(&self) -> String {
            fs::read_to_string(self.dir.path().join("calls.log")).unwrap_or_default()
        }
    }

    const CERT: &str = r#""mac.tail12345.ts.net""#;
    const DNS: &str = "mac.tail12345.ts.net.";
    const HOST: &str = "mac.tail12345.ts.net";

    #[test]
    fn default_candidates_include_the_localized_app_in_order() {
        assert_eq!(
            TailscaleCli::default().candidates,
            [
                "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
                "/Applications/Tailscale.localized/Tailscale.app/Contents/MacOS/Tailscale",
                "/opt/homebrew/bin/tailscale",
                "/usr/local/bin/tailscale",
            ]
        );
    }

    #[test]
    fn resolve_skips_stale_wrappers_and_broken_links() {
        let dir = TempDir::new();
        let missing = dir.path().join("missing/Tailscale");
        let stale = script(&dir, "stale", &format!("\"{}\" \"$@\"", missing.display()));
        let link = dir.path().join("broken-link");
        symlink(&missing, &link).unwrap();
        let denied = script(&dir, "denied", "exit 126");
        let working = script(&dir, "working", "echo 1.98.1");
        let found = cli(&[&stale, link.to_str().unwrap(), &denied, &working]).resolve();
        assert_eq!(found.unwrap(), working);

        let error = cli(&[&stale]).resolve().unwrap_err();
        assert_eq!(error, AccessError::new("Connect Tailscale to continue."));
        assert!(!cli(&[link.to_str().unwrap()]).is_installed());
        assert!(cli(&[&stale]).is_installed());
    }

    #[test]
    fn localized_bundle_is_found_when_it_is_the_only_install() {
        let mock = Mock::new(
            &status_json(
                "Running",
                true,
                true,
                "mac.tailnet.ts.net.",
                r#""mac.tailnet.ts.net""#,
            ),
            &serve_json("mac.tailnet.ts.net", brand::LOCAL_PORT),
            0,
            0,
        );
        let app = "Applications/Tailscale.localized/Tailscale.app/Contents/MacOS/Tailscale";
        let localized = mock.dir.path().join(app);
        fs::create_dir_all(localized.parent().unwrap()).unwrap();
        fs::copy(&mock.path, &localized).unwrap();
        let localized = localized.to_str().unwrap();
        let other = |name: &str| mock.dir.path().join(name).display().to_string();
        let cli = cli(&[
            &other("Applications/Tailscale.app/Contents/MacOS/Tailscale"),
            localized,
            &other("opt/homebrew/bin/tailscale"),
        ]);
        assert_eq!(cli.resolve().unwrap(), localized);
        let access = cli.connect().unwrap();
        assert_eq!(access.url, "https://mac.tailnet.ts.net:7443");
        assert_eq!(access.addresses, ["100.64.0.1"]);
    }

    #[test]
    fn resolved_path_is_reused_until_it_fails() {
        let dir = TempDir::new();
        let root = dir.path().display();
        let first = script(
            &dir,
            "first",
            &format!(
                r#"[ "$1" = "--version" ] && echo first >> "{root}/log"; [ ! -f "{root}/fail" ]"#
            ),
        );
        let second = script(
            &dir,
            "second",
            &format!(r#"[ "$1" = "--version" ] && echo second >> "{root}/log"; true"#),
        );
        let cli = cli(&[&first, &second]);
        assert_eq!(
            (cli.executable().unwrap(), cli.executable().unwrap()),
            (first.clone(), first.clone())
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("log"))
                .unwrap()
                .lines()
                .count(),
            1
        );

        fs::write(dir.path().join("fail"), "1").unwrap();
        cli.configure(&first).unwrap_err();
        assert_eq!(cli.executable().unwrap(), second);
    }

    #[test]
    fn a_cached_path_that_stops_being_trusted_is_dropped() {
        let dir = TempDir::new();
        let first = script(&dir, "first", "exit 0");
        let second = script(&dir, "second", "exit 0");
        let cli = cli(&[&first, &second]);
        assert_eq!(cli.executable().unwrap(), first);
        fs::set_permissions(&first, fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(cli.executable().unwrap(), second);
    }

    #[test]
    fn writable_binaries_and_folders_are_not_trusted() {
        let dir = TempDir::new();
        let file = |name: &str, mode| write_mode(&dir.path().join(name), "echo 1.106.4", mode);
        let group = file("group", 0o775);
        let world = file("world", 0o777);
        let in_open_folder = file("open/tailscale", 0o755);
        fs::set_permissions(dir.path().join("open"), fs::Permissions::from_mode(0o777)).unwrap();
        let good = file("good", 0o755);
        for bad in [&group, &world, &in_open_folder] {
            assert!(!is_trusted_executable(bad), "{bad}");
        }
        assert_eq!(
            cli(&[&group, &world, &in_open_folder, &good])
                .resolve()
                .unwrap(),
            good
        );

        // A link is judged both where it is and where it leads.
        let link = dir.path().join("link");
        symlink(&in_open_folder, &link).unwrap();
        assert!(!is_trusted_executable(link.to_str().unwrap()));
        let link = dir.path().join("open/link");
        symlink(&good, &link).unwrap();
        assert!(!is_trusted_executable(link.to_str().unwrap()));
        assert!(!is_trusted_executable("bin/tailscale"));
        assert!(!is_trusted_executable(dir.path().to_str().unwrap()));
    }

    #[test]
    fn system_programs_are_trusted_but_only_tailscale_as_the_app() {
        assert!(is_trusted_executable("/usr/bin/curl"));
        assert!(
            SIGNED_APP_PREFIXES
                .iter()
                .zip(DEFAULT_CANDIDATES)
                .all(|(p, c)| c.starts_with(p))
        );
    }

    #[test]
    fn userspace_mode_stops_before_serve_is_touched() {
        let mock = Mock::new(&status_json("Running", false, true, DNS, CERT), "{}", 0, 0);
        assert_eq!(mock.connect().unwrap_err(), AccessError::tun_required());
        assert_eq!(mock.calls().trim(), "status --json");
    }

    #[test]
    fn a_missing_route_is_added_with_exactly_our_arguments() {
        let mock = Mock::new(&status_json("Running", true, true, DNS, CERT), "{}", 0, 0);
        assert!(mock.connect().unwrap().online);
        assert_eq!(
            mock.calls().lines().collect::<Vec<_>>(),
            [
                "status --json",
                "serve status --json",
                "serve --bg --https=7443 http://127.0.0.1:17581"
            ]
        );
    }

    #[test]
    fn an_existing_route_stays_active_while_offline() {
        let mock = Mock::new(
            &status_json("Running", true, false, DNS, ""),
            &serve_json(HOST, brand::LOCAL_PORT),
            0,
            0,
        );
        let access = mock.connect().unwrap();
        assert_eq!(access.url, "https://mac.tail12345.ts.net:7443");
        assert_eq!(access.addresses, ["100.64.0.1"]);
        assert_eq!((access.peers.len(), access.online), (1, false));
        assert!(!mock.calls().contains("serve --bg"));
    }

    #[test]
    fn funnel_and_conflicts_are_refused_even_while_offline() {
        let status = status_json("Running", true, false, DNS, "");
        let own = serve_json(HOST, brand::LOCAL_PORT);
        let funnel = own.replacen(
            '{',
            &format!(r#"{{"AllowFunnel":{{"{HOST}:7443":true}},"#),
            1,
        );
        for serve in [funnel, serve_json(HOST, 9999)] {
            let error = Mock::new(&status, &serve, 0, 0).connect().unwrap_err();
            assert!(
                !error.is_transient && !error.preserves_remote_origin,
                "{serve}"
            );
        }
    }

    #[test]
    fn a_missing_route_waits_until_we_are_online() {
        let status = status_json("Running", true, false, "new-mac.tail12345.ts.net.", "");
        for serve in [
            "{}".to_owned(),
            serve_json("old-mac.tail12345.ts.net", brand::LOCAL_PORT),
        ] {
            let mock = Mock::new(&status, &serve, 0, 0);
            let error = mock.connect().unwrap_err();
            assert_eq!(error, AccessError::reconnecting_unconfigured());
            assert!(error.is_transient && !error.preserves_remote_origin);
            assert!(!mock.calls().contains("serve --bg"));
        }
    }

    #[test]
    fn transient_outages_keep_the_published_address() {
        let starting = Mock::new(&status_json("Starting", true, false, DNS, ""), "{}", 0, 0);
        let failing = Mock::new("{}", "{}", 1, 0);
        for mock in [&starting, &failing] {
            let error = mock.connect().unwrap_err();
            assert!(error.is_transient && error.preserves_remote_origin);
        }
        assert_eq!(failing.connect().unwrap_err().message, "daemon unavailable");
    }

    #[test]
    fn a_failed_configure_gives_up_the_published_address() {
        let certs = r#""new-mac.tail12345.ts.net""#;
        let status = status_json("Running", true, true, "new-mac.tail12345.ts.net.", certs);
        for serve in [
            "{}".to_owned(),
            serve_json("old-mac.tail12345.ts.net", brand::LOCAL_PORT),
        ] {
            let error = Mock::new(&status, &serve, 0, 1).connect().unwrap_err();
            assert_eq!(
                error,
                AccessError::transient("serve configure failed", false)
            );
        }
    }

    #[test]
    fn silent_failures_report_the_exit_code() {
        let dir = TempDir::new();
        let path = script(&dir, "silent", "exit 7");
        let error = cli(&[&path]).run(&path, &["status"], true).unwrap_err();
        assert_eq!(
            error,
            AccessError::transient("Tailscale exited with code 7.", true)
        );
        let error = cli(&[])
            .run("/nonexistent/tailscale", &["status"], true)
            .unwrap_err();
        assert!(!error.is_transient);
        assert_eq!(
            error.message,
            "Could not run Tailscale: No such file or directory"
        );
    }
}
