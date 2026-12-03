//! P5 proof: one shared service, many consumers, lifetime-bound leases.
//!
//! A consumer holds a lease only while it is active. The service starts when
//! the first lease is taken and stops when the last lease is dropped, so
//! suspend, disable, and removal all release the shared work without special
//! cases at the call site.

use std::{cell::RefCell, rc::Rc};

#[derive(Debug, Default)]
struct ServiceInner {
    active: usize,
    starts: u32,
    stops: u32,
}

/// Shared service handle. Cloning it does not start work.
#[derive(Clone)]
pub struct SharedService {
    inner: Rc<RefCell<ServiceInner>>,
}

impl SharedService {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(RefCell::new(ServiceInner::default())),
        }
    }

    /// Takes a lease, starting the service on the first active consumer.
    pub fn lease(&self) -> Lease {
        let mut inner = self.inner.borrow_mut();

        if inner.active == 0 {
            inner.starts += 1;
        }
        inner.active += 1;

        Lease {
            inner: Rc::clone(&self.inner),
        }
    }

    /// Number of live leases.
    pub fn active(&self) -> usize {
        self.inner.borrow().active
    }

    /// Times the service started from zero leases.
    pub fn starts(&self) -> u32 {
        self.inner.borrow().starts
    }

    /// Times the last lease was released.
    pub fn stops(&self) -> u32 {
        self.inner.borrow().stops
    }
}

impl Default for SharedService {
    fn default() -> Self {
        Self::new()
    }
}

/// Lifetime-bound use of a shared service.
pub struct Lease {
    inner: Rc<RefCell<ServiceInner>>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut inner = self.inner.borrow_mut();
        inner.active -= 1;

        if inner.active == 0 {
            inner.stops += 1;
        }
    }
}

/// Feature lifecycle for one consumer of a shared service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifecycle {
    Active,
    Suspended,
    Disabled,
}

/// One feature that borrows a service only while active.
pub struct Consumer {
    service: SharedService,
    lease: Option<Lease>,
    state: Lifecycle,
}

impl Consumer {
    pub fn new(service: &SharedService) -> Self {
        Self {
            service: service.clone(),
            lease: None,
            state: Lifecycle::Disabled,
        }
    }

    pub fn state(&self) -> Lifecycle {
        self.state
    }

    /// Enables or resumes the consumer.
    pub fn activate(&mut self) {
        if self.state == Lifecycle::Active {
            return;
        }

        self.lease = Some(self.service.lease());
        self.state = Lifecycle::Active;
    }

    /// Stops this consumer's work while keeping it configured.
    pub fn suspend(&mut self) {
        if self.state != Lifecycle::Active {
            return;
        }

        self.lease = None;
        self.state = Lifecycle::Suspended;
    }

    /// Removes the consumer and releases its lease.
    pub fn disable(&mut self) {
        self.lease = None;
        self.state = Lifecycle::Disabled;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_consumer_starts_once_and_second_shares_it() {
        let service = SharedService::new();
        let mut first = Consumer::new(&service);
        let mut second = Consumer::new(&service);

        first.activate();
        assert_eq!(service.active(), 1);
        assert_eq!(service.starts(), 1);

        second.activate();
        assert_eq!(service.active(), 2);
        assert_eq!(service.starts(), 1);
    }

    #[test]
    fn removing_one_consumer_does_not_stop_the_other() {
        let service = SharedService::new();
        let mut first = Consumer::new(&service);
        let mut second = Consumer::new(&service);
        first.activate();
        second.activate();

        first.disable();
        assert_eq!(service.active(), 1);
        assert_eq!(service.stops(), 0);

        second.activate();
        assert_eq!(service.active(), 1);
        assert_eq!(service.starts(), 1);
    }

    #[test]
    fn last_suspend_stops_and_resume_starts_again() {
        let service = SharedService::new();
        let mut consumer = Consumer::new(&service);
        consumer.activate();
        consumer.suspend();

        assert_eq!(service.active(), 0);
        assert_eq!(service.stops(), 1);

        consumer.activate();
        assert_eq!(service.active(), 1);
        assert_eq!(service.starts(), 2);
    }

    #[test]
    fn disable_releases_and_is_idempotent() {
        let service = SharedService::new();
        let mut consumer = Consumer::new(&service);
        consumer.activate();

        consumer.disable();
        consumer.disable();
        consumer.suspend();

        assert_eq!(consumer.state(), Lifecycle::Disabled);
        assert_eq!(service.active(), 0);
        assert_eq!(service.stops(), 1);
    }

    #[test]
    fn dropping_active_consumer_releases_lease() {
        let service = SharedService::new();
        {
            let mut consumer = Consumer::new(&service);
            consumer.activate();
        }

        assert_eq!(service.active(), 0);
        assert_eq!(service.stops(), 1);
    }

    #[test]
    fn repeated_cycles_do_not_leak_leases() {
        let service = SharedService::new();

        for _ in 0..100 {
            let mut consumer = Consumer::new(&service);
            consumer.activate();
            consumer.suspend();
        }

        assert_eq!(service.active(), 0);
        assert_eq!(service.starts(), 100);
        assert_eq!(service.stops(), 100);
    }
}
