//! Poison-free lock helpers (SEC-H1).
//!
//! A panic while a std `Mutex`/`RwLock` is held *poisons* it, after which every
//! `.lock().unwrap()` panics too — turning one transient panic (e.g. a guest
//! that trips a host-side panic mid-invocation) into a permanent, host-wide DoS.
//!
//! Our critical sections never leave shared state logically corrupt on panic:
//! the worst case is a half-updated cache or registry entry we can recompute or
//! overwrite. Recovering the guard via `into_inner()` is therefore safe and
//! strictly more available than propagating poison. Use `lock_safe()` /
//! `read_safe()` / `write_safe()` instead of `.lock()/.read()/.write().unwrap()`.

use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

pub trait LockExt<T> {
    /// Lock, recovering the guard if the lock was poisoned by a prior panic.
    fn lock_safe(&self) -> MutexGuard<'_, T>;
}

impl<T> LockExt<T> for Mutex<T> {
    fn lock_safe(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub trait RwLockExt<T> {
    /// Read-lock, recovering the guard if the lock was poisoned.
    fn read_safe(&self) -> RwLockReadGuard<'_, T>;
    /// Write-lock, recovering the guard if the lock was poisoned.
    fn write_safe(&self) -> RwLockWriteGuard<'_, T>;
}

impl<T> RwLockExt<T> for RwLock<T> {
    fn read_safe(&self) -> RwLockReadGuard<'_, T> {
        self.read().unwrap_or_else(|e| e.into_inner())
    }
    fn write_safe(&self) -> RwLockWriteGuard<'_, T> {
        self.write().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn mutex_lock_safe_recovers_from_poison() {
        let m = Arc::new(Mutex::new(5_i32));
        // Poison the lock by panicking while it is held on another thread.
        let m2 = m.clone();
        let _ = std::thread::spawn(move || {
            let _g = m2.lock_safe();
            // Unwinding while the guard is held poisons the lock.
            panic!("poison");
        })
        .join();
        // lock_safe recovers the guard rather than propagating the poison.
        *m.lock_safe() += 1;
        assert_eq!(*m.lock_safe(), 6);
    }

    #[test]
    fn rwlock_read_and_write_safe_round_trip_and_recover() {
        let rw = Arc::new(RwLock::new(String::from("a")));
        rw.write_safe().push('b');
        assert_eq!(&*rw.read_safe(), "ab");
        // Poison via a panic while the write guard is held, then keep working.
        let rw2 = rw.clone();
        let _ = std::thread::spawn(move || {
            let _g = rw2.write_safe();
            panic!("poison");
        })
        .join();
        rw.write_safe().push('c');
        assert_eq!(&*rw.read_safe(), "abc");
    }
}
