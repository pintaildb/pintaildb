//! A lock for what the threads of a query all use.

use std::sync::{MutexGuard, PoisonError, TryLockError};

/// [`std::sync::Mutex`] as `parking_lot`'s is used: without poisoning, so that a panic in one query doesn't fail those
/// after it.
///
/// `parking_lot`'s calls `sched_yield` a few times before it has a thread sleep until the lock is free. On a machine
/// with other work to do, macOS then lets the thread wait behind that work, long after the lock is free. This one's
/// threads sleep. It is for locks that threads do wait for; for the others either will do.
#[derive(Default)]
pub struct SleepingMutex<T: ?Sized>(std::sync::Mutex<T>);

impl<T> SleepingMutex<T> {
    pub const fn new(value: T) -> Self {
        Self(std::sync::Mutex::new(value))
    }
}

impl<T: ?Sized> SleepingMutex<T> {
    #[inline]
    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What it holds, without locking: no one else can reach it meanwhile.
    pub fn get_mut(&mut self) -> &mut T {
        self.0.get_mut().unwrap_or_else(PoisonError::into_inner)
    }

    /// The lock if no one has it.
    #[inline]
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        match self.0.try_lock() {
            Ok(guard) => Some(guard),
            Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }
}

impl<T: ?Sized + std::fmt::Debug> std::fmt::Debug for SleepingMutex<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_leaves_the_lock_usable() {
        let mutex = SleepingMutex::new(1);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            *mutex.lock() = 2;
            let _guard = mutex.lock();
            panic!("a panic with the lock held, as this test has it");
        }));
        assert!(panicked.is_err());
        assert_eq!(mutex.try_lock().as_deref(), Some(&2));
        let guard = mutex.lock();
        assert!(mutex.try_lock().is_none());
        assert_eq!(*guard, 2);
    }
}
