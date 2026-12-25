//! Runs `scripts/build-app.sh` on a copy of the project, with stand-ins for cargo and for the
//! user's certificate.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

const CERTIFICATE: &str = "Test Certificate";

const CARGO: &str = r#"#!/bin/bash
case $1 in
    pkgid) echo 'path+file:///remota#remota-app@1.2.3' ;;
    metadata) echo '{"packages": []}' ;;
esac
"#;

/// Signs ad hoc instead, which needs no key, and keeps every other argument.
const CODESIGN: &str = r#"#!/bin/bash
exec /usr/bin/codesign "${@/#Test Certificate/-}"
"#;

struct Project(PathBuf);

impl Project {
    fn new() -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let name = format!("remota-build-{}-{count}", std::process::id());
        let copy = Self(std::env::temp_dir().join(name));
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for dir in ["bin", "packaging", "scripts", "target/release"] {
            fs::create_dir_all(copy.0.join(dir)).unwrap();
        }
        for file in [
            "LICENSE",
            "NOTICE.md",
            "README.md",
            "scripts/build-app.sh",
            "scripts/third-party-licenses.py",
        ] {
            fs::copy(source.join(file), copy.0.join(file)).unwrap();
        }
        for file in fs::read_dir(source.join("packaging")).unwrap() {
            let file = file.unwrap();
            let to = copy.0.join("packaging").join(file.file_name());
            fs::copy(file.path(), to).unwrap();
        }
        let program = copy.0.join("target/release/remota");
        fs::copy(env!("CARGO_BIN_EXE_remota"), program).unwrap();
        for (tool, script) in [("cargo", CARGO), ("codesign", CODESIGN)] {
            let path = copy.0.join("bin").join(tool);
            fs::write(&path, script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        copy
    }

    fn build(&self, identity: &str) -> Output {
        Command::new(self.0.join("scripts/build-app.sh"))
            .env("PATH", format!("{}/bin:/usr/bin:/bin", self.0.display()))
            .env("SIGN_IDENTITY", identity)
            .output()
            .unwrap()
    }

    /// What `codesign` says about the last app, which must be complete.
    fn signature(&self) -> String {
        let app = self.0.join("dist/Remota.app");
        let codesign = |options: &[&str]| {
            let output = Command::new("/usr/bin/codesign")
                .args(options)
                .arg(&app)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stderr).into_owned();
            assert!(output.status.success(), "{text}");
            text
        };
        codesign(&["--verify", "--deep", "--strict"]);
        codesign(&["--display", "--verbose"])
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn only_a_certificate_turns_on_the_hardened_runtime() {
    let project = Project::new();
    for (identity, hardened) in [(CERTIFICATE, true), ("-", false)] {
        let output = project.build(identity);
        assert!(output.status.success(), "{output:?}");
        let signature = project.signature();
        assert_eq!(signature.contains("runtime"), hardened, "{signature}");
    }
}

#[test]
fn a_failed_build_keeps_the_last_app() {
    let project = Project::new();
    assert!(project.build("-").status.success());
    let before = project.signature();
    fs::write(project.0.join("scripts/third-party-licenses.py"), "exit(1)").unwrap();
    assert!(!project.build("-").status.success());
    assert_eq!(project.signature(), before);
}
