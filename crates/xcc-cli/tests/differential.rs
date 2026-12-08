//! The M6 acceptance item: the corpus compiled *and run*, xcc against `clang -O0` - and, since
//! M10, xcc's two lowerings against each other as well.
//!
//! This is the gate that asks what a program *does*, not what a compiler says about it. Every
//! corpus program is run as a process three ways - `xcc --run --opt-level=0 file.c`,
//! `xcc --run --opt-level=1 file.c`, and `clang -O0` with its executable - and every pair of the
//! three must agree on the exit status and on stdout. Comparing only each lowering with clang
//! would miss the case M10 exists for: two lowerings that agree with each other and disagree with
//! C. A program one level compiles and the other refuses is a difference too.
//!
//! Everything is a subprocess, so a crash in one program is a result for that program and not the
//! end of the run, and a hang is killed after a few seconds and reported as a difference.
//!
//! What is left out, and why: a *refusal* is not a behavioural difference - it is a recorded gap,
//! counted and printed here, and a program is counted as refused if any of the three answers with
//! one. That now includes a case worth naming: a floating-point argument to a variadic function is
//! compiled by level 2 and refused by levels 0 and 1, so its pair has one answer and one gap and it
//! belongs in the refused copy rather than in the agreed one. The back end's own ratchet
//! (`tests/x64.rs`) is where those programs are compared with `clang` instead. Both compilers read
//! the same headers (`-nostdinc` and the ones xcc ships), so an `#include` compares like anything
//! else. A program `clang` itself cannot build is skipped: the corpus holds programs that are
//! deliberately not C99, and this test is about the ones both compilers claim.
//!
//! The count is printed even when the test passes, so a shrinking subset is visible.
//!
//! **Windows only.** The program is compiled by xcc and run in-process (`--run`), and by clang
//! and run as an executable; both halves need this machine's C runtime, and the JIT calls its
//! symbols directly.
#![cfg(target_os = "windows")]

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long one program may run. Programs in the corpus finish in microseconds; this is the
/// difference between "slow" and "does not terminate".
const TIME_LIMIT: Duration = Duration::from_secs(10);

/// Files that have to disagree, and the reason. Every entry is a reason, never a count (the
/// preprocessor gate's rule). Empty: everything in the subset agrees.
const EXPECTED_MISMATCHES: &[(&str, &str)] = &[];

/// How many programs ran when this was last measured. A ratchet: it goes up when a gap closes
/// (headers, `printf`) and never down, because a drop means something that used to run is now
/// refused, which is the regression this test exists to catch.
const PROGRAMS_THAT_RAN: usize = 412;

/// How many programs xcc refused and `clang` built, when this was last measured. A ratchet in the
/// other direction: the gap may shrink, and never grow. Which programs they are, and why each is
/// refused, is `crates/xcc/tests/parse.rs`'s table - this only counts them.
const AT_MOST_REFUSED: usize = 8;

/// How the subset split.
#[derive(Default)]
struct Counts {
    /// Programs both compilers built and ran.
    ran: usize,
    /// Programs xcc would not compile *and* `clang` would: a recorded gap of ours, not a
    /// difference. A program neither would build is `skipped`.
    refused: usize,
    /// Programs outside the subset: `clang` will not build them, with or without our headers.
    skipped: usize,
    /// Programs that ran out of time in *both* compilers: the machine was busy, or the program
    /// does not terminate under either. Counted apart so a loaded machine cannot fail the ratchet,
    /// and printed, so a silent rise is visible.
    timed_out: usize,
}

/// What running a program came to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    /// It exited with this status.
    Exited(i32),
    /// It died with this Windows exception code (`ud2`, a bad address, a stack overflow).
    Crashed(u32),
    /// It was still running when the time limit came.
    Hung,
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Outcome::Exited(status) => write!(out, "exit {status}"),
            Outcome::Crashed(code) => write!(out, "crash {code:#x}"),
            Outcome::Hung => write!(out, "hung"),
        }
    }
}

/// A process's outcome, from its status: on Windows an abnormal end is an `NTSTATUS`, which is
/// above every normal exit code, and `code()` hands it over as one.
fn outcome(status: ExitStatus) -> Outcome {
    match status.code() {
        Some(code) if (code as u32) < 0xC000_0000 => Outcome::Exited(code),
        Some(code) => Outcome::Crashed(code as u32),
        None => Outcome::Crashed(0),
    }
}

