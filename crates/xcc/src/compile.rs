//! One compilation: the front end, the back end and the artefact it leaves behind.

use crate::diag::{Diagnostic, Diagnostics, Severity, Span};
use crate::options::Options;
use crate::pp::{self, Includes};
use crate::source::SourceFile;
use std::time::{Duration, Instant};

/// What a successful compilation produced.
#[derive(Debug, Clone)]
pub struct Artifact {
    object: Vec<u8>,
    /// Where each operation begins in the image, and the source bytes it came from.
    lines: Vec<(u32, Span)>,
    /// Where `.text` is loaded, so a record's offset becomes an address.
    text_address: u32,
    /// The compilation's files, in the order a span's `file` indexes them: one per `#include`,
    /// with the names and the line starts a map or a diagnostic needs.
    files: Vec<SourceFile>,
    diagnostics: Vec<Diagnostic>,
    /// The files this compilation read that somebody else could rebuild: the source, and whatever
    /// `#include` found on the host. A header that ships inside this compiler is not one of them.
    dependencies: Vec<String>,
}

/// What a build system would have to rebuild for this compilation: the files read, minus anything
/// this compiler answers for itself, sorted and deduplicated so the answer does not depend on the
/// order the preprocessor happened to read them in.
fn dependencies(files: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut dependencies: Vec<String> = files
        .into_iter()
        .filter(|name| !crate::headers::is_shipped(name))
        .collect();
    dependencies.sort();
    dependencies.dedup();
    dependencies
}

impl Artifact {
    fn new(
        object: Vec<u8>,
        lines: Vec<(u32, Span)>,
        text_address: u32,
        files: Vec<SourceFile>,
        diagnostics: Vec<Diagnostic>,
        dependencies: Vec<String>,
    ) -> Self {
        Self {
            lines,
            text_address,
            files,
            object,
            diagnostics,
            dependencies,
        }
    }

    /// The files this compilation read that a build system can rebuild: what a depfile lists.
    pub fn dependencies(&self) -> &[String] {
        &self.dependencies
    }

    /// What the compiler produced: a COFF object for `-c`, a PE32+ image for a link.
    /// Every operation's address in the image, and where it came from: the pair `bytes` cannot
    /// answer on its own, and what a crash address is looked up in.
    pub fn lines(&self) -> &[(u32, Span)] {
        &self.lines
    }

    /// Where `.text` is loaded: an offset from `lines` plus this is the address a crash prints.
    pub fn text_address(&self) -> u32 {
        self.text_address
    }

    /// The files those spans index, in order.
    pub fn files(&self) -> &[SourceFile] {
        &self.files
    }

    /// The object a `-c` produced, or the image a link wrote.
    pub fn bytes(&self) -> &[u8] {
        &self.object
    }

    /// The warnings and notes produced along the way.
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }
}

/// What one compilation produced: the object, and - when the caller asked to be told - what each
/// function became.
///
/// A struct rather than a tuple because the two callers each want one half, and `result.1` at a
/// call site says nothing about which half that is.
struct Outcome {
    artifact: Artifact,
    explanation: Option<String>,
}

/// One compilation, owning all of its state.
///
/// No state is shared between compilations: two `Compile`s can run on two threads, and a host
/// may keep one around to compile many sources in turn. Nothing here touches a filesystem of
/// its own accord: sources arrive as strings, and includes will be resolved through what the
/// host gives the compiler (M2).
#[derive(Debug)]
pub struct Compile {
    options: Options,
    includes: Box<dyn Includes>,
    /// Filled by the last compilation - or, for a link, summed over its units. Always recorded:
    /// four `Instant::now()` calls are nothing against a compile, and a knob that arms them would be
    /// a decision the caller has to make before it can ask how long something took.
    timings: Timings,
}

