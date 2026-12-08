//! What a compilation is asked for, and what it is allowed to spend.

/// Which C a source is allowed to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum CStandard {
    /// C99: the baseline, and the default.
    #[default]
    C99,
    /// C99 plus the C11 pieces a host meets in practice (`_Static_assert`, `_Generic`,
    /// `<stdatomic.h>`-free `_Atomic` declarations, anonymous members, `_Alignas`/`_Alignof`).
    C11,
}

/// What `__DATE__` and `__TIME__` report.
///
/// A compilation never reads a clock: the host that wants real values sets them, so that the
/// same source and the same options give the same tokens (CONSTRAINTS 4). Without one, the two
/// macros say what a compiler built in 1970 would say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    /// The date, in C's format: `"Nov 15 2026"`.
    pub date: String,
    /// The time, in C's format: `"12:34:56"`.
    pub time: String,
}

impl Stamp {
    /// A stamp that reads as C writes a date and a time.
    pub fn new(date: impl Into<String>, time: impl Into<String>) -> Self {
        Self {
            date: date.into(),
            time: time.into(),
        }
    }

    /// The stamp for a host that does not care: `"Jan  1 1970"`, `"00:00:00"`.
    pub fn epoch() -> Self {
        Self::new("Jan  1 1970", "00:00:00")
    }
}

impl Default for Stamp {
    fn default() -> Self {
        Self::epoch()
    }
}

/// Limits on one compilation, for hosts compiling code they did not write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Budgets {
    /// The largest source file, in bytes, that will be looked at.
    pub max_source_bytes: usize,
    /// The most diagnostics reported before the rest are dropped.
    pub max_diagnostics: usize,
    /// How deeply macros may expand inside one another (CONSTRAINTS 5).
    pub max_macro_expansion: usize,
    /// The most tokens preprocessing may produce, macro expansion included.
    pub max_tokens: usize,
    /// How deep `#include` may nest (CONSTRAINTS 5).
    pub max_include_depth: usize,
    /// How deep declarators and expressions may nest: the parser is recursive descent, so a
    /// limit on the input is a limit on the stack (CONSTRAINTS 5).
    pub max_nesting: usize,
    /// The most basic blocks one function may have.
    ///
    /// The dominator analysis is a matrix of `blocks x blocks` and is asked three times per
    /// function - the verifier's dominance check, `mem2reg`'s blockchain and the back end's
    /// lowering order - so work grows with the square of the count. A function with forty thousand
    /// blocks (which hostile input produces in one line) took longer than two minutes before this
    /// limit; a real function has hundreds. The default leaves room for a machine-generated one and
    /// keeps the matrix at 16 MiB.
    pub max_blocks: usize,
    /// The largest object, in bytes, one declaration may ask for. A frame slot is a `u32` in the
    /// back end, so an object past this is truncated rather than refused; the default is small
    /// enough to catch that and large enough for the globals a JIT'ed module plausibly holds, and
    /// a host that knows its own limits can raise it.
    pub max_object_bytes: u64,
}

impl Default for Budgets {
    fn default() -> Self {
        Self {
            max_source_bytes: 8 << 20,
            max_diagnostics: 100,
            max_macro_expansion: 64,
            max_tokens: 1 << 20,
            max_include_depth: 32,
            max_nesting: 256,
            max_blocks: 4096,
            max_object_bytes: 64 << 20,
        }
    }
}

impl Budgets {
    /// The budgets a *compiler* runs with, as opposed to the conservative defaults an embedder gets.
    ///
    /// The difference is size, not safety: a translation unit of nine megabytes is a normal thing to
    /// compile - sqlite's amalgamation is one - and an unusual thing to hand a JIT. Three limits
    /// stay exactly where the defaults put them, because they are about the *machine* and not the
    /// source: macro expansion depth, `#include` depth and nesting all bound a recursive descent
    /// over hostile input, and a bigger number would only buy a stack overflow.
    pub fn for_a_compiler() -> Self {
        Self {
            // A single source file, in bytes: the largest amalgamations are under twenty.
            max_source_bytes: 64 << 20,
            // Tokens preprocessing may produce, macro expansion included. **This is a memory bound
            // wearing a count**: a token is tens of bytes, so thirty-two million of them is a
            // five-gigabyte allocation that aborts the process instead of producing a diagnostic -
            // measured, by a macro fan-out in `tests/hostile.rs`. Four million is enough for sqlite's
            // amalgamation (which needs more than one) and small enough to be refused in time.
            max_tokens: 4 << 20,
            // The most blocks one function may have. The dominator analysis is quadratic in them, so
            // this is the one that decides how long a big function takes rather than how much memory
            // it takes; sqlite's largest are a few thousand.
            max_blocks: 1 << 16,
            // Objects: the image is written from these, and a big translation unit has a lot of them.
            max_object_bytes: 256 << 20,
            ..Self::default()
        }
    }
}

