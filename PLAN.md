# Plan

Working plan for `xcc`, in the order it should be built. Each milestone is shippable and
has an acceptance test that a machine can check. Sizes are focused effort for one person:
**S** a day or two, **M** a week, **L** two to four weeks, **XL** more, and are estimates, not
promises.

Targets: **Windows x86-64 only.** No other targets are implemented; the middle end keeps its
layouts and calling conventions behind traits so a second target is added to the back end
without touching the front end.

Not in scope, ever, unless this document changes: C++, other languages, an IDE, a debugger UI,
an optimiser of our own, byte-exactness with any existing compiler.

## Where the work is

Having a back end is the small part. Cranelift is the code generator; the cost of this project
is the C front end - lexing, preprocessing, declarators, types, and the parts of C that
everyone forgets (bitfields, aggregates by value, varargs, initialisers, shadowing). Plan
accordingly: milestones 2 to 4 are 70% of the effort of a usable compiler.

## Where the quality comes from

xcc is meant to take the merits of both projects it grew up next to, and to keep its own
licence while doing it. Which merit lands where:

| merit | from | lands in |
|---|---|---|
| compile speed in microseconds a line, a small binary, no dependency beyond the standard library | TCC | the whole design: nothing has to be optimised for the compiler to be usable |
| embedding: compile and call in process, host symbols callable from C, no filesystem unless asked | TCC (`libtcc`) | M4, M7 - with what xcc adds: no global state, so compiles run on any thread |
| a real optimiser: peephole, jump optimisation, cross-jumping (tail merging), register allocation, flow blocks, jump shortening, jump tables | Borland C++ 2.0's back end, as recovered in borland-reborn | M10: our own SSA, passes and x64 emitter |
| verification by reference: the compiler's output is checked against a compiler that shipped, not against hope | borland-reborn's byte-exactness, tinycc_in_rust's oracle loops | M2, M3, M6 differential harnesses |
| C99, the whole standard | both | M3 |

What is not borrowed: code. xcc is MIT and owns every line it ships (see ADR-001, decision 8).

### Cranelift is not the optimiser, and this is the pivot that makes that all right

Cranelift is a code generator built for compile speed. It gives a working compiler, a JIT and
adequate code; it does not give gcc-class output, and no amount of configuration will change
that. The ambition of one day standing in for gcc/clang therefore rests on two things that are
cheap to design in now and expensive to retrofit:

1. **`cir` is ours and is the boundary.** Front end produces `cir`; back ends lower `cir`. No
   Cranelift type may appear in the front end. A back end is a crate plus one match arm.
2. **The optimiser is ours, over `cir`.** SSA construction, mem2reg, folding, DCE, GVN, inlining,
   loop rotation, strength reduction (M10). Cranelift's own passes are not the plan and are not
   relied on; `--opt-level` chooses which lowering runs.

So the first back end is `back-cranelift`: fast, correct, JIT-capable. The second is `back-x64`:
our own register allocator and emitter, fed by our own optimiser, for when code quality is the
thing being asked for. Swapping either in or out must never touch `cparse`, `cir` or the API.


## M0 - decisions  (S)

- [x] Target `win-x64`; Cranelift as the back end; `long double` is `f64`; no C++.
- [x] Embedding is the product, not a side door: no global state, structured diagnostics, JIT.
- [x] `--target=dos16` drives `libbcc20` through FFI, for comparison.
- [x] Recorded in [docs/ADR-001-architecture.md](docs/ADR-001-architecture.md).
- [ ] Name is provisional; rename before the first release.

## M1 - skeleton, diagnostics, API shape  (S)  **done**

Everything after this milestone depends on the API being right, so it comes before the parser.

- [x] Cargo workspace: `xcc` (library) and `xcc-cli` (binary); `#![deny(unsafe_code)]` in the
      library, to be relaxed only in `jit/`, `capi/` and `bcc20-sys/`.
- [x] `struct Compile` (per-compilation state, owned, `Send`), `Options`, `Diagnostic`
      (severity, message, file, span, notes) - text rendering is a separate step from
      producing them.
- [x] Rendering with carets, hand-written: `--format=human|msvc|gcc` (`miette` was considered
      and is not needed - the three formats are ours to print anyway).
- [x] Exact-string tests for the renderers and the source map; a fuzz smoke test that feeds
      random bytes and requires no panic (2 000 inputs x every offset).
- [x] CI on `windows-latest`: `fmt --check`, `clippy -D warnings`, `test`, release build.
- [x] Acceptance: `xcc --version`, a deliberately broken source gives
      `t.c(1,1): error: <message>` and exit code 1, and random input causes no panic.

## M2 - preprocessor  (L)  **done**, except `--depfile` (which moved to M3)

- [x] Translation phases 1 and 2, then tokens with byte spans: identifiers, pp-numbers
      (C99 6.4.8 - `1e+5` and `0x1p-3` stay one token), string and character literals with
      escapes and `L` prefixes, all 55 punctuators longest-first, digraphs, comments,
      trigraphs, escaped newlines, CRLF. Errors: unterminated comment or literal, stray byte.
- [ ] Numbers become integer and floating constants with `u`/`l`/`ll` suffixes (M3: only the
      parser knows what context a number is in).
- [x] `#define` object-like and `#undef`, with redefinition checking; `#error`/`#warning`;
      `#pragma once`; and a diagnostic, not silence, for every directive not built yet.
- [x] `#define` with parameters, `#`/`##`, variadic `...`/`__VA_ARGS__`, argument prescan,
      rescanning after substitution, and the blue-paint rule that stops a macro expanding
      inside itself. Both budgets it needs are enforced and tested: nesting depth, and total
      tokens produced (a doubling macro nests not at all, so depth cannot bound it).
- [x] `#if`/`#ifdef`/`#ifndef`/`#elif`/`#else`/`#endif`, `defined`, and an integer
      constant-expression evaluator in `intmax_t`/`uintmax_t` semantics: C precedence, `?:`,
      short-circuit `&&`/`||` (so `#if 0 && 1/0` is not an error), and division by zero or
      signed overflow diagnosed. A skipped group is not read: no definitions leak, no errors
      fire, and a nested `#if` inside it is not evaluated.
- [x] `#include` quoted and angled through a host-supplied `Includes` (so an embedder's
      includes stay in memory and the compiler opens nothing), `#pragma once`, the include
      depth budget, `__FILE__`/`__LINE__`/`__DATE__`/`__TIME__`/`__STDC__`/`__STDC_VERSION__`/
      `__STDC_HOSTED__` (date and time from `Options::stamp`, never a clock), `#line` for
      `__LINE__`/`__FILE__`, and `-I`/`-D`/`-U` in the CLI.
- [x] The M2 gate (`crates/xcc/tests/pp_gate.rs`): every freestanding corpus program is
      preprocessed and compared **token for token** with `clang -E`, the reference's output
      being lexed by our own lexer so whitespace and line markers cannot hide a difference.
      426 of 426 agree; none needed to be excused. The test proves it can fail (one probe
      file that seeds a known disagreement makes it report a named failure and exit non-zero).
- [ ] `--depfile`, which needs `Artifact` to carry the files that were read - so it lands with
      the parser, when a compile has dependencies worth listing.
- [ ] `-I`, `-D`, `-U`, `--depfile`, `<...>` search that never escapes the configured roots
      (embedding hosts compile untrusted scripts).
- [ ] Limits: include depth, macro expansion depth, total source and output size.
- [ ] Acceptance: preprocesses every `.c` and header in borland-reborn's port corpus without
      crashing; token stream matches `clang -E` on the same files except Borland's extensions.

## M3 - parser and types  (XL)  **done**: M3.1 to M3.4

- [x] **M3.1**, declarations: types (an arena, structural identity, Win64 sizes), scopes and
      shadowing, declarations and declarators (pointers, arrays, functions, all nesting),
      `typedef`, `enum` with constant enumerators, constant expressions (arithmetic, `sizeof` a
      type, enumeration constants, character constants), parameter scopes, and the nesting
      budget. `struct`/`union`, grouped declarators and initialiser lists are refused with
      "not implemented yet (M3.3)" - and a refused `typedef` still declares its name, with the
      error type, so one refusal is one diagnostic and not a cascade down the file.
- [x] **M3.2**, statements and expressions: function bodies with parameter scopes, `if`,
      `while`, `do`, `for` (with its own scope), `return`, `break`/`continue`, blocks and C99
      declarations in them; one expression parser that types every value and folds the constant
      ones (assignment and compound assignment, `?:`, all binary operators with C's precedence
      and usual arithmetic conversions, unary `- + ~ ! * &`, `++`/`--`, casts, `sizeof` a type
      or an expression, subscripting, calls with argument checking, array-to-pointer decay);
      and the errors that follow: assignment to a non-lvalue, mismatched return, argument count
      and type, `break` outside a loop, calling a non-function. The parse gate went from 0 to
      **322 of 464** corpus programs read completely.
- [x] **M3.3**, aggregates and declarators in full: `struct`/`union` with tags, forward
      declarations, anonymous records, members with layout (sizes, alignment, bitfields),
      `.` and `->`; declarators parsed as a tree, so grouping rebinds and `int (*fp)(int)`,
      `int (*a)[3]` and `int (*table[2])(int)` all work; initialiser lists with C's brace
      elision (`int a[2][2] = {1,2,3,4}`), string initialisers that complete an array's size,
      and compound literals. The parse gate went from 322 to **387 of 464** corpus programs.
- [x] **M3.4**, control flow and designators: `switch`/`case`/`default` with the constraints
      C99 6.8.4.2p3 states (integer controlling expression, no duplicate `case`, one `default`,
      `break` legal inside a `switch`), `goto` and labels resolved at the end of the function so
      a forward jump works, and designated initialisers (`[3] = ...`, `.x = ...`) that move the
      cursor and let the list carry on from there (6.7.8p17). The parse gate went from 387 to
      **395 of 464**; every program the corpus can offer is now read, so nothing in it is
      refused for being unbuilt.
- [x] **M3 exit**, a review of every file the earlier passes had not opened (`intern.rs`,
      `lex.rs`, `source.rs`, and again `options.rs`, `symtab.rs`, `pp/eval.rs`, `render.rs`).
      The gate reads **394 of the 394** corpus programs that are not `#include`d and not
      deliberately invalid; the one refusal that changed is `char s[2] = "abc"`, which a
      conforming compiler must refuse and which the list had not named yet.
- [ ] Statements and expressions with correct precedence, assignment operators, comma,
      conditional, casts, `sizeof`/`alignof`, compound literals, designated initialisers.
- [ ] C99 as the baseline, not a bonus: declarations after statements, `for (int i...)`,
      `inline`, `restrict`, `//`, `long long` and `unsigned long long`, compound literals,
      designated initialisers, variably modified types, `<stdint.h>`-style typedefs, `__func__`.
- [ ] C11 where a host meets it, behind `--std=c11`: `_Static_assert`, `_Generic`,
      `_Alignas`/`_Alignof`/`alignas`, anonymous members.
- [ ] Semantic analysis: scopes and shadowing, type compatibility, implicit conversions,
      lvalue rules, function prototypes against definitions, constant folding, `sizeof` and
      alignment, static initialisers, tentative definitions.
- [ ] Acceptance: the `c-testsuite` (MIT) corpus and the in-tree corpus
      ([tests/corpus](tests/corpus/README.md), 464 programs) parse and type-check with the same
      accept/reject verdict as clang for every file (diagnostic text may differ); no false
      accepts, which is the test that matters.

## M4 - JIT: the embedding milestone  (L)

The first thing worth showing, and the reason the project exists.

- [x] `cir`'s shape is fixed and its verifier passes on hand-built functions before any lowering
      exists: CFG of blocks with parameters, SSA values minted by the builder, explicit
      `load`/`store`/`slot`, a span and a C type on every value, constants, calls with the callee
      as a value, globals by name. The verifier checks block termination, dominance, branch
      arguments against block parameters, and the types an instruction claims. Decided in
      [ADR-002](docs/ADR-002-intermediate-form.md); `cir` names no Cranelift type.
- [x] `cir::dump`, because the M10 harness compares text, not memory: one line per instruction,
      one block per section, pinned by tests.
- [x] **M4.2a/b**, the parser mints values as it parses: scalars, locals and parameters as
      slots, constants, arithmetic, shifts, bitwise operators, comparisons, assignment, casts,
      `sizeof`, direct calls with C's argument conversions, and the control flow of C -
      `if`/`else`, `while`, `do`/`while`, `for` (the increment in a block of its own), `break`,
      `continue`, `return` - as a CFG of blocks. Refused rather than dropped, each with one
      diagnostic: `&&`, `||` (short-circuit needs block splitting), `++`/`--`, pointer
      arithmetic, subscripts, members, `switch`, `goto`, and a body that mixes them is dropped
      whole. Three unit tests pin the IR text of `add`, of a loop, and of a refusal.
- [ ] `back-cranelift`: one lowering from `cir`; integers `char`..`long long`, pointers, arrays,
      structs, unions, control flow, calls, globals, string literals, `switch`.
- [x] JIT: `Jit::new()`, `Jit::with_symbols` (unsafe: the addresses outlive the JIT),
      `add_source(&str)`, `function(name) -> Option<*const u8>`. Calling one compiled function
      from another works, and so does a C function calling back into Rust.
- [ ] JIT: `remove`, and redefinition of a function by rebuilding the module.
- [ ] `extern "C"` ABI on x86-64 Windows: shadow space, stack alignment, varargs, `__chkstk`.
- [ ] Acceptance: from a string, `int add(int a, int b) { return a + b; }` is compiled and
      called as `extern "C" fn(i32, i32) -> i32` returning 5 for (2,3); a script calling back
      into a host function through `add_symbol` works; 100 compiles from 8 threads pass (no
      global state).
- [x] Gate before promising a `.exe` (M5): **answered - it does not carry it.** A Cranelift win64
      object has `.text` and no `.pdata`/`.xdata` (measured, and now asserted, in
      `back::tests`). M5 therefore promises "a `.exe` that runs and calls C functions", not
      exception throughput; see [ADR-003](docs/ADR-003-win64-unwind.md).

## M5 - objects and a real .exe  (M)

- [x] COFF object writing: `cranelift-object` writes `.text` and the symbol table, with
      relocations for the functions a unit defines and the symbols it imports. `.rdata`,
      `.data` and `.bss` wait for globals and string literals, which the emitter still refuses.
- [x] **An object links into a `.exe` that runs**: `tests/exe.rs` writes the object, links it
      with the host's `cc` (MinGW gcc driving GNU ld here) and runs the result, asserting the
      process exit status is the C `return` value (`int main(void) { return 42; }` -> 42). This
      is the first end-to-end claim of M5 and it is a test, not a paragraph.
- [ ] Globals and string literals, to the design in [ADR-004](docs/ADR-004-data.md): the front
      end fills `cir::Global.init` with bytes it computes from `Types`' layout, a string literal
      is an anonymous `Global`, and the back end declares data symbols and writes the bytes.
- [ ] `xcc-cli -c -o out.obj t.c` and `link.exe` against UCRT (the CLI writes objects, the
      linking is still the host linker's job).
- [x] `switch`: the condition is evaluated once, every arm gets a block, the comparison chain is
      written *after* the body is read (a block may be filled in any order), and the arms are
      linked in source order for C's fall-through. `pick(1)==10`, `pick(2)==0`, `pick(3)==30`,
      `fall(1)==3`, `fall(2)==2`, `fall(9)==9` - run-time assertions, in
      `back::jit::tests::switch_arms_break_default_and_fall_through`. Two bugs found by the
      test: opening a block cannot go through `emit` (which refuses when the current block
      ended), and the code after a `switch` belongs to the exit block or `break` jumps into an
      orphan that the orphan pass turns into a trap.
- [ ] Minimal `crt`, as decided in [ADR-005](docs/ADR-005-crt.md): `mainCRTStartup` written in C
      and compiled by xcc itself, ending the process with UCRT's `exit` (not `ExitProcess`, which
      skips the stdio flush), stack probing by Cranelift's inline strategy so no `__chkstk`
      import is needed, and `int main(void)` only - `argc`/`argv` move to M6 with their three
      imports and Windows' quoting rule recorded there.
- [ ] Acceptance: `hello.exe` builds on a clean `windows-latest` runner with only VS Build
      Tools installed, prints, and returns its exit code.

## M6 - enough C to be taken seriously  (XL)

- [x] Floats and doubles (SSE), conversions, comparisons, constants; `long double` = `f64`,
      documented, `sizeof` 8.
- [x] Aggregates by value in arguments and returns, struct assignment and initialisation,
      unions with type punning, nested members, anonymous members whose fields the enclosing record
      borrows (C11 6.7.2.1p13, done - tinyexpr found them); `_Noreturn` is consumed like `inline`;
      `_Complex` is C99 6.2.5p11 and its arithmetic is the parser's; `_Thread_local` (C11 6.7.3) has
      thread storage duration - one block per thread, allocated on first use over the runtime's
      `TlsAlloc`, with the offsets decided by the linker and an access that is a call **the first time in
      each block** - the address is a register after that, because `address_of` caches per block.
      **The trade, recorded where it was made and then measured: the PE TLS directory is the faster
      route - four instructions, no call - and the loader fills it, but it needs a `.tls` section, a
      24-byte directory with three relocated addresses and a data-directory entry. Measured after the
      fact, a tight loop over a `_Thread_local` counter runs 1.34x a plain static's (clang 1.17x), so
      the directory had 0.17x to win and does not exist.**
      Four of the five headers C11 adds ship: `stdalign.h`, `stdnoreturn.h`, `stdatomic.h` with real atomics - one
      `lock cmpxchg` in the back end (`__builtin_atomic_cas`) and every other operation a loop of it in C - and
      `threads.h`, which is threads over `_beginthreadex`, mutexes over the target's critical section, condition
      variables over its own, `tss_t` over the runtime's thread-local slot and `call_once` over the same swap - and
      `uchar.h`, whose compiler half is the three literal families. **All five of C11's headers ship.**

- [x] **A CAS loop written with a *loop-carried* value lost its increments - the allocator did not
      know the swap writes `rax`.** `writes_rax` names the operations that leave a value in the
      accumulator, and the function's *return* value is moved there by design. `lock cmpxchg`
      writes it too, and `Op::AtomicCas` was not in that list - so a CAS loop whose result fed the
      return value had that value destroyed by the swap, and `seen == old` compared the value just
      read with itself: the loop exited on the first attempt whether or not the swap happened, and
      two threads lost a sixth of their increments. `Op::ThreadAddress` was missing for the same
      reason - it is a call this back end emits itself, not an `Op::Call` - and would have broken a
      function that returns a thread-local value. One list, two entries, and the loops are exact.
- [x] Bitfields with C's layout rules - read, written, stepped, initialised; packed structs are
      refused (`#pragma pack`), which is "only where the ABI allows" and this ABI allows none.
- [x] `printf`-style calls with integer, character, string and pointer arguments: the call site's
      arguments *are* its signature, so the call is lowered indirectly with one built from them,
      and the default argument promotions are applied first. A floating-point argument stays
      refused - it needs `AL`, a physical register - and so do `va_list`/`va_start`/`va_arg`, which
      are the callee's side of the same convention ([ADR-006](docs/ADR-006-varargs.md), amended).
- [x] `long long` arithmetic including division and shifts at the edges. Settled by measurement
      rather than by decision: against `clang -O0` on this machine, a shift count at or beyond the
      width masks to the hardware's six bits in both (`(1LL << 70)` is 64 in each), and
      `LLONG_MIN / -1` raises the divide error in both. C leaves it undefined, so "no trap" was
      never reachable: the two agree by doing what the machine does.
- [x] Acceptance: differential testing in CI - compile and run a corpus with `xcc` and with
      `clang -O0`, compare stdout and exit codes: `crates/xcc-cli/tests/differential.rs`, over
      the [tests/corpus](tests/corpus/README.md) programs both compilers can build - 375 of
      464 run and agree, 49 refused and 40 skipped (`#include`, until M8). The cases M6 names but
      the compiler cannot run yet (varargs) are refused, so they wait for that feature rather than
      for the runner.

## M7 - embedding polish  (M)