/// **How long each stage took**, for `--time-report` - and the reason it exists is a measurement
/// that could not be finished without it: this compiler was timed for the first time in `M155` and
/// its per-function cost grew 2.3x over a 16x size range, which is the shape of a bad algorithm and
/// equally the shape of a working set leaving the cache. Distinguishing those needs the stage, not
/// the total, and guessing at the stage is what this project keeps refusing to do.
///
/// Four stages, because they are the boundaries the pipeline already has: `preprocess`, `parse`,
/// `passes` and everything the back end does. The passes carry **six rows of their own** - they time
/// themselves, and `PassTimes` says why - so the stage that the first measurement found to be the
/// expensive one can be broken down without patching the compiler again. The back end has not been
/// split further: `M158` measured it by hand and found lowering, and a second instrument belongs
/// beside this one when something asks again.
#[derive(Debug, Default, Clone, Copy)]
pub struct Timings {
    /// Tokens and directives.
    pub preprocess: Duration,
    /// Declarations, types, and `cir`.
    pub parse: Duration,
    /// The `cir` passes, and each one's share.
    pub passes: crate::cir::pass::PassTimes,
    /// Lowering, register allocation, encoding and the object's own bytes.
    pub back_end: Duration,
    /// **Allocations per stage**, read from the same counter the ratchet test gates on. Zero unless the
    /// running binary installed [`crate::allocations::Counting`] - an atomic increment per allocation is
    /// not something a normal compile should pay, so the CLI installs it behind a feature.
    ///
    /// `[preprocess, parse, passes, back end]`, in that order, matching the four rows above.
    pub allocations: [u64; 4],
}

impl Timings {
    /// Sum of the stages. Never asserted against a stopwatch in a test: a timing in CI is a gate
    /// whose result depends on the runner, which this project has already rejected once.
    pub fn total(&self) -> Duration {
        self.preprocess + self.parse + self.passes.total() + self.back_end
    }
}

impl Compile {
    /// A compiler that will compile with `options`, and read no files of its own.
    pub fn new(options: Options) -> Self {
        // No host files, but the compiler's own headers: `#include <stddef.h>` is part of the
        // compiler, and a host that wanted to be asked would be a host that cannot compile
        // `size_t` without work.
        Self {
            options,
            includes: Box::new(crate::headers::Headers::new(Box::new(()))),
            timings: Timings::default(),
        }
    }

    /// A compiler that reads `#include` through `includes`.
    ///
    /// The compiler itself never touches a filesystem: a host that wants includes gives it
    /// something that can answer, which is also how an embedder keeps includes in memory.
    pub fn with_includes(options: Options, includes: Box<dyn Includes>) -> Self {
        Self {
            options,
            includes: Box::new(crate::headers::Headers::new(includes)),
            timings: Timings::default(),
        }
    }

    /// **How long the last compilation took, stage by stage.** A link sums its units: a link
    /// compiles the program and the runtime through one pipeline, and a caller asking how long that
    /// took means the whole of it, not the last unit in the loop.
    pub fn timings(&self) -> Timings {
        self.timings
    }

    /// The options this compiler was made with.
    pub fn options(&self) -> &Options {
        &self.options
    }

    /// Preprocess `source` without parsing it: the tokens, the files read, and what was wrong.
    ///
    /// This is what `-E` prints and what a depfile lists, and it is the whole front end up to
    /// the parser: a host can run it on its own without asking for an object.
    pub fn preprocess(&self, name: &str, source: &str) -> Result<pp::Preprocessed, Diagnostics> {
        let file = SourceFile::new(name, source);
        if file.len() > self.options.budgets.max_source_bytes {
            let error = Diagnostic::error(format!(
                "`{name}` is {} bytes, more than the {} a single source may be",
                file.len(),
                self.options.budgets.max_source_bytes
            ))
            .with_file(name);
            let items = truncate_diagnostics(vec![error], &self.options);
            return Err(Diagnostics::new(items, vec![file]));
        }
        let preprocessed = pp::preprocess(&file, &self.options, &*self.includes);
        if preprocessed.has_errors() {
            let items = truncate_diagnostics(preprocessed.diagnostics.clone(), &self.options);
            return Err(Diagnostics::new(items, preprocessed.files.clone()));
        }
        Ok(preprocessed)
    }

