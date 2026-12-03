//! Owner-bound resource cleanup and cancellation primitives.
//!
//! This is deliberately not a task executor. A scope owns cleanup callbacks,
//! and its token allows consumers to observe shutdown without owning the scope.
#![allow(dead_code)] // Public API is ahead of its callers until the runtime slices land.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// A cloneable signal that observes its owning scope's shutdown.
#[derive(Clone, Debug)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    /// Returns true once the owner has started shutting down.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// Owns cleanup callbacks and a cancellation signal for a feature or subsystem.
///
/// Cleanup callbacks run in reverse registration order. Shutdown is idempotent.
/// A callback that panics is contained so remaining callbacks still run;
/// `shutdown` returns the number of callbacks that panicked.
pub struct ResourceScope {
    token: CancellationToken,
    cleanups: Vec<Box<dyn FnOnce() + 'static>>,
}

impl ResourceScope {
    /// Create a new resource owner.
    pub fn new() -> Self {
        Self {
            token: CancellationToken {
                cancelled: Arc::new(AtomicBool::new(false)),
            },
            cleanups: Vec::new(),
        }
    }

    /// Obtain a cloneable cancellation signal.
    pub fn token(&self) -> CancellationToken {
        self.token.clone()
    }

    /// Register cleanup for a resource owned by this scope.
    ///
    /// Returns true if retained for shutdown, or false if shutdown already
    /// started and the callback was run immediately.
    pub fn register_cleanup<F>(&mut self, cleanup: F) -> bool
    where
        F: FnOnce() + 'static,
    {
        if self.is_shutdown() {
            let _ = catch_unwind(AssertUnwindSafe(cleanup));
            false
        } else {
            self.cleanups.push(Box::new(cleanup));
            true
        }
    }

    /// Signal cancellation and run all registered cleanup callbacks.
    ///
    /// Returns the number of cleanup callbacks that panicked.
    pub fn shutdown(&mut self) -> usize {
        self.token.cancelled.store(true, Ordering::Release);
        let mut panics = 0;

        while let Some(cleanup) = self.cleanups.pop() {
            if catch_unwind(AssertUnwindSafe(cleanup)).is_err() {
                panics += 1;
            }
        }

        panics
    }

    /// Whether this scope has begun shutdown.
    pub fn is_shutdown(&self) -> bool {
        self.token.is_cancelled()
    }
}

impl Default for ResourceScope {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ResourceScope {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    fn token_observes_shutdown() {
        let mut owner = ResourceScope::new();
        let token = owner.token();
        assert!(!token.is_cancelled());
        owner.shutdown();
        assert!(token.is_cancelled());
    }

    #[test]
    fn cleanup_runs_in_reverse_registration_order() {
        let mut owner = ResourceScope::new();
        let order = Rc::new(RefCell::new(Vec::new()));

        for value in 1..=3 {
            let order = Rc::clone(&order);
            owner.register_cleanup(move || order.borrow_mut().push(value));
        }

        owner.shutdown();
        assert_eq!(*order.borrow(), vec![3, 2, 1]);
    }

    #[test]
    fn shutdown_is_idempotent() {
        let mut owner = ResourceScope::new();
        let count = Rc::new(RefCell::new(0));
        let count_for_cleanup = Rc::clone(&count);

        owner.register_cleanup(move || *count_for_cleanup.borrow_mut() += 1);
        owner.shutdown();
        owner.shutdown();

        assert_eq!(*count.borrow(), 1);
    }

    #[test]
    fn drop_runs_cleanup() {
        let count = Rc::new(RefCell::new(0));
        {
            let mut owner = ResourceScope::new();
            let count_for_cleanup = Rc::clone(&count);
            owner.register_cleanup(move || *count_for_cleanup.borrow_mut() += 1);
        }
        assert_eq!(*count.borrow(), 1);
    }

    #[test]
    fn cleanup_registered_after_shutdown_runs_immediately() {
        let mut owner = ResourceScope::new();
        owner.shutdown();

        let count = Rc::new(RefCell::new(0));
        let count_for_cleanup = Rc::clone(&count);
        let retained = owner.register_cleanup(move || *count_for_cleanup.borrow_mut() += 1);

        assert!(!retained);
        assert_eq!(*count.borrow(), 1);
    }

    #[test]
    fn cleanup_panics_do_not_prevent_remaining_cleanup() {
        let mut owner = ResourceScope::new();
        let count = Rc::new(RefCell::new(0));
        let count_for_cleanup = Rc::clone(&count);

        owner.register_cleanup(|| panic!("intentional test panic"));
        owner.register_cleanup(move || *count_for_cleanup.borrow_mut() += 1);

        assert_eq!(owner.shutdown(), 1);
        assert_eq!(*count.borrow(), 1);
        assert!(owner.is_shutdown());
    }
}
