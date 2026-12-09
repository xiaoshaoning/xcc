//! The passes that run on `cir` between the front end and the back end.
//!
//! M10's first step, and the one the measuring stick says matters most: the front end writes every
//! local into a stack slot and reads it back, so a three-line function is a dozen loads and stores
//! of values that never needed memory. [`mem2reg`] promotes the slots whose address never escapes
//! into SSA values, which is fewer instructions for both lowerings and the traffic Borland's
//! register allocator was already avoiding in 1991.
//!
//! The passes are optional in the sense that a caller may skip them; a `Compile` runs them with
//! `cir::optimise`, and the verifier runs after each one in debug builds, so a pass that breaks a
//! function is caught where it broke rather than where it was used.

pub mod dce;
pub mod fold;
pub mod mem2reg;
pub mod prune;
pub mod truth;
pub mod unused;

use super::{Broken, Func, Module};
use crate::types::Types;

/// What the passes changed. The tests read it; nothing on the command line prints it, which this
/// comment claimed `--explain` did for as long as the field existed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Changes {
    /// Loads and stores removed because their slot became values.
    pub memory: usize,
    /// Stack slots removed because nothing was left in them.
    pub slots: usize,
    /// Instructions whose result became a constant.
    pub folded: usize,
    /// Instructions removed because nothing read their result.
    pub dead: usize,
    /// Functions removed because nothing could reach them.
    pub functions: usize,
    /// Truth tests removed because the value they tested was already 0 or 1.
    pub simplified: usize,
}

/// The passes [`optimise`] runs, in the order it runs them.
///
/// **One list.** The report, the per-pass rows, the sums and the accumulation all read [`Pass::ALL`],
/// so a pass cannot be added to the pipeline and forgotten by the report, or timed and forgotten by a
/// sum. The first version of this had six named fields, a `rows()` that listed them again and an
/// `add()` that added them a third time - three places holding one fact, which is the shape this
/// whole review pass exists to remove.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum Pass {
    Unused,
    Prune,
    Mem2Reg,
    Truth,
    Fold,
    Dce,
}

impl Pass {
    /// Every pass, in the order they run. The one list.
    pub const ALL: [Pass; 6] = [
        Pass::Unused,
        Pass::Prune,
        Pass::Mem2Reg,
        Pass::Truth,
        Pass::Fold,
        Pass::Dce,
    ];

    /// How the pass is spelled in a report, and in the verifier's message (`checked` is given the
    /// same name, which is why the two cannot disagree).
    pub fn name(self) -> &'static str {
        match self {
            Pass::Unused => "unused",
            Pass::Prune => "prune",
            Pass::Mem2Reg => "mem2reg",
            Pass::Truth => "truth",
            Pass::Fold => "fold",
            Pass::Dce => "dce",
        }
    }
}

/// **How long each pass took**, per function, summed over the module.
///
/// It is here rather than beside `Timings` because it is the passes' own fact, and because it was
/// written twice as scratch instrumentation before it was worth keeping: `M157` timed these by hand
/// to find that `mem2reg` was 10.7 s of sqlite's 19, and `M158` timed the back end the same way. A
/// scratch instrument used twice is an instrument to ship.
///
/// The verifier that runs after each pass is inside the row of the pass it checks, because that is
/// where its cost belongs: it is the price of running that pass, not a pass of its own.
#[derive(Debug, Default, Clone, Copy)]
pub struct PassTimes {
    durations: [std::time::Duration; Pass::ALL.len()],
    /// **Allocations per pass**, from the shared counter: zero unless the running binary installed a
    /// counting allocator. Beside the duration because they are one measurement of one pass - and
    /// because the pass that allocates most is not always the pass that takes longest.
    allocations: [u64; Pass::ALL.len()],
}

impl PassTimes {
    /// Add one pass's time. `pass` is the enum rather than a field name, so a pass that is added to
    /// the pipeline cannot be silently unmeasurable.
    pub fn record(&mut self, pass: Pass, elapsed: std::time::Duration, allocations: u64) {
        self.durations[pass as usize] += elapsed;
        self.allocations[pass as usize] += allocations;
    }

    /// Each pass's allocation count, in the order [`Pass::ALL`] lists them.
    pub fn allocations(self) -> [u64; Pass::ALL.len()] {
        self.allocations
    }

