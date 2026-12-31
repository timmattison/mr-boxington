use super::*;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, channel};

/// Ends a walk that a broken test forgot, so that the test fails and does not hang.
const HANG: Duration = Duration::from_secs(60);

/// Store walks that stay open until a test releases them.
///
/// A walk ends with the next result that the test sent.
pub(crate) struct HeldWalks {
    started: Receiver<()>,
    ended: Receiver<()>,
    /// `None` makes the worker panic.
    results: Sender<Option<Option<StoreStats>>>,
    clock: Arc<Mutex<Instant>>,
}

impl HeldWalks {
    pub(crate) fn new() -> (Self, StoreWalk) {
        let (start, started) = channel();
        let (end, ended) = channel();
        let (results, released) = channel();
        let released = Mutex::new(released);
        let caller = std::thread::current().id();
        let clock = Arc::new(Mutex::new(Instant::now()));
        let read = move |_: &Path| {
            // A walk on this thread would wait for a release that the same
            // thread must send, thus it must fail here and not hang.
            assert_ne!(
                std::thread::current().id(),
                caller,
                "the walk must not run on the thread that draws and reads the keys"
            );
            let _ = start.send(());
            // This statement drops the guard, so a lost worker poisons nothing.
            let result = released.lock().unwrap().recv_timeout(HANG).ok().flatten();
            result.expect("the test lost this worker")
        };
        let now = Arc::clone(&clock);
        let walk = StoreWalk::new(read, move || {
            let time = *now.lock().unwrap();
            // A worker reads the clock one time, at the end of its walk.
            if std::thread::current().id() != caller {
                let _ = end.send(());
            }
            time
        });
        let held = Self {
            started,
            ended,
            results,
            clock,
        };
        (held, walk)
    }

    /// Let one walk end with `result`. It can be a walk that did not start yet.
    pub(crate) fn release(&self, result: Option<StoreStats>) {
        self.results.send(Some(result)).unwrap();
    }

    /// Let the worker of one walk end with no result.
    pub(crate) fn lose_worker(&self) {
        self.results.send(None).unwrap();
    }

    /// Move the clock of the walks. Time passes only here.
    pub(crate) fn advance(&self, time: Duration) {
        *self.clock.lock().unwrap() += time;
    }

    /// Wait until a walk started that [`Self::started`] did not count.
    pub(crate) fn wait_for_start(&self) {
        self.started.recv_timeout(HANG).expect("no walk started");
    }

    /// How many walks started since the last call.
    pub(crate) fn started(&self) -> usize {
        self.started.try_iter().count()
    }
}

pub(crate) fn stats(objects: u64) -> StoreStats {
    StoreStats {
        objects,
        object_bytes: objects * 1024,
        ..StoreStats::default()
    }
}

#[test]
fn the_store_rests_ten_times_as_long_as_a_walk_and_at_least_one_refresh() {
    for (walk_ms, rest_ms) in [(100, 2_000), (400, 4_000), (10_000, 100_000)] {
        assert_eq!(
            rest_after(Duration::from_millis(walk_ms)),
            Duration::from_millis(rest_ms),
            "after a walk of {walk_ms} ms"
        );
    }
    assert_eq!(rest_after(Duration::MAX), Duration::MAX);
}

#[test]
fn a_worker_that_cannot_start_is_a_walk_that_failed() {
    let (walks, mut walk) = HeldWalks::new();
    let store = Path::new("/store");
    let now = (walk.now)();
    walk.follow(now, Err(std::io::Error::other("no thread left")));
    assert!(matches!(walk.take(), Some(StoreUsage::Unavailable)));

    walks.release(Some(stats(1)));
    walk.start_if_due(store);
    walk.wait();
    assert_eq!(walks.started(), 0, "the store must rest after the failure");
    walks.advance(Duration::from_secs(2));
    walk.start_if_due(store);
    walk.wait();
    assert_eq!(walks.started(), 1);
}

#[test]
fn the_rest_counts_from_the_end_of_a_walk_and_not_from_the_look_at_it() {
    let (walks, mut walk) = HeldWalks::new();
    let store = Path::new("/store");
    walk.start_if_due(store);
    walks.wait_for_start();
    walks.release(Some(stats(1)));
    let ended = walks.ended.recv_timeout(HANG);
    ended.expect("the worker must read the clock at the end of its walk");
    walks.advance(Duration::from_secs(60));
    walk.wait();

    walks.release(Some(stats(1)));
    walk.start_if_due(store);
    walk.wait();
    assert_eq!(walks.started(), 1);
}
