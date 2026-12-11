# xcc

A small, embeddable C compiler for Windows x86-64, written in Rust. MIT.

`xcc` compiles C to native code in-process: to a COFF object you link, or to a JIT module whose
functions you call as function pointers. It is meant to be embedded in programs that need to run
C they did not ship with - a game's mod scripts, a plugin host, a teaching tool - so there is no
global state: every compilation owns everything it touches, and two can run on two threads.

## What works today

This is M6 of the plan in [PLAN.md](PLAN.md), with M7's C API and sandbox in place. The status
below is what `cargo test --workspace` proves, not what is intended.

```
source -> preprocess -> parse -> cir (verified SSA CFG) -> Cranelift -> COFF object
                                                        -> cranelift-jit -> callable from Rust
```

| | |
|---|---|
| preprocessor | trigraphs, splices, object- and function-like macros, `#`/`##`, variadics, conditionals evaluated in `intmax_t`, includes through a host trait, `#pragma once`, `#line`, and the macros an implementation owes a program: `__STDC__`, `__STDC_VERSION__` (the dialect's), `__STDC_HOSTED__`, `__FILE__`, `__LINE__`, `__DATE__`, `__TIME__`, and the target's own - **`_WIN32`, `_WIN64`, `__x86_64__`, `_M_X64`** - so `#ifdef _WIN32` answers the same way to `#if`, `#ifdef` and `defined()`. **428 corpus programs preprocess token-identical to `clang -E`**, 38 skipped because they include a header this machine has no copy of or `clang` refuses them, 0 differing. |
| headers | twenty-nine clean-room C headers ship inside the compiler (`crates/xcc/include`): all twenty-four of C99 7.1.2 - `assert`, `complex`, `ctype`, `errno`, `fenv`, `float`, `inttypes`, `iso646`, `limits`, `locale`, `math`, `setjmp`, `signal`, `stdarg` (whose `va_list`, `va_start` and `va_arg` are real at `--opt-level=2`), `stdbool`, `stddef`, `stdint`, `stdio`, `stdlib`, `string`, `tgmath`, `time`, `wchar`, `wctype` - and three of C11's: `stdalign`, `stdatomic` (real atomics: one `lock cmpxchg` in the back end, every other operation a loop of it in C, and two threads that must total exactly), `stdnoreturn`, and `threads` (mutexes and condition variables over the target's own critical sections, `thrd_create` over `_beginthreadex`, and `tss_t` over the runtime's thread-local slot), and
`uchar` (with `u"..."`, `U"..."` and `u8"..."` literals in the compiler itself: UTF-16 code units, code points, and
UTF-8 bytes). Wide characters work end to end: `L'a'` is a `wchar_t`, `L"ab"` an array of them stored as UTF-16, and the wide `printf`/`scanf` front ends are in the runtime like the narrow ones. `math.h` declares all three families 7.12 asks for - `sin`, `sinf` and `sinl`, where the last is a macro because this target's `long double` is its `double` - and `tgmath.h` picks between them with `_Generic`, so the argument's type decides and nothing is promoted - which is why that header needs `--std=c11`, and says so. `complex.h` ships the part of C99 7.3 that can be honoured: the `_Complex` types and their arithmetic are the compiler's, `creal`/`cimag` are its two halves, and `conj`, `cabs`, `carg` and `cproj` are the C runtime source's own - the universal runtime exports **none** of 7.3's sixty-six spellings, measured one link at a time, so all twenty bases are the runtime source's own - the four exact ones and the sixteen transcendentals - and a test compares each of them with `clang` at six points in every quadrant. Every other header of C99 7.1.2's table ships; a header that ever has to refuse does it by name with its reason, never `cannot find`. No `-I`, no filesystem, no host resolver; a host's own files come first. |
| C99 front end | scalars, enums, `typedef`, structs/unions with layout and bitfields, declarators including function pointers, all statements including `switch` parsing, initialisers with brace elision and designators, `sizeof`, casts. 394 of 394 corpus programs that are not `#include`d and not deliberately invalid are read completely. |
| code generation | locals and parameters as stack slots, globals and string literals as data (`.bss` for tentative definitions, anonymous `.strN` for literals), arithmetic, comparisons, conversions, casts, floats and doubles, aggregates by value (Win64 ABI), bitfields read/written/stepped/initialised, calls - direct, into host symbols, and through a function pointer - pointers, pointer arithmetic, subscripting, `if`/`else`, `while`, `do`/`while`, `for`, `goto`, `switch`, `break`, `continue`, `return`. |
| embedding | `Jit::new()`, `Jit::configured` for the dialect and the back end, `Jit::with_options` for those and calls back into the host, `Jit::add_source`, `Jit::function(name) -> Option<*const u8>`. Eight threads compiling at once is a test. From C, Python, Lua or anything with `dlopen`: `xcc_new`, `xcc_new_with` (an `xcc_options` with the dialect and the opt level), `xcc_add_source`, `xcc_function`, `xcc_last_error`, `xcc_free` in `crates/xcc-capi` (`xcc_capi.dll` and `include/xcc.h`) |
| objects | `Compile::compile` returns an `Artifact` whose bytes are a COFF object with `.text`, data sections and a symbol table; `tests/exe.rs` links one with the host linker and runs it. `xcc -c t.c --depfile t.d` writes the makefile rule too, naming the source and the host headers it read and *not* the headers that ship inside the compiler |
| linking | `xcc hello.c` writes `hello.exe` with no host tool: `back/x64/pe.rs` places the sections, patches `REL32`/`ADDR64`, writes a thunk per import, regenerates `.pdata`/`.xdata`, writes the import table and base relocations, and lays out a PE32+ image - and the C runtime that makes `main` a program (`crates/xcc-crt/src/main.c`) is compiled by xcc on every link - `printf` and `scanf` front ends, `atexit` and `argc`/`argv` included - and **every function the headers declare links**: the ten names with no home the measurement found (`scanf`, `fscanf`, `sscanf`, `atexit`, `_setjmp`, and the five 64-bit `time` names the library spells `_time64`, `_gmtime64`, ...) are placed, and a test asks `ucrtbase.dll`'s own export table for the rest. `tests/exe.rs` writes such an image, runs it, and checks both its output and its exit status. **And `#include <windows.h>` works**: the real SDK's headers compile, link and run - the platform's directories are searched without a flag, and the names those headers reach are imported from the library that really exports them (`KernelBase`, not `kernel32`; the spelling the library uses, not the one the source wrote). Real programs build this way, with no host tool anywhere: **cJSON** (3 206 lines, MIT) plus a driver parses, walks and round-trips a JSON file and prints byte-for-byte what a `clang` build prints, and **miniz** (9 500 lines, MIT) deflates, inflates, writes a zip archive and reads it back - the compressed stream is one real zlib can decompress, and the archive extracts byte-identical; **tinyexpr** (758 lines, zlib) parses and evaluates a list of expressions and compiles one with variables bound to it, byte for byte what a `clang` build prints; **lz4** (10 500 lines, BSD 2-Clause) compresses a hundred thousand bytes to 583 and back, through the block, streaming, high-compression, frame and stdio APIs, with **every compressed byte identical to a `clang` build's** - which LZ4 being deterministic makes a claim about bytes and not about behaviour. **All fifteen are vendored under `crates/xcc/tests/fixtures`**: the four above, then **SQLite** (265 977 lines) running a query through its own Windows layer, **Lua 5.5.1** matching `clang`'s output over a driver that touches the whole language and writing byte-identical `luac` bytecode, **yyjson** (11 224 lines), **mimalloc** (21 units, allocating and reallocating through its own thread-local heaps), **xxhash** (three hashes, and the MSVC intrinsic a program calls with no header), and **tre** (7 663 lines of POSIX regular expressions), then **fixed_point** (a 47-line program whose oracle is `gcc` on Linux, the only one not recorded from `clang`) **win32** (the SDK's own surface *used*: a file opened binary, written, read back and its length asked for, with `GetLastError` = 2 for one that is not there), **bzip2** (BWT plus Huffman: the compressed stream itself, fingerprinted byte by byte against a `clang` build's - it found three names on its first build), **intrin** (the Microsoft bit intrinsics - `_rotl64`, `_byteswap_uint64`, `__popcnt64`, `_BitScanForward`, `_umul128` - in a SipHash-style mixer, compiled against the **toolset's** include directory, which is what makes "the toolset is found" mean "the toolset is used"; six of those names were silently implicit `int` until it existed), and **stb_image** (a *binary format* decoded from its specification - PNG's chunks, zlib stream, scanline filters and per-pixel reconstruction, out of one 7 812-line public-domain header, with every decoded pixel hashed against a `clang` build's). `tests/real.rs` compiles and links them with this compiler alone and compares their output with the recorded `clang` build's, so the claim is a gate and not a paragraph - seven need no Windows SDK at all (cJSON, miniz, tinyexpr, lz4, yyjson, xxhash, fixed_point) and the SDK-gated ones run on CI too, because that gate is a *compile* of `windows.h` rather than a directory listing |
| lowering | two back ends behind one `cir` (ADR-001 section 9). `--opt-level=0` and `1` are Cranelift's, at its two levels; `--opt-level=2` is this compiler's own x86-64 back end - instruction selection, linear-scan register allocation, `rsp`-relative frames, and a COFF writer - which covers everything the front end accepts: integers, pointers, frames, control flow, direct and indirect calls, variadic definitions and `va_arg`, floating point inside a function and across calls and into variadic calls, aggregates by value, global objects with relocated addresses (including `char *p = "hello"` and `int *p = &x`), and stack-passed arguments ([ADR-008](docs/ADR-008-own-back-end.md)). **445 of the 465 comparable corpus programs** build, link, run and agree through it - the 20 the gate counts as refused are programs `clang` refuses too, or ones needing a header or another compiler's extension this machine does not have, and 4 compile only here because they name a symbol only this machine's libraries have - and `crates/xcc/tests/x64.rs` keeps that number from shrinking. **It is 2.939x `clang -O2`'s code size** - `.text` summed over the 422 corpus programs both compilers accept - measured here. `the_corpus_is_within_the_code_size_that_was_measured` holds the *bytes this compiler emits* under a ceiling - 69 500 of them, over every corpus program it compiles, against 68 217 today - and reports the ratio as context. It is not the assertion: the ratio depends on which `clang` is installed, and CI proved it by failing on a runner whose `clang` is a different build while every byte this compiler wrote was identical. Every number in this row was stale once - 443 of 464, 3.49x, and "except a file-scope initialiser that holds an address" - so it is worth knowing what the gate actually does: it **prints** the agreed count, the refusals and the ratio on every run, **fails** when the agreed count falls below the ratchet, and **fails** when `.text` passes the ceiling. The ratio is context and is not asserted, because it depends on which `clang` is installed; the count is a ratchet a person raises deliberately when it improves |
| optimising | six passes over `cir`, each of them timed by `--time-report`: `unused` (a `static` nothing can reach is dead C, dropped in one place above both back ends), `prune` (blocks nothing can reach), `mem2reg` (slots whose address never escapes become values, with block parameters where a loop carries one), `truth` (a truth test of a truth value removed), `fold` (constant folding to a fixpoint) and `dce` (dead-code elimination). Then, in the back end, constants that travel inside the instruction that reads them, a comparison a branch carries instead of a value, and an address made once per block. **5.76x `clang -O2`'s code size down to 3.46x** when it was measured; the running total is 2.939x and is now a test rather than a sentence. **The optimiser is frozen by decision, not by absence**: `PLAN.md`'s M11.3 says codegen work resumes when a measurement asks for it, because the seven milestones from M209 to M219 produced one instruction win of 9 272 bytes and eight refutations - which is what exhausted returns look like. The rest of the optimiser list - interval splitting, jump shortening, branch threading, cross-jumping - was measured and dropped with the numbers in [PLAN.md](PLAN.md). The differential runner compiles every corpus program at both levels *and* with clang, and every pair must agree |
| measuring | `xcc --target=dos16 -c t.c` hands the source to borland-reborn's port of Borland C++ 2.0 and writes its 16-bit OMF object; `cargo run -p bcc20-sys --example compare` prints time and code size for the same files both ways ([ADR-007](docs/ADR-007-measuring-stick.md)). A measuring stick, not a second product: the library is loaded at run time and never linked in |
| debugging | **`-g` writes DWARF 5** into the object *and* the linked image, and `llvm-dwarfdump --verify` says `No errors` on both: a line table `gdb` steps by, typed globals, the locals that stayed in the frame, and the ones a register holds as a `.debug_loclists` entry whose range opens at the operation *after* the one that defines the value - a breakpoint on the declaration stops before it runs, so a list that opened there would report the register's previous content as the variable. A local the optimiser left without a home still gets a DIE carrying its name and type and **no location at all** - the form `clang -O2` uses for the same variable. A debugger still refuses to *name* a local it cannot place, and refuses for `clang`'s output too. **What `ptype` answers for is stated exactly**: a global, a parameter, a local whose address escapes, and a local assigned exactly once - each of those is a value with a location, which is the condition a debugger sets. A name assigned twice has no DIE yet; a value with no location has a DIE and no name a debugger will answer to, and `clang -O2`'s output is refused the same way, so that is the debugger's rule rather than a gap here (`M240` review 3, `M241`). **Two states are deliberately not described**, and neither is guessed: a spilled value is in its slot only between a store and the next load, so one location would be stale at most addresses, and a register DWARF has no number for is skipped rather than mislabelled. **The object also carries a CodeView line table** - `.debug$S` with the file table, an MD5 per file and the line subsection - so `link.exe /DEBUG` builds a real PDB from an xcc-built object, and the PDB carries our lines back out under `llvm-pdbutil dump -l`. Function and variable records (`S_GPROC32`, `S_LOCAL`, `S_DEFRANGE_*`) are **not** written: `link.exe` answers `LNK4209: debug information corrupt` for the records this compiler emits, and five measured variants - each one a substitution or a promotion of a single field - have not found why, so they are absent rather than wrong (`AUDIT` `M246`-`M251`). Off by default, because that information is **1 333 633 bytes on `sqlite3.c`** - 29% of the object and 66% of `.text` - and a program that ships does not pay for it. (It was 977 468 and 23% when `M228` measured it; `.debug_loclists` and the parameter DIEs are the difference.) |
| explaining | `xcc --explain t.c` lists each C-level instruction under the source line it came from - conversions and decays included, because they are instructions - then what the back end made of it: at levels 0 and 1 Cranelift's own function text with its virtual registers, and at level 2 (the default) this compiler's machine operations with the **register each value ended up in**, under the same lines, labelled before the encoder's argument moves. `Compile::explain` is the same call for a host. |
| speed | **`sqlite3.c` - 9.6 MB, 266 000 lines - compiles in 4.4 s against `clang -c`'s 2.2 s** (measured 2026-11-28, `--opt-level=2`, this machine). That 2x is not evenly spread: this compiler's front end is within 20% of clang's (1 482 ms against 1 222, and clang's includes its optimizer), while **its pass pipeline and back end together cost 2.5x clang's code generation** (3 249 against 1 319) - and clang's figure buys optimisation this compiler does not do. Inside the passes the split is measurable rather than assumed: `mem2reg` is 442 ms of the 4.3 s, down from 10.7 s of 19 before `plan_slot` stopped walking every instruction once per slot, and the other five passes together are the rest. `xcc --time-report` prints preprocess / parse / passes / back end with each pass's own row, so this row is reproducible rather than remembered. **Timings are a measurement here and never a gate** - they depend on the runner, which is why the size ratchet is bytes and the performance ratchet is `crates/xcc/tests/allocations.rs`: an *allocation count* is a property of this code, so its ceilings mean the same on every machine (306 to preprocess a three-line program, 559 to compile it, 11 595 for a function with thirty blocks - where `M172` measured that per-block maps cost 13 allocations and were therefore never the cost, whatever the entry above it had guessed) |
| which header | `xcc --print-search-dirs` prints the three searches in the order each one runs - mingw + the Kits for a compiler, the Visual Studio **toolset** + the Kits for the SDK's own headers (never mixed), the Kits alone for the fallback case - then the header names this compiler ships a bridge or a fallback for. It answers "which `vcruntime.h` did it read?" and compiles nothing. |

