# Working notes for agents

## The antivirus deletes `target/release/xcc.exe`

**火绒 (Huorong) and Windows Defender treat this compiler's release binary as malicious and quarantine
it.** The build succeeds, then the file disappears - sometimes minutes later, sometimes mid-run. The
symptom is `FileNotFoundError: [WinError 2]` from a tool, or `No such file or directory` from a script
that worked a moment ago.

- `cargo test` binaries are **not** affected, because the test harness gets its own executable under
  `target/debug/deps/`.
- `target/debug/xcc.exe` is also left alone in practice; only the stripped release binary trips the
  heuristic.
- Restore the release binary with `cargo build --release -p xcc-cli`.
- When a measurement has to be reproducible for a while, ask the user to close 火绒 first. It has been
  observed once directly: a 300-program run of `crates/xcc/tools/random_programs.py` died with
  `FileNotFoundError` after about 40 programs because the release binary was gone. An earlier 120-program
  run produced no output at all, which is *consistent with* the same cause and was never confirmed - do not
  cite it as evidence.
- `crates/xcc/tools/random_programs.py` falls back to `target/debug/xcc.exe` for this reason and prints
  which compiler it chose. Any other tool that shells out to the binary should do the same.

**The library is the way around it**: `xcc::Compile` compiles in process, so a measurement can run
without the CLI at all - which is how the allocation ratchet survived the periods when the binary was
being eaten.

## The instruments in the compiler itself

Three counters live in the library, off in release builds, and each prints one table when its variable is set:

| variable | what it counts | where it is read |
|---|---|---|
| `XCC_COPIES` | every emitted register-to-register move, by reason | `M210` |
| `XCC_ADDRESS` | every memory address, folded or declined and why | `M217` |
| `XCC_LOCALS` | slots that reached the back end, named or temporary | `M225` |

**A counter that reads zero has to be shown reading non-zero once**, or it is the instrument's silence rather
than the compiler's answer - the same rule as a skip that cannot be told from a pass.

## The Windows debug-information tools, and the trap in `which link.exe`

M11.5 needs three tools that are **not on `PATH`**, and one that is on `PATH` under the same name:

- `llvm-pdbutil` (21.1.8) - `/c/msys64/ucrt64/bin/llvm-pdbutil.exe`. It dumps `.debug$S`/`.debug$T` from an object,
  dumps every stream of a PDB, and **`verify`** is the gate for anything we write.
- MSVC `link.exe` / `cl.exe` 14.44 -
  `C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Tools\MSVC\14.44.35207\bin\Hostx64\x64\`.
  Call them by absolute path.
- **`which link.exe` answers `/usr/bin/link.exe`, which is coreutils `link`.** It silently does nothing useful, so a
  probe that uses it reports a failure that has nothing to do with the input. This cost one measurement before it
  was noticed.

## Measured, not assumed

Numbers in `docs/AUDIT.md` are measurements with a rule behind them: an instrument lives in
`crates/xcc/tools/`, has a `--self-test` where it classifies, and can be re-run to give the same table.
If a milestone quotes a number, the tool that produced it is in the repository, or the milestone says it
is not.

## Every commit ends green

`cargo test` for the workspace, `cargo fmt --all`, and `cargo clippy --all-targets` with and without
`--features allocation-count`. Git identity is `xiaoshaoning <xiaoshaoning@foxmail.com>`.