/// Run `command`, waiting at most [`TIME_LIMIT`], and give its outcome and its output.
///
/// The pipes are drained by threads *while* the program runs: a program that writes more than
/// a pipe buffer would block on its own output, miss the time limit, and be reported as a hang.
fn run(mut command: Command) -> (Outcome, Vec<u8>, Vec<u8>) {
    let started = Instant::now();
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the program to run");
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());
    let outcome = loop {
        match child.try_wait() {
            Ok(Some(status)) => break outcome(status),
            Ok(None) if started.elapsed() > TIME_LIMIT => break Outcome::Hung,
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
            Err(error) => panic!("waiting for a program: {error}"),
        }
    };
    if outcome == Outcome::Hung {
        let _ = child.kill();
    }
    let _ = child.wait();
    (outcome, collect(out), collect(err))
}

/// Read one of the child's pipes to its end on a thread of its own.
fn drain<P: std::io::Read + Send + 'static>(pipe: Option<P>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buffer = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = std::io::Read::read_to_end(&mut pipe, &mut buffer);
        }
        buffer
    })
}

fn collect(reader: std::thread::JoinHandle<Vec<u8>>) -> Vec<u8> {
    reader.join().unwrap_or_default()
}

fn corpus() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/corpus")
}

/// The headers xcc ships: what a corpus program's `#include` resolves to for both compilers.
fn headers() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../xcc/include")
}

fn clang_exists() -> bool {
    Command::new("clang")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Run one side, and once more if it timed out: a program that hung while the machine was running
/// forty of them at once is a measurement about the machine, and a real hang hangs twice. Two
/// clean runs and one full of false timeouts is exactly the flakiness this avoids.
fn again_if_hung<T>(mut attempt: impl FnMut() -> Option<(Outcome, T)>) -> Option<(Outcome, T)> {
    let first = attempt()?;
    if first.0 != Outcome::Hung {
        return Some(first);
    }
    attempt()
}

/// The program compiled by xcc at `opt_level` and run in process, or `None` when xcc refused it -
/// which is how a refusal is told from a program that exits: the refusal is a diagnostic on stderr.
fn xcc_runs(source: &Path, opt_level: u8) -> Option<(Outcome, Vec<u8>)> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcc"));
    command
        .arg("--run")
        .arg(format!("--opt-level={opt_level}"))
        .arg(source);
    let (outcome, out, err) = run(command);
    if err.is_empty() {
        Some((outcome, out))
    } else {
        None
    }
}

/// The program compiled by `clang -O0` and run, or `None` when clang will not build it.
/// The executable `compiler -O0` builds and runs, or `None` when it will not build the program.
///
/// **One helper, two oracles.** `clang` and `gcc` want the same command line here - `-nostdinc` plus our
/// own headers, so that a program including one is the *same* program for both of them - and a second copy
/// of fourteen lines would be a second thing to keep in step (`M220`).
fn reference_runs(compiler: &str, source: &Path, exe: &Path) -> Option<(Outcome, Vec<u8>)> {
    let built = Command::new(compiler)
        .args(["-O0", "-std=c99", "-w", "-nostdinc", "-isystem"])
        .arg(headers())
        .arg("-o")
        .arg(exe)
        .arg(source)
        .output()
        .unwrap_or_else(|error| panic!("{compiler} to run: {error}"));
    if !built.status.success() {
        return None;
    }
    let mut command = Command::new(exe);
    command.stdin(Stdio::null());
    let (outcome, out, _) = run(command);
    Some((outcome, out))
}

fn clang_runs(source: &Path, exe: &Path) -> Option<(Outcome, Vec<u8>)> {
    reference_runs("clang", source, exe)
}

/// The executable **this compiler links** and runs, or `None` when it refuses the program.
///
/// **Not `--run`**, which is what the clang gate uses: `--run` resolves the C runtime's names from the
/// libraries on the machine and takes the first that answers, which is `msvcrt.dll`'s `printf`; a linked
/// image uses this project's own CRT front end over `ucrtbase.dll`. The two print `%e` differently - three
/// exponent digits against two - so a program can behave one way in process and another as a program. That
/// is a real difference, and this gate measures the one a user ships (`M220`).
fn xcc_links(source: &Path, exe: &Path) -> Option<(Outcome, Vec<u8>)> {
    let built = Command::new(env!("CARGO_BIN_EXE_xcc"))
        .arg("--opt-level=2")
        .arg("-o")
        .arg(exe)
        .arg(source)
        .output()
        .expect("this compiler to run");
    if !built.status.success() {
        return None;
    }
    let mut command = Command::new(exe);
    command.stdin(Stdio::null());
    let (outcome, out, _) = run(command);
    Some((outcome, out))
}

