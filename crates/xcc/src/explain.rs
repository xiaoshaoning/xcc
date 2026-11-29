//! `--explain`: what one compilation made of each function, and why.
//!
//! Two views of the same function, in the order the compiler made them. First the `cir`
//! instructions - what the C said, after the promotions, decays and conversions that C's rules
//! imply - each under the source line it came from, so an instruction whose reason is not obvious
//! can be read next to the expression that asked for it. Then what the back end made of it, and
//! *that* half differs by level, because the two back ends keep different facts:
//!
//! - levels 0 and 1 print Cranelift's own function text, where its virtual registers appear -
//!   `v3 = iadd v1, v2` is the answer to "which registers were used";
//! - level 2 prints this back end's machine operations, each under the line that asked for it. They
//!   still name the `VReg`s the lowering made - allocation comes after - so what level 2 adds is not
//!   a register name but a **line per operation**, which Cranelift's text cannot give.
//!
//! The two are not paired line by line, and that is honest: one C instruction becomes zero, one or
//! several machine instructions (a constant folds away, a call becomes a load and a call), and
//! pretending otherwise would need a mapping the back end does not keep. The order is the same on
//! both sides, which is enough to read them together.

use std::fmt::Write;

use crate::back::Explained;
use crate::source::SourceFile;

/// Write the explanation of every function in `explained`.
pub(crate) fn render(explained: &[Explained], files: &[SourceFile]) -> String {
    let mut out = String::new();
    for (index, function) in explained.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let _ = writeln!(out, "function {}", function.name);
        if function.cir.is_empty() {
            let _ = writeln!(out, "  (no instructions)");
        }
        // The source line is printed once per run of instructions from it: a return statement
        // emits several, and repeating the line four times hides the shape instead of showing it.
        let mut shown: Option<u32> = None;
        for (span, instruction) in &function.cir {
            if let Some(line) = line_of(*span, files) {
                if shown != Some(line) {
                    if let Some(text) = files.first().and_then(|file| file.line(line)) {
                        let _ = writeln!(out, "{line:>6} | {text}");
                    }
                    shown = Some(line);
                }
            }
            let _ = writeln!(out, "       |   {instruction}");
        }
        // **The operations this compiler emitted, under the same lines.** Level 2 keeps one span per
        // operation, so this half resolves exactly as the `cir` half does - the line table and this
        // listing are the same fact read two ways.
        if !function.machine.is_empty() {
            // **`before the encoder's moves`**, because that is what is being shown: the lowering's
            // operations with the registers the allocator chose, and the encoder then moves call
            // arguments into `rcx`, `rdx`, `r8`, `r9` and results into `rax`. A listing that said
            // only `lowered:` shows `printf`'s first argument in `%rbx` and reads as a bug.
            let _ = writeln!(
                out,
                "  lowered (before the encoder's argument and result moves):"
            );
            let mut shown: Option<u32> = None;
            for (span, operation) in &function.machine {
                if let Some(line) = line_of(*span, files) {
                    if shown != Some(line) {
                        if let Some(text) = files.first().and_then(|file| file.line(line)) {
                            let _ = writeln!(out, "{line:>6} | {text}");
                        }
                        shown = Some(line);
                    }
                }
                let _ = writeln!(out, "       |   {operation}");
            }
        }
        // **Cranelift's own text at levels 0 and 1**, which is a listing without per-line spans: it
        // says which registers it chose, and there is no line to put a register next to.
        if !function.listing.is_empty() {
            let _ = writeln!(out, "  cranelift:");
            for line in function.listing.lines() {
                let _ = writeln!(out, "    {line}");
            }
        }
    }
    out
}

/// The line a span starts on, when the span is a real one in the unit's own file.
///
/// A `Span` is an offset and a length, without the file it is an offset into: the translation
/// unit's own source is the file every instruction of a one-file compile came from, and until the
/// span carries a file (M8, when headers make the question real) an offset past the end of it is
/// an instruction listed without a line rather than one shown against the wrong line.
fn line_of(span: crate::diag::Span, files: &[SourceFile]) -> Option<u32> {
    let file = files.first()?;
    if span.start as usize > file.len() {
        return None;
    }
    Some(file.position(span.start).line)
}

