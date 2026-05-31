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
