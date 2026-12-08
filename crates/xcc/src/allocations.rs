//! **The allocation counter**, shared by everything that measures this compiler's work.
//!
//! It is a number rather than an allocator on purpose: **the library denies `unsafe` code**
//! (`lib.rs`'s `#![deny(unsafe_code)]`), and `GlobalAlloc` is unsafe. So what lives here is the counter,
//! which is safe, and the wrapper that installs it lives in the final crate that wants it - the ratchet
//! test, and the CLI behind its `allocation-count` feature:
//!
//! ```ignore
//! #[global_allocator]
//! static ALLOC: Counting = Counting;
//!
//! struct Counting;
//! unsafe impl GlobalAlloc for Counting { /* forward to System, then */ xcc::allocations::record() }
//! ```
//!
//! **One counter, because two would be two numbers.** The gate in `tests/allocations.rs` and the
//! per-stage rows `--time-report` prints must be counting the same thing, or the gate and the
//! measurement drift apart - which this project records as "a fact written down twice will disagree with
//! itself". The wrapper is twenty lines of forwarding; the counter is the part that has to agree.
//!
//! The count is per process and **every thread adds to it**: a test running beside another sees both
//! threads' allocations (`M172` measured 1 666 for a 559-allocation program that way). Install it in one
//! test with sequential measurements, or expect the number to include a neighbour's work.

use std::sync::atomic::{AtomicU64, Ordering};

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);

/// Count one allocation. Every installed wrapper calls this once per `alloc`, `realloc` and
/// `alloc_zeroed`, which is the convention every number in this project is stated in.
pub fn record() {
    ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
}

/// Whether the diagnosis counters are compiled into this build.
///
/// **Every instrument here is a debug-build instrument** - `XCC_COPIES`, `XCC_ADDRESS`, `XCC_LOCALS`,
/// `XCC_STORES` - and each is compiled out of release. A report that printed zeros there would read as
/// "measured, and the answer is zero", which is the shape this project keeps finding: a skip that cannot be told
/// from a result (`M232` review).
pub fn instruments_counted() -> bool {
    cfg!(debug_assertions)
}

/// How many allocations have happened in this process.
pub fn now() -> u64 {
    ALLOCATIONS.load(Ordering::Relaxed)
}

/// Zero the counter, for a measurement that wants no history.
pub fn reset() {
    ALLOCATIONS.store(0, Ordering::Relaxed);
}
