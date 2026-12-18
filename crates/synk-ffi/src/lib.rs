//! Shared Rust engine behind the Android `aa.synk` app, compiled into `libsynk_ffi.so`.
//!
//! `engine` owns the connection, pointer path and transfers on top of `synk-core`'s handshake and
//! session runner; `jni_bridge` is the thin `extern "system"` layer Kotlin calls.

#[cfg(any(test, target_os = "android"))]
mod crash;
mod discovery;
pub mod engine;
pub mod events;
mod hosts;
pub mod incoming;
pub mod jni_bridge;
mod jni_storage;
pub mod outgoing;
mod session;
mod spool;
pub mod storage;
pub mod telemetry;
pub mod trust;

use std::sync::{Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// Poison-tolerant locking: a panic on one thread must not turn every later call into a panic.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn read<T>(rw: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    rw.read().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn write<T>(rw: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    rw.write().unwrap_or_else(PoisonError::into_inner)
}