- [x] C API for hosts that are not Rust (`crates/xcc-capi`): `xcc_new` (with the host symbols it
      may call), `xcc_add_source`, `xcc_function`, `xcc_last_error`, `xcc_free` - five functions,
      an opaque handle, and a `xcc.h`. It is the one crate where `unsafe` lives; a failure is a
      message on the handle rather than a return code to decode, and a panic inside the compiler
      reaches the host as one of those messages instead of an abort.
- [x] Sandbox: no filesystem access unless given a resolver (`Includes` is a trait, and `Jit`
      passes none), memory budgets per compile (`Budgets`: source bytes, tokens, object bytes,
      diagnostics), and recursion limits. This item is what turned three of the four holes up:
      expressions were not counted against the nesting budget (a stack overflow), a macro fanning
      out inside an argument was outside the token budget (an unbounded hang), and the renderer
      echoed whole source lines (39 MB of diagnostics from a 200 KB file). Work is bounded by
      tokens rather than by a clock, because a compilation refused on a slow machine and accepted
      on a fast one breaks determinism - [CONSTRAINTS](docs/CONSTRAINTS.md) 4 and 5 record the
      measurements.
- [x] Deterministic output: pinned clock (`Options::stamp` is the epoch unless a host sets it),
      stable symbol order, reproducible objects - `the_same_source_writes_the_same_bytes` compiles
      one program in two *processes* and compares the objects byte for byte, which is what catches
      an order that came from a hash map or an address.
- [x] `--explain`: why this instruction, which registers were used - borrowed from
      borland-reborn's port, where it turned out to be the most useful debugging aid. Each C-level
      instruction sits under the source line it came from, so a conversion the C rules added
      reads as the instruction it is, and the Cranelift function follows with the virtual
      registers in it. `Compile::explain` is the same pipeline as `Compile::compile`, not a
      second one, and the back end only formats the Cranelift function when it is asked.
- [~] Acceptance: `printf`, `snprintf`, `fprintf`, `malloc`, `free`, `qsort` and
      `fopen`/`fwrite`/`fseek`/`fgetc` work in a program compiled by `xcc` and linked against the
      SDK's libraries - `tests/exe.rs` compares such a program's stdout *and* stderr byte for byte
      with clang's build of the same source. A floating-point argument to `printf` is still
      refused (ADR-006). `tests/host.py` is a Python ctypes host that compiles a snippet at run time,
      calls it, calls a host symbol through it, and reads a diagnostic; `tests/hostile.rs` runs
      seven hostile shapes through the binary and asserts a refusal, not a crash or a hang. The
      Lua half is not done: there is no Lua on this machine, and a script nobody can run is worse
      evidence than none - the ABI is the same for any FFI, and the Python host is the proof of it.

## M8 - runtime and headers  (M)

- [x] Clean-room C headers: `stddef`, `stdarg`, `stdbool`, `stdint`, `stdio`, `stdlib`,
      `string`, `ctype`, `math`, `time`, `limits`, `float`. They ship *inside the compiler*
      (`crates/xcc/include`, `include_str!`), so they need no `-I`, no filesystem and no host
      resolver - `--run` finds them too - and a host's own files are consulted first, so `-I`
      can shadow any of them. `stdarg.h` refuses with a reason instead of declaring functions
      nothing can compile ([ADR-006](docs/ADR-006-varargs.md)). `offsetof` is
      `__builtin_offsetof`: C's own definition needs a pointer-to-integer conversion this
      compiler does not do, and the layout is already in the type table.
- [ ] Decide the libc story: import UCRT (`ucrtbase.dll`, `kernel32.dll`) from our own import
      libraries, so no MSYS/mingw and no SDK headers are needed to compile; linking a final
      `.exe` still uses `lld-link` and the SDK's `.lib` files.
      *Partly there*: a program including our headers and calling `malloc`, `free`, `qsort`,
      `fopen` and `printf` compiles with `xcc -c`, links with `clang`, and behaves as clang's own
      build does; and `--run` resolves those same functions from the machine's C runtime, so an
      in-process program calls the library too (`back::crt`). What is missing is the import
      libraries of our own, so that the link needs no toolchain beyond `lld-link`.
- [ ] `-nostdlib` freestanding mode: no headers, no UCRT, our own entry - for embedding and
      for kernels/firmware-shaped code.
- [ ] Acceptance: `printf`, `malloc`, `fopen`/`fread`, `qsort`, `snprintf` work in a program
      built only with `xcc` + `lld-link` + the SDK import libraries.

## M9 - compare with the DOS compiler  (S)

The reason `--target=dos16` stays. It is a measuring stick, not a product.

- [x] `crates/bcc20-sys`: bindgen-free hand-written FFI over `libbcc20`'s `bcc20.h`
      (compile a job from memory, get files back). The library is **loaded at run time**
      (`BCC20_LIB`, else `libbcc20.dll` on `PATH`), so a machine without the port still builds the
      workspace and a missing library is `None` rather than a link error - which also sidesteps
      linking a mingw DLL from an MSVC-targeted crate. It is not reentrant; the tests take a lock
      ([ADR-007](docs/ADR-007-measuring-stick.md)).
- [x] `xcc --target=dos16 -c t.c` compiles a source with the ported Borland compiler (large model,
      optimised) and writes Borland's own OMF object; `-D`/`-U`/`-I` pass through because BCC spells
      them the same, and `-E`, `--run` and `--explain` are refused because they are xcc's own.
- [x] A `compare` example that compiles the same files both ways and prints: time, code size,
      diagnostics. This is how PLAN's successor gets its numbers, and how the front end gets
      cross-checked against a 1991 implementation: `crates/bcc20-sys/examples/compare.rs`, over
      `crates/bcc20-sys/corpus` - six freestanding C89 files, because Borland's own headers are not
      in this repository.
- [x] Acceptance: the comparison runs on the six-file corpus and reports a table -
      `crates/bcc20-sys/tests/acceptance.rs` asserts both compilers build all six and prints the
      sizes. Measured: **4857 bytes of 64-bit code from xcc against 1233 bytes of 16-bit code from
      Borland** on those six files. Some of that gap is the target and some is that Borland has
      register allocation and xcc has none - which is M10's number to move.

## M10 - the quality path: our optimiser and our emitter  (XXL, the long arc)

The milestone that makes "one day stand in for gcc/clang" a statement about code rather than
ambition. Nothing here starts before M6 is solid, and nothing here may change the front end:

- [x] SSA construction over `cir` and `mem2reg`; a verifier and per-pass fixtures.
      `mem2reg` promotes every slot **whose address never escapes** - and builds block parameters
      where values meet, by the iterated dominance frontier of the store blocks, so a local assigned
      in a loop is a value too. Measured on the six-file corpus: **4857 -> 3281 bytes of x64 code at
      `--opt-level=0`, 1981 at `1`**, against Borland's 1233 - a gap of **1.6x**. Per-pass fixtures
      pin what it proves and what it leaves (an escaping address, a pun through a union, a load with
      no value), and the verifier grew the check that caught its first bugs: every value used must
      be one a block still defines. The back end also lowers blocks in dominator order now, which
      SSA needs and the parser's own numbering never promised - and `cir` computes dominators by
      Cooper-Harvey-Kennedy (one array, not a matrix), because the verifier, `mem2reg` and the back
      end each ask. A function past `Budgets::max_blocks` (4096) is refused: everything downstream
      is polynomial in blocks, and measuring a thousand `if`s at sixteen seconds was the alternative.
- [ ] Passes, in the order Borland's own back end had them and this project can measure them:
      constant folding and propagation, DCE, GVN/CSE, jump and branch threading, cross-jumping
      (tail merging, the one borland-reborn documents in detail), loop rotation, strength
      reduction, inlining.
- [x] `back-x64`, **as a slice**: our own instruction selection, linear-scan register allocation
      over callee-saved registers, `rsp`-relative frames with no `rbp` and no `push`, block
      parameters through frame slots, direct calls, and the COFF writer. `--opt-level=2` selects it
      and Cranelift is not in the path (ADR-008). **300 of the 464 corpus programs** build through
      it, link, run and agree with the same program built by Cranelift's path; the other 164 are
      refused with a span and named (`crates/xcc/tests/x64.rs`). It refuses floating point, indirect
      calls, aggregates by value, globals, more than four arguments and `va_arg`.
      **Code size, measured, before any shrinking: 60 108 bytes across the 302 programs that
      compile, against Cranelift's 11 626 and `clang -O2`'s 9 255 - 5.2x and 6.5x.** Correct and
      large, which is what a first slice is.
- [x] `back-x64` shrinking, round one: **60 108 -> 40 716 bytes (-32%)**, 3.5x Cranelift and 4.4x
      `clang -O2`, with all 302 programs still agreeing. The measurement said where it was: 73.4% of
      the instructions this back end emitted were `mov`. Two changes took a third of them. *Compute
      in place*: an operation whose destination's register already holds an operand emits the
      operation alone, not three moves around it (and `Incoming` canonicalises in the register the
      value lives in rather than in `rax` and then a move). *Coalesce copies*: a value computed from
      another asks the allocator for that value's register and takes it when it is free, so the copy
      never exists; an interval that ends where another begins releases its register first, because
      x86 reads an instruction's operands before it writes the destination. Instructions 11 028 ->
      8 798, `mov` 7 235 -> 4 985.
      **Measured and rejected:** coalescing block parameters was 2.6% of the instruction stream (94
      parameter loads and 192 stores across the whole corpus), so it is not worth the machinery.
- [x] `back-x64` shrinking, round two: **40 716 -> 34 632 bytes (-15%)**, now **3.0x Cranelift and
      3.7x `clang -O2`** from 5.2x and 6.5x at the slice, with all 302 programs agreeing. A leaf
      function has no call to survive, so it allocates **caller-saved** registers and saves none:
      the prologue and epilogue's frame discipline fell from **19.6% of the instruction stream to
      3.7%** (881 saves to 129). The set is chosen by what the function contains, and that is the
      whole design: `rax` is never allocatable (a comparison writes its low byte, a division its
      whole width, the return value goes there), `rcx`/`rdx` only stay out when the function shifts
      or divides, and four registers are lent out when it does neither. **Two corpus programs
      disagreed the first time** - three and four argument functions - because a value moved into
      `r8` destroyed the third argument still sitting in it; caller-saved registers are therefore
      only allocated to functions of two arguments or fewer, which is the count whose registers
      cannot collide, and both shapes are now hand-written tests.
- [x] `back-x64` shrinking, round three: **34 632 -> 30 848 bytes (-11%)**, now **2.7x Cranelift and
      3.3x `clang -O2`** from 5.2x and 6.5x at the slice, 302 programs still agreeing. The round
      began by measuring what spills cost and finding **254 spill instructions in the whole corpus** -
      the guess in the plan ("spills are what the corpus pays for") was wrong, and a pass to split
      intervals would have bought almost nothing. Counting the copies instead, and which encoder path
      emitted each, put the bytes where they were: a comparison's answer was computed in `rax` and
      moved out (317 copies), call arguments were staged through memory even when no two could
      collide, and a function with an empty frame still paid `sub rsp`/`add rsp` (fourteen bytes
      each). All three are gone: `setcc` writes the destination's own low byte, arguments go
      straight to their registers unless the move can destroy one that has not been read, and a
      function with nothing in its frame has no frame.
- [x] `back-x64` shrinking, round four: **30 848 -> 30 564 bytes**, all 302 programs still agreeing.
      Small, and one half of the round was a loss rather than a win, which is worth recording:
      **canonicalisation at observation points was measured and rejected.** The plan's reasoning was
      that 914 corpus instructions widen a 32-bit result that nothing looks at, so moving the
      canonicalisation from the definition to the few uses that read the upper bits (a comparison, a
      division, a right shift) should remove most of them. Built, measured, reverted: **1009
      extensions against 914, 30 940 bytes against 30 848**. Uses outnumber definitions - one value
      feeds several consumers - so canonicalising where the value is made is cheaper than
      canonicalising it wherever it is read, and the front end's converts are semantic rather than
      noise. What the attempt did produce is a sharper statement of where canonical form is needed:
      the conversion's *source* signedness decides a widening extension, the destination's a
      truncation, and both are now written down where the encoder needs them.
      What did land is the other half: **a returned value lives in `rax`** when nothing in its life
      writes that register (a comparison, a division, a call, or a spilled result), so the copy at
      the return does not exist; a register that ends up empty is no longer saved either.
- [x] `back-x64` **globals**: a `.data` section in the object, each object laid out at its type's
      alignment, and `lea reg, [rip + disp32]` with a relocation for its address. **302 -> 383 of the
      464 corpus programs** now compile through this back end, link, run and agree with Cranelift's
      lowering; the 81 left are 13 floating-point programs, 13 that pass more than four arguments, and
      the rest are gaps in the front end or in ADR-004 (a pointer initialised from a string literal),
      not in the back end. A global, a `static` local and an initialised array are hand-written cases
      in `tests/x64.rs` beside the corpus ratchet.
      What is *not* here: a function's address as a value (a call through a pointer), and a `.data`
      section that is separate from a read-only one - string literals sit in `.data`, writable, which
      is correct and not what a linker's `--dynamicbase` would prefer.
- [x] `back-x64` **stack arguments**: the fifth argument onwards goes in the caller's outgoing area,
      above the shadow space, where a callee reads it at `[rsp + frame + 40]` - the forty being the
      shadow space and the return address. The frame's layout is now shadow, outgoing slots, saved
      registers, the lowering's frame, spills, staging, and the widest call in a function decides how
      many slots there are. **383 -> 396 of the 464 corpus programs** compile, link, run and agree.
      **The work found an older bug**, which is the part worth keeping: a leaf function with three or
      more arguments cannot use caller-saved registers (moving the first argument into `r8` would
      destroy a later one), so it takes the callee-saved set - and the allocator only recorded saves
      when a function *called something*, which a leaf does not. It clobbered `rbx`, `rsi`, `rdi` and
      `r12`-`r15` without preserving any, and its caller's values died at the call. The save list is
      now "every callee-saved register touched", which is what the ABI asks for and needs no
      knowledge of whether a call happens; a leaf usually touches none because its set is
      caller-saved.
- [x] `back-x64` **floating point, inside a function**: a second register file (`xmm2`-`xmm5`, with
      `xmm0`/`xmm1` as the encoder's scratch), `addsd`/`subss`/… in both widths, constants through a
      general register, `ucomisd` comparisons whose answer is an `int`, `cvtsi2sd` and its
      counterparts both ways, and `cvtss2sd`/`cvtsd2ss`. **396 -> 406 of the 464 corpus programs**
      compile, link, run and agree. The class of a value - a general register or an XMM one - comes
      from its C type and is carried in `MachineFunction::classes`; the allocator scans each class
      against its own pool and a floated interval can only spill against a float.
      **Not here, and the next round of it:** a `double` parameter, a `double` return, and a float
      argument to a call - the ABI puts those in `xmm0`-`xmm3` *by argument position*, and three
      corpus programs refuse for exactly that. Four encoding faults were found by hand tests before
      the corpus saw any of them: SSE's two-operand form puts the destination in the *register* field
      (the opposite of the integer form); a float destination whose register holds a still-live
      operand needs a scratch, as the integer path already knew; `ucomisd` takes `66` and not `F2`,
      and a wrong prefix is not a wrong answer but an illegal instruction; the two conversions need
      their REX byte or they read `rax`; and `==` needs `setnp`, not `setp`, or every equality is
      quietly false.
- [x] `back-x64` **function pointers and indirect calls**: a function's address is a symbol like any
      other, so `lea reg, [rip + disp32]` with a relocation materialises it; a call through one is
      `call r/m` with the same argument placement as a direct call, in one function used by both. A
      callee whose only reader is the call stays a direct `call rel32`, so a promoted pointer costs
      nothing. **406 -> 411 of the 464 corpus programs** compile, link, run and agree; the refusals are
      now 53, and every one of them is the front end or ADR-004 except three float-ABI programs.
      **`Op::DataAddress` became `Op::SymbolAddress`**, because the address of a function is the same
      instruction and the same relocation as the address of an object, and one name for one thing is
      what keeps a reader from looking for the other. The callee's register survives the argument
      placement for a reason the register plan guarantees - a function with any call allocates only
      callee-saved registers - and that is written where it is relied on.
      **A test whose premise expired was replaced, not kept**: `a_function_address_read_as_a_value_is_refused`
      asserted the gap this round closed. Its two programs are now cases in the constructs table with
      their right answers (1 and 7), and `a_function_address_that_never_escapes_is_still_a_direct_call`
      still holds the other half.
- [x] `back-x64` **floating point across calls**: parameters, returns and float arguments in
      `xmm0`-`xmm3` *by position*, counted separately per class, with a `Target` plan (integer register,
      XMM register, outgoing slot) and a 64-byte staging area for both. **411 -> 414 of the 464 corpus
      programs** compile, link, run and agree; 50 refuse, and every one is the front end's or ADR-004's.
      It took three attempts, and the fault that stopped the first two was **a missing REX byte**: every
      SSE instruction's operand above `xmm7` is only nameable through it, and `ucomisd`, the arithmetic
      operations and the width conversions all emitted their registers without one. That was invisible
      while the pools were `xmm2`-`xmm5` and became a wrong answer the moment a calling function
      allocated `xmm6`-`xmm15` - `d2and.c` read an operand out of `xmm0`, the register holding the
      callee's leftovers. Three faults in this feature have now been the same fault: a REX byte that
      only matters for a high register (the float moves, the conversions, and now the comparisons).
      **The lesson kept**: the third attempt's debug dump - allocation correct, instruction reading a
      register no value occupied - is what turned "somewhere in the float path" into one instruction's
      encoding, so the dump stays in the review log rather than being thrown away.
      The invariant the pools now hold by construction: *a result, its operands and the scratch are
      pairwise distinct* - `xmm0`/`xmm1` scratch, `xmm2` a spilled result's home, `xmm3`-`xmm5` (calls
      nothing) or `xmm6`-`xmm15` (calls) for values.
- [x] `cir` **folding and dead-code elimination**, measured first and then three passes deep:
      `--opt-level=2` over the 414 corpus programs went **118 848 -> 97 432 bytes (-18%)**, from 7.11x
      `clang -O2` to **5.83x**, and from 2.62x Cranelift's size to **2.19x**. The chain that made it so:
      the front end writes an initialiser one byte per `store`, each byte's address being
      `bitcast + sext(index) * sizeof` and then `+ const`; **folding** (1 565 foldable instructions of
      19 289, 1 274 of them `sext` of a constant) collapses the arithmetic to constants, the *back end's*
      new address rule turns `base + k` into a memory operand's displacement, and **dead-code
      elimination** removes the arithmetic nothing reads any more. Each alone was measured and each
      alone *lost*: folding without the address rule was +9% (the constants were emitted and the
      arithmetic stayed), and the address rule without DCE was +1% (the same, one level down). That
      three-pass dependency is the finding worth keeping.
      **And the differential harness caught a semantic bug in the fold**: `unsigned int u = 0 - 2; u >>= 1;`
      answered 0xFFFFFFFF instead of 0x7FFFFFFF, because the front end's constant for `0 - 2` is the
      *signed* -2 in 64 bits and a logical shift of that drags bit 63 into the low word. Folding now
      canonicalises each operand for the operation's own type first, which is the rule the whole pass
      rested on and did not state.
- [x] `back-x64` shrinking, rounds one to five, each measured before it was written. Code size over the
      414 corpus programs: **118 848 -> 96 348 bytes**, from 7.11x `clang -O2` to **5.76x**, and from
      2.62x Cranelift's size to **2.17x**. In order: operands computed in place and copies coalesced
      (-32%), a leaf function saving nothing (-11%, the callee-saved set is for functions that call),
      comparisons answering in their own register, arguments placed directly, an empty frame not
      emitted, the frame's immediates in one byte (-1%), and the largest of all - `cir` folding with an
      address rule and dead-code elimination (-18%, and the three only pay together).
      **Measured and dropped, with the numbers**: jump shortening (405 bytes, 0.3%), block-parameter
      coalescing (2.6% of the stream), interval splitting (125 spill accesses over 419 programs, about
      625 bytes - and this entry used to say "254 spill instructions", a number nobody re-measured until
      a review did), DCE and
      folding *on the old six-file corpus* (zero opportunities each - they mattered only once the whole
      corpus was measured, which is the caution below in its most useful form).
      **A caution for whoever measures next**: a quick grep of `mov` operands counted 10 048 copies where
      the anchored pattern counts 2 760, and the wrong number was briefly believed. A pattern must anchor
      at the end of the line, and a measurement that disagrees with instrumented counting by a factor of
      four is the measurement that is wrong.
