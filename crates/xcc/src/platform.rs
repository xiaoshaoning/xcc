//! Where this machine keeps the headers a compiler does not ship.
//!
//! The compiler reads nothing by itself: `Headers` wraps whatever `Includes` the *host* builds, and
//! the host is the layer that knows an installation's layout. This module is that knowledge, in one
//! place and free of policy - [`platform_directories`] answers "where might they be", and the caller
//! decides whether to look.

use std::path::PathBuf;

/// The directories a machine keeps its **platform** headers in - the C runtime's and the Windows
/// SDK's - in the order a search should try them.
///
/// A compiler that ships its own `<stdio.h>` still has to find `<windows.h>` and `<unistd.h>`
/// somewhere, and on Windows "somewhere" is one of four places. This is the one function that knows
/// them; the *host* decides whether to use it, because the compiler's rule is that it reads nothing
/// by itself - `Headers` wraps whatever `Includes` the host builds, and the command line's host is
/// `platform_directories()` after its `-I`s.
///
/// `INCLUDE` comes first: a build system that sets it means it, and that is MSVC's own convention.
/// Nothing here is cached or probed twice; the list is computed once per compile and the cost is a
/// handful of `is_file` calls on directories that are usually not there.
pub fn platform_directories() -> Vec<PathBuf> {
    let mut directories: Vec<PathBuf> = Vec::new();
    // A directory is a search path if it **is** a directory. It used to require `stdio.h`, as a cheap
    // "is this really a header directory" probe - and that silently dropped the two Windows SDK
    // directories that hold `windows.h` and nothing from the C runtime, so on a machine with Visual
    // Studio and no mingw the search found `ucrt` and stopped one directory short. The order below is
    // what decides preference; existence is all this has to ask.
    let mut add = |path: PathBuf| {
        if path.is_dir() && !directories.contains(&path) {
            directories.push(path);
        }
    };

    // MSVC's own convention, and the only one a build system can set: `INCLUDE=dir;dir;...`.
    if let Some(include) = std::env::var_os("INCLUDE") {
        for directory in std::env::split_paths(&include) {
            add(directory);
        }
    }

    // mingw-w64, which is what a machine with clang and no Visual Studio has. `ucrt64` first: it is
    // the one whose runtime this compiler links against.
    for candidate in ["C:/msys64/ucrt64/include", "C:/msys64/mingw64/include"] {
        add(PathBuf::from(candidate));
    }

    // **The Kits, not the toolset.** A general search lists mingw and the Kits; adding the MSVC
    // toolset to it produces a translation unit holding mingw's `_mingw.h` and Microsoft's
    // `vcruntime.h`, which both define `_CRT_STRINGIZE` and `__CRTDECL` differently - measured, four
    // "redefinition ... is different" errors on the first `windows.h` that tried it. The toolset is
    // in [`windows_sdk_directories`], which the SDK-only callers use and which never has mingw in it.
    for directory in windows_kits_directories() {
        add(directory);
    }

    directories
}

/// The Windows SDK's own directories - the *toolset's* headers and the Kits' three - and **nothing
/// else**.
///
/// Separate from [`platform_directories`] because the two answer different questions, and a test that
/// used the first was measuring a chimera: on a machine with mingw the search found mingw's
/// `process.h` before the SDK's, so the SDK fixtures compiled a mixture of two C runtimes here and the
/// real SDK on CI, where mingw is absent - and CI is where it broke. A caller that means "the
/// platform's own headers" asks for these; a compiler looking for `<unistd.h>` as well asks for
/// [`platform_directories`].
///
/// Order, again: the toolset first, because the Kits' headers include `vcruntime*.h`, which only the
/// toolset has; then the Kits, newest version first, `ucrt` (the C runtime), `shared` and `um` (the
/// API).
pub fn windows_sdk_directories() -> Vec<PathBuf> {
    let mut directories: Vec<PathBuf> = Vec::new();
    let mut add = |path: PathBuf| {
        if path.is_dir() && !directories.contains(&path) {
            directories.push(path);
        }
    };
    // **Both `Program Files` roots, because `Build Tools` installs into the `(x86)` one.** The
    // product `winget` installs - and the one a machine without the full IDE has - puts its toolset
    // under `Program Files (x86)`; a search that knew only `Program Files` read this compiler's
    // fallback `vcruntime.h` on exactly the machines most likely to have the SDK and no IDE. The
    // second root was once tried and reverted because Microsoft's `vcruntime.h` did not compile at
    // all; `__pragma` and `_CRT_PACKING` in the bridge `vadefs.h` are what made it compile, and the
    // root came back with them. (CI's runner appears to find *no* toolset at all - the
    // `--print-search-dirs` test reports which branch a machine is on - so this machine is the one
    // witness for the branch, and `tests/real.rs` asserts by *text* which `vcruntime.h` was read.)
    for root in [
        "C:/Program Files/Microsoft Visual Studio/2022",
        "C:/Program Files (x86)/Microsoft Visual Studio/2022",
    ] {
        let visual_studio = PathBuf::from(root);
        for edition in ["Community", "Professional", "Enterprise", "BuildTools"] {
            let toolsets = visual_studio.join(edition).join("VC/Tools/MSVC");
            let Ok(entries) = std::fs::read_dir(&toolsets) else {
                continue;
            };
            let mut versions: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
            versions.sort();
            versions.reverse();
            for version in versions {
                add(version.join("include"));
            }
        }
    }
    for directory in windows_kits_directories() {
        add(directory);
    }
    directories
}

