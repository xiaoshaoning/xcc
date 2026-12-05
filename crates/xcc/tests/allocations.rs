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

use xcc::{Compile, Options};

/// Forwards everything to the system allocator and **counts through the library's counter**, which is
/// the same one `--time-report`'s allocation rows read: the gate and the measurement must not disagree.
struct Counting;

// SAFETY: every method forwards to `System` unchanged; the only addition is a counter.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        xcc::allocations::record();
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        xcc::allocations::record();
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    // `alloc_zeroed` is deliberately not implemented: the trait's default calls **`self.alloc`** and
    // then zeroes, so a zeroed allocation is counted by the method above. A method here would count it
    // twice.
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const SOURCE: &str = "int main(void) { int a = 1; return a; }\n";

/// **299 measured**, and 306 before `M201`: the preprocessor copied every identifier's spelling to ask
/// whether it was a predefined name, so this number tracked the identifier count. The ceiling is 33% above
/// the measurement, which is what a regression of that shape would break.
const MOST_TO_PREPROCESS: u64 = 400;
/// **551 measured**, 559 before `M201`.
const MOST_TO_COMPILE: u64 = 700;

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

/// **10 287 measured**, and the history is the point: 11 608 before `M172` turned `mem2reg`'s per-block
/// maps into `Vec`s (a difference of **thirteen** allocations, which was the surprise - the per-block
/// collections are 0.1% of a thirty-block function, so *they* were never where `M171`'s nine million
/// lived), 11 595 after, **10 777 when `M192` stopped the verifier collecting a `Vec` per instruction**,
/// **10 287 when `M193` did the same to the three builders that collected `operands()`**, and **8 721 when
/// `M194` found the verifier's second half doing it too, and 8 661 when the back end's use counter did**.
/// The ceiling is 2% above the last of those - it was 8% before, because that is what the number looked like then -
/// and it is a per-*statement* guard: a per-block map costs thirteen allocations, which fits inside any
/// headroom this file carries. The assertion's message says so, because a gate must not name a cost it
/// cannot see.
const MOST_FOR_MANY_BLOCKS: u64 = 6_300;

/// **7 268 measured**, with the headroom the other ceilings carry. The history is the same shape as the
/// thirty-block one and tells the same story: 23 573 (its first measurement), 18 353 when the verifier
/// stopped collecting an operand list per instruction (`M192`), 15 544 when the passes' own builders did
/// (`M193`), and 10 338 when the verifier's *other* half - the "is it defined" walk - stopped doing it
/// too (`M194`). Four measurements of one defect's removal, one per place it was hiding.
const MOST_FOR_A_LONG_FUNCTION: u64 = 7_500;

/// **One test, not three.** The counting allocator sees every thread, and `cargo test` runs test
/// functions in parallel - so two of them measure each other, and the first version of this file
/// reported 1 666 allocations for a program that costs 559. Sequential measurements in one function
/// are the only way a process-wide counter can be read.
#[test]
fn the_allocation_ratchet() {
    // 1. The preprocessor alone, on a compiler of its own.
    let before = xcc::allocations::now();
    Compile::new(Options::default())
        .preprocess("t.c", SOURCE)
        .expect("it preprocesses");
    let preprocessed = xcc::allocations::now() - before;
    assert!(
        preprocessed <= MOST_TO_PREPROCESS,
        "preprocessing a three-line program allocated {preprocessed} times, past {MOST_TO_PREPROCESS}:          something now allocates per token or per line"
    );

    // 2. The whole pipeline on the same source, so it **contains** the 306 above - `compile`
    //    preprocesses first. A fix to the front end moves both numbers, which is why both are pinned.
    let before = xcc::allocations::now();
    Compile::new(Options::default())
        .compile("t.c", SOURCE)
        .expect("it compiles");
    let compiled = xcc::allocations::now() - before;
    assert!(
        compiled <= MOST_TO_COMPILE,
        "compiling a three-line program allocated {compiled} times, past {MOST_TO_COMPILE}:          something now allocates per instruction"
    );

    // 3. **A function with thirty blocks**, which is the shape `M171` found the allocations in: the
    //    three-line program has two blocks, so it cannot see a per-block collection at all.
    let before = xcc::allocations::now();
    Compile::new(Options::default())
        .compile("many.c", MANY_BLOCKS)
        .expect("it compiles");
    let many = xcc::allocations::now() - before;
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

    // 4. **A long function**, the shape that can see a per-*instruction* cost - the two above cannot, and
    //    this is the measurement `M192` changed: 23 573 before, 18 353 after.
    // **Built here rather than written as a constant**, because a constant long enough to have enough
    //    instructions is two hundred lines of C with a ceiling nobody can audit. The first version of
    //    this shape was a twelve-statement "200" - the name, the comment and the number disagreed, which
    //    is the failure this file keeps recording.
    let mut long_source = String::from(
        "int f(int a)
{
    int x = 0;
",
    );
    for i in 0..200 {
        long_source.push_str(&format!(
            "    x = x + a * {i};
"
        ));
    }
    long_source.push_str(
        "    return x;
}
int main(void) { return f(2); }
",
    );
    let before = xcc::allocations::now();
    Compile::new(Options::default())
        .compile("long.c", &long_source)
        .expect("it compiles");
    let long = xcc::allocations::now() - before;
    // **The gate says what it measured**, when asked: a ceiling is a number somebody has to be able to
    // check, and until now this test reported nothing on success.
    if std::env::var("XCC_RATCHET").is_ok() {
        eprintln!("ratchet: preprocess {preprocessed} compile {compiled} many {many} long {long}");
    }
    assert!(
        long <= MOST_FOR_A_LONG_FUNCTION,
        "a two-hundred-statement function allocated {long} times, past {MOST_FOR_A_LONG_FUNCTION}:          something now allocates per instruction"
    );
}
