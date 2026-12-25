//! A value that is slow to load, refreshed in the background once it is too old.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

type Load<T> = Box<dyn Fn() -> T + Send + Sync>;
type ServeStale<T> = Box<dyn Fn(&T) -> bool + Send + Sync>;

pub struct StatusCache<T> {
    shared: Arc<Shared<T>>,
}

struct Shared<T> {
    ttl: Duration,
    serve_stale: ServeStale<T>,
    load: Load<T>,
    state: Mutex<State<T>>,
}

struct State<T> {
    cached: Option<(T, Instant)>,
    /// Raised by every `invalidate`, so a load that was already running is not kept.
    generation: u64,
    refreshing: bool,
    waiters: Vec<mpsc::Sender<T>>,
}

enum Lookup<T> {
    Ready(T),
    Wait(mpsc::Receiver<T>),
}

impl<T: Clone + Send + 'static> StatusCache<T> {
    /// A value older than `ttl` is still returned at once when `serve_stale` accepts it, and
    /// replaced in the background. Otherwise the caller waits for a new one.
    pub fn new(
        ttl: Duration,
        serve_stale: impl Fn(&T) -> bool + Send + Sync + 'static,
        load: impl Fn() -> T + Send + Sync + 'static,
    ) -> Self {
        let state = State {
            cached: None,
            generation: 0,
            refreshing: false,
            waiters: Vec::new(),
        };
        Self {
            shared: Arc::new(Shared {
                ttl,
                serve_stale: Box::new(serve_stale),
                load: Box::new(load),
                state: Mutex::new(state),
            }),
        }
    }

    /// Forgets the value and starts loading a new one.
    pub fn invalidate(&self) {
        let start = {
            let mut state = self.shared.state.lock();
            state.generation += 1;
            state.cached = None;
            !std::mem::replace(&mut state.refreshing, true)
        };
        if start {
            self.refresh_in_background();
        }
    }

    pub fn snapshot(&self) -> T {
        let (lookup, start) = self.look_up();
        if start {
            self.refresh_in_background();
        }
        match lookup {
            Lookup::Ready(value) => value,
            Lookup::Wait(value) => value.recv().unwrap_or_else(|_| (self.shared.load)()),
        }
    }

    /// Also says whether the caller must start a refresh.
    fn look_up(&self) -> (Lookup<T>, bool) {
        let shared = &self.shared;
        let mut state = shared.state.lock();
        if let Some((value, loaded_at)) = &state.cached {
            let stale = loaded_at.elapsed() >= shared.ttl;
            if !stale || (shared.serve_stale)(value) {
                let value = value.clone();
                let start = stale && !std::mem::replace(&mut state.refreshing, true);
                return (Lookup::Ready(value), start);
            }
        }
        let (sender, receiver) = mpsc::channel();
        state.waiters.push(sender);
        (
            Lookup::Wait(receiver),
            !std::mem::replace(&mut state.refreshing, true),
        )
    }

    fn refresh_in_background(&self) {
        let shared = Arc::clone(&self.shared);
        let spawned = thread::Builder::new()
            .name("status-cache".into())
            .spawn(move || shared.refresh());
        if let Err(error) = spawned {
            log::warn!("Status refresh runs inline: {error}");
            self.shared.refresh();
        }
    }
}

impl<T: Clone> Shared<T> {
    fn refresh(&self) {
        loop {
            let generation = self.state.lock().generation;
            let loaded = catch_unwind(AssertUnwindSafe(|| (self.load)()));
            let Ok(value) = loaded else {
                let mut state = self.state.lock();
                state.refreshing = false;
                // Whoever is waiting now loads the value itself.
                state.waiters.clear();
                return;
            };
            let waiters = {
                let mut state = self.state.lock();
                if state.generation != generation {
                    continue;
                }
                state.cached = Some((value.clone(), Instant::now()));
                state.refreshing = false;
                std::mem::take(&mut state.waiters)
            };
            for waiter in waiters {
                // A send fails only when that caller is gone.
                let _ = waiter.send(value.clone());
            }
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    use super::*;
    use crate::fakes::wait_until;

    /// Loads 1, 2, 3 and so on. Odd values may be served stale.
    fn counting(ttl: Duration, load_time: Duration) -> (StatusCache<usize>, Arc<AtomicUsize>) {
        let loads = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&loads);
        let cache = StatusCache::new(
            ttl,
            |value| value % 2 == 1,
            move || {
                let value = counter.fetch_add(1, SeqCst) + 1;
                thread::sleep(load_time);
                value
            },
        );
        (cache, loads)
    }

    #[test]
    fn a_fresh_value_is_loaded_once() {
        let (cache, loads) = counting(Duration::from_secs(60), Duration::ZERO);
        assert_eq!(
            (cache.snapshot(), cache.snapshot(), loads.load(SeqCst)),
            (1, 1, 1)
        );
    }

    #[test]
    fn concurrent_first_readers_share_one_load() {
        let (cache, loads) = counting(Duration::from_secs(60), Duration::from_millis(50));
        thread::scope(|scope| {
            let readers: Vec<_> = (0..8).map(|_| scope.spawn(|| cache.snapshot())).collect();
            for reader in readers {
                assert_eq!(reader.join().unwrap(), 1);
            }
        });
        assert_eq!(loads.load(SeqCst), 1);
    }

    #[test]
    fn a_stale_value_is_served_only_when_acceptable() {
        let (cache, loads) = counting(Duration::ZERO, Duration::ZERO);
        assert_eq!(cache.snapshot(), 1);
        assert_eq!(cache.snapshot(), 1, "1 is served stale while 2 loads");
        assert!(wait_until(|| loads.load(SeqCst) == 2));
        assert!(wait_until(|| !cache.shared.state.lock().refreshing));
        assert_eq!(
            cache.snapshot(),
            3,
            "2 may not be served stale, so the caller waits for 3"
        );
    }

    #[test]
    fn a_panicking_load_leaves_nobody_waiting() {
        let loads = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&loads);
        let cache = Arc::new(StatusCache::new(
            Duration::from_secs(60),
            |_| true,
            move || match counter.fetch_add(1, SeqCst) + 1 {
                1 => panic!("boom"),
                value => value,
            },
        ));
        for expected in [2, 3, 3] {
            let cache = Arc::clone(&cache);
            let reader = thread::spawn(move || cache.snapshot());
            assert!(wait_until(|| reader.is_finished()));
            assert_eq!(reader.join().unwrap(), expected);
        }
    }

    #[test]
    fn invalidating_discards_a_running_load() {
        let (cache, loads) = counting(Duration::from_secs(60), Duration::from_millis(50));
        thread::scope(|scope| {
            let reader = scope.spawn(|| cache.snapshot());
            assert!(wait_until(|| loads.load(SeqCst) == 1));
            cache.invalidate();
            assert_eq!(reader.join().unwrap(), 2);
        });
        cache.invalidate();
        assert_eq!(cache.snapshot(), 3);
    }
}