- [x] Measured the copies, and the measurement **closed one door**. Tagged by source over the 414
      programs: 2 234 copies, of which ~50% are conversions, 401 argument placement, 351 writes, 191
      returns. The conversions looked like the win - `pointer -> unsigned long long -> pointer` around
      every address - and the pass to drop them is illegal: substituting a same-*width* conversion away
      breaks `cir`'s typing, and the verifier says so ("block 0 converts other types than it says"),
      because a `pointer` and an `unsigned long long` are different `cir` types even when their machine
      form agrees. Dropping only conversions between *identical* types is legal and finds nothing. So
      those copies are the price of a typed IR, and they are only removable by giving the destination and
      the source the same register - an allocator question, whose own measurement is hint *attempts*
      against hint *fires*.
- [x] `back-x64` shrinking: the register-copy question, **measured and closed**. The coalescing hint was
      instrumented at the allocator: over the 414 programs it makes **6 297 attempts, fires on 4 128
      (65.6%), and is blocked on 2 119 (33.7%) because the value it would share a register with is still
      live at that point** - a copy that two live values require, not a missed opportunity - and on 50
      (0.8%) because that value is in memory. The blocked 2 119 are, to within a hundred, the whole of the
      copies the object code still contains, and the rest are the ABI's own moves: an argument arrives in
      `rcx` and lands in `rbx`, a result arrives in `rax`.
      So the allocator is doing what coalescing can do, and what is left of it needs interval *splitting*
      with live-range reordering - a real design change whose ceiling is those 6% - rather than another
      measurement. Written down rather than attempted, because the measurement says the ceiling is small
      and two allocator changes this session were written before their measurement.
      The frame's 12.8% is saves, which is the ABI's price for a value that outlives a call.
- [x] **`va_arg`** - and it was a slice after all, once the shape was seen. `va_list` is a `char *`;
      Win64's home area holds arguments 0-3 at `[rsp + 8 .. +40)` with the stack arguments following at
      `+40`, so *one pointer walks both*; a variadic function's prologue writes its four register
      arguments there, `va_start` is one `lea`, and `va_arg` is a load plus an eight-byte step the front
      end writes back into the list. `cir` gained `VaStart` and `VaArg`, the parser two builtins beside
      `__builtin_offsetof`, and `stdarg.h` is a real header. Cranelift cannot lower either operation - it
      has no home area to point at - so it refuses with a span, which makes this **the first construct
      where level 2 accepts what 0 and 1 refuse**: the corpus ratchet cannot hold such a program, and
      `tests/x64.rs` compares them against clang instead. `va_arg` of a floating-point type is still
      refused, because the vector half of Win64's duplicate needs `AL` and `cir` does not carry the
      count.
- [x] **`cJSON.c` compiles, and its output is byte-identical to clang's.** The three bugs real code found,
      all in constructs the corpus never uses:
      **One symbol, and every address works.** A file-scope initialiser holding an address had been
      limited to a *string literal*: `static struct hooks hooks = { my_malloc, my_free };` - a table of
      callbacks, which is how every C program with a vtable is written - was refused, and so were `&x` and
      an array's name. The `cir`-less paths threw the symbol away instead of keeping it; `Value` now carries
      the symbol whose address it is, and the initialiser writes a relocation. That is the ADR-004 hole
      closed for every address *expression* C allows at file scope, not just the literal case.
      **A `switch` on a narrow type was ill-typed.** C99 6.8.4.2p5 promotes the controlling expression;
      `switch (c)` with `unsigned char c` compared an `unsigned char` with `int` case labels, and `cir` is
      typed. cJSON's number parser is written exactly that way.
      **And the verifier said the wrong thing about it.** The front end's `cir` was never verified before
      the first pass, so a type error the *front end* wrote was reported as *"a pass broke `parse_number`"*
      - and the pass had done nothing wrong. `optimise` now verifies what the front end wrote before it runs
      anything, and the message says what is true (`internal: `parse_number` is not valid: ...`) rather than
      guessing which half of the compiler did it. That cost an hour of bisecting to find out, which is what
      a message that names the wrong layer always costs.
      **Measured: `cJSON.c` (3 206 lines, MIT) compiles, links, and parses/prints JSON with output
      byte-identical to a clang build of the same source.** 443 corpus programs still agree, 20 refused, and
      the refusal oracle is now 19 - the function-address initialiser became a construct that works.
- [x] **Real code, and the two bugs 443 corpus programs could not find.** The audit discipline says a
      milestone ends with a run over code nobody here wrote, and it had not been done since M3: every
      corpus program is this project's own. `cJSON.c` - 3 206 lines, MIT, nobody here wrote it - was
      fetched and compiled. **Two bugs, both in constructs the corpus never uses:**
      **A `\`-continued macro was a syntax error.** C99 5.1.1.2 phase 2 splices backslash-newline, so a
      directive ends at a newline, not at a *line number* - and `directive()` grouped a directive's tokens
      by `span` line, so every continued macro in real C was cut in half. **No corpus file has a
      line-ending backslash** (checked: zero of 464), which is why 443 compiled programs, 415 differential
      programs and a fuzz target never saw it. The lexer now says which side of a *surviving* newline each
      token is on (`PpToken::starts_line`), because only phase 2 knows.
      **`p->x` on an array of structs was refused.** C99 6.3.2.1p3 decays the array before `->` applies,
      and every flexible-array member in real C is written that way. The first fix decayed only for the
      type test and computed the field's address from the array - which the verifier caught by name
      ("loads a value of another type than its address points to"), the second time this milestone that a
      verifier message turned a wrong answer into a sentence.
      **What is left in `cJSON.c` is one blocker**: a file-scope initialiser holding *function* addresses
      (`static internal_hooks hooks = { my_malloc, my_free };`) - the same ADR-004 relocation that works for
      a string literal, one symbolic constant away.
- [x] **The last twenty refusals are asked of an oracle, not assumed.** "Solve the 20 refused" has a
      truthful answer only if the number means something, and it did not: a *count* of refusals hides the
      only thing worth knowing - whether the reason is the program's or the compiler's. `clang -std=c99`
      was run over all twenty: **it refuses every one**, for the same reasons the corpus's own comments
      give - `// Negative: too many array initializers must error`, `<mex.h>` (MATLAB's), and `word` (a
      comment in `cc26_word.c` says *"`word` is a cc_int extension, so gcc cannot be the oracle"*).
      So the count is not a defect list and "solving" it would mean compiling C that no compiler accepts.
      **What was worth doing is pinning the invariant that the count was hiding**:
      `every_program_refused_here_is_refused_by_clang_too` runs both compilers over the corpus and fails on
      a program clang accepts and this does not - printed as *"refusal oracle: 20 refused, 0 of them only
      here"*. A gap now has nowhere to hide in the arithmetic.
- [x] **The C11 row finished: `_Alignof`, `_Alignas`, `_Atomic`.** `--std=c11` had two constructs; the
      matrix promised five. `_Alignof` is `sizeof` for alignment; `_Atomic T` and `_Atomic(T)` declare an
      object of type `T` - the atomicity of the accesses is not implemented, and the matrix says so rather
      than implying it; `_Alignas` raises an object's alignment in the frame and in the data section.
      **Three things had to be true for `_Alignas` to be honest rather than decorative.** The alignment is
      the *object's*, not its type's, so it travels with the slot and the global rather than being inferred
      from the type - `_Alignas(16) int x` is a sixteen-byte object holding an `int`. The frame's body base
      had to be rounded to sixteen, because `saved_float_base` sits after an odd number of eight-byte
      pushes as often as an even one and a sixteen-aligned *offset* from an eight-aligned base is not a
      sixteen-aligned object. And above sixteen is an *extended* alignment, which C11 6.7.5p6 lets an
      implementation decline: `_Alignas(32)` is refused with the number named instead of quietly
      under-aligning.
      **And it found a list that had drifted.** `_Alignas(16) int x;` inside a *function* was read as a call
      to a function called `_Alignas`, because `SPECIFIERS` - the words that start a declaration - decides
      whether a statement is a declaration, and the specifier reader had learned the word without the list.
      The comment above that list claimed *"a test pins it against the specifier reader so the two cannot
      drift apart"*. **There was no such test.** There is now:
      `a_declaration_can_begin_with_every_specifier` runs all twenty-four words at block scope, which is
      the direction that fails when the two drift.
      **Measured at the time: 443 corpus programs agree, 20 refused, 0 wrong, 3.45x `clang -O2`** (the
      live number is 3.49x and `tests/x64.rs` holds it). The frame rounding
      costs **60 bytes over 444 programs** (79 592 -> 79 652) - measured by stashing the commit and
      rebuilding, because the corpus had also grown by twenty-five programs in between and the two numbers
      were not comparable.
- [x] **The embedding API can ask for what the command line can.** The C API was five functions and no
      options, so a host compiled as C99 at level 0 - and the two things this milestone added, `--std=c11`
      and `--opt-level=2`, were reachable only from the command line. That is a capability that exists and
      cannot be used, which is the same defect as a README that lies.
      One struct, `xcc_options { standard, opt_level }`, and one function, `xcc_new_with` - with
      `xcc_new(..)` still meaning "the defaults", so nothing that worked stopped working. In the library
      the `Jit` now *holds* an [`Options`], which is the front end's own struct rather than a second one for
      the same three questions, and `add_source` uses it: a host embedding this compiler is asking what the
      command line asks. `Jit::with_options(symbols, options)` replaces `with_symbols`, which was the same
      function with a dial fixed at zero.
      **Measured by the tests that now exist**: C11 source compiles through the C API and the same source is
      refused at C99 naming `--std=c11`; a `va_arg` program with floating-point variadic arguments compiles
      at level 2 and is refused at level 0; and level 3 - a level nobody wrote - is refused rather than
      quietly served, which is the rule the whole option set follows.
- [x] **The level-2 JIT: the back end that could not be run, runs.** The gap was measured first - **9
      corpus programs compiled at `--opt-level=2` and could not be run at all**, and `--run
      --opt-level=2` refused outright, so a host calling `Jit::with_opt_level(2)` was told the compiler's
      own code generator could not be JITted. Both halves of that are now false: **`--run` works at every
      level**, and the embedding API gains the back end that makes the smallest code.
      The work was a join, not a code generator: the encoder already produced two sections and a list of
      places naming a symbol, and the object writer handed those places to a linker. `coff::assemble` now
      answers an `Image` - text, functions, data - and has two consumers, `write` for a file and a new
      `x64::load` for memory, which allocates, copies, resolves each relocation against the C runtime and
      the units already loaded, and makes it executable. Nothing in code generation learned that a JIT
      exists.
      **Two faults, both found by running it.** A symbol address was the offset inside the allocation
      rather than the address, so the first `call` went to page zero of the process. And a `REL32` reaches
      two gigabytes, while the allocator put the region sixteen hundred *gigabytes* from the C runtime -
      so `VirtualAlloc` is now given an address hint that walks outwards from the first symbol the unit may
      call, which is what a JIT has to do on an ISA whose calls are relative.
      **Measured: 444 corpus programs run at `--run --opt-level=2`, 20 refused** - the same 20 as the
      object path, all of them not C. `va_arg`, a floating-point variadic argument and a file-scope address
      now run in process, which is what the three constructs had in common: they could be compiled and not
      run.
- [x] **The refusals, finished: 45 -> 20, and the 20 are not C.** After the implicit-declaration work, the
      last solvable group was the four programs that assign an implicit call's `int` result to a pointer -
      `char *p = malloc(10)` with nothing declared. C89 let that through because the two were one width
      where C89 compilers ran, and MSVC still does with C4047, so it is a **warning** now and the
      assignment is made. The leniency is *narrow*: it applies only to a value a call to an implicit
      declaration returned - tracked by the invented function type and the `cir` values those calls
      produced - so an `int` from anywhere else still needs a cast, which a test pins in both directions.
      **Measured: 20 refused, 443 of the 464 corpus programs compile, link, run and agree.** The 20 that
      remain are 6 that need MATLAB's `<mex.h>`, 11 that are not C at all (an array or an rvalue assigned
      to, `&` of an rvalue, a wrong argument count, `<<` on a `double`), and 3 that want a file-scope
      initialiser evaluated by a startup prologue - a feature every one of them is also refused by `clang`
      for, checked program by program rather than assumed.
- [x] **The 45 refusals, sorted into "not ours" and "ours", and 21 of them solved.** The corpus gate
      counted 45 refused programs; a script ran `clang -std=c99` over every one of them and found that
      clang refuses 42 - so the number was never a measure of the compiler. What it hid was two places
      where this compiler was *stricter than the platform*:
      **A call to a function nothing declared** was an error. C99 6.5.2.2p1 makes it a constraint
      violation, and MSVC's C4013, GCC's `-std=gnu89` and every 1990s program on Windows take the callee
      to be a function returning `int`. It is now the same: **a warning**, and the call site's arguments
      become the signature - which is the *existing* variadic lowering (ADR-006), so the feature cost no
      new mechanism at all. **24 corpus programs** compiled by that alone.
      **Excess array initialisers and a too-long string for its array** were errors. C99 6.7.8p2 and
      6.7.8p14 make them constraint violations too, and every compiler reports and carries on: they are
      warnings now, and what fits is what is written. That needed a second fix underneath: `char s[2] =
      "ab"` is *valid* C - 6.7.8p14 drops the terminating NUL when there is no room - and it was being
      refused. **3 more programs.**
      **Measured: 45 -> 24 refusals, 419 -> 439 corpus programs that compile, link, run and agree.**
      What remains is 6 that need MATLAB's header, 11 that are not C at all (assigning to an array or an
      rvalue, `&` of an rvalue, a wrong argument count, `<<` on a `double`), 3 that want a file-scope
      initialiser evaluated at startup (a feature, not a diagnostic), and 4 that want C89's habit of
      treating an implicit `int` result as a pointer.
      **And one program had to be named as uncomparable**: `pp_pptr` prints `%p` of a local, and a stack
      address is a property of the run rather than of the source - two builds disagree in exactly the way
      the comparison looks for. It is excluded by name, with the reason, because "the test cannot see
      this" and "this disagrees" must never look alike.
- [x] **`--std=c11`, and the two constructs the matrix had been promising behind it.** The flag did not
      exist, so every "planned behind `--std=c11`" row was unreachable - a support matrix is a promise,
      and this one had a promise with no mechanism for four milestones. `--std=c99` (the default) and
      `--std=c11` now exist, `__STDC_VERSION__` follows them (`199901L` / `201112L`), and the dialect
      travels with the tokens so the parser can answer for it.
      `_Static_assert` is a declaration that declares nothing - checked where it is asked, reported with
      the source's own message - and `_Generic` reads every arm for its type and its syntax, then reads
      the winner again for real: two passes over a token span rather than one pass with a deferred
      decision, because the parser is a function over a token slice and a rewind is cheaper than a way to
      evaluate an expression later. The arms that lose are read with the same `unevaluated` switch
      `sizeof` uses, so they emit nothing - which is what C asks for and what makes
      `_Generic(x, int: 1, char: x = 2)` legal.
      **And it needed a front-end fix underneath.** `_Generic(l, int: 1, default: 9)` answered 1 for a
      `long`: the specifier path chose a type from `(signed, bits)`, so a declared `long` *was* the `int`
      type object - the LLP64 trap this project recorded in M8, this time in the type system rather than
      in a header. C99 6.2.5p4 says `int` and `long` are two types even when the target makes them the same
      width; the spelling now picks the type, and `Types::identical` asks the question `_Generic` actually
      asks (identity, recursively through pointers and arrays) rather than the structural `same` that
      answered it wrongly.
- [ ] **Branch threading, measured and dropped: 136 bytes of 59 660 (0.2%).** The count that suggested it
      was real: **415 of the corpus's 2 203 `cir` blocks are "hallways"** - no instructions, no
      parameters, and a jump for a terminator, so a jump to one is a jump to somewhere else. Threading
      them is sound (the parameter half of the condition is what makes it so) and the pass found all 415;
      it saved **136 bytes**, because the encoder already emits *no* jump when the target is the next block
      and the layout puts a hallway immediately before its destination almost every time. The upper bound
      had assumed a `jmp` per hallway; the fall-through rule had already collected them.
      **Cross-jumping, closed by the same measurement**: 7 blocks in the whole corpus duplicate another
      block. That is not a pass, it is a rounding error, and it does not go on the list.
      Both numbers are here rather than in a deleted comment, because "we thought about it" without a
      number is what this list is for.
- [x] **An address is made once per block.** Eighth measurement, and the first one whose *prediction* was
      wrong in an instructive way. Counting address materialisations in the encoder: **584, with 292 of them
      repeats of an address the same function had already made (50%)**, and nothing can invalidate an
      address - a symbol's is fixed, a frame slot's is fixed, what changes is the bytes *at* it. So the
      lowering keeps a map and aliases the second `cir` value to the first register, like the free
      widening.
      **Measured: -296 bytes (0.5%)**, against a prediction of ~2 044. The histogram said why: the address
      ops fell by ~1 400 bytes and the `store` and `load` buckets *grew* by 1 200, because a register
      shared across a whole function lives from the first mention to the last and the allocator spilled
      the difference. The reuse was paying for itself in pressure.
      **So the map is cleared per block** - a block is a straight line, so a repeated address there is
      close to free, and it is the common case: `p->a` and `p->b` off one base, a global read twice in a
      row. Measured again: **60 556 -> 59 660 (-1.5%)**, 3.52x -> **3.46x `clang -O2`**. The lesson is the
      one this back end keeps teaching: an optimisation's *scope* is as much a measurement as its
      mechanism, and the first version of this one was right about the mechanism and wrong about the
      scope.
- [x] **An address in a file-scope initialiser.** The last hole in ADR-004, and the last corpus program
      refused for a compiler gap: `char *p = "hello"` and `char *names[] = {"alpha", "beta"}` - the pointer
      and the table that every C program has, and the one thing the data format could not say. An address
      is eight bytes the *linker* fills, so a `cir::Global` now carries relocations beside its bytes and
      the COFF writer turns each into `IMAGE_REL_AMD64_ADDR64`. Levels 0 and 1 refuse it with the span,
      because `cranelift-object` cannot name a data symbol the way its relocation type wants - the third
      deliberate asymmetry, recorded in ADR-004 with the two others.
      **It needed a second fix that the string table found**: `int a[] = {1,2,3}` at file scope was refused
      too, and had been all along. An object with no size yet learns its length from the brace list, but
      the byte writer refused to grow past a buffer of zero bytes and abandoned the whole initialiser -
      `self.bytes = None`, and the caller's "cannot evaluate" - so a file-scope array whose length comes
      from its initialiser was a gap nobody had looked at. The writer grows the buffer only when the
      object's size is *unknown*; a complete object may not grow, which is the error the brace walker
      already reports.
      **Measured 418 -> 419 corpus programs compile and agree at `--opt-level=2`, 45 refused** - and every
      one of those 45 is a program `clang -std=c99` refuses too, or one that needs a header this machine
      does not have. That is the milestone worth recording: the corpus no longer contains a program this
      compiler cannot compile for a reason of its own.
- [x] **The argument staging area was for a case that cannot happen.** Seventh measurement: with the
      frame's operations accounted for, the call path was next. Instrumented per call, **no call in the
      corpus collides in either register file** - an argument's value is never in a register another
      position needs - so every call was paying for a staging area it did not use: four stores and four
      loads, in a 64-byte frame reservation, on the *chance* of a collision.
      The chance is nil by construction, which is the part worth writing down: `Registers` gives the
      **caller-saved** set - which contains `r8` and `r9`, two of the four integer argument registers - to
      functions that call **nothing**, and a function that calls nothing places no arguments. So the
      staging path, its second pass and its 64 bytes are gone, replaced by a `debug_assert` that names the
      invariant so a future pool which allows an argument register says so instead of quietly clobbering
      one.
      **Measured 60 964 -> 60 476 (-0.8%)** - small, and smaller than the 4 KB I estimated, because the
      estimate counted *calls with register arguments* rather than *calls that stage*; all-integer calls
      already took the direct path. The commits that pay for themselves in size are not always the ones
      that pay for themselves in clarity, and this one is the second kind.
      **And it exposed two layout faults**, which is the real story: removing the padding made
      `cc32_byval` crash. The total the prologue moved was `max(body, pushes)` where it had to be
      `body + pushes` - the pushed registers sit *above* the body, so taking the larger of the two put a
      function's locals on top of its saved registers as soon as the body outgrew them. The 64 bytes of
      staging had been hiding that since the pushes landed, in the previous commit. One wrong answer
      (`va_start` pointing into the frame) was found by the last review; this one was found by a corpus
      program that copies a struct into a local.