#[cfg(test)]
mod tests {
    use crate::options::Options;

    fn explanation(source: &str) -> String {
        // **Level 0, and the test says so.** The listing is Cranelift's - it names virtual registers
        // and Cranelift's own instruction forms - so a level that does not go through Cranelift has
        // nothing to explain, and this test is about the *format* the explanation prints in.
        let options = Options {
            opt_level: 0,
            ..Options::default()
        };
        let mut compiler = crate::compile::Compile::new(options);
        compiler
            .explain("t.c", source)
            .expect("the explanation of a program that compiles")
    }

    /// **Level 2 explains too**, and says `lowered:` rather than `cranelift:` - a mode that refused
    /// the default level was unusable, and one that printed the wrong back end's name would be
    /// worse. The operations come with the line that asked for each, because that back end keeps one
    /// span per operation.
    #[test]
    fn the_other_back_end_is_explained_with_its_own_name() {
        let options = Options {
            opt_level: 2,
            ..Options::default()
        };
        let mut compiler = crate::compile::Compile::new(options);
        let text = compiler
            .explain(
                "t.c",
                "int main(void) { int a = 2; int b = 3; return a + b; }",
            )
            .expect("level 2 explains its own code");
        assert!(text.contains("lowered (before the encoder"), "{text}");
        // A physical register, not the lowering's `VReg(n)`: that is the whole point of showing the
        // listing after allocation.
        assert!(text.contains("%r"), "no register was named: {text}");
        assert!(
            !text.contains("VReg("),
            "an unallocated value was printed: {text}"
        );
        assert!(
            !text.contains("cranelift:"),
            "the wrong back end is named: {text}"
        );
        assert!(text.contains("1 | int main(void)"), "{text}");
    }

    #[test]
    fn each_instruction_sits_under_the_line_it_came_from() {
        let text = explanation(
            "int add(int a, int b) {\n\
             \x20   return a + b;\n\
             }\n",
        );
        // The function, the source line, its instruction, and the registers the back end chose.
        assert!(text.contains("function add"), "{text}");
        assert!(text.contains("     2 |     return a + b;"), "{text}");
        // The parameters are values already: mem2reg took the slots and their loads away, so the
        // addition is of `v0` and `v1` rather than of two loads (M10).
        assert!(text.contains("add int v0, v1"), "{text}");
        assert!(!text.contains("slot"), "{text}");
        assert!(text.contains("  cranelift:"), "{text}");
        assert!(text.contains("iadd"), "{text}");
    }

    #[test]
    fn a_line_that_emits_several_instructions_is_printed_once() {
        // `s = a * b + c;` is a multiply, an add and a store, all from one line.
        let text = explanation(
            "int f(int a, int b, int c) {\n\
             \x20   int s;\n\
             \x20   s = a * b + c;\n\
             \x20   return s;\n\
             }\n",
        );
        // Two instructions on one line: printed once. (`return s;` is a line that emits nothing
        // once `s` is a value, which is why it is not what this test counts.)
        assert_eq!(text.matches("s = a * b + c;").count(), 1, "{text}");
        assert!(text.contains("mul int"), "{text}");
        assert!(text.contains("add int"), "{text}");
        // `s` is stored once and read after, so it is a value: no slot, no load, no store.
        for gone in ["slot", "load", "store"] {
            assert!(!text.contains(gone), "{gone} survived: {text}");
        }
    }

    #[test]
    fn what_a_promotion_added_is_visible_as_an_instruction() {
        // `char + char` is an `int` addition: the conversion is an instruction of its own, and
        // this is the feature's whole reason - it is what the C rules added to a plain `+`.
        let text = explanation(
            "int f(char a, char b) {\n\
             \x20   return a + b;\n\
             }\n",
        );
        assert!(text.contains("sext char to int"), "{text}");
        assert!(text.contains("add int"), "{text}");
        // And what the back end made of each: the C-level sign extension is one instruction.
        assert!(text.contains("sextend.i32"), "{text}");
    }
}