    /// Compile `source`, which the caller calls `name`.
    ///
    /// Returns the object and any warnings, or every error the front end found. The source is
    /// read as UTF-8: hosts hold their sources as strings, and a file that is not UTF-8 is a
    /// host problem, not a compiler one.
    ///
    /// Takes `&mut self` although nothing is kept yet: the preprocessor's arenas and interner
    /// arrive with M2, and callers should not have to change because of it.
    pub fn compile(&mut self, name: &str, source: &str) -> Result<Artifact, Diagnostics> {
        Ok(self.run(name, source, false)?.artifact)
    }

    /// Compile `source`, and say what each function became: the C-level instruction next to the
    /// source line it came from, and the Cranelift function with the virtual registers it chose.
    ///
    /// This is `--explain`, and it is the same pipeline as [`Compile::compile`]: a second way to
    /// ask one compilation what it did, not a second compilation.
    pub fn explain(&mut self, name: &str, source: &str) -> Result<String, Diagnostics> {
        Ok(self
            .run(name, source, true)?
            .explanation
            .unwrap_or_default())
    }

    /// The pipeline both entry points share: tokens, declarations, `cir`, and the passes - up to the
    /// point where a back end is chosen. `compile` then writes an object and `link` keeps the image,
    /// so a linked program and a `-c` object are the same `cir` and the same passes.
    fn front_end(
        &mut self,
        name: &str,
        source: &str,
    ) -> Result<(crate::cir::Module, crate::pp::Preprocessed, Vec<Diagnostic>), Diagnostics> {
        let mut diagnostics = Vec::new();
        // A level this back end does not have is the caller's mistake, and it is reported as one:
        // the back end's refusal would arrive as an internal error, which blames the compiler for
        // a number it was handed. Asked first, because it is not about the source.
        if let Err(reason) = crate::back::check_opt_level(self.options.opt_level) {
            diagnostics.push(
                Diagnostic::error(reason)
                    .with_file(name)
                    .with_span(Span::at(0)),
            );
            let items = truncate_diagnostics(diagnostics, &self.options);
            return Err(Diagnostics::new(items, vec![SourceFile::new(name, source)]));
        }

        // Phases 1 and 2, tokens, and the directives that exist so far.
        let started = Instant::now();
        let before = crate::allocations::now();
        let mut preprocessed = self.preprocess(name, source)?;
        self.timings.preprocess += started.elapsed();
        self.timings.allocations[0] += crate::allocations::now() - before;
        let sources = preprocessed.files.clone();
        diagnostics.extend(preprocessed.diagnostics.clone());

        // Declarations and their types: the first slice of M3.
        let started = Instant::now();
        let before = crate::allocations::now();
        let parsed = crate::parse::parse(&mut preprocessed, &self.options.budgets);
        self.timings.parse += started.elapsed();
        self.timings.allocations[1] += crate::allocations::now() - before;
        let failed = parsed.diagnostics.iter().any(Diagnostic::is_error);
        diagnostics.extend(parsed.diagnostics);
        if failed {
            // The parser refuses past the budget, so the number it refused comes in beside the
            // list: a list capped where it grows has the length of the cap, not one more.
            let items = report(diagnostics, parsed.dropped, &self.options);
            return Err(Diagnostics::new(items, sources));
        }

        // The passes, before either lowering sees the module: one `cir` in, one optimized `cir`
        // out, so an object and a JIT run the same code (M10). A pass that breaks a function is a
        // compiler bug, so it says so rather than blaming the source.
        let mut module = parsed.module;
        // **The passes time themselves**, so this stage's report is their sum and each one's share
        // arrives with it: two facts from one instrument rather than a second clock around each call.
        let before = crate::allocations::now();
        let failed = match crate::cir::pass::optimise(&mut module, preprocessed.names()) {
            // **Added, not assigned**: a link runs this once per unit, and every other stage sums
            // its units - so a link that assigned here would print the last unit's passes beside
            // every unit's preprocess.
            Ok((_, times)) => {
                self.timings.passes.merge(times);
                None
            }
            Err((function, broken)) => Some((function, broken)),
        };
        self.timings.allocations[2] += crate::allocations::now() - before;
        if let Some((function, broken)) = failed {
            diagnostics.push(
                // Neither layer is named: `optimise` verifies the front end's `cir` before its first
                // pass, so this covers both, and the function is named either way. The message says
                // what is true - the compiler wrote something the verifier refuses - rather than
                // guessing which half of it did.
                Diagnostic::error(format!(
                    "internal: `{}` is not valid: {}",
                    preprocessed.names().resolve(function),
                    broken.message
                ))
                .with_file(name)
                .with_span(Span::at(0)),
            );
            let items = truncate_diagnostics(diagnostics, &self.options);
            return Err(Diagnostics::new(items, sources));
        }

        Ok((module, preprocessed, diagnostics))
    }