- [x] **A callee-saved register is pushed, not stored.** Sixth measurement, and the first on the frame
      rather than on an operation: the prologue and epilogue were 12.2% of the bytes between them, and
      **351 integer saves** across 514 functions were costing ten bytes each - `mov [rsp+disp8], r64` to
      keep it and the same to restore. `push r64` and `pop r64` are one byte each. Measured
      **64 156 -> 60 964 (-5.0%)**, 3.73x -> **3.54x `clang -O2`**.
      What makes it safe is arithmetic rather than care: the pushes go *outside* the frame, so the two
      of them together move `rsp` by the same total that the frame alone used to, and **every
      `rsp`-relative offset in the function is unchanged**. The total is rounded up from whichever is
      larger - the frame's own body or the pushes - so the alignment rule (`rsp` 16-byte aligned inside
      the function) still holds and the subtraction is never negative; a function with seven saved
      registers and nothing else in its frame is the case that made `max` necessary.
      The registers are restored by pop order, so nothing ever addresses them - which is why the
      `saved_base` slot they used to own is gone from the encoder.
- [x] **A widening conversion is free, and 96% of conversions are widenings.** Fifth measurement, and the
      first one that cost nothing to act on: `canonical` was 6.5% of the bytes, so a breakdown of those
      operations by width was next. **4 239 of 4 427 canonicalise to sixty-four bits** - and a
      canonicalisation to sixty-four bits is a no-op by construction, because a value in a register is
      already canonical for its own C type and every type of size eight *is* its own sixty-four bits.
      `(long)x` is `x`: sign-extended for an `int`, zero-extended for an `unsigned`, and neither needs an
      instruction here because the register already holds that form. So the lowering *aliases* the two
      `cir` values to one machine value instead of emitting an instruction that copies a register to
      itself, and narrowing is the only conversion left with work to do.
      **Measured 67 868 -> 64 156 (-5.5%)**, 3.94x -> **3.73x `clang -O2`**; 418 programs still agree.
      The saving is larger than the bytes the instruction printed (3 801), because a no-op operation still
      owns an interval: the two values had to be given registers and sometimes paid a `mov` to be made
      equal. Saying they are one value removes the question.
      **The risk is the one this back end keeps meeting** - a `cir` value with no definition is a wrong
      answer waiting for a reader, which is what the branch-fusion review found. Here the definition is
      not removed: both names point at the *same* `VReg`, whose definition is the source's. The corpus
      ratchet and the construct tests are what say so.
- [x] **The truth test of a truth value is the value.** Fourth measurement: `binary` led at 18.5%, but the
      question behind `compare`'s 13.1% was bigger. Counting the corpus's `cir`: **530 of 1 177 comparisons
      (45%) are `cmp ne (cmp ...), 0`** - the front end's literal truth test, because `if (a < b)` asks for
      the comparison and *then* asks whether its answer is non-zero. That wrapper is not free: it hides the
      comparison from the branch that could have carried it, so the comparison is materialised (`cmp`,
      `setcc`, a widening to 64 bits) and then tested again, where the fused form is `cmp` and a `jcc`.
      A new pass - `cir::pass::truth`, between `mem2reg` and `fold` - substitutes the comparison for its
      wrapper and removes it. It is a *substitution*, not a fold, which is why it is its own pass: folding
      turns instructions into constants, and that pass's module doc says so.
      **Measured 73 432 -> 67 868 (-7.6%)**, 4.27x -> **3.94x `clang -O2`**, and the ratio has passed a
      milestone of its own: the back end is under four times clang's -O2 for the first time. 418 programs
      still agree. Both lowerings gain - the wrapper was an `icmp` and a `brif` in Cranelift too.
      **Only `!= 0`.** `(a < b) == 0` is the *negation*: substituting would answer a flipped branch the
      wrong way round, so it is left alone, with a test that pins it (`!(a < b)` keeps both comparisons).
      That is a decision a future change can revisit - the branch can turn its own condition over - but it
      is not this substitution and the code says which it is.
