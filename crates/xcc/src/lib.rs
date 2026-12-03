//! A small, embeddable C compiler for Windows x86-64.
//!
//! `xcc` compiles C99 (with C11 pieces where a host meets them) to native code in process, to
//! be linked or called as a function pointer. It is designed to be embedded in another
//! program, so it has no global state: every compilation owns its own [`Compile`], and two of
//! them can run on two threads.
//!
//! ```no_run
//! use xcc::{Compile, Options};
//!
//! let mut compiler = Compile::new(Options::default());
//! match compiler.compile("t.c", "int add(int a, int b) { return a + b; }\n") {
//!     Ok(artifact) => println!("{} bytes of object", artifact.bytes().len()),
//!     Err(diagnostics) => eprintln!("{}", diagnostics.render(xcc::Format::Human)),
//! }
//! ```
//!
//! Diagnostics come back as data ([`Diagnostic`]) so a host can show them in its own editor;
//! [`render`] and [`render_all`] turn them into text if it would rather not.
//!
//! # Status
//!
//! M6 of [PLAN.md]: the preprocessor, the C99 front end, and code generation for scalars, floats,
//! pointers, aggregates by value and bitfields are all in place, and a corpus of C programs runs
//! with the same results as `clang -O0`. Varargs is the one M6 item still refused, with the reason
//! in [docs/ADR-006-varargs.md]; [docs/C99-SUPPORT.md] is the line-by-line answer to "can this
//! compiler do X".

#![deny(unsafe_code)]
#![deny(missing_docs)]
#![deny(missing_debug_implementations)]

// One module still has items nothing calls; see the allow below it.

/// **The allocation counter**: the one performance number here that is a property of this code rather
/// than of the machine. The counter is safe code and lives here; a final crate installs a `GlobalAlloc`
/// that calls [`allocations::record`] - `tests/allocations.rs` gates on it, and the CLI reports it
/// behind its `allocation-count` feature.
pub mod allocations;
mod back;
mod cir;
mod compile;
mod diag;
mod explain;
mod headers;
mod intern;
mod lex;
mod literal;
mod options;
mod parse;
pub mod platform;
pub mod pp;
mod render;
mod source;
mod symtab;
mod types;

pub use back::jit::Jit;
pub use compile::{Artifact, Compile, Timings};
pub use diag::{Diagnostic, Diagnostics, Severity, Span};
pub use intern::{Interner, Symbol};
pub use lex::{lex, Lexed, Prepared, Token, TokenKind};
pub use options::{Budgets, CStandard, Options, Stamp};
pub use pp::{preprocess, Includes, PpToken, Preprocessed};
pub use render::{render, render_all, Format};
pub use source::{Position, SourceFile};
// **Two facts from `headers`, and not the module.** `--print-search-dirs` prints which header names
// this compiler ships a bridge or a fallback for; `pub mod headers` would have exposed the whole
// table, the `Disposition` type and the search itself to anyone who asked what a header is called,
// which is an interface larger than the caller's need.
pub use headers::{bridges, fallbacks};