    /// Compile every source and link them into one executable, with the C runtime that makes
    /// `main` a program.
    ///
    /// The runtime is not the caller's business: `crates/xcc-crt/src/main.c` goes through this same
    /// pipeline on every link, so the first program a link produces is also a test of the compiler.
    /// Linking needs the *image* of each unit - sections, symbols, relocations - and only level 2 has
    /// one, so a link at any other level is refused rather than quietly lowered by a back end that
    /// keeps its sections to itself.
    pub fn link(&mut self, units: &[(&str, &str)]) -> Result<Artifact, Diagnostics> {
        self.timings = Timings::default();
        // **Every level links now.** Level 2 links this compiler's own code; levels 0 and 1 link a
        // Cranelift object read back by `back::x64::coff_read`, which is what used to be the reason
        // this refusal existed. What a level-0 program does *not* carry is unwind info and a line
        // table, because the object has neither - `--map` says so rather than printing an empty map.
        let mut images = Vec::new();
        let mut sources = Vec::new();
        // Every file of every unit, in the order the spans index them.
        let mut files: Vec<SourceFile> = Vec::new();
        // A warning is about one compilation, and a link makes several: they are collected here so
        // that the caller of a link is told what the caller of `-c` is told.
        let mut diagnostics = Vec::new();
        // A link's dependencies are the units it was given: the runtime it compiles in is nobody's file.
        let dependencies = dependencies(units.iter().map(|(name, _)| (*name).to_owned()));
        let runtime = [("xcc-crt/main.c", crate::back::CRT_SOURCE)];
        // The runtime is *this compiler's* source, so it is compiled in the dialect this compiler
        // is written for, not the caller's: `threads.h` uses `_Static_assert`, and a program that
        // asks for C99 must still link - the runtime's dialect is not the program's choice. Found
        // by the C99 copy of `tests/crt.rs` failing the moment `threads.h` joined the runtime.
        let runtime_options = Options {
            standard: crate::CStandard::C11,
            // **The runtime is the program's platform, not part of it**, so it is lowered by this
            // compiler's own back end whatever level the program asks for. The reason is not
            // preference: `main.c` implements `printf`'s variadic front end with `va_arg`, and
            // Cranelift has no signature for one. A level-0 program is therefore Cranelift code
            // calling a level-2 runtime - which is what a `crt0` compiled by a different compiler
            // would be, and it keeps the flag's promise about *the program*.
            opt_level: 2,
            ..self.options.clone()
        };
        for (name, source) in runtime.iter().copied().chain(units.iter().copied()) {
            let options = if name.starts_with("xcc-crt/") {
                runtime_options.clone()
            } else {
                self.options.clone()
            };
            // Swapped in for this one compilation and put back whatever happens next: the `?` on a
            // failed front end would otherwise leave the whole `Compile` compiling in the runtime's
            // dialect, which is a state leak a caller would meet as a strange `_Static_assert`.
            let saved = std::mem::replace(&mut self.options, options);
            // **The unit's level, read before the options are put back.** It was read after, so the
            // runtime - compiled at level 2 on purpose - was lowered at the program's level and
            // refused with `va_arg in the Cranelift back end`, which read as a linker problem for a
            // while. One variable, captured where it belongs.
            let level = self.options.opt_level;
            let compiled = self.front_end(name, source);
            self.options = saved;
            let (module, preprocessed, warnings) = compiled?;
            diagnostics.extend(warnings);
            // **A `_Thread_local` cannot be linked below level 2.** Cranelift reaches a thread's object
            // through `_tls_index`, which this linker does not define; level 2 lays the per-thread
            // block out itself. Asked here, where the module already exists, rather than by a second
            // front-end pass over every unit - the first version compiled the whole program twice to
            // look for one word.
            if level < 2 {
                // The runtime is exempt only in the sense that it has no thread-local object; if it
                // ever gains one the same rule applies, and the message names the unit.
                if module.globals.iter().any(|global| global.thread) {
                    return Err(Diagnostics::new(
                        vec![Diagnostic::error(
                            "`_Thread_local` at `--opt-level 0`/`1`: Cranelift reaches a thread's object through `_tls_index`, which this linker does not define - link at `--opt-level=2`, which lays the per-thread block out itself",
                        )
                        .with_file(name)
                        .with_span(Span::at(0))],
                        preprocessed.files.clone(),
                    ));
                }
            }
            match crate::back::image(&module, preprocessed.names(), level, &preprocessed.files) {
                Ok(Some(mut image)) => {
                    // **A unit's file indices start at zero**, so a program of two units has two
                    // `h.h`s at index 1. Rebasing here - where the file table is built - keeps that
                    // arithmetic in one place, and out of the linker, which is about offsets.
                    let base = u16::try_from(files.len()).unwrap_or(u16::MAX);
                    for (_, span) in &mut image.lines {
                        span.file = span.file.saturating_add(base);
                    }
                    files.extend(preprocessed.files.clone());
                    images.push(image)
                }
                Ok(None) => unreachable!("every level lowers to an image now"),
                Err(error) => {
                    let message = match error.not_lowered {
                        Some(_) => format!("not lowered at `--opt-level=2`: {error}"),
                        None => format!("internal: {error}"),
                    };
                    return Err(Diagnostics::new(
                        vec![Diagnostic::error(message)
                            .with_file(name)
                            .with_span(Span::at(0))],
                        preprocessed.files.clone(),
                    ));
                }
            }
            sources.extend(preprocessed.files.clone());
        }
        // What nothing defines comes from a library, and *which* library, under *which* name, is a
        // fact about the target rather than about the program - so it lives next to the runtime's
        // own name list.
        // The program's name, the library, and the name the library knows it by: the first is what
        // a relocation asks for, the last is what the import table must look up.
        let mut wanted: Vec<(String, &'static str, String)> = Vec::new();
        for name in required_names(&images) {
            if crate::back::made_by_the_linker(&name) {
                continue;
            }
            match crate::back::import_for(&name) {
                Some((library, exported)) => wanted.push((name, library, exported)),
                None => {
                    return Err(Diagnostics::new(
                        vec![Diagnostic::error(format!("undefined symbol `{name}`"))
                            .with_file("link")
                            .with_span(Span::at(0))],
                        sources,
                    ))
                }
            }
        }
        let imports: Vec<crate::back::x64::pe::Imported<'_>> = wanted
            .iter()
            .map(|(name, library, exported)| crate::back::x64::pe::Imported {
                library,
                name,
                exported,
            })
            .collect();

        let debug_info = self.options.debug_info;
        match crate::back::x64::pe::link(&images, "mainCRTStartup", &imports, &files, debug_info) {
            Ok(linked) => Ok(Artifact::new(
                linked.bytes,
                linked.lines,
                linked.text_address,
                files,
                diagnostics,
                dependencies,
            )),
            Err(error) => {
                use crate::back::x64::pe::LinkError;
                let message = match error {
                    LinkError::Undefined { name } => format!("undefined symbol `{name}`"),
                    // C99 6.9p5: one external definition of each name in a program. A linker that
                    // took the first of two would build whichever unit came first, which is the same
                    // program only when the two are identical.
                    LinkError::Duplicate { name } => format!(
                        "`{name}` is defined in more than one translation unit: a program has one external definition of each name (C99 6.9p5). A definition in a header, or a `.c` file compiled beside a unit that already includes it, is the usual cause"
                    ),
                    // One name, two sizes: the tentatives C99 6.9.2p2 allows in every unit still
                    // have to agree about the object they mean, or one of the units writes past it.
                    LinkError::Mismatched { name, here, there } => format!(
                        "`{name}` is {here} bytes in one translation unit and {there} in another: a definition with no initialiser may appear in every unit, but they have to be the same size"
                    ),
                };
                Err(Diagnostics::new(
                    vec![Diagnostic::error(message)
                        .with_file("link")
                        .with_span(Span::at(0))],
                    sources,
                ))
            }
        }
    }

    /// One compilation. `explain` asks the back end to keep what each function became, which
    /// costs the formatting of every function and nothing else.
    fn run(&mut self, name: &str, source: &str, explain: bool) -> Result<Outcome, Diagnostics> {
        // **Reset, because the accessor promises the *last* compilation.** Without this the stages
        // accumulated across every `compile` a caller made with one `Compile`, and the doc comment
        // said otherwise - the defect this arc keeps finding, a comment describing behaviour the code
        // does not have. A link resets once at its own entry and then sums its units, which is what
        // "how long did that take" means for a link.
        self.timings = Timings::default();
        let mut diagnostics = Vec::new();
        let (module, preprocessed, from_front_end) = self.front_end(name, source)?;
        diagnostics.extend(from_front_end);
        // A `_Thread_local` object lives in a block the *linker* lays out - the offsets are assigned
        // once every unit is in one place - so an object file on its own would carry code that calls
        // the runtime with an offset nobody wrote. Refused by name, rather than written into an
        // object that no linker can finish.
        if let Some(thread) = module.globals.iter().find(|global| global.thread) {
            let what = thread.name.clone();
            let message = format!(
                "`_Thread_local` is laid out by the linker: link the program instead of compiling `{what}` alone"
            );
            return Err(Diagnostics::new(
                vec![Diagnostic::error(message)
                    .with_file(name)
                    .with_span(thread.span)],
                preprocessed.files.clone(),
            ));
        }
        let sources = preprocessed.files.clone();
        let opt_level = self.options.opt_level;

        // A module with no function is a translation unit of *objects* - a table, a constant, the
        // bytes of a lookup - and they still need an object file: `lopcodes.c` in Lua is one such
        // file, and skipping the back end when the function list was empty wrote a zero-byte object
        // whose symbols then "did not exist" at link time. There is one path, and it handles both.
        let explained;
        let started = Instant::now();
        let before = crate::allocations::now();
        let debug_info = self.options.debug_info;
        let object = match crate::back::object(
            &module,
            preprocessed.names(),
            explain,
            opt_level,
            &sources,
            debug_info,
        ) {
            Ok(lowered) => {
                explained = explain.then(|| crate::explain::render(&lowered.explained, &sources));
                lowered.bytes
            }
            // A gap the back end has not lowered yet is refused at the expression that asked
            // for it, like every other thing this compiler does not do; anything else is a
            // compiler bug and says so rather than blaming the source (CONSTRAINTS 6).
            Err(error) => {
                let diagnostic = match error.not_lowered {
                    Some(span) => Diagnostic::error(format!(
                        "not lowered yet at opt level {}: {}",
                        self.options.opt_level, error.message
                    ))
                    .with_file(name)
                    .with_span(span),
                    None => Diagnostic::error(format!("internal: {error}"))
                        .with_file(name)
                        .with_span(Span::at(0)),
                };
                diagnostics.push(diagnostic);
                let items = truncate_diagnostics(diagnostics, &self.options);
                return Err(Diagnostics::new(items, sources));
            }
        };
        self.timings.back_end += started.elapsed();
        self.timings.allocations[3] += crate::allocations::now() - before;
        let items = truncate_diagnostics(diagnostics, &self.options);
        let dependencies = dependencies(sources.iter().map(|file| file.name().to_owned()));
        Ok(Outcome {
            // A single object's map is in the object's own `.xccmap` section; the artifact's is for
            // a *link*, where the caller has no object file to read it from.
            artifact: Artifact::new(object, Vec::new(), 0, Vec::new(), items, dependencies),
            explanation: explained,
        })
    }
}

/// Cut a diagnostic list down to the budget, saying how many were dropped.
fn truncate_diagnostics(diagnostics: Vec<Diagnostic>, options: &Options) -> Vec<Diagnostic> {
    report(diagnostics, 0, options)
}

/// What a compilation reports: at most the budget, and a note saying how many were not shown.
///
/// `refused` is what the parser turned away *past* the budget - a list capped where it grows cannot
/// say it was capped, because its length is the budget and not one more. The count comes in beside
/// the list, and the arithmetic happens once, here.
fn report(mut diagnostics: Vec<Diagnostic>, refused: usize, options: &Options) -> Vec<Diagnostic> {
    let budget = options.budgets.max_diagnostics;
    let over = diagnostics.len().saturating_sub(budget);
    let dropped = refused + over;
    if over > 0 {
        // **An error is never the one dropped.** The budget is one number and the two severities are
        // not equal: a Windows header filled it with 2 400 warnings about pragmas this compiler drops,
        // and the four errors behind them were cut here - a compile that failed with `exit 1` and
        // nothing in the log saying why. So warnings are what the budget is spent on, and the count
        // of errors decides how much of it they may use.
        let errors = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.severity == Severity::Error)
            .count();
        let room = budget.saturating_sub(errors);
        let mut warnings = 0usize;
        diagnostics.retain(|diagnostic| {
            if diagnostic.severity == Severity::Error {
                return true;
            }
            warnings += 1;
            warnings <= room
        });
        // More errors than the budget keeps the first ones, in source order.
        diagnostics.truncate(budget);
    }
    if dropped > 0 {
        diagnostics.push(not_shown(dropped));
    }
    diagnostics
}

