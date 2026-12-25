//! Mouse, keyboard and text injection, and the root daemon that takes over while macOS keeps other
//! apps' events out (password fields and the lock screen).

mod client;
mod code_signing;
mod console_user;
mod daemon;
mod frame;
mod keys;
mod layout;
mod peer_socket;
mod service;
mod session;

pub use daemon::run as run_daemon;
pub use frame::{InputFrame, RawPoint};
pub use keys::{KeyStroke, LayoutMap};
pub use service::{DaemonStatus, daemon_plist_name, daemon_status, set_daemon_enabled};
pub use session::{InputBackend, InputSession};

#[cfg(test)]
mod test_support {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A fresh folder, deleted when dropped. Its path is short enough for a Unix socket.
    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new(name: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let unique = NEXT.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("remota-{name}-{}-{unique}", process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}