/// Everything one [`crate::Compile`] needs to know.
///
/// What is not here is deliberate: the target is Windows x86-64 (ADR-001, decision 5) and
/// `long double` is 64-bit, the same as `double` (decision 3). A field that only ever holds one
/// value is a knob nobody turns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// The C the source is allowed to use.
    pub standard: CStandard,
    /// What this compilation may spend.
    pub budgets: Budgets,
    /// Macros defined before the source is read: `NAME` or `NAME=VALUE`.
    pub defines: Vec<String>,
    /// Macros undefined after those defines are installed.
    pub undefines: Vec<String>,
    /// How hard the back end works over the code. `0` and `1` are Cranelift, chosen for compile
    /// speed; `2` is *this* compiler's back end, which lowers everything the front end accepts - the
    /// four shapes the Cranelift path refuses (a `va_arg`, a run-time stack allocation, a `gs:` read,
    /// a `double` in a variadic call) are the ones a default must not have, so **the command line
    /// defaults to `2`**. This structure's own default is `0` for the reason in
    /// [`Default for Options`], which is a JIT fault and not a judgement about the back end.
    ///
    /// The completeness costs nothing measurable: on a 649-line corpus file, 108-110 ms at `2`
    /// against 110-127 at `0`. The code it writes is larger than Cranelift's at `-O0` (22 411 bytes
    /// against 11 061 on that file), because this back end has no optimiser yet - and that is the
    /// next thing to work on, not a reason to make the incomplete path the default.
    ///
    /// `3` is refused rather than quietly served by `2`: a number never means two things.
    pub opt_level: u8,
    /// What `__DATE__` and `__TIME__` say. The epoch by default, so a compilation that sets no
    /// stamp is still deterministic - and nothing downstream has to decide what "unset" means.
    pub stamp: Stamp,
    /// Whether the object carries DWARF line and variable information.
    ///
    /// **Off by default, and that is a measurement**: on `sqlite3.c` the debug sections are 977 468 bytes -
    /// 23% of a 4 232 987-byte object and 48% of `.text` - and since they follow the image, a linked program
    /// carries them too. This compiler is meant to be embedded and to produce artifacts people ship, so a
    /// fifth more bytes on every object is a tax on the common case to serve the occasional one. A host knows
    /// whether it will debug; the compiler does not.
    pub debug_info: bool,
}

impl Default for Options {
    /// Written out rather than derived, because **one field is a decision**: the level. Deriving
    /// would make `0` the answer - the path with four gaps - and a host that said nothing would get
    /// the compiler this project does not mean to be the default.
    ///
    /// The two defaults were briefly different, and this comment said why: flipping the level to `2`
    /// made the level-2 JIT fault on every call into a host function. The fault was a `rel32`
    /// written without a range check (see `back::x64::load`), it is fixed, and the command line and
    /// this structure now agree.
    fn default() -> Self {
        Self {
            standard: CStandard::default(),
            budgets: Budgets::default(),
            defines: Vec::new(),
            undefines: Vec::new(),
            opt_level: 2,
            stamp: Stamp::default(),
            debug_info: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_c99_with_the_stated_budgets() {
        let options = Options::default();
        assert_eq!(options.standard, CStandard::C99);
        assert_eq!(options.budgets.max_source_bytes, 8 << 20);
        assert_eq!(options.budgets.max_diagnostics, 100);
        assert_eq!(options.budgets.max_macro_expansion, 64);
        assert_eq!(options.budgets.max_tokens, 1 << 20);
        assert_eq!(options.budgets.max_include_depth, 32);
        assert_eq!(options.budgets.max_nesting, 256);
        assert_eq!(options.budgets.max_blocks, 4096);
        assert_eq!(options.budgets.max_object_bytes, 64 << 20);
        assert!(options.defines.is_empty() && options.undefines.is_empty());
        assert_eq!(options.stamp, Stamp::epoch());
    }

    #[test]
    fn a_stamp_can_be_the_epoch() {
        assert_eq!(Stamp::epoch().date, "Jan  1 1970");
        assert_eq!(Stamp::epoch().time, "00:00:00");
    }
}
