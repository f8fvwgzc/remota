//! Shared by this crate's tests.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use remota_core::{PlatformError, Result};

use crate::peer_http::{PeerRequest, PeerResponse, PeerTransport};

/// A private temporary folder, removed when dropped.
pub(crate) struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> Self {
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes).unwrap();
        let name = format!("remota-tailnet-{:016x}", u64::from_ne_bytes(bytes));
        let dir = std::env::temp_dir().join(name);
        fs::create_dir(&dir).unwrap();
        Self(dir)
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

/// Polls until `condition` holds, failing after a few seconds.
pub(crate) fn eventually(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

type Answer = Box<dyn Fn(usize, &PeerRequest) -> Result<(u16, String)> + Send + Sync>;

/// Answers requests from a script and records them.
pub(crate) struct FakeTransport {
    answer: Answer,
    requests: Mutex<Vec<PeerRequest>>,
    timings: (Duration, Duration),
}

impl FakeTransport {
    fn new(
        answer: impl Fn(usize, &PeerRequest) -> Result<(u16, String)> + Send + Sync + 'static,
    ) -> Self {
        let timings = (Duration::from_millis(5), Duration::from_millis(2));
        Self {
            answer: Box::new(answer),
            requests: Mutex::default(),
            timings,
        }
    }

    pub fn answering(answers: Vec<Result<(u16, String)>>) -> Self {
        Self::new(move |call, _| answers[call].clone())
    }

    /// Everything not listed is unreachable.
    pub fn by_url(answers: &[(&str, u16, &str)]) -> Self {
        let answers: HashMap<_, _> = answers
            .iter()
            .map(|(url, status, body)| ((*url).to_owned(), (*status, (*body).to_owned())))
            .collect();
        Self::new(move |_, request| {
            answers
                .get(&request.url)
                .cloned()
                .ok_or_else(|| PlatformError::internal("unreachable"))
        })
    }

    pub fn echoing_host(body: impl Fn(&str) -> String + Send + Sync + 'static) -> Self {
        Self::new(move |_, request| {
            let host = request
                .url
                .trim_start_matches("https://")
                .split('.')
                .next()
                .unwrap();
            Ok((200, body(host)))
        })
    }

    pub fn with_timings(mut self, total: Duration, exchange: Duration) -> Self {
        self.timings = (total, exchange);
        self
    }

    pub fn requests(&self) -> Vec<PeerRequest> {
        self.requests.lock().clone()
    }
}

impl PeerTransport for FakeTransport {
    fn send(&self, request: &PeerRequest) -> Result<PeerResponse> {
        let call = {
            let mut requests = self.requests.lock();
            requests.push(request.clone());
            requests.len() - 1
        };
        let (status, body) = (self.answer)(call, request)?;
        let (total, exchange) = self.timings;
        Ok(PeerResponse {
            status,
            body: body.into_bytes(),
            total,
            exchange,
        })
    }
}
