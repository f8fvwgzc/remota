//! Clipboard sync, file uploads and downloads, and dropping files onto the desktop.

mod clipboard;
mod drag;
mod drag_session;
mod events;
mod folders;
mod paste;
mod paths;
mod probe;
mod strings;
mod uploads;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use parking_lot::Mutex;
use remota_core::Result;
use remota_core::traits::{
    ClipboardFile, ClipboardSink, DropHost, DropPoint, DropResult, DropTarget, TransferHost,
    UploadRequest, UploadTarget,
};

use self::clipboard::Clipboard;
use self::drag::FileDrag;
use self::drag_session::LiveDragHost;
use self::folders::Folders;
use self::paste::{Desktop, PasteTiming};
use self::probe::DropProbe;
use self::uploads::Uploads;

pub use self::clipboard::Board;
pub use self::uploads::Places;

const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// The clipboard as the watcher thread sees it.
struct Watched {
    clipboard: Clipboard,
    sink: Mutex<Option<ClipboardSink>>,
}

impl Watched {
    fn poll(&self) {
        let sink = self.sink.lock().clone();
        if let (Some(frame), Some(sink)) = (self.clipboard.poll(), sink) {
            sink(frame);
        }
    }
}

/// Clipboard calls wait for the main thread, so its event loop has to be running.
pub struct MacTransfer {
    watched: Arc<Watched>,
    folders: Arc<Folders>,
    uploads: Uploads,
    /// Dropping the sender stops the watcher thread.
    watcher: Mutex<Option<mpsc::Sender<()>>>,
}

impl Default for MacTransfer {
    fn default() -> Self {
        Self::new(Board::General, Places::default())
    }
}

impl MacTransfer {
    /// Tests pass a named board and temporary places, to stay away from the user's own.
    pub fn new(board: Board, places: Places) -> Self {
        let clipboard = Clipboard::new(board, places.clipboard.clone());
        let folders = Arc::new(Folders::default());
        Self {
            watched: Arc::new(Watched {
                clipboard,
                sink: Mutex::default(),
            }),
            uploads: Uploads::new(places, folders.clone()),
            folders,
            watcher: Mutex::default(),
        }
    }
}

impl TransferHost for MacTransfer {
    fn set_clipboard_sink(&self, sink: ClipboardSink) {
        *self.watched.sink.lock() = Some(sink);
    }

    fn set_watching(&self, active: bool) {
        let mut watcher = self.watcher.lock();
        if !active {
            *watcher = None;
            return;
        }
        if watcher.is_some() {
            return;
        }
        let (keep_running, stop) = mpsc::channel();
        let watched = self.watched.clone();
        // All of it on the new thread: the caller may be one the main thread is waiting for.
        let run = move || {
            watched.clipboard.mark_seen();
            watched.clipboard.prune_files();
            while stop.recv_timeout(POLL_INTERVAL) == Err(RecvTimeoutError::Timeout) {
                watched.poll();
            }
        };
        match std::thread::Builder::new()
            .name("clipboard-watch".into())
            .spawn(run)
        {
            Ok(_) => *watcher = Some(keep_running),
            Err(error) => log::warn!("Cannot watch the clipboard: {error}"),
        }
    }

    fn clipboard_text(&self) -> String {
        self.watched.clipboard.text()
    }

    fn set_clipboard_content(&self, text: Option<&str>, html: Option<&str>) -> Result<()> {
        self.watched.clipboard.set_content(text, html)
    }

    fn resolve_clipboard_files(&self, names: &[String]) -> Result<Vec<ClipboardFile>> {
        self.watched.clipboard.resolve_files(names)
    }

    fn write_clipboard_files(&self, files: &[ClipboardFile]) {
        self.watched.clipboard.write_files(files);
    }

    fn register_probed_folder(&self, path: &str) -> Option<String> {
        self.folders.register(path)
    }

    fn create_upload(&self, request: UploadRequest) -> Result<UploadTarget> {
        self.uploads.create(&request)
    }

    fn lookup_download(&self, token: &str) -> Option<(PathBuf, String)> {
        self.watched.clipboard.download(token)
    }
}

/// Dropping and pasting must happen off the main thread, which has to be free to handle the events.
pub struct MacDrop {
    probe: DropProbe,
    drag: FileDrag<LiveDragHost>,
}

impl Default for MacDrop {
    fn default() -> Self {
        Self::new()
    }
}

impl MacDrop {
    pub fn new() -> Self {
        Self {
            probe: DropProbe::default(),
            drag: FileDrag::new(LiveDragHost),
        }
    }

    /// Ends a drag in progress, releasing the mouse button, and refuses new ones. For use when the
    /// app quits.
    pub fn cancel_drags(&self) {
        self.drag.cancel();
    }
}

