//! **How many times this compiler asks the allocator**, as a ratchet.
//!
//! `--time-report` found where the time goes (`M157`). A counting allocator found *why* one file was
//! slow, and cleared this compiler of allocating more as a module grows (`M162`). What no test pins is
//! the count itself - and a count is the one performance number that can be a gate: it is a property
//! of this code, not of the machine, so a ceiling here means the same thing on every runner, which a
//! duration never does.
//!
//! **Two measurements, and they are not the same number.** The ceilings below are calibrated on what
//! *this test* sees through `Compile::new` - no CLI, no object file, no host include search:
//!
//! ```text
//!   int main(void) { int a = 1; return a; }     preprocess 306   compile 559
//! ```
//!
//! The attribution that motivated the gate came from the CLI, where the same source costs 602 and 836
//! and `sqlite3.c` costs **1 706 941** and **18 218 634**. The difference is the CLI's own work, and
//! it does not matter to the ceilings: what they pin is the compiler's count, and the finding they
//! come from is that preprocessing is 9% of sqlite's allocations while **the front end and back end
//! are 91%** - about 68 per line of C. That is where a future improvement goes, and these ceilings are
//! what will say whether it went backwards.
//!
//! **What the ceiling is for**: a doubling. The numbers above are exact for a given build on a given
//! platform, but hashbrown's growth and the growth of `Vec`s inside a pass are free to differ by
//! platform, so the ceilings carry generous headroom and are not "the number" - they are a floor
//! under which nobody may quietly hide a new per-instruction allocation.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use xcc::{Compile, Options};

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

/// Forwards everything to the system allocator and counts. The count is `Relaxed` because nothing
/// reads it concurrently: the compile happens on this thread between two `load`s.
struct Counting;

// SAFETY: every method forwards to `System` unchanged; the only addition is a counter.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    // `alloc_zeroed` is deliberately not implemented: the trait's default calls **`self.alloc`** and
    // then zeroes, so a zeroed allocation is counted by the method above. A method here would count it
    // twice.
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const SOURCE: &str = "int main(void) { int a = 1; return a; }\n";

/// Six hundred and two measured; the ceiling is what a doubling would break.
const MOST_TO_PREPROCESS: usize = 600;
/// Eight hundred and thirty-six measured.
const MOST_TO_COMPILE: usize = 1_100;

#[test]
fn a_small_compile_allocates_a_bounded_number_of_times() {
    // Preprocess first, on a compiler of its own: the two counts must not share state.
    let before = ALLOCATIONS.load(Ordering::Relaxed);
    Compile::new(Options::default())
        .preprocess("t.c", SOURCE)
        .expect("it preprocesses");
    let preprocessed = ALLOCATIONS.load(Ordering::Relaxed) - before;

    // (306 measured)
    assert!(
        preprocessed <= MOST_TO_PREPROCESS,
        "preprocessing a three-line program allocated {preprocessed} times, past {MOST_TO_PREPROCESS}: \
         something now allocates per token or per line"
    );

    // **The whole pipeline, so it contains the 306 above** - `compile` preprocesses first. What this
    // second ceiling bounds is a compile's total, not the front end's share of it; a fix to the front
    // end moves both numbers, which is the point of pinning both.
    let before = ALLOCATIONS.load(Ordering::Relaxed);
    Compile::new(Options::default())
        .compile("t.c", SOURCE)
        .expect("it compiles");
    let compiled = ALLOCATIONS.load(Ordering::Relaxed) - before;

    // (559 measured)
    assert!(
        compiled <= MOST_TO_COMPILE,
        "compiling a three-line program allocated {compiled} times, past {MOST_TO_COMPILE}: \
         something now allocates per instruction"
    );
}