/// **`gcc` is the second oracle**, and its absence is a failure for the same reason `clang`'s is: a test
/// that skips reports `ok` while comparing nothing.
///
/// Why a second one at all: every number in this repository is agreement with `clang`. A misreading of
/// the standard the two share would be invisible - the one program whose oracle is not `clang`
/// (`fixed_point`, `gcc` on Linux) is the exception that shows the shape of the hole. Here the same
/// corpus is run through `gcc -O0` and `xcc --opt-level=2` and the answers must match.
fn gcc_exists() -> bool {
    Command::new("gcc")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// How many corpus programs `gcc` and this compiler both build, measured: a corpus that stopped being
/// compared cannot report `ok`.
const SECOND_ORACLE_COMPARED: usize = 422;

#[test]
fn the_corpus_runs_like_a_second_oracle() {
    assert!(
        gcc_exists(),
        "the second-oracle gate compares this compiler with `gcc -O0`, and no `gcc` is on PATH: install          one, because a skip here reports ok while checking nothing"
    );
    let mut files: Vec<PathBuf> = std::fs::read_dir(corpus())
        .expect("the corpus is in the repository")
        .map(|entry| entry.expect("an entry").path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "c"))
        .collect();
    files.sort();
    let workers = std::thread::available_parallelism().map_or(4, |count| count.get());
    let next = AtomicUsize::new(0);
    let agreed = AtomicUsize::new(0);
    let compared = AtomicUsize::new(0);
    let mismatched: Mutex<Vec<String>> = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for worker in 0..workers {
            let (files, next, agreed, compared, mismatched) =
                (&files, &next, &agreed, &compared, &mismatched);
            scope.spawn(move || {
                let exe = std::env::temp_dir().join(format!(
                    "xcc-second-oracle-{}-{worker}.exe",
                    std::process::id()
                ));
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(path) = files.get(index) else {
                        break;
                    };
                    let name = path
                        .file_name()
                        .expect("a file name")
                        .to_string_lossy()
                        .into_owned();
                    let ours = again_if_hung(|| xcc_links(path, &exe));
                    let theirs = again_if_hung(|| reference_runs("gcc", path, &exe));
                    let _ = std::fs::remove_file(&exe);
                    let (Some(ours), Some(theirs_val)) = (ours, theirs) else {
                        continue; // one of them will not build it: the corpus holds non-C99 programs
                    };
                    compared.fetch_add(1, Ordering::Relaxed);
                    if ours == theirs_val {
                        agreed.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    mismatched.lock().expect("the mismatches").push(format!(
                        "{name}: xcc {} {:?}, gcc {} {:?}",
                        ours.0,
                        String::from_utf8_lossy(&ours.1),
                        theirs_val.0,
                        String::from_utf8_lossy(&theirs_val.1)
                    ));
                }
            });
        }
    });
    let agreed = agreed.load(Ordering::Relaxed);
    let compared = compared.load(Ordering::Relaxed);
    let mut mismatched = mismatched.into_inner().expect("the mismatches");
    mismatched.sort();
    eprintln!("second oracle: {agreed} of {compared} agree with gcc -O0");
    assert!(
        mismatched.is_empty(),
        "the corpus behaves differently from gcc -O0:\n{}",
        mismatched.join("\n")
    );
    // A ratchet, because a corpus that stopped being compared would otherwise report `ok`: the same
    // hole this file's first gate was built to close.
    assert!(
        compared >= SECOND_ORACLE_COMPARED,
        "{compared} programs were compared with gcc, and {SECOND_ORACLE_COMPARED} used to be"
    );
}