impl DropHost for MacDrop {
    fn probe(&self, point: DropPoint) -> DropTarget {
        self.probe.probe(point)
    }

    fn drop_files(
        &self,
        files: &[ClipboardFile],
        point: DropPoint,
        paste: &dyn Fn() -> bool,
    ) -> DropResult {
        self.drag.drop_files(files, point, paste)
    }

    fn paste_at(&self, point: DropPoint) -> bool {
        if !events::may_post() {
            return false;
        }
        let point = probe::screen_point(point);
        paste::paste_into(
            probe::app_at(point),
            &mut Desktop::at(point),
            PasteTiming::default(),
        )
    }
}

#[cfg(test)]
mod tests {
    use remota_core::control_frame::{ControlFrame, decode};

    use super::clipboard::testing::{PrivateBoard, has_seen_any};
    use super::paths::testing::TempDir;
    use super::*;

    const TEXT: &str = "public.utf8-plain-text";

    fn transfer(board: &PrivateBoard, tmp: &TempDir) -> MacTransfer {
        let places = Places {
            desktop: tmp.join("Desktop"),
            downloads: tmp.join("Downloads"),
            clipboard: tmp.join("Clipboard"),
        };
        MacTransfer::new(board.board(), places)
    }

    fn is_shared<T: Send + Sync>(_: &T) {}

    #[test]
    fn the_sink_hears_of_changes_only_while_watching() {
        let (board, tmp) = (PrivateBoard::new(), TempDir::new());
        let transfer = transfer(&board, &tmp);
        is_shared(&transfer);
        let (tx, frames) = mpsc::channel();
        let tx = Mutex::new(tx);
        transfer.set_clipboard_sink(Arc::new(move |frame| tx.lock().send(frame).unwrap()));
        let soon = Duration::from_secs(10);
        let quiet = POLL_INTERVAL * 3 / 2;

        board.copy(&[(TEXT, b"before")]);
        assert_eq!(frames.recv_timeout(quiet), Err(RecvTimeoutError::Timeout));
        transfer.set_watching(true);
        transfer.set_watching(true);
        while !has_seen_any(&transfer.watched.clipboard) {
            std::thread::sleep(Duration::from_millis(1));
        }
        board.copy(&[(TEXT, b"after")]);
        let frame = decode(&frames.recv_timeout(soon).unwrap());
        assert_eq!(
            frame,
            Some(ControlFrame::ClipboardText {
                fetch: false,
                text: "after".into()
            })
        );
        transfer.set_clipboard_content(Some("ours"), None).unwrap();
        assert_eq!(frames.recv_timeout(quiet), Err(RecvTimeoutError::Timeout));

        transfer.set_watching(false);
        board.copy(&[(TEXT, b"unwatched")]);
        assert_eq!(frames.recv_timeout(quiet), Err(RecvTimeoutError::Timeout));
        assert_eq!(transfer.clipboard_text(), "unwatched");
    }

    #[test]
    fn an_upload_can_be_put_on_the_clipboard() {
        let (board, tmp) = (PrivateBoard::new(), TempDir::new());
        let transfer = transfer(&board, &tmp);
        let request = UploadRequest {
            filename: "a%20b.txt".into(),
            destination: "clipboard".into(),
            transfer_id: Some("t1".into()),
            ..Default::default()
        };
        let target = transfer.create_upload(request).unwrap();
        assert_eq!(target.relative_path, "t1/a b.txt");
        transfer
            .set_clipboard_files(&[target.relative_path])
            .unwrap();
        assert_eq!(
            transfer
                .resolve_clipboard_files(&["t1/a b.txt".into()])
                .unwrap()[0]
                .path,
            target.path
        );
        assert_eq!(
            transfer
                .set_clipboard_files(&["../x".into()])
                .unwrap_err()
                .status,
            400
        );
        assert_eq!(transfer.lookup_download("unknown"), None);
    }

    #[test]
    fn dropping_nothing_does_nothing() {
        let drop = MacDrop::new();
        is_shared(&drop);
        let point = DropPoint {
            x: 0.5,
            y: 0.5,
            display: 0,
        };
        assert_eq!(
            drop.drop_files(&[], point, &|| panic!("nothing to paste")),
            DropResult::default()
        );
        drop.cancel_drags();
        let file = ClipboardFile {
            path: tmp_path(),
            is_regular_file: true,
        };
        assert_eq!(
            drop.drop_files(&[file], point, &|| panic!("cancelled")),
            DropResult::default()
        );
    }

    fn tmp_path() -> PathBuf {
        std::env::temp_dir().join("never-dropped")
    }
}