/// The Windows Kits' three directories, newest version first, and **nothing else** - no toolset.
///
/// Separate from [`windows_sdk_directories`] because the two answer different questions: a machine
/// with a toolset reads Microsoft's `vcruntime.h` and never sees this compiler's fallback, while a
/// machine without one reads the fallback for every SDK header - and **both kinds exist among the
/// machines that test this compiler**: the developer machine has a `BuildTools` toolset under
/// `Program Files (x86)`, and CI's runner has no `Microsoft Visual Studio/2022` under either root
/// (measured, 2026-11-28). Asking for the Kits alone makes the fallback path a test on *both*, which
/// is what `a_fallback_header_carries_the_sdk_without_a_toolset` does.
pub fn windows_kits_directories() -> Vec<PathBuf> {
    let mut directories: Vec<PathBuf> = Vec::new();
    let kits = PathBuf::from("C:/Program Files (x86)/Windows Kits/10/Include");
    let Ok(entries) = std::fs::read_dir(&kits) else {
        return directories;
    };
    let mut versions: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    versions.sort();
    versions.reverse();
    for version in versions {
        for part in ["ucrt", "shared", "um"] {
            let path = version.join(part);
            if path.is_dir() && !directories.contains(&path) {
                directories.push(path);
            }
        }
    }
    directories
}

#[cfg(test)]
mod tests {
    use super::{platform_directories, windows_kits_directories};

    /// Whatever this machine has, the answer is directories that exist - and it is the same answer
    /// twice. *Which* of them exist is a fact about the machine, so it is not asserted: a test that
    /// requires an SDK is a test that fails on the machine that has none.
    ///
    /// It used to assert `stdio.h` in every one, which passed on this machine and would have hidden
    /// the bug it was written next to: the Windows SDK keeps `windows.h` in `um` and `shared`, which
    /// have no `stdio.h`, and those two were being dropped.
    /// Every directory the Windows SDK keeps `windows.h` in is in the search, not only the one that
    /// keeps the C runtime's headers.
    ///
    /// This is the bug the first version shipped: `add` accepted a path only if it held `stdio.h`, and
    /// `um` and `shared` hold `windows.h` and no `stdio.h` - so a machine with Visual Studio and no
    /// mingw found `ucrt` and stopped one directory short, and *nothing on this machine showed it*
    /// because mingw's own `windows.h` was found first. The assertion is a relationship, so it holds
    /// whether or not the Kits are installed.
    #[test]
    fn every_sdk_directory_that_holds_windows_h_is_searched() {
        // **Asked of the compiler, not spelled again.** This test used to build the Kits path by hand
        // and re-derive "the newest version that has `um/windows.h`" - a third copy of knowledge that
        // `windows_kits_directories` owns, and one that would have drifted the moment the function
        // learned about a new layout. What it asserts is a *relationship* between two answers of the
        // compiler, so it holds whether or not the Kits are installed.
        let kits = windows_kits_directories();
        if kits.is_empty() {
            eprintln!("no Windows Kits on this machine: the test is skipped");
            return;
        }
        let searched = platform_directories();
        for directory in kits {
            assert!(
                searched.contains(&directory),
                "{} holds headers and is not searched: {searched:?}",
                directory.display()
            );
        }
    }

    #[test]
    fn platform_directories_names_only_directories_that_exist_once_each() {
        let first = platform_directories();
        let again = platform_directories();
        assert_eq!(first, again, "the same question, the same answer");
        for directory in &first {
            assert!(
                directory.is_dir(),
                "{} was named and is not a directory",
                directory.display()
            );
            assert_eq!(
                first.iter().filter(|other| *other == directory).count(),
                1,
                "{} is named twice",
                directory.display()
            );
        }
    }
}
