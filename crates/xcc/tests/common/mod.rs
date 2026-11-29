//! **The oracles these tests compare against, and what happens when one is absent.**
//!
//! It is in one place because the answer has to be the same everywhere, and because it had already
//! drifted: `exe.rs` and `x64.rs` each kept their own `linker()` - the second one's comment said so
//! out loud, "`x64.rs` asks the same question in the same order" - and then five sites in three files
//! each decided *separately* to report `ok` when the answer was missing. `M145` found one such skip in
//! the SDK fixtures and `M147` found five more here.
//!
//! **An oracle is not optional.** These suites exist to compare this compiler's output with somebody
//! else's, so a machine without the somebody cannot check the claim, and a test that says `ok` anyway
//! is worse than no test: it is a green light over an empty room. `clang` is therefore a development
//! requirement of this repository, and asking for it here panics with the claim it was needed for.
//!
//! The *SDK* is the other kind of thing - see `real.rs`: a Windows machine without the Windows SDK is
//! a real machine, so its absence skips, and the *unusable* SDK is the case that fails.
#![allow(dead_code)] // each test binary compiles this module and uses part of it

use std::process::Command;

/// `clang`, or a panic naming the claim that needed it.
///
/// `claim` is what the caller is about to assert - "compares the corpus with `clang -O0`" - because a
/// panic is read by whoever is setting up a machine, and "clang is missing" without the *reason* is a
/// demand rather than an explanation.
pub fn clang(claim: &str) -> &'static str {
    assert!(
        Command::new("clang")
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success()),
        "this test {claim}, and `clang` is not on PATH. It is a development requirement of this \
         repository: a test that skips instead reports ok while comparing nothing."
    );
    "clang"
}

/// A host compiler used to link the objects this compiler writes - `clang` first, because it is the
/// compiler the comparison tests build against, then `cc` and `gcc`.
///
/// Which one is found does not matter and is never asserted; that *one* is found does.
pub fn linker(claim: &str) -> &'static str {
    ["clang", "cc", "gcc"]
        .into_iter()
        .find(|candidate| {
            Command::new(candidate)
                .arg("--version")
                .output()
                .is_ok_and(|output| output.status.success())
        })
        .unwrap_or_else(|| {
            panic!(
                "this test {claim}, and none of `clang`, `cc` or `gcc` is on PATH. A host compiler \
                 is a development requirement of this repository: a test that skips instead reports \
                 ok while linking nothing."
            )
        })
}