## What does not work yet

Stated here rather than discovered later.

- **`--opt-level=2` is the default**, because it lowers everything the front end accepts and levels
  0 and 1 are **Cranelift**, which refuses four shapes by name: a `va_arg` (no home area to walk),
  a run-time stack allocation (`alloca`, a VLA - its frame is fixed in the prologue), a `gs:`/`fs:`
  read (the x86-64 instruction definitions have no segment field), and a `double` in a variadic call
  (Win64 wants it in two registers; Cranelift's model is one argument, one register). Each refusal
  says which level lowers it, and `PLAN.md` M10.5 records the reading of the crate behind each. The
  completeness costs nothing measurable: 108-110 ms at level 2 against 110-127 at level 0 on a
  649-line corpus file - the code is larger (22 411 bytes against 11 061) because this back end has
  no optimiser yet, and that is the next thing to work on rather than a reason for a gap in the
  default. `--explain` is the one mode that means level 0 unless asked otherwise: its listing is
  Cranelift's.
- **Debug information costs 23% of an object, so it is `-g` and off by default.** On `sqlite3.c` the DWARF
  sections are 977 468 bytes against 2 036 252 of `.text`, and a linked program carries them too. With `-g` a
  debugger prints globals and the locals that stayed in the frame; without it, nothing is written.
  Register-resident locals are still not described - that needs location lists.
- **`--run` and a linked program can print differently.** `--run` resolves the C runtime's names from
  the libraries on the machine and takes the first that answers - `msvcrt.dll`'s `printf` - while a
  linked image uses this project's own CRT front end over `ucrtbase.dll`. The two disagree about `%e`:
  `1.250000e+000` in process against `1.250000e+00` as a program. Neither is wrong and the standard
  permits both, but a program should not change its output because it was run instead of linked, so
  this is a defect with a name and not a design: the fix is for `--run` to compile the same CRT the
  linker uses. Until then `tests/differential.rs` compares with `gcc` through **linked** images, and
  says why (`M220`).
- **Three things are refused on purpose, and no compiler accepts them.** A file-scope initialiser
  that is not constant (`int h = g + 2;` at file scope - a job for a startup prologue this compiler
  does not generate), `word` as a 32-bit type (another compiler's extension), and `<mex.h>` (MATLAB).
  Everything else the corpus refuses is not C: assigning to an array or an rvalue, `&` of an rvalue,
  a wrong argument count, `<<` on a `double`.
- **A file-scope initialiser may hold an address**, at either level: `char *p = "hello"`,
  `char *names[] = {"a", "b"}`, `int *p = &x;`, `void *table[] = { f }` - a relocation in the data
  section, written by this back end and by Cranelift's (`write_data_addr` / `write_function_addr`).
  What is still refused is a file-scope initialiser that is *not* constant (`int h = g + 2;`), which
  is a job for a startup prologue this compiler does not generate ([ADR-004](docs/ADR-004-data.md)).
- **A link works at every level.** Levels 0 and 1 hand the linker a Cranelift object, which
  `back/x64/coff_read` reads back into the image a link needs: `.text`, `.data`/`.rdata`/`.bss`
  concatenated at their alignments, functions and objects from the symbol table, and the two
  relocation kinds an object carries (`rel32` and an absolute `addr64` in code). Two things such a
  program does not get, because the object has neither: **unwind tables** (nothing can unwind through
  a level-0 frame) and a **line table** (so `--map` is refused below 2). `_Thread_local` below 2 is
  refused by name - Cranelift reaches a thread's object through `_tls_index`, which this linker does
  not define - and the C runtime is always lowered at level 2, because it is the program's platform
  and its `printf` front end is variadic. Measured: **438 of the 439 corpus programs that link at both
  levels behave identically**, the exception being `pp_pptr`'s stack address.
- **`--run` runs at every level, including this compiler's own back end.** `--opt-level=2 --run` loads
  the code the encoder made, applies its relocations in memory, and calls it - so the constructs that only
  level 2 compiles (`va_arg`, a floating-point variadic argument, a file-scope address) run in process
  too. The differential harness still compares the two Cranelift levels; putting the third code generator
  into it is the next step, and the corpus gate already compares its output through linked objects.
- **`--run` calls a subset of the C library.** A JIT is not a linker, so it resolves the C
  runtime's own functions itself - `printf`, `malloc`, `qsort`, `fopen` and the rest - from one
  library (the classic runtime, which exports the `printf` family under its own names). What that
  library does not export is absent: `snprintf`, and the `stdin`/`stdout`/`stderr` accessor, work
  in a linked build and not in process. A name that cannot be resolved is a diagnostic naming it.
- **No unwind data.** A Cranelift win64 object carries `.text` and no `.pdata`/`.xdata` (measured,
  and asserted, in `back::tests`; [ADR-003](docs/ADR-003-win64-unwind.md)). Calling compiled C
  works; *unwinding* through it - SEH, a debugger walking frames - does not.
- **Internal linkage is scoped everywhere, by two different rules.** The linker keys a `static`
  name - a function, an object, a string literal - by the unit it belongs to, because it sees each
  unit's own symbols. A `Jit` compiles each source separately: at `--opt-level=2` two sources may
  each define `static int helper(void)` and each keeps its own, and at levels 0 and 1 `add_source`
  refuses the second with `DuplicateDefinition` rather than resolving to the first. Both were
  measured; the linker's version was three bugs, and cJSON found the first of them.
- **Refused with one diagnostic each**: `_Complex`, `#pragma pack`, `#include_next`, a file-scope
  pointer initialised from a literal, and a struct value inside a brace list.
  [docs/C99-SUPPORT.md](docs/C99-SUPPORT.md) is the line-by-line answer, including the refusals
  that C itself asks for - the address of a bitfield, an array assigned to another array.
- **No optimiser.** `cir` is SSA from the first instruction, so `mem2reg` and friends are passes
  on this shape rather than a rewrite of it (M10).

## Using it

```rust
use xcc::Jit;

let mut jit = Jit::new()?;
jit.add_source("int add(int a, int b) { return a + b; }")?;
let address = jit.function("add").expect("compiled");
let add: extern "C" fn(i32, i32) -> i32 = unsafe { std::mem::transmute(address) };
assert_eq!(add(2, 3), 5);
```

From the command line, `xcc --run file.c` compiles the source in process, calls `main`, and
leaves with its value - the embedding API used the way a host would:

```
$ xcc --run hello.c; echo $?
```

For a host function callable from C, register it at construction - the addresses must outlive the
`Jit`:

```rust
let mut jit = unsafe { Jit::with_symbols(&[("host_double", host_double as *const u8)]) }?;
jit.add_source("int host_double(int); int twice(int x) { return host_double(x); }")?;
```

To produce an object instead:

```rust
let artifact = xcc::Compile::new(xcc::Options::default()).compile("t.c", source)?;
std::fs::write("t.obj", artifact.object())?;
```

## How it is built

The middle end is `cir`: a control-flow graph of blocks with parameters, SSA by construction, with
an explicit `load`/`store` for every C variable and a span and C type on every value. It is the
one seam between the front end and every back end; Cranelift is the first lowering, not the
architecture. [ADR-002](docs/ADR-002-intermediate-form.md) argues that choice against a quad list,
against Cranelift's IR as the middle end, and against an AST.

Decisions that were expensive to get wrong are recorded as they were made:
[ADR-001](docs/ADR-001-architecture.md) (architecture, and the MIT boundary),
[ADR-002](docs/ADR-002-intermediate-form.md) (the intermediate form),
[ADR-003](docs/ADR-003-win64-unwind.md) (unwind data: absent, and what that costs),
[ADR-004](docs/ADR-004-data.md) (where data lives, and the naming rule behind `Symbol` vs
`String`). [docs/AUDIT.md](docs/AUDIT.md) keeps the record of what each milestone's review found.

## Building and testing

```
cargo build --workspace          # library and the `xcc` binary
cargo test --workspace           # unit, parser, CLI, preprocessing gate, fuzz, exe, the fixtures
cargo test -- --ignored          # the tests that state what is not built yet
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

**The compiler builds on a Linux host; what it compiles does not run there.** The target is Windows
x86-64 - PE32+, `ucrtbase`, and a C runtime this compiler writes - so the test files that *run* what
they build are `#![cfg(target_os = "windows")]` as a whole: `x64`, `cli`, `differential`, `hostile`,
and the `exe` and `real` tests that run a program. On another host those files have no tests rather
than failing ones. The half that *is* host-agnostic - the preprocessor, the parser, the type system,
`cir`, the passes and the x86-64 encoder - is checked by pointing cargo at another target:

```
cargo check --workspace --all-targets --target x86_64-unknown-linux-musl   # reports no errors
```

Requires Rust 1.82 or newer. `tests/corpus/` holds 464 C programs used as a gate; their
provenance is in [tests/corpus/README.md](tests/corpus/README.md).

## Licence

MIT. The corpus is the author's own, granted under the same terms. No code, table or message text
is taken from any other compiler: reference compilers are run as oracles, never linked.
