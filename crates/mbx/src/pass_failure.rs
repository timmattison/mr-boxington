//! Collections that fail after they removed something, for the tests of what a
//! sweep makes of them.
//!
//! An I/O error partway through a collection gives this state. No test can make
//! that error on each platform and still measure the class afterwards.
use std::cell::Cell;

thread_local! {
    static FAILING: Cell<Option<&'static str>> = const { Cell::new(None) };
}

/// Fails the collections of one class in this thread for as long as it lives.
pub(crate) struct Failing;

impl Failing {
    pub(crate) fn collections_of(class: &'static str) -> Self {
        FAILING.set(Some(class));
        Self
    }
}

impl Drop for Failing {
    fn drop(&mut self) {
        FAILING.set(None);
    }
}

/// The error of a finished collection of `class`, when a test asked for one.
pub(crate) fn check(class: &str) -> jdx_err::Result<()> {
    if FAILING.get() == Some(class) {
        jdx_err::bail!("a collection of {class} failed after its removals");
    }
    Ok(())
}
