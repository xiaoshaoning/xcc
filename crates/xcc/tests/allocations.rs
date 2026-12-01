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

/// A function with **many blocks**: an if-chain of thirty arms, each with its own block, so a
/// per-block collection costs what it costs in real code. The three-line program above has two
/// blocks, which is why it could not see the maps `M171` found - the ratchet needs a shape the
/// change it guards actually touches.
const MANY_BLOCKS: &str = "int f(int a, int b, int c) {
    int x = 0;
    if (a == 0) { x += 1; }
    if (a == 1) { x += 2; }
    if (a == 2) { x += 3; }
    if (a == 3) { x += 4; }
    if (a == 4) { x += 5; }
    if (a == 5) { x += 6; }
    if (a == 6) { x += 7; }
    if (a == 7) { x += 8; }
    if (a == 8) { x += 9; }
    if (a == 9) { x += 10; }
    if (b == 0) { x += 11; }
    if (b == 1) { x += 12; }
    if (b == 2) { x += 13; }
    if (b == 3) { x += 14; }
    if (b == 4) { x += 15; }
    if (b == 5) { x += 16; }
    if (b == 6) { x += 17; }
    if (b == 7) { x += 18; }
    if (b == 8) { x += 19; }
    if (b == 9) { x += 20; }
    if (c == 0) { x += 21; }
    if (c == 1) { x += 22; }
    if (c == 2) { x += 23; }
    if (c == 3) { x += 4; }
    if (c == 4) { x += 5; }
    if (c == 5) { x += 6; }
    if (c == 6) { x += 7; }
    if (c == 7) { x += 8; }
    if (c == 8) { x += 9; }
    if (c == 9) { x += 10; }
    return x;
}
int main(void) { return f(1, 2, 3); }
";

/// **11 595 measured**, and 11 608 before `M172` turned `mem2reg`'s per-block maps into `Vec`s - a
/// difference of thirteen allocations, which was the surprise: the per-block collections are 0.1% of
/// what a thirty-block function costs, so *they* were never where `M171`'s nine million lived. The
/// ceiling is 8% above the measurement, which is what makes it a per-*statement* regression guard and
/// **not** a guard on the per-block shape it was written for - thirteen allocations would disappear
/// inside that headroom. The comment on the assertion says so: a gate must not name a cost it cannot
/// see.
const MOST_FOR_MANY_BLOCKS: usize = 12_500;

/// **One test, not three.** The counting allocator sees every thread, and `cargo test` runs test
/// functions in parallel - so two of them measure each other, and the first version of this file
/// reported 1 666 allocations for a program that costs 559. Sequential measurements in one function
/// are the only way a process-wide counter can be read.
#[test]
fn the_allocation_ratchet() {
    // 1. The preprocessor alone, on a compiler of its own.
    let before = ALLOCATIONS.load(Ordering::Relaxed);
    Compile::new(Options::default())
        .preprocess("t.c", SOURCE)
        .expect("it preprocesses");
    let preprocessed = ALLOCATIONS.load(Ordering::Relaxed) - before;
    assert!(
        preprocessed <= MOST_TO_PREPROCESS,
        "preprocessing a three-line program allocated {preprocessed} times, past {MOST_TO_PREPROCESS}:          something now allocates per token or per line"
    );

    // 2. The whole pipeline on the same source, so it **contains** the 306 above - `compile`
    //    preprocesses first. A fix to the front end moves both numbers, which is why both are pinned.
    let before = ALLOCATIONS.load(Ordering::Relaxed);
    Compile::new(Options::default())
        .compile("t.c", SOURCE)
        .expect("it compiles");
    let compiled = ALLOCATIONS.load(Ordering::Relaxed) - before;
    assert!(
        compiled <= MOST_TO_COMPILE,
        "compiling a three-line program allocated {compiled} times, past {MOST_TO_COMPILE}:          something now allocates per instruction"
    );

    // 3. **A function with thirty blocks**, which is the shape `M171` found the allocations in: the
    //    three-line program has two blocks, so it cannot see a per-block collection at all.
    let before = ALLOCATIONS.load(Ordering::Relaxed);
    Compile::new(Options::default())
        .compile("many.c", MANY_BLOCKS)
        .expect("it compiles");
    let many = ALLOCATIONS.load(Ordering::Relaxed) - before;
    assert!(
        many <= MOST_FOR_MANY_BLOCKS,
        // **The message says what this ceiling can catch, and it is not the shape `M172` refuted.** A
        // per-block map on a thirty-block function costs about *thirteen* allocations - measured, and
        // 0.1% of 11 595 - so a ceiling 8% above the number cannot see it. What this catches is a
        // per-*statement* explosion, which is where the count actually lives: ~44 allocations for each
        // statement added. A gate whose message named the smaller shape would be measuring the
        // wrong thing and saying so, which is worse than measuring the right one and staying quiet.
        "compiling a thirty-block function allocated {many} times, past {MOST_FOR_MANY_BLOCKS}:          something now allocates per statement, where the count actually lives"
    );
}
