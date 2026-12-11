//! **A1's gate**: an object this compiler writes, linked by Microsoft's own linker, carries our lines in the PDB.
//!
//! Until this file existed, every A1 claim lived in a transcript in `AUDIT` - `llvm-pdbutil dump -l` printing our
//! line table, `link.exe` accepting the object - and `M227`'s review had already said what that is worth: *a
//! transcript is not a gate*. The line subsection could break tomorrow and every suite in this repository would stay
//! green, because nothing linked an object with Microsoft's linker and read the PDB back.
//!
//! **The tools are not development requirements, and the two failures are not the same.** `link.exe` and
//! `llvm-pdbutil` need a Visual Studio install and an LLVM build; a machine without them cannot check CodeView, so
//! the test says `SKIPPED` and **prints why**, under the same rule as the SDK fixtures: absence skips, and a tool
//! that is present but answers wrongly **fails**. A skip that could be mistaken for a pass would buy the confidence
//! without the evidence.
#![cfg(target_os = "windows")]

use std::path::{Path, PathBuf};
use std::process::Command;

use xcc::{Compile, Options};

/// Where the Windows toolchain keeps its linker, when it is installed at all. Not on `PATH`, and `which link.exe`
/// answers coreutils `link` - see `AGENTS.md`.
const MSVC_LINK: &str = r"C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Tools\MSVC\14.44.35207\bin\Hostx64\x64\link.exe";
const PDBUTIL: &str = r"C:\msys64\ucrt64\bin\llvm-pdbutil.exe";

fn found(path: &str) -> Option<PathBuf> {
    Path::new(path).exists().then(|| PathBuf::from(path))
}

fn workdir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("xcc_codeview_{}_{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a temporary directory");
    dir
}

#[test]
fn microsofts_linker_puts_our_lines_in_a_pdb() {
    let (Some(link), Some(pdbutil)) = (found(MSVC_LINK), found(PDBUTIL)) else {
        // **A skip that says it is a skip.** The absence of a Visual Studio install is a fact about the machine,
        // not about the compiler, and the message names which tool was missing so a green suite is not read as
        // evidence for a feature that was never checked.
        println!(
            "SKIPPED: CodeView's end-to-end gate needs both `link.exe` and `llvm-pdbutil`; missing {}",
            if found(MSVC_LINK).is_none() {
                MSVC_LINK
            } else {
                PDBUTIL
            }
        );
        return;
    };

    let dir = workdir("lines");
    let source = "#include <stdio.h>\nstatic int sink(int y) { return y; }\nint f(int n)\n{\n    int x = n * 2;\n    sink(x);\n    return x;\n}\nint main(void) { return f(3); }\n";
    // **The gate asks for what it checks** (`M228`): without `debug_info` the object has no `.debug$S` and the
    // failure would read "the PDB has no lines" when the real answer is that `-g` was off.
    let options = Options {
        debug_info: true,
        ..Options::default()
    };
    let artifact = Compile::new(options)
        .compile("gate.c", source)
        .expect("the program compiles");
    let object = dir.join("gate.obj");
    std::fs::write(&object, artifact.bytes()).expect("the object is written");

    let pdb = dir.join("gate.pdb");
    let image = dir.join("gate.dll");
    let link_output = Command::new(&link)
        .args(["-nologo", "-DEBUG", "-DLL", "-NOENTRY", "-NODEFAULTLIB"])
        .arg(&object)
        .arg(format!("-OUT:{}", image.display()))
        .arg(format!("-PDB:{}", pdb.display()))
        .output()
        .expect("link.exe runs");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&link_output.stdout),
        String::from_utf8_lossy(&link_output.stderr)
    );
    // **The linker is the first reader, and its complaint is the answer**: `LNK4209` means the stream we wrote is
    // corrupt, and a test that only looked at the PDB would find nothing and blame the wrong milestone.
    assert!(
        !said.contains("LNK4209"),
        "link.exe called our `.debug$S` corrupt:\n{said}"
    );
    assert!(
        pdb.exists(),
        "link.exe did not produce a PDB, so nothing was read:\n{said}"
    );

    let dump = Command::new(&pdbutil)
        .args(["dump", "-l"])
        .arg(&pdb)
        .output()
        .expect("llvm-pdbutil runs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&dump.stdout),
        String::from_utf8_lossy(&dump.stderr)
    );
    // **The file, the checksum and the entries**: a name without entries would mean the linker copied the table
    // and no lines, and entries without a name would mean the reader could not attribute them.
    assert!(
        text.contains("gate.c"),
        "the PDB's line table does not name our source:\n{text}"
    );
    assert!(
        text.contains("line/addr entries = "),
        "the PDB has no line entries for our function:\n{text}"
    );
    assert!(
        !text.contains("line/addr entries = 0"),
        "the PDB names the file and carries no lines:\n{text}"
    );
    println!("A1's gate: link.exe accepted the object and the PDB carries our line table");
}