#[test]
fn the_corpus_runs_like_clang() {
    // **`clang` is the oracle of this whole file, so its absence is a failure and not a skip.**
    // Returning here reported `ok` while comparing nothing at all - the shape of hole M145 found in
    // the SDK fixtures, one suite over. The ratchets below would catch a corpus that shrank, and they
    // cannot catch a corpus that was never looked at.
    assert!(
        clang_exists(),
        "the differential gate compares this compiler with `clang -O0`, and no `clang` is on PATH:          install one (it is a development requirement of this project), because a skip here reports          ok while checking nothing"
    );
    let mut files: Vec<PathBuf> = std::fs::read_dir(corpus())
        .expect("the corpus is in the repository")
        .map(|entry| entry.expect("an entry").path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "c"))
        .collect();
    files.sort();

    // One compilation and one executable per worker: `clang` is the slow half, and the corpus
    // takes minutes in one thread.
    let workers = std::thread::available_parallelism().map_or(4, |count| count.get());
    let next = AtomicUsize::new(0);
    let counts = Mutex::new(Counts::default());
    let refused: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let mismatched: Mutex<Vec<String>> = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for worker in 0..workers {
            let (files, next, counts, mismatched, refused) =
                (&files, &next, &counts, &mismatched, &refused);
            scope.spawn(move || {
                let exe = std::env::temp_dir().join(format!(
                    "xcc-differential-{}-{worker}.exe",
                    std::process::id()
                ));
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(path) = files.get(index) else {
                        break;
                    };
                    let name = path
                        .file_name()
                        .expect("a file name")
                        .to_string_lossy()
                        .into_owned();
                    // Both lowerings, because `--opt-level=1` is a path a host picks and the plan
                    // asks for a harness that compiles with both: one that disagrees with the
                    // other is a bug in whichever moved the code, whether or not clang notices.
                    let plain = again_if_hung(|| xcc_runs(path, 0));
                    let optimised = again_if_hung(|| xcc_runs(path, 1));
                    let theirs = again_if_hung(|| clang_runs(path, &exe));
                    let built_by_clang = theirs.is_some();
                    if plain.is_some() != optimised.is_some() {
                        mismatched.lock().expect("the mismatches").push(format!(
                            "{name}: xcc compiled it at {}, and not at {}",
                            if plain.is_some() { 0 } else { 1 },
                            if plain.is_some() { 1 } else { 0 }
                        ));
                        continue;
                    }
                    let (Some((ours, our_output)), Some((theirs, their_output))) = (plain, theirs)
                    else {
                        // One of them would not build it. Which one matters: a program `clang`
                        // cannot build is outside the subset - the corpus holds programs that are
                        // not C99 on purpose, and ones that need headers nobody has - while a
                        // program only *xcc* refuses is a gap of ours, and is counted as one.
                        // Asking both, not just xcc first, is what tells them apart.
                        if !built_by_clang {
                            counts.lock().expect("the counts").skipped += 1;
                        } else {
                            counts.lock().expect("the counts").refused += 1;
                            refused.lock().expect("the refusals").push(name.clone());
                        }
                        continue;
                    };
                    let (optimised, optimised_output) = optimised.expect("both compiled");
                    if ours == Outcome::Hung && theirs == Outcome::Hung {
                        // Neither finished, twice: not a disagreement about a value. A program
                        // that hangs in one and not the other is still a mismatch below.
                        counts.lock().expect("the counts").timed_out += 1;
                        continue;
                    }
                    counts.lock().expect("the counts").ran += 1;
                    let known = EXPECTED_MISMATCHES.iter().any(|(file, _)| *file == name);
                    // Three answers, and every pair of them must be the same one: the two
                    // lowerings, and the compiler this project is defined against.
                    let answers: [(&str, &Outcome, &Vec<u8>); 3] = [
                        ("opt-level=0", &ours, &our_output),
                        ("opt-level=1", &optimised, &optimised_output),
                        ("clang", &theirs, &their_output),
                    ];
                    if !known {
                        for left in 0..answers.len() {
                            for right in left + 1..answers.len() {
                                let (a_name, a_outcome, a_output) = answers[left];
                                let (b_name, b_outcome, b_output) = answers[right];
                                if a_outcome == b_outcome && a_output == b_output {
                                    continue;
                                }
                                let mut note =
                                    format!("{name}: {a_name} {a_outcome}, {b_name} {b_outcome}");
                                if a_output != b_output {
                                    note.push_str(&format!(
                                        ", output {:?} against {:?}",
                                        String::from_utf8_lossy(a_output),
                                        String::from_utf8_lossy(b_output)
                                    ));
                                }
                                mismatched.lock().expect("the mismatches").push(note);
                            }
                        }
                    }
                }
                let _ = std::fs::remove_file(&exe);
            });
        }
    });

    let counts = counts.lock().expect("the counts");
    let mut mismatched = mismatched.into_inner().expect("the mismatches");
    mismatched.sort();
    eprintln!(
        "differential: {} ran, {} refused, {} skipped, {} timed out, {} mismatched",
        counts.ran,
        counts.refused,
        counts.skipped,
        counts.timed_out,
        mismatched.len()
    );
    if !refused.lock().expect("the refusals").is_empty() {
        eprintln!(
            "differential: refused what clang builds: {}",
            refused.lock().expect("the refusals").join(", ")
        );
    }
    assert!(
        counts.refused <= AT_MOST_REFUSED,
        "{} programs are refused that clang builds, and {AT_MOST_REFUSED} used to be: something          refuses code it used to compile",
        counts.refused
    );
    assert!(
        counts.ran + counts.timed_out >= PROGRAMS_THAT_RAN,
        "{} programs ran (and {} timed out), and {PROGRAMS_THAT_RAN} used to: something refuses          code that ran",
        counts.ran,
        counts.timed_out
    );
    assert!(
        mismatched.is_empty(),
        "the corpus behaves differently from clang -O0:\n{}",
        mismatched.join("\n")
    );
}