/// The note that says the list was capped. One wording, because two would be two things to read:
/// the parser refuses a diagnostic past the budget and counts it, and a list that already grew past
/// the budget is cut here.
fn not_shown(dropped: usize) -> Diagnostic {
    Diagnostic::new(
        Severity::Note,
        format!("{dropped} further diagnostics not shown"),
    )
}

/// Every name the units refer to and none of them defines, in a stable order so that the same
/// program links to the same file twice.
fn required_names(images: &[crate::back::x64::coff::Image]) -> Vec<String> {
    let defined: std::collections::BTreeSet<&str> = images
        .iter()
        .flat_map(|image| {
            image
                .functions
                .iter()
                .map(|function| function.name.as_str())
                .chain(image.data.symbols.iter().map(|object| object.name.as_str()))
        })
        .collect();
    let mut wanted: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for image in images {
        for function in &image.functions {
            for relocation in &function.relocations {
                wanted.insert(relocation.symbol.clone());
            }
        }
        for relocation in &image.data.relocations {
            wanted.insert(relocation.symbol.clone());
        }
    }
    wanted
        .into_iter()
        .filter(|name| !defined.contains(name.as_str()))
        .collect()
}

#[cfg(test)]
mod tests {
    /// The command line's budget is the one a *program* needs, not a snippet: a nine-megabyte
    /// translation unit compiles. sqlite's amalgamation is 9 018 109 bytes, which the default
    /// refused - and a compiler that cannot read the file a user has is measuring itself.
    #[test]
    fn a_program_sized_source_compiles_with_the_compilers_budget() {
        let mut source = String::with_capacity((9 << 20) + 2);
        source.push_str(
            "int f(void) { return 0; }
",
        );
        while source.len() <= 9 << 20 {
            source.push_str(
                "/* pad */
",
            );
        }
        let mut compiler = Compile::new(Options {
            budgets: Budgets::for_a_compiler(),
            ..Options::default()
        });
        let artifact = compiler
            .compile("big.c", &source)
            .expect("a nine-megabyte source compiles");
        assert!(!artifact.bytes().is_empty());
    }