    /// Add another unit's times to these.
    ///
    /// A link compiles several units through one pipeline, and the other stages *sum* them - so this
    /// one must too. It used to be assigned, which made a link report the last unit's passes beside
    /// every unit's preprocess: two halves of one table measuring different things.
    pub fn merge(&mut self, other: PassTimes) {
        for index in 0..Pass::ALL.len() {
            self.durations[index] += other.durations[index];
            self.allocations[index] += other.allocations[index];
        }
    }

    /// The passes' share of a compile, in the order they run.
    pub fn rows(&self) -> impl Iterator<Item = (&'static str, std::time::Duration)> + '_ {
        Pass::ALL
            .iter()
            .map(|pass| (pass.name(), self.durations[*pass as usize]))
    }

    /// The sum, which is what `--time-report` prints as `passes`.
    pub fn total(&self) -> std::time::Duration {
        self.durations.iter().sum()
    }
}

/// The verifier, with the name of whoever should have been the last to touch the function: a pass
/// that breaks a function is a compiler bug, and "a pass broke it" without the pass is a search.
fn verified(func: &super::Func, types: &Types, by: &str) -> Result<(), super::Broken> {
    func.verify(types).map_err(|broken| super::Broken {
        message: format!("after {by}: {}", broken.message),
    })
}

/// Run every pass over every function, and check that each one left a function the verifier
/// accepts.
///
/// The check is here, not at the call sites, because a pass that breaks a function is a compiler
/// bug wherever it is run from - and a caller that forgot to look would get a wrong program
/// instead of a message. `Broken` names the function and the value, which is what makes a broken
/// pass debuggable at all.
pub fn optimise(
    module: &mut Module,
    names: &crate::intern::Interner,
) -> Result<(Changes, PassTimes), (crate::intern::Symbol, Broken)> {
    // First, because it decides *which* functions the rest of this loop sees: a `static` nothing can
    // reach is dead C (C99 6.1.2.2p7), and dropping it here is the one place both back ends agree -
    // a header's unused `FORCEINLINE` body cannot fail a link and cannot make the JIT refuse a
    // program the linker accepts. See [`unused`].
    let mut times = PassTimes::default();
    let clock = std::time::Instant::now();
    let before_allocations = crate::allocations::now();
    let removed = unused::remove(module, names);
    times.record(
        Pass::Unused,
        clock.elapsed(),
        crate::allocations::now() - before_allocations,
    );
    let mut changes = Changes {
        functions: removed,
        ..Changes::default()
    };
    for func in &mut module.funcs {
        // A pass that breaks a function is a compiler bug, so each one is verified under its own
        // name: the message says "after `fold`: ..." rather than "a pass broke it", which was a
        // search through five passes every time. One `fail` closure, because every one of them
        // reports the same way afterwards.
        let name = func.name;
        let fail = |broken: Broken| (name, broken);
        // First, the cir the *front end* wrote. A function that is already ill-typed here has a
        // front-end bug, and verifying before the first pass is what tells the two layers apart:
        // without it, a `switch` on an `unsigned char` that compared itself with `int` case labels
        // was reported as "a pass broke `parse_number`", and the pass had done nothing wrong.
        verified(func, &module.types, "the front end").map_err(fail)?;
        // Dead first: `dce` would otherwise remove a definition in one dead block and leave its use
        // in another, which is a broken function by the verifier's lights and nobody's fault.
        let clock = std::time::Instant::now();
        let before_allocations = crate::allocations::now();
        checked(func, &module.types, "prune", prune::run).map_err(fail)?;
        times.record(
            Pass::Prune,
            clock.elapsed(),
            crate::allocations::now() - before_allocations,
        );
        let before = mem2reg::count_memory(func);
        let clock = std::time::Instant::now();
        let before_allocations = crate::allocations::now();
        changes.slots += checked(func, &module.types, "mem2reg", |func| {
            mem2reg::run(func, &module.types)
        })
        .map_err(fail)?;
        times.record(
            Pass::Mem2Reg,
            clock.elapsed(),
            crate::allocations::now() - before_allocations,
        );
        let after = mem2reg::count_memory(func);
        changes.memory += before.saturating_sub(after);
        // A condition's truth test goes first: it is the one pass that *removes* a comparison rather
        // than folding it, and what it leaves is what the branch can carry.
        let clock = std::time::Instant::now();
        let before_allocations = crate::allocations::now();
        changes.simplified += checked(func, &module.types, "truth", truth::run).map_err(fail)?;
        times.record(
            Pass::Truth,
            clock.elapsed(),
            crate::allocations::now() - before_allocations,
        );
        // Folding runs after `mem2reg`, because promotion is what turns a local's value into a
        // constant in the first place.
        let clock = std::time::Instant::now();
        let before_allocations = crate::allocations::now();
        changes.folded += checked(func, &module.types, "fold", |func| {
            fold::run(func, &module.types)
        })
        .map_err(fail)?;
        times.record(
            Pass::Fold,
            clock.elapsed(),
            crate::allocations::now() - before_allocations,
        );
        // Folding is what makes instructions dead, so this runs last and to a fixpoint of its own.
        let clock = std::time::Instant::now();
        let before_allocations = crate::allocations::now();
        changes.dead += checked(func, &module.types, "dce", dce::run).map_err(fail)?;
        times.record(
            Pass::Dce,
            clock.elapsed(),
            crate::allocations::now() - before_allocations,
        );
    }
    Ok((changes, times))
}

/// Run one pass, then verify what it left, with the pass's name for the message.
fn checked(
    func: &mut Func,
    types: &crate::types::Types,
    by: &str,
    run: impl FnOnce(&mut Func) -> usize,
) -> Result<usize, Broken> {
    let before = crate::allocations::now();
    let changed = run(func);
    let ran = crate::allocations::now() - before;
    let before = crate::allocations::now();
    verified(func, types, by)?;
    if std::env::var("XCC_PASS_SPLIT").is_ok() {
        eprintln!(
            "SPLIT {} run {} verify {}",
            by,
            ran,
            crate::allocations::now() - before
        );
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::super::dump::dump;
    use super::*;
    use crate::options::Options;
    use crate::pp::preprocess;
    use crate::source::SourceFile;

    /// Count the instructions a program's `cir` holds, before and after the passes: what folding a
    /// chain of address arithmetic is worth, in one number.
    pub(crate) fn folded(source: &str) -> (usize, usize) {
        let file = SourceFile::new("t.c", source);
        let options = Options::default();
        let mut preprocessed = preprocess(&file, &options, &());
        let parsed = crate::parse::parse(&mut preprocessed, &options.budgets);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let mut module = parsed.module;
        // Counting instructions cannot see a fold - one instruction replaces another - so count the
        // ones that still do something: everything but a constant.
        let count = |module: &crate::cir::Module| {
            module
                .funcs
                .iter()
                .flat_map(|f| &f.blocks)
                .flat_map(|b| &b.insts)
                .filter(|inst| !matches!(inst, crate::cir::Inst::Const { .. }))
                .count()
        };
        let before = count(&module);
        let names = preprocessed.names().clone();
        let _ = optimise(&mut module, &names)
            .unwrap_or_else(|(_, broken)| panic!("{}", broken.message));
        (before, count(&module))
    }

    #[test]
    fn a_local_is_recorded_with_every_value_it_took() {
        // **The provenance `11.4c` needs, gated where it can be seen.** A local with one store becomes one value,
        // and the debug information is that value's own location list; a local stored twice becomes *several*
        // values, and a location list has an entry per stretch - so it is recorded with two, not dropped
        // (`M242`). Both directions, because a rule that keeps everything and a rule that keeps nothing would each
        // pass a test with one case in it.
        let (module, names) = promoted_module("int f(void) { int x = 7; return x; }");
        let function = &module.funcs[0];
        assert_eq!(
            function.variables.len(),
            1,
            "one single-store local is one variable"
        );
        assert_eq!(
            names.resolve(function.variables[0].name),
            "x",
            "and it keeps the program's name"
        );

        let (module, names) = promoted_module("int f(int n) { int x = 1; x = n; return x; }");
        let recorded = &module.funcs[0].variables;
        assert_eq!(
            recorded.len(),
            1,
            "a local stored twice is still one variable: {:?}",
            recorded
                .iter()
                .map(|variable| names.resolve(variable.name))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            recorded[0].values.len(),
            2,
            "with two values, one per store - the stretches its location list needs"
        );
    }

    /// Compile with the passes run, giving back the module and the names it was compiled with.
    fn promoted_module(source: &str) -> (crate::cir::Module, crate::intern::Interner) {
        let file = SourceFile::new("t.c", source);
        let options = Options::default();
        let mut preprocessed = preprocess(&file, &options, &());
        let mut parsed = crate::parse::parse(&mut preprocessed, &options.budgets);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let names = preprocessed.names().clone();
        optimise(&mut parsed.module, &names).unwrap_or_else(|(function, broken)| {
            panic!(
                "the passes broke `{}`: {}",
                names.resolve(function),
                broken.message
            )
        });
        (parsed.module, names)
    }

    /// Compile one function, run the passes, and give back the `cir` written down.
    fn promoted(source: &str) -> (String, Changes) {
        let file = SourceFile::new("t.c", source);
        let options = Options::default();
        let mut preprocessed = preprocess(&file, &options, &());
        let mut parsed = crate::parse::parse(&mut preprocessed, &options.budgets);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let changes = optimise(&mut parsed.module, preprocessed.names())
            .map(|(changes, _)| changes)
            .unwrap_or_else(|(function, broken)| {
                panic!(
                    "the passes broke `{}`: {}",
                    preprocessed.names().resolve(function),
                    broken.message
                )
            });
        (dump(&parsed.module, preprocessed.names()), changes)
    }

    #[test]
    fn a_parameter_stored_into_a_slot_becomes_the_value_it_holds() {
        // The front end writes every parameter into a slot at entry and reads it back; with one
        // store that dominates every load, there is nothing memory was adding.
        let (text, changes) = promoted("int add(int a, int b) { return a + b; }");
        assert!(!text.contains("slot"), "{text}");
        assert!(!text.contains("load"), "{text}");
        assert!(!text.contains("store"), "{text}");
        assert!(text.contains("add int"), "{text}");
        // Two slots, one per parameter, each with a store and a load: four instructions.
        assert_eq!(changes.memory, 4, "{changes:?}");
        // Two slots, one per parameter: the field counts slots, and `memory` the loads and
        // stores that went with them.
        assert_eq!(changes.slots, 2, "{changes:?}");
    }

    #[test]
    fn a_local_written_once_and_read_afterwards_becomes_a_value() {
        let (text, _) = promoted("int f(int a, int b, int c) { int s; s = a * b + c; return s; }");
        assert!(!text.contains("slot"), "{text}");
        assert!(!text.contains("load"), "{text}");
        assert!(text.contains("mul int"), "{text}");
        assert!(text.contains("add int"), "{text}");
    }

    #[test]
    fn a_slot_whose_address_escapes_stays_memory() {
        // `&x` is visible to whoever gets it - `f` may write through it - so x's store and load
        // stay. (`q` is a different slot, and promoting it is what turns `f(q)` into `f(&x)`.)
        let (text, _) =
            promoted("int f(int *p); int g(void) { int x; x = 1; int *q = &x; return f(q) + x; }");
        assert!(text.contains("slot"), "{text}");
        assert!(text.contains("store"), "{text}");
        assert!(text.contains("load"), "{text}");
    }

    #[test]
    fn a_slot_written_in_a_loop_becomes_a_block_parameter() {
        // The case the first version of this pass left alone: two stores meet at the loop's
        // header, and the classic construction puts a parameter there. Nothing of the loop's
        // counter or accumulator is memory afterwards.
        let (text, _) = promoted(
            "int f(int n) { int i; int s = 0; for (i = 0; i < n; i = i + 1) { s = s + i; } return s; }",
        );
        assert!(!text.contains("slot"), "{text}");
        assert!(!text.contains("load"), "{text}");
        assert!(text.contains("add int"), "{text}");
    }

    #[test]
    fn a_union_punned_through_two_types_stays_memory() {
        // `u.i = x; return u.c;` is a load of a different type than the store: memory is the
        // mechanism, so it stays.
        let (text, _) = promoted(
            "union U { int i; char c; }; int f(void) { union U u; u.i = 0x41424344; return u.c; }",
        );
        assert!(text.contains("load"), "{text}");
    }
}
