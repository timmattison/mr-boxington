use super::*;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, channel};

/// Store walks that stay open until a test releases them.
///
/// A walk ends with the next result that the test sent. A walk that waits when
/// the test drops this value ends with a panic, thus with no result.
pub(crate) struct HeldWalks {
    started: Receiver<()>,
    results: Sender<Option<StoreStats>>,
}

impl HeldWalks {
    pub(crate) fn new() -> (Self, StoreWalk) {
        let (start, started) = channel();
        let (results, released) = channel();
        let released = Mutex::new(released);
        let caller = std::thread::current().id();
        let walk = StoreWalk::new(move |_| {
            // A walk on this thread would wait for a release that the same
            // thread must send, thus it must fail here and not hang.
            assert_ne!(
                std::thread::current().id(),
                caller,
                "the walk must not run on the thread that draws and reads the keys"
            );
            let _ = start.send(());
            let released = released.lock().unwrap();
            released.recv().expect("the test released no result")
        });
        (Self { started, results }, walk)
    }

    /// Let one walk end with `result`. It can be a walk that did not start yet.
    pub(crate) fn release(&self, result: Option<StoreStats>) {
        self.results.send(result).unwrap();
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