    /// The default budget refuses a source past it, with a diagnostic naming the limit.    /// The default budget refuses a source past it, with a diagnostic naming the limit.
    ///
    /// The *command line* raises this budget (`Budgets::for_a_compiler`) because a compiler is not
    /// an embedder; the default is what a host that hands over a snippet gets, and it still says no.
    #[test]
    fn a_source_past_the_default_budget_is_refused() {
        let mut source = String::with_capacity((8 << 20) + 2);
        source.push_str(
            "int f(void) { return 0; }
",
        );
        while source.len() <= 8 << 20 {
            source.push_str(
                "/* pad */
",
            );
        }
        let compiler = Compile::new(Options::default());
        let Err(diagnostics) = compiler.preprocess("big.c", &source) else {
            panic!("a source past the default budget is refused");
        };
        let messages: Vec<&str> = diagnostics
            .items()
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect();
        assert!(
            messages
                .iter()
                .any(|message| message.contains("more than the")),
            "{messages:?}"
        );
    }

    use super::*;
    use crate::options::Budgets;

    #[test]
    fn a_source_over_budget_is_refused_without_reading_it() {
        let options = Options {
            budgets: Budgets {
                max_source_bytes: 8,
                ..Budgets::default()
            },
            ..Options::default()
        };
        let mut compiler = Compile::new(options);
        let errors = compiler
            .compile("t.c", "int main(void) { return 0; }")
            .unwrap_err()
            .items()
            .to_vec();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].severity, Severity::Error);
        assert!(errors[0].message.contains("more than the 8"));
        assert_eq!(errors[0].file.as_deref(), Some("t.c"));
    }

    #[test]
    fn a_translation_unit_of_objects_still_writes_an_object() {
        // `lopcodes.c` in Lua is a table and nothing else. This used to write a zero-byte file, so
        // every symbol it defined was missing at link time - and the compile reported success.
        let mut compiler = Compile::new(Options::default());
        let artifact = compiler
            .compile(
                "t.c", "int x;
",
            )
            .expect("no error");
        assert_eq!(&artifact.bytes()[0..2], &[0x64, 0x86], "x86-64 COFF");
        assert!(artifact.bytes().len() > 20 + 40, "a header and a section");
    }

    #[test]
    fn a_body_is_read_and_lowered() {
        let mut compiler = Compile::new(Options::default());
        let artifact = compiler
            .compile(
                "t.c",
                "int main(void) { return 0; }
",
            )
            .expect("a function lowers");
        assert!(!artifact.bytes().is_empty(), "an object came out");
        assert_eq!(&artifact.bytes()[0..2], &[0x64, 0x86], "x86-64 COFF");
    }

    #[test]
    fn a_lexical_error_stops_before_the_missing_stages() {
        let mut compiler = Compile::new(Options::default());
        let errors = compiler
            .compile(
                "t.c",
                "char *s = \"abc;
",
            )
            .unwrap_err()
            .items()
            .to_vec();
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].message,
            "string is not terminated before the end of its line"
        );
        assert_eq!(errors[0].span, Some(Span::new(10, 1)));
    }

    #[test]
    fn too_many_diagnostics_are_cut_and_counted() {
        let options = Options {
            budgets: Budgets {
                max_diagnostics: 1,
                ..Budgets::default()
            },
            ..Options::default()
        };
        let mut list = vec![
            Diagnostic::error("one"),
            Diagnostic::error("two"),
            Diagnostic::error("three"),
        ];
        list = truncate_diagnostics(list, &options);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].message, "one");
        assert_eq!(list[1].severity, Severity::Note);
        assert_eq!(list[1].message, "2 further diagnostics not shown");
    }
}