- [x] **A constant travels inside the instruction that reads it.** Third measurement, same method: after
      the fusion, `const` was **31.5%** of the bytes (22 684) and `compare` had fallen from 18.2% to 11.0%,
      so the constants were the whole story. The reader table said where they go: **binary 31.5%, compare
      30.7%, store 18.0%, return 10.8%**, and **96% of constants have exactly one reader**.
      So the machine form now says what it always meant: an operand is **`Operand::Value(vreg)` or
      `Operand::Immediate(u64)`**. The lowering carries a constant inside `add`, `sub`, `and`, `or`, `xor`
      and any comparison when it has one reader, is an integer, and fits a signed 32-bit immediate; the
      `Const` instruction is then *not lowered at all*, so the value has no register and no `mov`. A
      comparison against zero needs no constant either - `test x, x` sets the same flags for every
      condition this back end emits, in three bytes.
      **Measured 80 936 -> 73 432 (-9.3%)**, 4.70x -> **4.27x `clang -O2`**; 418 programs still agree.
      The type change is the point of the exercise, not an accident: with `right: VReg` the constant had to
      exist as a value, and a register nothing defines is a wrong answer waiting for a reader - which is
      exactly the fault the review found in the branch fusion. `Operand` makes the compiler ask at every
      use site whether it handled the constant.
      **Left out, and said so in the code**: `mul` and the shifts (their encodings take a register, and
      `imul`'s three-operand form is a different family), a constant on the *left* of a non-commutative
      operation (x86 puts the immediate field on the right, and swapping is a separate decision worth its
      own measurement), and stores, which would need the immediate-store form.
- [x] **A comparison that only a branch reads never becomes a value.** Re-measured after the constant
      change: `const` still led at 28.9%, then `compare` at **18.2%** and `canonical` at 5.0% - and those
      two are one decision. A comparison materialised `cmp`, `setcc`, a widening to 64 bits, and then the
      branch tested it against zero: about eleven bytes to answer a question the branch had to ask
      anyway. Counting the readers of every comparison: **1 306 comparisons, 593 of them (45.4%) read by
      nothing but a branch.** Those now become `BlockTerm::BranchCompare`, and the branch emits `cmp` and
      a `jcc` - eight bytes of `setcc`, widening and test gone, and a value that no longer exists.
      **Measured 87 768 -> 80 936 (-7.8%)**, 5.10x -> **4.70x `clang -O2`**. The estimate was 4 150 bytes
      and the result 6 832, because the fused branch also stops materialising the constant the
      comparison compared against.
      Three things made it cheap enough to be worth it, and all three were already there: `cir` values are
      defined once, so a comparison's operands cannot change between it and the branch; the lowering
      already built a read-count map for direct calls, so "read exactly once" cost one field; and a value
      with no definition needs no interval, which `regalloc` already assumed for an unused function
      address. Floating-point comparisons are left alone - `ucomisd` and the unordered cases are settled
      by different condition codes than `setcc` and this branch code use, and 45% of the integer ones is
      where the money is.
- [x] **The cheapest form of a constant, which was 37.7% of the code.** Measured first: a histogram of
      the emitted bytes by operation kind over the 418 corpus programs put `const` at **37.7%** - twice
      anything else, ahead of `compare` (16.0%), `binary` (8.2%), `store` (6.9%) and the prologue and
      epilogue together (8.0%). The reason is the fold pass's own success: folding initialisers and their
      address arithmetic makes constants, and each constant was materialised as `mov r64, imm32` (seven
      bytes) however small it was. A second histogram of the *values*: 4 790 constants, **29.5% of them
      zero** and **67.9% between one and 255**, 1.9% fitting `u32`, 0.7% signed 32-bit, 10 wide.
      So two forms: `xor r32, r32` for zero (two bytes, sets all sixty-four) and `mov r32, imm32` for
      anything non-negative that fits `u32` (five bytes instead of seven). Both are *exactly* the value,
      never a truncation, because a value arrives canonical for its C type and a non-negative constant's
      canonical form **is** its zero-extension - which is the invariant the whole encoder rests on, used
      here to save bytes instead of to explain a load. Predicted **13 755 bytes**; measured
      **98 776 -> 87 768 (-11.1%)**, 5.74x -> **5.10x `clang -O2`**. The gap between prediction and
      measurement is the REX prefix on `r8`-`r15`: three of the four short forms are one byte longer there.
      **And the first attempt was a wrong answer that ran**: in `31 /r` the register sits in the *modrm*
      field, so `xor r8d, r8d` needs the REX bit for it twice, and naming the extended register through
      `B` alone emits `xor r8d, eax` - which assembles, executes, and computes something else. It cost four
      minutes and one segfaulting array program; the construct test's `a[4]` and the corpus ratchet found
      it, exactly as they found the seven faults of the first slice.
- [x] **`printf("%f")`: a floating-point argument *to* a variadic function.** The last row of ADR-006,
      and the premise behind its refusal was wrong. Win64 asks the caller to write each variadic
      floating-point argument to a vector register **and** to the general register of its position, and
      to say how many vector registers it used in `AL`. The duplicate is what lets one
      eight-byte-per-argument walk read a list that mixes the classes - the same walk `va_arg` already
      did - and a callee told *zero* reads the general registers, where the copies are. `clang` does
      exactly that and leaves `AL` unspecified at such a call; writing zero is the same answer made
      deterministic. So this is not "the ABI we cannot express": it is one extra load from a staging
      slot the caller had already written, plus two bytes.
      **Where it is**: `--opt-level=2` only, because Cranelift's lowerer writes the vector register
      alone and would print zeros - it now refuses with the span that asked, at the call, which is the
      second construct where the two lowerings differ on purpose and the first where the difference is a
      call rather than a definition. **Measured**: 414 -> **418 of 464 corpus programs** compile and agree
      through our back end (the four: `dmath`, `dmore`, `dreg_denseprint`, `dsmoke`), and the acceptance
      test's `printf("%f|%.2f|%e|%g|%d|%f")` is byte-identical to clang's output from the real C runtime.
      **And the review of the accounting found a hole worth more than the feature**: the corpus ratchet
      counted a program as "refused" when *either* lowering refused, so four programs we now compile were
      reported as gaps we had not closed - and, once that was fixed, as "compiled only here" and compared
      with *nothing*. They are now compared with `clang` where Cranelift refuses. A ratchet that counts a
      program and never looks at what it answers is a coverage hole wearing a number.
- [x] **`va_arg` of a `double`**, and the duplicate is what makes it easy: Win64 passes a variadic
      `double` in a vector register *and* a general one, so a callee walking the general slots - which is
      what our `va_list` is - finds it with no `AL` and no vector save area. Verified against a
      **clang-built caller**, which is the only way: a test that compiles both sides itself cannot see a
      convention they share.
      **That test found two real ABI bugs in what we had already shipped.** First, the argument register
      is chosen by the argument's *position*, not by a per-class counter: `f(int, double, double)` has its
      doubles in `xmm1` and `xmm2`, and we were putting them in `xmm0` and `xmm1`. Second - found by the
      same test after the first fix - a callee whose fourth parameter arrives in `xmm3` could not keep a
      value in `xmm3`, because the float pool's caller-saved set starts there: moving the first parameter
      into it destroyed the fourth before anything read it. Both are invisible to any test where one
      compiler builds both sides, which every test we had did.
- [ ] **`va_arg`, the older plan, kept for what it got wrong:** It is not a back-end feature at all:
      `stdarg.h` is a stub that `#error`s, the front end has no builtin for `va_start`/`va_arg`, and
      `cir` has no operation for either. The work, in order: a `__builtin_va_list` type (`char *` on
      Win64) and the three builtins; the parser's special case for `__builtin_va_arg(ap, T)`, whose
      second argument is a *type* and not an expression; a `cir` operation that says "the address of
      the first unnamed argument" and one that reads and steps; and on this back end the variadic
      prologue - the four register arguments and the float ones written into the caller's 32-byte home
      space, which is already below the stack arguments, so one pointer walks both.
      **The structural consequence to decide first**: Cranelift cannot express a variadic definition at
      all, so levels 0 and 1 will refuse what level 2 accepts. The corpus ratchet compares the two
      lowerings and would call that a mismatch; a variadic program therefore needs the *clang*
      comparison in `tests/x64.rs` instead, and ADR-006 needs a sentence saying the two lowerings
      deliberately differ in what they accept.
- [x] **`.pdata` / `.xdata`: the frame table.** Done: the codes are recorded as the prologue emits them,
      `.pdata` is written with `ADDR32NB` relocations, and the JIT registers the table with
      `RtlAddFunctionTable`. A `longjmp` out of three compiled frames returns 42 at both levels and under
      `--run`; Lua's 34 files compile and link, and the interpreter runs.
- [x] **A `//` comment lost the newline that ends its line.** The lexer consumed the newline and never set
      `starts_line`, so the line after any `//` comment was invisible to directives - and a directive reads until a
      token that starts a logical line, so `#define A 1 // c` took the rest of the file as the macro body. Found by
      `stb_image.h`, which was then made to compile (and decode a PNG byte-identically to `clang` with its own
      `STBI_NO_SIMD`). The same file found a second bug beside it: a struct initialiser could not end with a comma.
- [x] **`const` was consumed and dropped.** `Type::Const(inner)` with a peeling `kind()`, so the qualifier reaches a
      typedef, a member, a pointer's target and an array element without a parallel fact anywhere; two write sites
      (`assign`, which every compound assignment routes through, and `step`) and one rule: a modifiable lvalue is not
      `const`-qualified (C99 6.3.2.1p1). A parameter keeps its qualifier as an object and loses it in the function type
      (6.7.5.3p15) - two facts, and the sweep caught the first version losing the first while doing the second.
      Duplicate member names too (6.7.2.1p1), and `tests/invalid.rs` holds seventeen forbidden programs measured
      against `clang`, so the next one is found by the suite.
- [x] **`&(f)`, the parenthesised function designator.** Closed: the question is about the operand's token *range*
      (open parens, a function's name, the matching closes, nothing after), not about the token in front of it.
      The second half is the one that was learned twice - a range check with no "nothing follows" clause accepts
      `&mk` in `&mk(1)->d` and reproduces the lz4frame.c bug - and both halves are in `operand_is_a_function_designator`.
- [x] **A universal character name in an identifier.** The lexer decodes it, so the token's spelling *is* the character:
      `caf\u00e9` and `café` intern to one symbol (asserted as a redefinition, and linked end to end), and a raw
      character outside ASCII travels as the bytes it is written in. C99 6.4.3p2's rules are the literal ones, plus
      the three characters below `0xA0` a name may spell - `$`, `@`, the backtick - which are refused as not part of
      an identifier. One divergence from `clang`, deliberate: a code point at or above `0xA0` is an identifier
      character here whatever it is, where `clang` asks Unicode's XID tables and so refuses an emoji. The complete
      rule is a table of several thousand ranges; accepting a name `clang` would refuse is a portability trap worth a
      sentence, not a dependency.
- [x] **`#pragma pack`**, all five forms of it, against a matrix measured from `clang`. The whole of packing is
      **one line**: `complete_record` caps a member's alignment at the limit (`.min(pack)`), and every offset, the
      record's own alignment and its size follow from that line - `{char,int,short}` is 12/4/8 unpacked, 7/1/5 under
      `pack(1)`, 8/2/6 under `pack(2)`; a `double` member moves from 8 to 4 under `pack(4)`; a bitfield unit's
      alignment is capped the same way (5 and 6 bytes against 8). **The correction that mattered**: an earlier note
      here said packing "reaches nested records", because a nested struct appeared to be re-laid out at 6 bytes - it
      was not, it had been declared *inside* the pragma region, and the measurement that showed it is
      `offsetof(outer2, in.i)`, which stays 2+4. A record is laid out once, with the limit in force where its
      declaration is. `pack` also caps an explicit `_Alignas(16)` (6 bytes, align 2 under `pack(2)`) - measured, and
      not what MSVC's own `align` attribute does.
      **How it reaches layout**: the pp owns the pragma's grammar (`push`/`pop`/the stack, like `#if`) and records
      `(token index, limit)`; `Preprocessed::pack_at(index)` answers for a position, so no loop that reads a
      declaration has to know a pragma exists. A pragma *inside* a struct body is refused by name, because one record
      gets one layout.
- [x] **`__attribute__((packed))` and `((aligned(N)))`**, on a record, on one member, and on an object. Measured from
      `clang`, and **the two spellings are not the same decision**: `#pragma pack(1)` caps an explicit `_Alignas(16)`
      member to 1, while `__attribute__((packed))` leaves it at 16 - so `Layout` takes the explicit alignment *after*
      the packed cap and *before* the pragma's. A record `packed, aligned(8)` is 8 bytes with alignment 8, so `aligned`
      is a floor over the packed cap, and `aligned` on an object is `_Alignas` (16 is the ceiling, refused above it
      exactly as `_Alignas` is). Eight measured rows, seven of them `sizeof`/`offsetof`/`_Alignof`, the last the
      address of an over-aligned global.
      **How it reaches layout**: the preprocessor records `(token index, attribute)` for the two that matter - `packed`
      and `aligned(N)` - and the parser asks about the *range* it parsed, which is how an attribute that comes *after*
      a record's body (`struct S {...} __attribute__((packed))`) is found by a parser that completes the record at the
      `}`. A reader for the argument during the same pass, because the parentheses belong to the name. `#pragma pack(N)` /
      `push` / `pop` and `__attribute__((packed))` / `((aligned(N)))`. Measured against `clang` - the matrix the
      refusal rests on: `struct { char c; int i; short s; }` is 12/4/8 by default, **7/1/5** under `pack(1)` and
      8/2/6 under `pack(2)`; a `double` member is 12 bytes at offset 4 under `pack(4)`; `pack()` resets; `push`/`pop`
      nest. Two rules make it a milestone and not an afternoon: **packing reaches nested records** - `struct inner
      { char c; int i; }` used as a member of a `pack(2)` struct is laid out *again* with its members capped at 2, so
      the member is 6 bytes and the outer is 8, not 10 - and **bitfields pack differently** (`unsigned a:3; unsigned
      b:20; char c;` is 5 bytes under `pack(1)` and 6 under `pack(2)`, against 8 natural). A layout that depends on
      global state means `Types` cannot cache one layout per record: `size_of`/`align_of`/`complete_record` all take
      the pack in force, or a packed struct's layout is computed into a copy. Also decide `_Alignas` against `pack`
      (C11 6.7.5 says an alignment shall not be lowered; MSVC's `align` attribute beats pack).
- [x] **`__attribute__((...))` is read in the preprocessor and *dropped only by name*.** The list is
      `HARMLESS_ATTRIBUTES` - what asks for nothing this compiler implements (`unused`, `noreturn`, `format`,
      `always_inline`, `visibility`, ...) - and **anything else is refused by name**, because an attribute nobody thought
      about could change the program: the first version dropped everything except `packed`/`aligned` and quietly
      accepted `vector_size` (a type's size), `section` (where the bytes go), `cleanup` (what runs at the end of a
      block) and `weak` (whether a definition wins). The reader lives where tokens are read because the attribute
      appears in every position a declaration can carry one - before it, after the declarator, on a member, on a
      parameter, after a struct's `}` - and a parser needs a case in each, the one it forgets being a parse error on a
      program that asks for nothing.
      Measured demand in the local corpus (95 119 C files): 2 304 use `__attribute__`, 528 of those name
      `packed`/`aligned`.
- [x] **Two units defining one external name are refused.** `LinkError::Duplicate`, with the name and the rule
      (C99 6.9p5) in the message. The check is order-independent by construction: every unit's functions are gathered
      before any unit's objects, so one state can answer for both, and the four cases are measured - a function twice, an
      object with an initialiser twice, a real definition beside a tentative one (either order), and a function beside
      an object of one name. "Tentative" needed no new field in the IR: it *is* `external && init.is_none()`, so the
      object writer reads it off the global it already had.
      **One deliberate divergence, in the permissive direction**: two *tentative* definitions are one object, which is
      what C99 6.9.2p2 says the linker should merge and what `-fcommon` used to do; the `clang` beside this one refuses
      them because its default is `-fno-common`. Refusing valid C would be the gap, so the merge is kept and AUDIT says
      where it differs. The `inline` case needs nothing yet: `inline` is consumed and dropped, so a header's `inline`
      definition is an ordinary external one, and two of those are duplicates - which is what C99 6.7.4p6 says is
      ill-formed anyway (the program needs one external definition).
- [x] **`sqlite3.c` is measured, and it compiles to seven errors, three classes.** 265 977 lines, 9.6 MB, the Windows
      path, with `-I <mingw-w64 include>`: **8 errors, then 7**, where before this the file could not be read at all.
      What it found, in the order it found them:
      (1) **A stray byte is a token, and the preprocessor judges it.** `sqlite3.c` keeps a page of Tcl inside `#if 0`
      - `foreach c {d s} { scan $c %c x }` - and the *lexer* reported `$` as a stray, which is translation phase 3
      judging before phase 4 has decided the text is not part of the program. `TokenKind::Stray` now travels to the
      preprocessor, which reports one it is about to hand on and ignores the rest. `clang` accepts the file; so do we.
      (2) **A hexadecimal constant may be `unsigned`.** C99 6.4.4.1p5 has two axes and the *radix* is one: for hex and
      octal the candidate list includes the unsigned types before `long long`, so `0xfffffffffc000000LL` is a
      `unsigned long long` - and was refused as "too large for any integer type". `_Generic` on five spellings now
      answers what `clang` answers.
      (3) **A declarator can hold two parameter lists, and the function's own is the first.**
      `int (*getter(vfs *p))(struct vfs *)` takes a `vfs *` and *returns* a function pointer; the group's recursive
      declarator was read with `capture_parameters: false`, so only the return type's list was captured and `p` was
      undeclared in the body. sqlite writes this shape for every VFS entry point.
      (4) **One header, one struct.** Our `time.h` and the SDK's `sys/types.h` both define `struct timespec` (and
      `struct tm`), under different guards; ours now says `_TIMESPEC_DEFINED` and `_TM_DEFINED`, so whichever is read
      first the other stays out.
- [x] **The relocation addend**, which was the address gap from both sides at once. `GlobalRelocation` and
      `DataRelocation` carry `addend: i64`; the linker answers `S + A`; the object writer puts `A` in the field,
      because that is what an `IMAGE_REL_AMD64_ADDR64` means. On the parser side an *address* became a symbol **and
      how far into it** (`Value.address: Option<(Symbol, i64)>`), and every way of reaching an offset adds to it: a
      walk at file scope (`&table[4]`), a member (`&points[1].y`), a cast, and a *constant* base, where the walk folds
      to a constant with no symbol at all - sqlite's `SQLITE_INT_TO_PTR`, whose `&((char*)0)[X]` is
      `(char*)0 + X` by C99 6.5.3.2p3. `constant_bytes` had said "only the null pointer is a constant"; it now writes
      the number, which is what a table of function pointers at file scope is made of. sqlite3.c: **7 errors to 3**.
- [x] **A diagnostic about a macro body now says which use it came from.** `PpToken::expansion` is an index into
      `Preprocessed::sites`, stamped as a token leaves an expansion - an *index* and not a span, because every
      expansion of one macro produces tokens with the same body spans, which is the mistake a span-keyed table made on
      its first try (sqlite3.c's two errors were both reported at use number one). The parser adds the note where every
      diagnostic passes, as `in `MACRO`, used at file:line:col`.
      **Its limit, measured**: the note attaches when the diagnostic's span belongs to the token just consumed or the
      one under the cursor. `&((char*)0)[X]` is refused by the `&` *after* `X` has been read, so the caret is on the
      `&` and the cursor is on the `]` - no note, and the span cannot say which use either. Closing that needs the
      site to travel *with* the span (a location type), which is the honest next step rather than a wider search.
- [x] **The last three of sqlite3.c.** Two were sqlite asking "what kind of compiler is this" - it casts through
      `__PTRDIFF_TYPE__` on any compiler that has it and falls back to `&((char*)0)[X]` on the others, so that family of
      type-spelling macros is now predefined (it is a true statement about the typedefs). The third was a real feature:
      an *aggregate* `?:` carries the arms' addresses through the join, because a record's value already is its
      address. sqlite3.c compiles with **0 errors** and links.
- [ ] **sqlite3.c does not run**: `sqlite3_open(":memory:")` faults with a NULL dereference where `clang`'s build of
      the same two files answers `sum = 6`. Not the mutex path (`SQLITE_THREADSAFE=0` faults too). **The obstacle is
      that a linked image has no symbol table**, so `0x14012ae2d` took an `objdump` of the object plus arithmetic to
      name - and the name it gives (`fkLookupParent + 0xa44`, a function `sqlite3_open` does not call) is not to be
      trusted. Next: **a symbol table in the linked image** (or `--map`), which turns every future miscompilation from a
      search into a lookup.
- [ ] **A nameless struct member is accepted.** `struct H { void * ( __cdecl * ) ( unsigned long long ) ; };`
      compiles silently; C99 6.7.2.1p1 wants a declarator with an identifier. Found while bisecting the
      eleven-gigabyte member loop, which is fixed - this is the diagnostic that was missing beside it.
- [x] **`windows.h`, and the boundary it turned out not to be.** It is *read*, not vendored:
      `xcc -I <mingw-w64 include>` compiles a program that includes it, with zero errors - it was 86, and every step
      down was a fact about C this compiler had wrong rather than a compromise. The empty declaration `;` a macro
      leaves behind (which every SDK header is made of), `unsigned __int64` and its three siblings, the other
      compilers' spellings of `inline` and of the alignment qualifiers (`__inline__`, `__forceinline`, `__unaligned`,
      `__ptr32`/`__ptr64`/`__w64`, `__extension__`), a pragma's arguments expanded like any other directive's
      (`#pragma pack(push, _CRT_PACKING)`), the *architecture* macros an SDK selects on (`winnt.h` tests `__x86_64`,
      without the trailing underscores, for its `CONTEXT`), and two **bridge headers** that answer what an SDK asks a
      compiler about itself - `vadefs.h` (`va_list` is `char *` here; mingw's says `#error VARARGS not implemented`
      about anything that is not GCC, clang or MSVC) and the empty `emmintrin.h`/`x86intrin.h`. The compiler's own
      headers are read *before* the host's `-I` directories, which is the standard's reading of `<...>` and what makes
      one SDK directory usable beside one runtime.
      The libraries are captured the way `ucrtbase` was - nine of them, 6 364 names - and the linker asks the export
      tables **first**, which is the `TlsAlloc` lesson twice: `C_RUNTIME` lists the names the runtime *calls*, so
      answering "which library" from it sent `TlsAlloc` to `ucrtbase` and every linked program failed to load.
      The segment read is a real instruction: `__readgsqword(0x30)` is `NtCurrentTeb()`, and a program that declares
      it by hand can prove it - the TEB's client id, 0x48 bytes in, equals `GetCurrentThreadId()`.
- [x] **`windows.h` links and runs.** `xcc -I <mingw-w64 include>` compiles, links and *runs* a Win32 program, and
      the fixes were three, each smaller than the call-graph work I had planned for it:
      (1) `__NO_INLINE__` is predefined, because it is *true* - this compiler has no inliner, so a header's inline
      wrapper makes a symbol instead of being baked in, and `stralign.h`'s `ua_CharUpperW` calls `uaw_CharUpperW`,
      which x64 has never had (its own TODO says so). That single macro was the difference between "compiles" and
      "links". (2) The MSVC intrinsics the SDK's inline functions name are **arithmetic, not encodings**, so they are
      C in the runtime: `__shiftright128`/`__shiftleft128`/`__stosb`/`__stosw`/`__stosd`/`__stosq`/`_umul128`/
      `_mul128`, every one checked against `clang`, whose versions are `shrd` and `mul`. (3) A **back-end bug** they
      found: `shift` wanted a third scratch register when both operands were spilled - `(low >> n) | (high << (64 - n))`
      in a function with parameters, where the register pool is empty - and the count's scratch was never needed
      because the instruction reads `rcx`.
      Still open, and the general answer to this whole class: **require an import only for a name reachable from the
      entry point**. Every `extern inline` definition in a header is emitted today, so a link demands symbols nothing
      calls. It costs nothing while a program links, and it is why a header's *unused* helpers can still refuse a
      build.
- [x] **`wchar.h`.** Closed: fifty-seven of its seventy-five C99 names were already exported, and the eighteen that
      were not are the runtime source's - the twelve wide `stdio` front ends over `__stdio_common_vfwprintf` and its
      three siblings, four `wmem*`, `wmemset` and `mbsinit`. `fwide` is the platform's stub: this runtime tracks no
      stream orientation and mingw's own header answers with the mode it is asked for, which the header says where it
      is declared. `mbstate_t` is the UCRT's layout, because the library writes through the pointer. Wide I/O measured
      identical to a `clang` build. Four of the five headers that used to refuse now ship; `complex.h` and `tgmath.h`
      are left, and `complex.h` needs `_Complex` in the type system rather than a header.
- [x] **The real code is a fixture, not a claim.** cJSON and miniz are vendored unmodified under
      `crates/xcc/tests/fixtures`, with their upstream licence notices and a README that says what each one
      found and how the expected output was recorded. `tests/real.rs` compiles both with this compiler's own
      back end, links with its own linker, runs them, and compares stdout with a `clang` build's - 4.3 seconds
      for the pair, which is cheap for the only test that catches what small programs cannot.
- [x] **miniz, all of it.** `miniz_zip.c` compiles with `-DMINIZ_NO_STDIO` (its `<sys/stat.h>` is POSIX and this
      compiler has no POSIX headers; the library's own switch turns the file APIs off) and a driver writes a zip
      archive in memory and extracts the file back byte-identical. Building it found the last `mem2reg` hole:
      `int *p = c ? &a : &b;` threads those addresses through the join as block arguments, and the escape analysis
      read instructions and never terminators - so a slot was promoted, its `Slot` deleted, and the argument named a
      value nothing defined. The check now asks `term_operands`, the same list the verifier and both back ends use.
- [x] **A frame slot is not an instruction.** Closed, and the blocker was not the slot. A slot's `Slot` instruction
      was emitted where the declaration stood, so a `switch` whose `case` labels sit inside nested `do { } while (0)`
      blocks (miniz's inflater) read a slot from a block that did not dominate it, and the verifier refused the
      function. The slot goes to the entry block now. What stood in the way was `liveness`: the backwards fixpoint
      kept its live sets in `Vec<VReg>` and compared them with `contains`, which is quadratic in the number of values
      - 2 992 of them in `tinfl_decompress`, and the function never finished (over 30 minutes, measured; `lower` had
      taken 9 ms and every other function's allocation microseconds). With `BTreeSet<VReg>` the file compiles in
      1 990 ms, 82 ms of it the back end, and miniz round-trips a 209 793-byte file through its own deflate and
      inflate, byte-identical, with zlib agreeing on the stream.
- [x] **A real program, built and run by xcc alone.** cJSON - 3 206 lines of MIT C - and a driver over it,
      compiled and linked with no host tool: `xcc jd.c cJSON.c -o jd.exe` parses a JSON file, walks it, round-trips
      it, and prints byte-identical output to the same sources built by `clang` (13 lines on one input, 1 328 bytes on
      another, and the same `not JSON` answer on a broken one). The driver is what found the next bug.
- [x] **Every declared name links.** Measured against `ucrtbase.dll`'s export table: ten of the 178 names
      the headers declare had no home - `scanf`/`fscanf`/`sscanf` (the scanning front ends are the program's
      half of the UCRT, like `printf`'s, so the runtime carries them over `__stdio_common_vfscanf`),
      `atexit` (a wrapper over `_crt_atexit`), `_setjmp` (the library exports `__intrinsic_setjmp`), and
      `time`/`difftime`/`gmtime`/`localtime`/`mktime` (the target's 64-bit `time_t` names them `_time64` and
      friends). The rename lives in one table, and the measurement is a gate: a test asks the library for
      every name, so a name that drifts fails there rather than as `ERROR_PROC_NOT_FOUND` in a user's program.
      The gate was first written with `contains(name)`, which passes for `time` because `runtime` contains it -
      a gate satisfied by prose is not a gate.
- [x] **A linked program is a command-line tool.** `argc`/`argv` come from the runtime the link
      compiles in - `_configure_narrow_argv` plus the two accessors, the same three imports `clang`'s
      startup uses - so the entry point is three lines and no quoting rule of ours. Measured first:
      a real tool (argv, `fopen`, `fread`, `malloc`, `printf`) linked cleanly and segfaulted, because
      the runtime called `main()` with nothing and the program read register garbage. `int main(void)`
      is unaffected; narrow arguments are code-page limited, which the ADR now says.
- [x] **Lua runs.** Closed: two C bugs stood in the way - a bare `return;` in a `void` function emitted
      nothing, and an initialiser was parsed as a conditional-expression instead of an assignment-expression.
      Every one of Lua's 33 objects is now correct alone and the interpreter's output matches a clang build's.
- [x] **The linker.** Closed: `back/x64/pe.rs` writes a PE32+ image that Windows loads, binds and runs, and
      `xcc hello.c` writes `hello.exe` with no host tool. The blocker was not the loader: **the import address
      table must start out as a copy of the import lookup table.** With an all-zero IAT the loader binds nothing
      and reads no imports at all - the first call through a thunk jumps to zero - and no header field in the
      image changes that (dll characteristics, the exception table, the IAT directory, the import directory's
      size and the section name were each varied against the running image and none of them mattered). Filling
      the slots from the lookup table turned a fault at `rip = 0` into a program that exits 7. Two more bugs
      came out of the same walk: the import table's size was counted without the even-alignment of its hint/name
      entries, so the table was *resized down* and the library name lost its last letter (`ucrtbase.d`, which
      the loader reports as a missing DLL); and `ucrtbase.dll` exports `__stdio_common_vfprintf`, not `printf`,
      because the UCRT keeps every variadic front end in the program - so the C runtime carries them now, eight
      short wrappers compiled by xcc and tested by every `printf` in a linked program.
- [x] **Lua's messages, and its suite's stopping point.** `va_start` pointed at the wrong slot in any file with
      more than one variadic function (`skip = 2n - 1`), so every diagnostic Lua printed was built from the wrong
      arguments; it now matches clang's. The suite stops in `main.lua` at `getoutput` - **and a clang build stops at
      the same line with the same error**, because those tests need a Unix-like shell. Not ours to fix.
- [ ] `back-x64` shrinking, round six: **jump tables for `switch`**, which is the one item in this
      list nobody has measured, and the passes below on machine code rather than `cir`. **Two
      measurements have since said the local opportunities are gone**: an encoder no-op sweep found
      ~1% (`arith $0`, now emitted as nothing - see `docs/AUDIT.md` M126), and the copies that were
      the candidate for a coalescing pass turn out to be **93% ABI-forced** - a move per argument
      into `rcx`/`rdx`/`r8`/`r9`, or through `rax` (M127). Coalescing could remove 7% of them, ~0.9%
      of code bytes. The remaining win is the *seam*: allocate arguments into their fixed registers
      instead of moving them there afterwards. Do not start it without a benchmark that pays for it
      - today that is the sqlite query at 1.46x. The other two
      things this item used to name are settled and must not be re-proposed: jump shortening was
      measured at **405 bytes (0.3%)** and interval splitting at **125 spill accesses, 81 loads and 44
      stores, about 625 bytes (1.0%)** - see the dropped list below, where both now live with their
      numbers. The 2 119 copies that liveness blocks are a *coalescing* ceiling and not a splitting
      one: a value that could not be coalesced is a `mov`, not a spill, and shortening its live range
      does not remove it.
- [x] A differential harness that compiles with both lowerings and compares behaviour, so moving
      work between them is safe. It is the *same* test rather than a second one: each corpus program
      is compiled and run at `--opt-level=0` and at `1` and by `clang -O0`, and every pair of the
      three answers must agree - exit code, stdout, and refusal. It also catches a program one
      level compiles and the other does not, which is the failure a compiler is most likely to have
      first. 412 programs agree; 8 are refused at both levels with reasons; running the extra
      lowering costs 18% of the test's time because the work is already parallel.
- [~] `--opt-level` picks the lowering: `0`/`1` Cranelift (compile speed), `2`/`3` ours (code
      quality), with numbers in `docs/COMPARISON.md` style rather than claims.
      **`0`, `1` and `2` are there**: `0` leaves Cranelift at `opt_level=none`, `1` turns its
      optimiser on, and `2` is this compiler's own back end, Cranelift not in the path at all. `3`
      is refused as the caller's mistake: a number never means two things. Measured on the six-file corpus: **3822 bytes of x64 at `0`,
      2459 at `1`** (55 ms against 180), which takes the gap the measuring stick reports from 3.1x
      to **2.0x**. All 414 corpus programs that run agree between the two levels, and a JIT test
      keeps it that way.
- [ ] Acceptance: on a named benchmark set, `--opt-level=2` beats `back-cranelift` on runtime and
      stays within a stated factor of `clang -O2`, with every result checked against the same
      program built by clang.

Once `back-x64` is real, Cranelift becomes what it is best at: the fast path and the JIT.

## M10.5 - the level-0 path: what it does not lower, and why  (S per gap)

Levels `0` and `1` are Cranelift; level `2` is this compiler's own back end. **Measured over the 466 corpus programs**:
443 compile at level 0, 447 at level 2, and the difference is **four programs, one shape** (`dmath`, `dmore`,
`dreg_denseprint`, `dsmoke` - a `double` passed to a variadic function). The x64 gate's ratchet is what keeps this honest:
`PROGRAMS_ONLY_THIS_BACK_END_COMPILES` in `tests/x64.rs` is **4**, and the gate fails if the number moves without a
deliberate edit.

The list is a checklist so it cannot rot. Each item names the gap, the *reading of `cranelift-codegen-0.117.2`* that settles
it, and what closing it would take - because a refusal is only worth its reason.

- [x] **A file-scope initialiser that holds an address** (`char *p = "hello"`, `void *table[] = {f}`). Closed in `e94be6d`.
      `cranelift-module` has both writers - `DataDescription::write_data_addr(offset, global_value, addend)` and
      `write_function_addr(offset, func_ref)`, reached through `declare_data_in_data` / `declare_func_in_data` - so the
      refusal was ours and not the crate's. It cost two corpus programs. Two orders matter and are now stated in the code:
      functions are declared **before** objects (a data initialiser may need a `FuncId`, and declaring that name as data
      first makes the later `declare_function` an "incompatible declaration"), and an initialiser naming an object declared
      *later* is answered by declaring that object on demand, which needs no signature.
- [ ] **`va_arg`.** `grep -rn variadic cranelift-codegen-0.117.2/src` has **no hits**: `ArgumentPurpose` is Normal,
      StructArgument, StructReturn, VMContext, SignatureId, StackArgument, and none of them is the home area a `va_list`
      walks. A variadic callee never spills its incoming registers, so a `va_arg` in Cranelift-lowered code would read
      another function's arguments. **Closing it needs** either a Cranelift argument purpose for the home area (not in
      0.117) or an ABI shim: a variadic function lowered at level 0 that copies its own registers to the home area as its
      first act - possible with `x86_shl`-level tricks that Cranelift does not expose, so realistically: not closable
      without patching the crate.
- [ ] **A variable-length array, `alloca`, or any block-scoped stack allocation.** Cranelift's frame is fixed in the
      prologue. The IR *has* `ExplicitDynamicSlot` / `DynamicStackSlotData`, and **no backend lowers them**: the name appears
      nowhere outside `ir/`, and the x64 backend has no `dynamic` in `abi.rs` or in its ISLE. **Closing it needs** a dynamic
      frame in the x64 backend, which is a second implementation of what `Op::StackAlloc` already does in ours.
- [ ] **A segment-relative read** (`__readgsqword`, the TEB). The x86-64 backend has no `segment` anywhere - the
      instruction set's `Mov` has no segment field for Cranelift to set - so `gs:` cannot be written. **Closing it needs**
      either a Cranelift instruction variant (crate change) or the read expressed as a call to a helper the *linked* program
      provides (which changes what a `-c` object requires).
- [ ] **A `double` in a variadic call.** Win64 wants the value in a vector register **and** in the general register of its
      position; Cranelift's model is one argument, one register, and it has no purpose for the duplicate. This is the four
      corpus programs still on the list. **Closing it needs** the same crate-level argument purpose as `va_arg` - the two
      are one problem seen from the caller's side and the callee's.

Follow-ups, in the order they should be decided:

- [x] **Make level 2 the default for `-c`.** Done: the command line defaults to `2`, and the measurement the decision was
      waiting on is in - **108-110 ms at `2` against 110-127 ms at `0`** on a 649-line corpus file, so completeness costs
      nothing measurable; the object is larger (22 411 bytes against 11 061) because this back end has no optimiser yet.
      `--explain` is the documented exception: its listing is Cranelift's, so it means level 0 unless one is asked for.
      The *library* default is still `0`, and deliberately - see the item below, which is a fault and not a preference.
- [x] **The level-2 JIT fault, found by flipping that default.** `back::jit::tests::aggregates_cross_a_call_on_the_abi` dies
      with an access violation when the library default is `2`: JIT'ed code passing or returning an aggregate across the
      bridge to a *host* function. `--run --opt-level 2` of the same shapes is fine, so the fault is in the bridge (the
      `Jit`'s symbol/ABI path) and not in the calling convention. **Fixed**: the loader wrote a `rel32` displacement
      without a range check (`relative as i32`), and a host function twelve gigabytes from `ucrtbase` does not fit - the
      truncated displacement pointed into no page. The image now carries a **thunk per external name** (`jmp [rip+0]` plus
      the address, fourteen bytes, no register touched), which is what a linker does with the same problem. Two facts pin
      it: `call_runtime` worked at level 2 and `call_host` did not, and level 0 (Cranelift, which has its own far-call
      stubs) worked for both. The library default is `2` now, so the command line and the API agree, and
      `aggregates_cross_a_call_on_the_abi_at_level_two` is an ordinary test instead of an `#[ignore]`d reproducer.
- [ ] **Say what level 0 is, where a user reads it**: `--help` and `README` - "the fast path, with four named gaps, each
      refused by name with the level that lowers it" - so nobody has to discover the list from an error.
- [x] **A test that pins the four by name.** `the_four_shapes_cranelift_refuses_are_named` in `tests/parse.rs` compiles one
      program per gap at level 0 and asserts the *first clause* of each message - the part that identifies the gap, not the
      sentence, so a rewrite that improves the reason does not fail it and a rewrite that changes the identity does. Checked
      by mutation: renaming the segment message fails it. It also asserts that two of the four compile at the default level,
      so "the gap is only Cranelift's" is a fact the test holds rather than one the comment claims.

## Layout

```
Cargo.toml                 workspace
crates/xcc/             the library: no CLI, no globals
  src/lex.rs  pp.rs        M2
  src/parse/  ast.rs  sem/ M3 (types.rs, scope.rs, consts.rs, check.rs)
  src/cir/                 M4 (ir.rs blocks and values, build.rs the builder, dump.rs, verify.rs)
  src/back/                M4/M5 (cranelift.rs, coff.rs, abi/win64.rs)
  src/jit/                 M4, the only unsafe of the code path
  src/diag.rs              M1
  src/capi.rs              M7
crates/xcc-cli/         M1, M5 (main.rs, args.rs, render.rs)
crates/bcc20-sys/          M9
tests/                     conformance, differential, snapshots
fuzz/                      M1, M3
docs/                      ADR, this plan
```

## Risks, and what to do about them

- **The front end is the project.** If M3 overruns, the compiler is not usable no matter how
  good the back end is. Mitigation: acceptance tests are conformance-based from the start, and
  the C99 syntax list is fixed (nothing gets added mid-flight).
- **C's corner cases are where compilers lose trust**: bitfield layout, aggregates by value,
  varargs, `long long` edges. Mitigation: differential testing against clang in CI from M4 on,
  not at the end.
- **Cranelift's fluid API**: pin the version, keep lowering behind one module, and keep
  `--emit=asm` as an escape hatch so a back end swap is possible.
- **Mistaking Cranelift for an optimiser.** It is a code generator tuned for compile speed. Any
  plan that reaches gcc-class output by configuring Cranelift is wrong; hence M10 owns the
  optimiser, and `cir` keeps Cranelift behind a seam.
- **Licence creep from the neighbours.** borland-reborn's translations are Borland-derived and
  tinycc_in_rust is LGPL: neither contributes code here. Oracles may be *run* (comparing
  against a binary is not deriving from it); corpora must be MIT or public domain. See ADR-001,
  decision 8.
- **Embedding expectations**: hosts want sub-millisecond compiles and no surprises. Mitigation:
  benchmark from M4 (`criterion`), and treat every `panic` path as a bug with a fuzz test.
- **Scope creep into optimisation.** Until M10, Cranelift's default is fine: an optimiser is a
  later milestone with its own acceptance test, and the answer to "make it faster" *this quarter*
  is still "use clang".


## Linking at level 0 and 1: built, 2026-12-01

**The goal.** `xcc t.c --opt-level 0` should write a `.exe`. Today it refuses: "linking needs
`--opt-level=2`: the Cranelift back end keeps its sections to itself". Level 1 is Cranelift with its
optimiser on, and it produces code **19% faster than this compiler's own back end**: 277 ms against
343, with `clang -O2` at 197, on `crates/xcc/tests/microbench.c` - a mix loop, a 4 MB memory walk and a
function called 30 million times, run by hand because a duration is not a gate. Making Cranelift
linkable is therefore the cheapest quality the project has left.

**What a Cranelift object actually contains** - measured with `objdump` on `xcc -c --opt-level 0`, which
is the fact that decides the size of the job:

```
  sections:      .text, .data            (no .pdata, no .xdata, no .debug$S)
  relocations:   .text: REL32 to g/.str0/gp/f, and ADDR64 to printf (address taken into a register)
                 .data: ADDR64 to g
```

So the object is the information the linker wants, in the format the linker also writes: two
relocation kinds, no unwind tables, no line table. The work is a *reader*, not an interpreter.

**The four pieces, in order:**

1. `encode::Relocation` needs a kind - `REL32` or `ABS64` - because Cranelift puts an **absolute
   address inside `.text`** (a function's address as a register immediate), which this compiler's own
   encoder never does. `pe.rs` must patch it and add a page entry to `.reloc`, the same way it already
   does for an `ADDR64` in `.data`;
2. `back/x64/coff_read.rs`: parse the object with `object` 0.36 (the crate `cranelift-object` already
   links, so no new dependency), producing `coff::Image` - `.text` as-is, `.data`/`.rdata`/`.bss`
   concatenated at their alignments, functions and objects from the symbol table, relocations grouped
   by the function whose bytes contain them, and the data addend read out of the field;
3. `back::image` for `opt_level < 2`: lower through Cranelift, then read the bytes back;
4. remove the refusal in `Compile::link`, and refuse `--map` below 2 with a message instead of printing
   an empty map (a flag may not accept and do nothing).

**The known gaps the reader will have to live with**, both from the measurement above: a level-0
program has **no `.pdata`**, so Windows cannot unwind through it (code that does not throw is
unaffected; a `catch` or a debugger's stack walk is not), and it has **no line table**, so `--map` has
nothing to say. `_Thread_local` at level 0 is the open question, **checked in the source rather than assumed**:
`cranelift-object`'s COFF backend declares `_tls_index` as an undefined TLS symbol
(`backend.rs:608`, `SymbolKind::Tls`, size 32), and this linker defines no such thing - the runtime's
per-thread block is this compiler's own mechanism. So a `_Thread_local` at level 0 needs refusing by
name rather than mis-linking.

**Built, and what the build cost.** `xcc --opt-level 0 t.c` writes a program that runs, and **438 of
the 439 corpus programs that link at both levels behave identically** (`pp_pptr` prints a stack address,
which differs between any two builds). Three defects were found by running it rather than by reading
it, and each is worth knowing because each was invisible in a different way:

1. **`.bss` has a size and no bytes.** Copying a section's contents gave the *next* section the same
   offset, so a program with an uninitialised global had its format string land on top of the global
   and printed nothing - with every exit code correct.
2. **An absolute address in code needs the image base** added, where a `rel32` does not (it is a
   difference). `movabs $0xfe60` called into the middle of nothing; the disassembly is what showed it.
3. **The C runtime must be lowered at level 2 whatever the program asks for.** Its `printf` front end
   uses `va_arg`, which Cranelift cannot express - so the failure surfaced as a *link* error in
   `main.c`, which read as a linker problem for a while. The unit's level is now captured per unit,
   not read back from `self.options` after it is restored.

What a level-0 program still does not carry: unwind tables and lines (the object has neither), so
`--map` is refused and nothing can unwind through it.

**Acceptance**: met - `--opt-level 0 hello.c` links and runs, `--map` says why it cannot at level 0,
`_Thread_local` is refused by name, and the corpus comparison above is the behavioural evidence.

## O1 in this compiler's own back end: what it is, and the checklist, 2026-12-01

**Where we stand, measured on `crates/xcc/tests/microbench.c`** (a mix loop, a 4 MB memory walk, and a
function called 30 million times - all six build the same program and print the same three values):

```
                        runtime     .text      vs clang -O1   vs clang -O0
  xcc level 0           251 ms      553 B         1.29x         0.98x
  xcc level 1           239 ms      478 B         1.23x         0.93x
  xcc level 2 (default) 347 ms      744 B         1.78x         1.36x
  clang -O0             256 ms      530 B
  clang -O1             195 ms      214 B
  clang -O2             192 ms      450 B
```

Three readings, and they point in different directions:

1. **An O1 compiler already ships: `--opt-level 1`**, Cranelift's `speed` level, 1.23x clang -O1's
   runtime. It is not *our* optimiser, and it refuses four C shapes (`va_arg`, a run-time stack
   allocation, a `gs:` read, a `double` in a variadic call), so a program needing one of them must take
   the slower level.
2. **Level 2 - the default - is worse than `clang -O0`**: 1.36x its runtime and 744 B against 530. The
   reason is structural rather than a matter of "not optimising enough": no SSA, a linear-scan allocator
   over seven callee-saved registers, six passes that do not cross a block boundary, and no inlining.
   Cranelift's *unoptimising* level (251 ms) beats us for the same reason.
3. **O1 is not "O2 with less"**: clang -O1's `.text` is *smaller* than -O2's (214 against 450), because
   -O2 unrolls and vectorises. So the bar for calling level 2 "O1" includes **not growing code**.

**The goal**, stated as a measurement rather than a feeling: level 2 within **1.3x `clang -O1` on the
microbenchmark**, with the corpus behaving exactly as it does now, and `.text` **below** today's ceiling
- not above it.

### The checklist

Each item is a pass or a back-end change, with what it buys and how it is held. **Every one is gated by
the same three things**, so they are not repeated: the `cir` verifier after every pass, the 418-program
differential corpus (stdout and exit status must match `clang` at both Cranelift levels), and the
`tests/allocations.rs` ratchet for anything that changes how much is allocated.

- [ ] **1. Inline small functions.** The `calls` shape here is decided entirely by it: 30 million calls
      to a one-line function. Needs a call graph, a size rule (callee under N instructions, or called
      once), body cloning with value renumbering, and parameter/return substitution. *Bought*: the
      benchmark's `calls` term; *held*: a test where a tiny function's call disappears from the
      listing, plus the corpus.
- [ ] **2. SCCP instead of `fold`.** Today folding is a per-block fixpoint, so a constant that crosses a
      block boundary is never propagated. Sparse conditional constant propagation subsumes `fold` and
      removes the `truth` pass's reason to exist as a separate step. *Bought*: dead branches after a
      constant condition, which is most of what an optimiser removes in real C. *Held*: the folding
      tests already in `cir::pass`, which count instructions before and after.
- [ ] **3. GVN/CSE.** Value numbering keyed by (operation, operands, type). Catches the repeated address
      arithmetic and the repeated loads that `char *p` loops generate - the shape `M126` found surviving
      as `lea 0x0(%rip)` and as repeated `mov`s.
- [ ] **4. DSE and store forwarding.** Generalise `mem2reg`'s `address_chains` to memory that is not
      promotable: a store to a slot nothing reads again, or a load that a store just before it answers.
- [ ] **5. LICM.** Natural loops from back edges (the dominator tree and the frontier already exist, in
      `mem2reg`), hoisting what is safe: no memory write, no trapping operation, operands loop-invariant.
- [ ] **6. Strength reduction and induction variables.** `x * 7` as shift/add; `i * k + c` inside a loop as
      an add. The `mix` shape is made of multiplies.
- [ ] **7. Tail calls for self-recursion.** `return f(args)` where `f` is the enclosing function becomes a
      jump to the entry after copying the parameters. O1-standard, small, and it removes a frame per call.
- [ ] **8. The allocator seam - and the measurement says this is FIRST, not last.** `M127` measured the
      copies (492 register-to-register moves, 93% ABI-forced, one coalescible) and this plan put the seam
      last on that basis. That reasoning was about *copies*, and the gap is not copies: it is **block
      parameters going through frame slots**. A loop-carried variable is a block parameter, the lowering
      writes it to a slot on every edge and reads it back at the top of the block, so a two-variable loop
      pays four to six memory operations per iteration that `clang -O0` does not. Measured on the `mix`
      loop: 26 instructions against clang -O0's 16, with the shift fix below taking it to 23.
      What it needs is the SSA-elimination problem proper: register block parameters plus **parallel
      copies on edges with cycle breaking**, or live-range splitting in the allocator. It is the biggest
      single item and the plan's ordering was wrong about it.

      **Tried, and it made things worse - the measurement matters.** The cheap half was built
      (`2026-12-01`): every edge copies into the parameter's own value with `Op::Canonical`, the block
      reads that value directly, the frame slots stay laid out and unaddressed. **`mix` went from 39
      instructions to 43.** The stores left and the *allocator* put the traffic straight back: a
      loop-carried parameter is live across the whole loop with no hint, so it was spilled, and every
      copy became `mov scratch -> spill`. With slots, the machine did that spilling for the price of one
      `mov` in each direction; without them the allocator's own spilling costs a scratch move as well.

      So **B alone did not pay on this loop**. What that does *not* establish is *why*, and the first
      version of this note said "all-or-nothing: the allocator must learn to keep a parameter in a
      register" - which the code does not support: `hint_source` **already** covers
      `Op::Canonical { src }`, and the allocator consults the hint (`free.contains(register)` on the
      source's register at the definition point). So a hint existed and was asked for; whether it applied,
      and which value spilled instead, is **not established** - the review found the claim without the
      evidence, and it is the same defect this file keeps recording. Reverted, with the numbers here.

      **Settled (`M183`), and it was neither the hint nor the copies**: a leaf function containing a
      shift or a divide had **two** allocatable registers (`CALLER_SAVED[..2]`), because the scratch pair
      takes `r10`/`r11` and `left_to_lend` appended the callee-saved set only when that pool came out
      empty. Two loop-carried variables and every temporary competed for two registers, and the longest
      intervals lost. The cliff is gone (callee-saved registers are always offered, `regalloc` sorts the
      free list caller-saved first, and `Allocation::saved` makes an unused register free), which took
      `mix` from 39 instructions to **34** and the corpus `.text` down 3.5%; **the slots were never the
      cost**. Rebuilding B on top of the fixed pool gave 36 - worse than slots - and it broke the VLA
      test (20 000 where 29 997 is right). **The cause is not established**: the first note blamed
      hardcoded `r12`-`%r15` in the dynamic-stack path and `--explain` contradicts it - `StackMark { dst:
      %r14 }` is a home the *allocator* chose. The spill area is not a suspect either -
      `base()` returns `RBP` whenever the frame pointer is in use, which is the VLA case. The measurement was
      made: **the variable-length array is not involved** - eight lines with a `continue` and an
      accumulator give 7 where 9 is right, and the pairing is provably correct (instrumented: every
      edge's parameter/argument pairs are distinct and equal in number). So the wrong value is produced
      downstream of the pairing, and the next experiment is a block-by-block print of the machine
      function rather than a diff of `--explain`'s text. The copies stay out.

      **Retired, not deferred (`M184`).** The block-by-block print found it: the allocator gave a block
      parameter and a temporary in the same block the same register, because the parameter's definition
      is on edges of blocks laid out *after* the block that reads it - a live range wrapping a back edge,
      which one `[start, end]` interval cannot express. Widening such an interval to `[0, end]` made the
      copies *correct*, and they were then **36 instructions on `mix` against the slots' 34**: the copies
      cost a `mov` the slots do not. So the slots stay, and the assumption they rest on is now a
      `debug_assert!` in `regalloc` that fires if a future design breaks it again.

      **The instrument that settled it** is `--explain --opt-level 2`, which prints the allocated form
      of every operation (`[spill+8]` beside the op that spills); the attempt was reverted before that was
      read. Do that first, then decide between "model a live range that wraps a back edge" (the classic
      linear-scan weakness: intervals are built from *linearised* positions, so a value live-in to a loop
      head and defined at its edge has a shape the scan does not represent) and "the hint needs to be
      asked later, when the source has died".

      Two facts the attempt produced for free: a **float** parameter cannot use that path at all -
      `Canonical` moves an integer and panics on an XMM register ("a floating-point value read as an
      integer"), so floats need a `movsd` copy op - and the frame still reserves the slots, so a real fix
      also deletes `param_offsets`/`frame_bytes` bookkeeping once nothing addresses it.
- [x] **9. A peephole in the encoder.** **Closed by measurement, not by building it (`M185`).** The
      item claimed "three of the `mov %r9d,%r9d` in the `mix` loop are [a dead extension], because the
      machine value is 64 bits and only the type table knows the C value is 32" - and that was wrong in
      the way that matters: the moves were repairing a register that a **64-bit encoding** had dirtied,
      so the fix was to encode 32-bit operations in 32 bits (`prefix_for`), not to delete the moves.
      Measured with that done: `mix` 34 -> 29 instructions, loop body 19 -> 13, corpus `.text`
      69 680 -> 69 296 bytes, benchmark median 230 -> 170 ms.
      What is left of the item was then counted rather than assumed: over the 446 corpus objects
      `lea 0(%reg)` does **not occur at all**, a same-register 64-bit `mov` occurs **9** times, and over
      `sqlite3.c` **all three are zero** - so `mov_reg` already skips the case and the `lea` one has no
      demand. The 35 remaining same-register 32-bit moves are `Canonical` narrowings (a 64-bit bitfield
      extraction, then the field's type), whose redundancy needs a range fact this compiler does not
      have; building that analysis for 35 instructions in 446 small programs is not worth it.
- [x] **9a. Immediates for shifts and multiplies.** Done (`2026-12-01`). `x >> 13` used to cost
      `mov $0xd,%r8d` + `mov %r8,%rcx` + `shr %cl` and is one `shr $0xd,%r8`; `x * 1664525` used to cost
      `mov $0x19660d,%r9d` + `imul %r10,%r9` and is one `imul $0x19660d,%r10,%r9` (the three-operand
      form, so it does not clobber the destination either). The `mix` function: **43 instructions to 39**,
      deterministic and measured. The *runtime* of that change is **not claimed**: the machine's noise
      floor moved `clang -O0`'s own number by 20% between rounds that afternoon, so the timings taken
      said both "2% faster" and "8% slower" depending on the minute. Instruction count is the number to
      trust here until a quieter measurement exists. One trap recorded: a multiply's immediate is
      `69 /r id`, **not** the `81` group, so its fit rule is its own
      (`encode::multiply_immediate_fits`) - and the elision asks the same function, which is the lesson
      `M179` learned about shifts the hard way.

**Order matters**: 1, 2 and 6 are what the benchmark rewards; 3 and 4 are what real programs reward; 5 and 7
are cheap and safe; 8 is the expensive one that must be measured before it is believed.

### The other half of "being an O1 compiler", which is not optimisation

A user choosing O1 wants *their program*, at O1 quality. Today that is impossible for four shapes, and
O1-quality-but-refused is not O1:

- [ ] **The four Cranelift refusals do not exist at level 2** - `va_arg`, a run-time stack allocation, a
      `gs:`/`fs:` read, a `double` in a variadic call. So "O1 quality" has to arrive **in level 2**, not
      by pointing at level 1. This is the reason the checklist above is about the owned back end.
- [ ] **Level 0/1 programs carry no unwind tables** (Cranelift's objects have none and
      `back/x64/coff_read` records that), so nothing can unwind through them.
- [ ] **`_Thread_local` is refused below level 2** by name (it needs `_tls_index`, which this linker does
      not define).

### What would make the word "O1" honest

The measurement above, re-run and recorded in `AUDIT.md`, under these conditions: level 2 within 1.3x
`clang -O1` on `microbench.c`, the corpus agreeing 438/439 as it does today, `.text` for the 422
comparable corpus programs **lower** than the current ceiling, and `--time-report` showing that the new
passes did not cost more compile time than the quality they buy.

## Compile time: the first measurement, 2026-11-28

**Where it stands.** `sqlite3.c` (9.6 MB, one unit) takes **9 531 ms** through `-c --opt-level 2` against `clang -c`'s
**2 367 ms** - **4.0x** - and **1 484 ms** of that is preprocessing (16%). On a synthetic file xcc is *faster* than clang
(272 vs 752 ms per 1000 functions at 2 000 functions), which says sqlite's cost is not "the compiler is slow", it is
"something about many declarations and deep expressions".

**Scaling.** Per-1000-function cost on generated files, one process per file, exit code checked, best of two:

```
   n       xcc       clang
 2 000   272        752
 4 000   267        705
 8 000   309        707
16 000   369        796
32 000   628        n/a   (xcc alone: 20 086 ms)
```

xcc's per-unit cost **grows 2.3x** over a 16x size range, and the growth accelerates (1.19x on 8k->16k, 1.70x on
16k->32k); clang's is flat. Preprocessing is linear (`-E`: 98.5 -> 39.9 ms/1000 fn, the fall is the fixed ~100 ms
process floor amortising), and `--explain` - front end + lowering + register allocation, no encoder - shows the same
acceleration (347 -> 732). So the superlinear term is in the **front end or the lowering**, not in the preprocessor, the
encoder or the object writer.

**What is and is not established.** The shape is superlinear, which is the "bad algorithm" class rather than a constant
factor - but algorithm and memory locality produce the same curve over this range, and choosing between them needs a
*stage* timer. One candidate was ruled out **by reading, not by measuring**: `cir::pass::unused::remove` - the only
module-wide pass with a name that suggests it - is a worklist over a `HashMap`, which is linear on inspection. That is the
weakest kind of evidence this document allows, and it is written here as "looks linear" rather than "is not it".

**Answered, and fixed.** `--time-report` is built (`M157`): preprocess, parse, optimise, back end. On `sqlite3.c` the
`cir` passes were **76%** of the compile, and inside them `mem2reg` alone was **10.7 s** - because `plan_slot` walked
every instruction of the function once *per slot*, and then rebuilt the dominance frontier once per slot, both of them
the function's facts rather than the slot's. Indexing the slots once and hoisting the frontier and the dominator tree's
children took sqlite from **20 096 ms to 4 387 ms** (`optimise`: 15 344 -> 1 364), and the same code is faster on the
generated series too, measured A/B in one sitting: 686 -> 562 ms at n = 2 000, 24 153 -> 22 676 at n = 32 000. sqlite is
now **4.4 s against clang's 2.2 s**.

**The next target, from the same instrument, and it has been split once more.** At n = 32 000 the back end is 77% of the
run, and scratch timers put **lowering** at 3 424-5 128 ms against `coff`'s 748-1 070 (allocation 284 + encoding 438). The
per-function cost of lowering across the series:

```
  n         lower     per function   coff
 2 000       38 ms     19 us          63 ms
 8 000      309 ms     39 us         281 ms
16 000    1 116 ms     70 us         479 ms
32 000    5 128 ms    160 us       1 070 ms
```

Per-function cost doubling on each doubling of n: an exponent near 1.5 between 2k and 8k, near 2.0 between 8k and 32k. And
**100 functions lower in 0 ms** (the same code, tiny), so it is not a constant per function: it is a term in the number of
functions.

**The experiment was run (2026-11-28), one variable at a time:**

```
  file                        functions   stmts/fn   lower     per function
  fn32k_s1                    32 000          1      2 120 ms    66 us
  fn32k_s10                   32 000         10      2 185 ms    68 us
  fn3k_s107                    3 000        107        108 ms    36 us
  one_huge                         1    100 000         39 ms    39 ms
  tiny_3000                    3 000          3         23 ms     7.7 us
  tiny_8000                    8 000          3        110 ms    13.8 us
```

**Lowering is a function of function count, not of instructions**: ten times the body costs 3% more at a fixed function
count, and one 100 000-statement function lowers in 39 ms. The per-function cost itself grows with n - 7.7 / 13.8 / 66 us
at 3 000 / 8 000 / 32 000 - so the term is superlinear in *functions* alone.

**And the separation is done, without a profiler: a counting allocator.** A `GlobalAlloc` wrapper that forwards to the
system allocator and counts - twenty lines, temporary, reverted after - gives the allocation count per compile:

```
  file         functions   allocations   per function   ns per allocation (from the lower time)
  tiny_3000        3 000     1 287 837        429         18
  tiny_8000        8 000     3 428 810        429         32
  fn32k_s1        32 000    13 705 268        428        154
  one_huge             1     5 912 647      5.9 M         7
```

**Allocations per function are constant** (429, 429, 428) while the time per function tripled - so this compiler's own code
does **not** allocate more as a module grows, and the rising cost is the *allocator*: ~18 ns per allocation at 3 000
functions, ~154 ns at 32 000. It is the Windows heap, not a loop of ours, and the loop search can stop.

**The attribution, by stage (2026-11-28, sqlite3.c):**

```
  preprocess   1 706 608    9.4%
  parse        1 585 955    8.7%
  passes       9 697 713   53.2%
  back end     5 222 778   28.7%
  total       18 213 054
```

**The pass pipeline allocates more than everything else together** - and it is 27% of the *time*, so the two measurements
rank the stages differently: by time the back end is largest, by allocations the passes are. Both are true; only the second
has one place to fix.

**The shape, tried and refuted.** `mem2reg` built its per-block collections as `HashMap<Block, HashSet<Block>>` and
`HashMap<Block, Vec<Block>>`; `M172` replaced them with `Vec`s indexed by block id - and the count moved from **11 608 to
11 595** for a thirty-block function. Thirteen allocations, 0.1%: the per-block maps were never where the pass pipeline's
nine million live. The change stays because it also removed an O(blocks²) predecessor scan (a *time* fix) and because
`frontiers[block.0 as usize]` reads better than a `get().into_iter().flatten()`, not because it saved allocations.

**Where they are is now a narrower question**: a thirty-block function costs 11 595 allocations against 559 for a three-line
one - about **44 per added statement**, so the count is per *instruction* rather than per block. Attributing that needs a
counter read per instruction - a different instrument from any built so far - and there is no point naming a fix before that
number exists.

**Why this is where the thread stops.** The payoff is a translation unit an order of magnitude larger than any fixture:
sqlite has 2 000 functions and lowers in 213 ms, which is 5% of its 4.4 s. The next step is a profiler, not a guess -
and `M115` is what guessing at an instrument costs.

**The instrument, for the record.** A `--time-report` flag (clang's `-ftime-report`, same convention) printing
per-stage wall times for preprocess / parse / CIR passes / lower / regalloc / encode / object. It has to be a flag and not
a test: a timing in CI is a gate whose result depends on the runner, which this project has already rejected once. With the
stage named, the fix is either an algorithm (worth doing) or a constant (worth recording).

**Three harnesses lied before this one.** `xcc -c a.c b.c` is a usage error (`-c` takes one input), Windows Python's
`/tmp` is not bash's `/tmp`, and `-w` is not a flag this compiler has - each produced plausible, flat, fast numbers from a
failing command. Every measurement above checks the exit code and the object size before it reports a time.

## Token dump for the highlight cross-check

The format, the three buckets and the consumer side live in one place:
`D:\Projects\codes
otepad_rust\PLAN.md`, section "Cross-checking syntax
highlighting against a real lexer". Only what is specific to C belongs here:

- `#include <stdio.h>`: the header name is not a comparison;
- backslash-newline joining, so one token can span two physical lines;
- `L"..."` / `u8"..."` prefixes belong to the literal;
- `'a'` versus `'AB'` (multi-character constants);
- digraphs `<:`, `%:`, `<%` are punctuation, not brackets.

---

# The preprocessor: 6.2x slower than clang's, and the work that follows from it

Measured `2026-12-01` on `sqlite3.c` (9.66 MB), best of three, back to back:

```text
xcc -E        965 ms        clang -E      155 ms      6.2x
xcc -c L2   2 462 ms        clang -O0   1 213 ms      2.03x
```

Preprocessing is 40-59% of a whole compile here, so it is the single largest thing we can still
make faster. What follows is ordered: **each step's claim is what the step before it measured.**

## Phase 0 - measure time, not allocations (nothing is changed in this phase)

- [x] **0.1 Time per phase inside `pp::preprocess`.** **Done, and it disagreed with the allocations**: Every number we have is allocations
      (1 288 593 for `sqlite3.c`, 97% in `run()`, 51% of that in `emit`). Allocations are not
      time: the last fix removed 398 000 of them and its *time* effect was never measured. Four
      `Instant`s - read/lex, `run`, `emit`, directives - printed under an env var, one run,
      recorded in `AUDIT.md`.
- [x] **0.2 Tokens in, tokens out.** **Done**: 2 357 955 tokens are read; `wc -w` is not comparable (we space every token, clang does not). Count the output tokens of `-E` for both compilers. Without
      this, "965 ms" cannot say whether we are slow per token or doing more work per token than
      clang. The number to drive is **allocations per output token**.
- [ ] **0.3 The per-token allocation budget**: 1 288 593 / (tokens). That is the number a gate can
      hold and a duration cannot.

## Phase 1 - the three contenders, each tried and measured alone

- [x] **1.1 `hide: Vec<Symbol>` scanned per identifier.** **Ruled out by 0.1**: `emit` is 110 ms of 2.3 s - its own work, not the instrument, which sits outside
      the measured interval and inflates `run()`'s total instead. `expansion_of` does
      `raw.hide.contains(&raw.token.text)` for every `Ident` - a linear scan of a vector that is
      empty for source tokens and short for expansions. Measure first: if `expansion_of` is not a
      large share of `emit`, this is not it.
- [x] **1.2 The line number, recomputed per token.** **Ruled out**: not visible at this scale. `SourceFile::position(span.start).line` is a
      binary search per token, and the loop already carries `last_line`; the line can advance
      instead of being searched. Cheap to try, and only worth it if 0.1 says `run`'s time is in
      this loop rather than in lexing.
- [ ] **1.3 Capacities.** Still worth trying, but it is an *allocation* fix and the time is elsewhere. `out: Vec<PpToken>` and each file's `Vec<Token>` grow by doubling from
      zero; both sizes are guessable from the input's byte count. This is the change that made
      `regalloc` cheap in allocations - but here the question is *time*, so it is measured like the
      others and dropped if it is not visible.

## Phase 1a - what 0.1 actually found (587 ms of 1.3 s)

- [ ] **1a.1 `#include` re-reads, re-copies and re-lexes the same file on every inclusion.**
      `read_file` builds a `SourceFile` (a copy of the text), a `Prepared` (another, spliced) and a
      `Vec<Token>` - per inclusion. `sqlite3.c` includes 751 times and spends **587 ms** there, out of
      688 ms of directive time and ~1.3 s of preprocessing. Include guards skip the *body*, which does
      not save the lexing that already happened.
      The fix is a cache of the lexed tokens per physical path, with the `file` index patched per use
      (that field is the only thing that differs between two inclusions). Expected: 751 lexes become
      a few dozen, and the 587 ms becomes the cost of patching token indices.
      **The gate**: preprocess allocations per output token (G1) and the whole suite, because a
      cached token stream that is patched wrongly is a wrong program.

## Phase 2 - only if Phase 1 leaves a gap worth the risk

- [ ] **2.1 `Raw` through the work queue.** Every token is a `Raw` (24 bytes plus a `Vec` when
      expanding); `splice_front` pushes a body's tokens back into the queue. If profile-by-phase
      puts the time in queue traffic, this is where it is.
- [ ] **2.2 The structural question**: clang's preprocessor is one pass with a token cursor; ours
      is a work queue with `splice_front`. Rewriting is **not** on this list - a 6x gap does not
      justify a rewrite until Phase 1 has shown what the 6x is made of.

## The gate

- [ ] **G1 A per-token ratchet in `tests/allocations.rs`**: a generated source with a known token
      count (say 20 000), ceilinged on `preprocess` allocations, so the wins stay won and a
      regression of the `to_owned` shape fails the build.
- [ ] **G2 Time is an observation, never a gate** - ours moved 1 800 to 2 900 ms between two runs
      of the same command (`M168`). Every claim in `AUDIT.md` from this work quotes a **count** and
      reports the duration with its variance.

## Non-goals, stated so they are not re-litigated

- Not rewriting the preprocessor (see 2.2).
- Not SIMD, not a parallel preprocessor, not caching between compiles.
- Not the include search: nothing has measured it as slow.

## M11 - the trust surface: debug lines and a second oracle  (M, then freeze)

**The question this answers**: is the compiler finished? Everything that can be *measured against one
oracle* is done - 15 real fixtures byte-identical, 447 corpus programs agreeing at three levels, 600 random
programs over four axes. What is missing is not features; it is the two things a user needs in order to trust
a compiler they did not write:

- [x] **11.1 Line information a standard tool reads** - the object half is done (`M221`):
      `.debug_abbrev`/`.debug_info`/`.debug_line`, `llvm-dwarfdump --verify` says `No errors`, and the line
      table maps an address to file and line across headers. **What remains**: `pe.rs` does not carry the
      `M222` carries them into the linked image too - `/N` long section names through the file's own string
      table, rows moved to `.text`'s runtime address, one unit for the whole program - so this item is
      **closed**. `back/x64/coff.rs` already writes `.xccmap`, an
      address-to-span table of delta-encoded varints - our own format, which no debugger reads, and `AUDIT`
      records the reason: the mapping had to be collected first, and it is. What is missing is a **standard**
      section: DWARF `.debug_line` with a minimal `.debug_info`/`.debug_abbrev` so `llvm-dwarfdump
      --debug-line` and `gdb` can map an address to file and line. The long section names a PE needs
      (`/4`-style COFF string-table references) are the second half of this, for the linked image.
      Not in scope: types, variables, `--explain`-style source text, CodeView/PDB.
- [ ] **11.2 A second oracle.** Every number in this repository is agreement with `clang`. If `clang` and
      `xcc` misread the standard the same way, nothing notices - `fixed_point` is the only program whose
      oracle is not clang. `gcc -O0` is on this machine (`15.2.0`) and becomes the second reference for the
      same corpus, in its own test, with its absence a **failure** rather than a skip, exactly as `clang`'s
      absence already is.
- [ ] **11.3 Then freeze optimisation**, and say so in `README.md`: the seven milestones from `M209` to
      `M219` produced one instruction win of 9 272 bytes and eight refutations, which is what exhausted
      returns look like. Codegen work resumes when a measurement asks for it, not before.

### M11.4 - variables a debugger can print, and types to print them as

`M222` closed line information: a debugger can step and break by file and line, and it still cannot answer
`print x`. What that needs, measured rather than guessed:

- [ ] **A base-type table.** One `DW_TAG_base_type` per distinct C scalar the program uses, with
      `DW_AT_encoding` from signedness and `DW_AT_byte_size` from the width, plus `DW_TAG_pointer_type` for
      pointers. `types::Types::describe` already spells the name (`int`, `unsigned int`, `char *`) and
      `size_of` already gives the width, so this is a table keyed by `(name, size, signed)` and nothing else.
- [ ] **A channel from the front end to the writer.** `cir::Global` already carries `name` and `ty`; a local
      does not. `Inst::Slot` has its type and no name, and the parser has the name in hand at the declaration
      and drops it. So `Inst::Slot` gains an `Option<Name>` (six builder call sites, and every pattern match
      already uses `..`), and the object/link layers take a small `Vec<VariableDebug { name, ty, location }>`
      built where the C facts are - which is the same shape as `M217`'s rule: the reason goes where the
      decision is made.
- [x] **Locations** (`M224`, `M227`). A global that survives is `DW_OP_addr(link address)`, absolute in an image
      because the image is fixed-base and `gdb` takes the address literally. A local that `mem2reg` did **not**
      promote is a frame slot, and its location is `DW_OP_fbreg(body_base + slot offset)` from a base of
      `DW_OP_breg7(0)` - `rsp`, the register the encoder already addresses locals from, so the two cannot drift.
      A local that `mem2reg` promoted lives in a register and moves: that is the location list `M11.4c` is for.
- [x] **Globals a debugger can print** (`M224`): types, variable DIEs, `DW_OP_addr`, and the channel from
      `cir::Global` through both writers. `gdb` answers `print counter` with `7` and `ptype counter` with `int`.
      Two defects cost this milestone twice: the abbreviation terminator is a **pair** of zero bytes, and a
      scripted edit without an assertion silently left an experiment in the product.
- [x] **The name channel** (`M225`): `Inst::Slot` carries `Option<Symbol>`, the declaration path fills it, and
      `XCC_LOCALS` counts what survives. The measurement decided the rest: ordinary locals are promoted, so a
      frame-relative location alone would describe almost nothing.
- [x] **Locals, part B** (`M226`, `M227`): `DW_TAG_subprogram` and a `DW_OP_fbreg` variable per surviving
      named slot - exact, and the half that needs no provenance. **The frame base is `DW_OP_breg7(0)`, not
      `DW_OP_call_frame_cfa`**, for the reason in the subprogram entry below. `gdb` prints such a local: `1` after
      its store, `2` after the pointer write. One limitation is measured and recorded: past the epilogue the
      `rsp`-relative location is stale, because one location cannot cover both halves of a function.
- [ ] **Locals, part C**: register-resident locals as location lists - **every prerequisite measured**:
      `regalloc::positions.intervals` already returns `{start, end}` per value; `encode.rs` pushes one
      `(offset, span)` per operation, so an operation index becomes an address; `mem2reg` already has `chains`
      (slot to promoted value) and the slot now carries `Option<Symbol>`. The slice is a named slot with
      **exactly one store** - `int x = 7; ... x ...` - whose value is one value for its whole live range: one
      location-list entry `[start, end) -> DW_OP_reg(n)` (or `fbreg` when spilled), in `.debug_loc`. The gate is
      `gdb` printing a *promoted* local: `7` after the definition, "not available" before it. A slot written
      more than once needs one list per SSA value joined by ranges, which is the same machinery one step further.

      **Two hazards, and the first version of this note named the wrong one.** *Every* operation has an entry in
      `Encoded::lines` - the loop pushes one unconditionally - so the map is simpler than "only operations with
      a span" suggests, and the subtlety is the opposite: `at` is read *before* the operation writes, so an
      operation that emits nothing **shares its address with the one after it** and a live range can have
      `start == end`. Such a range must be **dropped**: a zero-length entry tells a debugger a variable was in a
      register for no time at all. And confirm that the interval positions are the same flat order as
      `Encoded::lines` before trusting the arithmetic - the first test should be a function with **two blocks
      and a call**, because an index off by one block is off by everything after it.

      **The plumbing was attempted and stopped at the addresses.** The chain is `cir::Func.variables` -> the
      value's `VReg` (the lowering has it) -> `live_location` (the register) and `ranges` (the operation range) ->
      `Encoded::lines` (one code offset per operation); it compiled and produced a location list, and the list was
      wrong: `[0x12, 0x5314)` for a two-instruction function, and `--verify` reported 57 invalid locations - the
      CRT's own promoted locals, so the machinery ran and the arithmetic did not.

      **The hypothesis was then measured, and it was right.** With `XCC_LOC` printing the raw numbers:
      `LOC x start 0 end 1 ranges 1 lines 1 fnstart 0 codelen 6` - the indices are in range, nothing fell back, and
      the addresses were simply unit-relative. Two further defects fell out of fixing it:

      - `pe.rs` moved a function's `low_pc` and left its promoted ranges behind; they need the same sum;
      - `info()` resolved a promoted variable's register **after** writing the list's two addresses, so an
        unnameable register left an unterminated list in the section. **It is a real defect and it was not the
        source of the 57 reader errors**: the count was 57 before the fix and 57 after it, and a fix that leaves a
        count identical has not explained it. What the invariance does point at is that *every* list is
        unreadable rather than one - which is consistent with the section-level disagreement below and not with
        any single list being malformed.

      **The oracle did not materialise, and the search was split instead.** `clang -O2 -gdwarf-4 -c` on a probe
      with two locals emits **no `.debug_loc` at all** - its optimiser either drops the locals or inlines their
      locations - so there is nothing to compare against. What did help was asking whether the **object** verifies,
      where the same bytes are written into a file with one unit:

      ```text
      object: error: Invalid DW_AT_location occurred 1 time(s).
      object: .debug_loc 0x0: unexpected end of data at offset 0x22 while reading [0x12, 0x5014)
      ```

      One error for one promoted variable, and the reader starts reading a list at **offset 0x12** while the
      list this compiler wrote begins at **offset 0**. Everything else follows from that: the DIE's
      `DW_AT_location` and the section disagree about where the list is, and no reader can recover. The next
      measurement was one line of instrument, and it exonerated every handle on this side:

      | what was checked | what it says |
      |---|---|
      | the offset in the DIE | `LOC DIE x offset 0` - the first list, as expected |
      | the section | 34 bytes: `00000000 00000006 02 50` and a zero pair - `[0, 6) -> rax` |
      | the section's registration | `llvm-readobj` resolves the name to `.debug_loc`, size 34, at `0x378` |

      A list of one entry whose range is the function's own code, in a correctly named and sized section, addressed
      by an offset of zero. That is DWARF 4's format as far as this project can check it, and the reader still
      reports `[0x12, 0x5014)` - numbers that appear **nowhere in the file**, which was checked rather than
      assumed: neither value occurs as a 32-bit or a 64-bit little-endian quantity in any of its 1 278 bytes, so
      the reader is not reading a real part of this object at all.

      **One more discriminator was eliminated and one more thing was verified.** Eliminated: the *form* of
      `DW_AT_location` - `DW_FORM_data8` instead of `DW_FORM_sec_offset`, since older DWARF spells a loclist pointer
      that way - fails identically. Verified: the DIE itself is **right** - `llvm-dwarfdump --debug-info` prints
      `DW_AT_name ("x")`, `DW_AT_type (0x49 "int")`, `DW_AT_location (0x00000000: ...)`, an offset of zero, which
      is where the list begins. So the reader is told "the list is at offset 0", and what it then reports is an
      **address range** of `[0x12, 0x5014)` - not section offsets, which is what a first version of this entry
      said, and `0x12` is well inside a 34-byte section. Neither number exists in the file at any width, so the
      range it believes is not one this object contains.

      **One discriminator was tested and eliminated**: a location list's addresses could have needed relocations
      the way a `.debug_line`'s sometimes do. Both sections carry **none** in this object (`.debug_line` three
      times elsewhere, `.debug_loc` zero), and the reader accepts the line table and rejects the list - so the
      difference is not relocation. So the next experiment is not another
      reading of our bytes; it is a **constructed control**: the smallest possible object with one CU, one
      subprogram and one list, written by hand as bytes, to find out whether the reader accepts the format at all
      or wants something else for a COFF/PE (a `DW_AT_loclists_base`, or `.debug_loclists`) - and the answer to
      that decides whether this is our defect or a format choice.

      **What is left is a disagreement with the reader, not with the format.** With both fixed the section holds
      what DWARF 4 asks for - `0x140001117 0x140001142 02 53` and a zero pair, the values a `g` of two
      instructions should have - and `llvm-dwarfdump` still reports `[0x12, 0x5314)`, numbers that appear nowhere
      in the bytes at the address the section header gives. The next step is an oracle: `clang -gdwarf-4 -g -c`
      writes a `.debug_loc` this machine's readers accept, so the two can be compared byte for byte - and the
      question to ask is whether a reader wants DWARF 5's `.debug_loclists` here rather than the section it is
      being given.

      **The earlier hypothesis framing is kept below** because it records how the diagnosis was reached before it
      was measured, and because the first version of the entry had stated it as fact. The first version of this entry stated "the offsets are
      unit-relative and a DIE carries an absolute address" as though it had been measured; it was inferred from
      the shape of the numbers. Two candidates fit, and one run decides between them: print the raw `start` and
      `end` operation indices, `allocation.ranges.len()`, `encoded.lines.len()` and the function's `start` for the
      failing function. If the indices are in range and the addresses are simply short by the unit's offset, the
      diagnosis holds; if an index is out of range, `Encoded::lines.get()` fell back to the code length and the
      list is describing nothing.

      **And "everything up to the last arrow worked" was never checked.** No test asserted that the register in a
      list is the one the allocator picked, or that the range's indices are the right ones - a list was emitted,
      which is not the same thing. When the arithmetic lands, the test that should exist first is the one that
      compares a list against `live_location` and `ranges` for a known value.

      The sum the addresses need has three parts, the same three the frame locals and the globals already use: the
      function's start in `.text`, the unit's offset in the merged `.text`, and (`-g` in a link) `IMAGE_BASE`. One
      helper, called by both writers, rather than `start` added in one place and the base forgotten in the other.
- [ ] **Locals, part A, superseded by C**: the full provenance - the complete answer, and the expensive
      one. The allocator already has one home per value and knows which values have a range; the missing piece
      is the map from a named variable to the values it became.
- [x] **Subprogram DIEs** (`M226`, `M227`): `DW_TAG_subprogram` per function with `low_pc`, `high_pc` and
      `DW_AT_frame_base` - which is **`DW_OP_breg7(0)`, `rsp`**, not `DW_OP_call_frame_cfa`: the encoder already
      addresses locals as `[rsp + body_base + offset]`, so the base is the register the code uses and there is no
      second rule to keep in step. A function that moves `rsp` (a VLA, an `alloca`) is skipped.

      **The control was built and it answered** (`crates/xcc/tools/debug_loc_control.py`, `M235`): the smallest
      hand-written COFF object - one CU, one subprogram, one list, no symbols, no relocations - is refused with the
      **identical** error, `unexpected end of data at offset 0x22 while reading [0x12, 0x5014)`. Two objects whose
      contents differ produce the same garbage range, so the reader reads neither section: `llvm-dwarfdump` does
      not implement DWARF 4 `.debug_loc` for COFF, and `gdb` refuses the linked image too.

      That leaves a decision: emit DWARF 5's `.debug_loclists` and test whether anything reads *that* in COFF (the
      same script answers it with one more section), or keep `.debug_loc` and record the limitation. The six
      discriminators were worth running because they converged on the answer that saves the work.

## M11.5 - CodeView in the object, then a PDB writer (the expensive one)

**The demand this answers**: debug an xcc-built program in WinDbg or Visual Studio **on a machine with no Visual
Studio**. That is the same test the linker and the CRT had to pass - the toolchain stops needing Microsoft's tools -
and it is the only thing that makes an MSF writer worth weeks. Everything short of that is served by emitting
`.debug$S`/`.debug$T` and letting `link /DEBUG` build the PDB.

**The oracles exist on this machine, and that is a precondition** (checked 2026-12-01, not assumed):

| tool | path | what it answers |
|---|---|---|
| `llvm-pdbutil` 21.1.8 | `/c/msys64/ucrt64/bin/llvm-pdbutil.exe` | `dump --obj .debug$S` as a spec; `dump` each stream of a PDB; `pdb2yaml` for a structural diff; `yaml2pdb` to build one from YAML |
| MSVC `link.exe` 14.44 | `C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Tools\MSVC\14.44.35207\bin\Hostx64\x64\link.exe` | the reference PDB writer for the same input |
| `cl.exe`, `clang-cl.exe` | same directory; `/c/msys64/ucrt64/bin/clang-cl.exe` | reference objects carrying `.debug$S`/`.debug$T` |

**Trap, recorded because it cost a probe**: `which link.exe` answers `/usr/bin/link.exe`, which is coreutils `link`.
The MSVC one lives only under `Program Files (x86)`, is not on `PATH`, and must be called by absolute path.

**And a second trap, found by running the tool instead of citing it**: **`llvm-pdbutil verify` does not exist** in LLVM
21.1.8 - the subcommands are `bytes`, `diadump`, `dump`, `explain`, `export`, `merge`, `pdb2yaml`, `pretty` and
`yaml2pdb`. A plan that names a validator which is not installed has no gate at all, so the gate for everything
below is the honest one: **`pdb2yaml --all` must succeed and its output must equal the reference PDB's, stream by
stream** - and a deliberately corrupted copy must make it fail, or "it passed" means nothing. Both halves were run
on a reference PDB before this paragraph was written: `--all` gives 12 239 238 bytes of YAML with
`NumStreams: 8`, and the same file truncated to 200 000 bytes exits 1 with *"the PDB file is corrupt. File size is
not a multiple of block size"*.

**`--all` is not optional**: without it the same PDB yields 276 bytes of YAML saying `NumStreams: 0` - the MSF shell
and no streams - so a gate on the default output would pass while every stream was garbage. A skip that cannot be
told from a pass, in the one place the whole milestone is checked. The real consumer, WinDbg or Visual Studio, is
the last word after that.

Reference shape, measured on a PDB already on this machine
(`.../MSVC/14.44.35207/lib/x86/libconcrt.i386.pdb`, 2 363 392 bytes): `Block Size: 4096`, `Number of blocks: 577`,
`Number of streams: 8`, plus `Signature`, `Age`, `GUID` and `Features` in the superblock. That is a shape to match,
not the size ratchet - the ratchet comes from A4's fixture PDB.

### Prerequisite that is easy to miss: structured debug types

The debug information carries each type as **a label** (`type_label: String`) plus an encoding and a size, because
DWARF only ever needed a name and a `DW_ATE_*` in one table. CodeView does not: a TPI stream is a graph of
`LF_*` records with type indices, and a `struct` with three members cannot be spelled as a label.

So before any CodeView record is written, the shared table becomes structured - `DebugType::{Base, Pointer,
Struct, Array, Enum, Function}` with children by index - and `dwarf::encoding_of` becomes one of its renderings
rather than the only one. This is the "different layer, different abstraction" test applied in advance: the *facts*
(name, type, location stretches) stay where they are; the *vocabulary* gains a second consumer.

Gate: the DWARF sections stay byte-identical for the fixtures that already have them, so the refactor is proved
empty before CodeView is built on it.

### Phase A - `.debug$S` and `.debug$T` in the object (the cheap half)

- [x] **A1** **Done** (`M245`): `crates/xcc/src/back/x64/codeview.rs` writes `.debug$S` with the string table, a
      checksum per file and the line subsection, from the **same rows DWARF uses** (`dwarf::line_rows`), so the two
      formats cannot disagree about which file an address belongs to.
      Gate passed: `llvm-pdbutil dump -l` on our object prints the file, the MD5 and the four entries; `link.exe
      -DEBUG` accepts the object and the PDB it builds carries our line table back out.
      **Two facts measured, not recalled**: a file block's size counts its own 12-byte header (`12 + 8n`), and the
      line block's `NameIndex` addresses the **checksum table**, not the string table - both reference writers put
      0 where the name's string offset is 1.
- [ ] **A2** Symbols: `S_GPROC32`/`S_LPROC32` per function with code range and **parent/child/end offsets**, `S_LOCAL`
      for each name, `S_DEFRANGE_REGISTER` / `S_DEFRANGE_FRAMEPOINTER_REL` from the `VariableLocation` list that
      already exists, `S_BPREL32` for frame-resident locals.
      **Attempted and reverted** (`M246`): `llvm-pdbutil` reads our records exactly as it reads `cl.exe`'s, and
      `link.exe` answers `LNK4209: debug information corrupt` and drops the module's symbols. Ruled out by bisect:
      **the function records** (removing them still warns) and **the subsection's position** (moving `0xF1` first
      changes nothing). **Also rejected** (`M247`): a four-byte `.debug$T` beside the `.debug$S` (every reference
      object has one) and a non-zero `S_COMPILE3` version word. With a symbols subsection present the module is
      rejected whatever else is emitted; without one it is accepted - so the warning is reached **only when `0xF1`
      is there**, which is weaker than saying the fault is inside it. Note that neither experiment `M246` named was
      actually run; both were replaced by cheaper ones, which is the habit the tool exists to end.
      **The tool exists** (`M248`): `crates/xcc/tools/codeview_splice.py` rewrites an object's `.debug$S` and links
      it, with `--self-test` and a `--symbols-from` substitution. Its first run settled where the fault is - our
      **symbol records**, not the object: `cl.exe`'s records inside our object link clean, ours inside `cl.exe`'s do
      not.
      **Rejected one at a time** (`M249`-`M251`), each in a command: `S_OBJNAME`, `S_COMPILE3` and `S_FRAMEPROC`
      substituted from `cl.exe`; `S_GPROC32` promoted to `S_GPROC32_ID` with a **valid** type stream behind it (the
      stream proven by a control: `cl.exe`'s object with our records appended links clean); and the function's debug
      range set to `0..codesize-1`. All five still answer `LNK4209`, so **the type stream is not the cause** and
      `A3` cannot unblock this.

      **Tested with the compiler's own writer and rejected** (`M253`): `segment = 1` instead of 0, and `End = 0` as
      both reference writers leave it. Seven field-level exclusions in total, listed in `AUDIT` `M253` - so the
      remaining question is not a field but the records **as a set**, and the instrument it needs is a minimal
      stream grown one record at a time inside `cl.exe`'s own object.

      **Not pursued** (`M254`), which is a stronger statement than "parked": nine experiments have not found why
      `link.exe` rejects the records, and the one capability this milestone can verify end to end - the line table -
      is shipped and now **gated by a test that links an object with `link.exe` and reads the PDB back**
      (`crates/xcc/tests/codeview.rs`). Two things would reopen it, and both are named rather than hoped for: a
      minimal-stream instrument (grow a stream one record at a time inside `cl.exe`'s own object, half a day, every
      step starting clean), or a person with Visual Studio saying whether the PDB is usable despite the warning.
      The evidence and every exclusion are in `AUDIT` `M246`-`M253`.
- [ ] **A3** `.debug$T`: the structured types, `LF_PROCEDURE`, `LF_ARGLIST`, `LF_STRUCTURE`, `LF_POINTER`, with
      forward references where a type refers to itself. **Not pursued with `A2`, and no longer a prerequisite for it**:
      the type stream was the stated reason `A2` came second, and `M251` measured that a valid type stream does not
      make `link.exe` accept our symbols.
      Gate: `llvm-pdbutil dump --obj --types` on our object and on `clang-cl /Z7`'s object agree on the *records we
      claim to support*, and `link /DEBUG` builds a PDB that `llvm-pdbutil pdb2yaml` reads end to end.
- [x] **A4** **Measured 2026-12-01**, sqlite3.c, `cl -Z7 -c` against `xcc -g -c`:

      | | `cl /Z7` | `xcc -g` |
      |---|---|---|
      | object | 3 482 027 | 4 589 182 |
      | line information | `.debug$S` 1 178 808 (lines **and** symbols) | `.debug_line` 796 521 |
      | type information | `.debug$T` 251 264 | `.debug_info` 323 535 + `.debug_abbrev` 92 |
      | location lists | inside `.debug$S` | `.debug_loclists` 213 485 |
      | debug total | 1 430 072 = **41.1%** of the object | 1 333 633 = **29.1%** |

      Three facts worth keeping: **CodeView in the object is no smaller than DWARF** (1.43 MB against 1.33 MB), so the
      PDB's advantage is that it is written once for a whole link rather than once per object. **`/Zi` and `/Z7`
      differ in where the types live** - `/Zi` put `.debug$T` at 72 bytes and the types in `vc140.pdb`, `/Z7` put
      251 264 bytes in the object - so an object-level comparison of type information is only meaningful with
      `/Z7`. And **the DWARF side has grown**: this measurement is 1 333 633 bytes where `M228` recorded 977 468,
      because `.debug_loclists` (213 485) and parameter DIEs arrived since. The README said 23%; it is 29%.

**A is worth doing on its own**: it makes xcc output debuggable in WinDbg/VS wherever `link.exe` exists, with no
MSF code at all, and it *creates the target* Phase B must match - a PDB whose every stream can be dumped and
diffed, instead of a format specification read once and misremembered.

### Phase B - the MSF writer, in the order that keeps every step verifiable

Each step ends at a PDB that `pdb2yaml` reads end to end and whose YAML matches the reference's for the streams
that step writes - **and at a corrupted copy that it refuses**, because a reader that shrugs at garbage cannot tell
a good file from a bad one. That gate is why the phases are in this order rather than "write the container last".

- [ ] **B1** MSF container: 4096-byte pages, superblock (magic `Microsoft C/C++ MSF 7.00`, block size, free-block
      map block, number of blocks, directory byte count, block map address), FPM1/FPM2 bitmaps, stream directory
      with sizes.
      Gate: a PDB with one stream dumps with the block size and stream count we wrote, and `pdb2yaml` reads it;
      growing that stream past one page still does.
- [ ] **B2** TPI stream: header (`Version 20040203`), type records with hashing, dedup, `TypeIndex` allocation,
      forward references resolved in a second pass.
      Gate: `llvm-pdbutil dump --types` round-trips our records, and `pdb2yaml` on our PDB matches the reference's
      type stream modulo the types we do not emit; the type hash of a known record matches the one LLVM computes
      for the same input (this is the only step where a *hash* must agree, not just a shape).
- [ ] **B3** DBI stream: module list, section contributions, the four optional substreams, per-module symbol
      streams holding the same records A2 emitted plus cross-scope imports.
      Gate: `llvm-pdbutil dump --modules --symbols` shows the tree, `pdb2yaml` reads it, and a breakpoint set by
      *line* resolves in WinDbg.
- [ ] **B4** The **publics** stream (the name hash that makes WinDbg's `x sqlite3_open` answer) and the **GSI**
      stream (the same index over the module symbols the DBI stream carries - two streams, not one job).
      Gate: `llvm-pdbutil dump --globals --publics` lists our symbols and WinDbg's `x` finds one.
- [ ] **B5** `/names` stream and string table; `S_OBJNAME` for each object.
      Gate: `llvm-pdbutil dump --string-table` prints what we put in.
- [ ] **B6** PE wiring: `.debug` section with the `RSDS` record (signature, **GUID derived from a hash of the
      inputs**, age 1, PDB path), the `IMAGE_DIRECTORY_ENTRY_DEBUG` entry, and `IMAGE_FILE_DEBUG_STRIPPED` only
      when it is stripped.
      Gate: `link.exe` is not involved and Visual Studio / WinDbg still loads the image and shows source.
- [ ] **B7** The ratchet: rebuilding the same source twice produces **byte-identical** PDBs, and the PDB size is
      within the multiple of A4's reference that the measurement sets.

### Phase C - only if a consumer without COM is wanted

- [ ] **C0** A reader for the same layout, so a shell can debug xcc output without `dbgeng.dll` or `msdia140.dll`.
      Gate: it reads **LLVM's** PDB and **Microsoft's** PDB for the same program and prints the same variables -
      two writers, one reader, which is the strongest available check that the format was understood rather than
      matched.

### What this is not

`/Zi` (incremental PDBs), `/GL` (LTCG), `/DEBUG:FASTLINK`, `/DEBUG:GHASH`, indexed/source-server PDBs, inlinee
line records and column info. Each needs a mechanism this compiler does not have, and none is reached by any
measurement above.

**Not in scope, and named so it is not re-litigated**: an optimiser at level 2 (the size is 2.939x
`clang -O2`'s, measured over 446 programs, and the runtime is mixed), SIMD, inlining, the four Cranelift gaps at levels 0/1, and the
diagnostic-quality work - each is a demand that has not been measured.
