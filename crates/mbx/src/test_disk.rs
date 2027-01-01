//! A disk whose free space a test decides.
//!
//! How much the disk of the test has free changes while the test runs, thus no
//! test can make that disk short by a few bytes.
use crate::util::DiskSpace;
use std::cell::RefCell;
use std::rc::Rc;

type Available = Rc<dyn Fn() -> u64>;

thread_local! {
    static AVAILABLE: RefCell<Option<Available>> = const { RefCell::new(None) };
}

/// Stands in for each disk that this thread measures, for as long as it lives.
pub(crate) struct TestDisk;

impl TestDisk {
    /// `available` gives the free bytes each time that the disk is measured.
    pub(crate) fn with_available(available: impl Fn() -> u64 + 'static) -> Self {
        AVAILABLE.set(Some(Rc::new(available)));
        Self
    }
}

impl Drop for TestDisk {
    fn drop(&mut self) {
        AVAILABLE.set(None);
    }
}

/// The space of the disk that a test put in place of the real ones.
pub(crate) fn space() -> Option<DiskSpace> {
    let available = AVAILABLE.with_borrow(Clone::clone)?;
    Some(DiskSpace {
        total: u64::MAX,
        available: available(),
    })
}
