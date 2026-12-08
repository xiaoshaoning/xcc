//! **Line information a standard tool reads**: DWARF 4 `.debug_line`, with the smallest
//! `.debug_info`/`.debug_abbrev` a debugger needs to find it.
//!
//! `M11.1` of the plan. `.xccmap` (in `coff.rs`) already records an address for every source span -
//! that is this compiler's own format, and no debugger reads it - so what was missing was not the
//! mapping but its *publication*: `llvm-dwarfdump --debug-line` and `gdb` both read what is written
//! here, and the whole point of a debug section is that somebody else's tool can read it.
//!
//! **Not in scope, deliberately**: types and variables (`.debug_info` here is one compile unit with no
//! children), inlining records, discriminators, and CodeView. A debugger can step and set breakpoints
//! by file and line with this; it cannot show you a variable, and that is a separate milestone with a
//! separate interface.
//!
//! The line table is a **program**, not a table: DWARF stores rows as deltas from the previous row, so
//! the encoder keeps the last row in registers and emits the cheapest opcodes that reach the next one.
//! A wrong delta is a wrong line, which is why every opcode below writes to the accumulating state it
//! will be read against.

/// One row of the table: where an instruction is, and the source position that produced it.
pub(super) struct LineRow {
    /// Offset in `.text`, ascending across the table.
    pub address: u32,
    /// One-based line number.
    pub line: u32,
    /// Index into `files`.
    pub file: u16,
}

/// The three sections DWARF needs, in the order they are written: `.debug_abbrev`, `.debug_info`,
/// `.debug_line`.
pub(super) struct Sections {
    pub abbrev: Vec<u8>,
    pub info: Vec<u8>,
    pub line: Vec<u8>,
}

const DW_TAG_COMPILE_UNIT: u64 = 0x11;
/// `DW_AT_name`, `DW_AT_comp_dir`, `DW_AT_low_pc`, `DW_AT_high_pc`, `DW_AT_stmt_list`.
const AT_NAME: u64 = 0x03;
const AT_STMT_LIST: u64 = 0x10;
const AT_LOW_PC: u64 = 0x11;
const AT_HIGH_PC: u64 = 0x12;
/// `DW_FORM_string`, `DW_FORM_sec_offset`, `DW_FORM_addr`, `DW_FORM_data8`.
const FORM_STRING: u64 = 0x08;
const FORM_DATA8: u64 = 0x07;
const FORM_ADDR: u64 = 0x01;
const FORM_SEC_OFFSET: u64 = 0x17;

const DW_LNS_COPY: u8 = 1;
const DW_LNS_ADVANCE_PC: u8 = 2;
const DW_LNS_ADVANCE_LINE: u8 = 3;
const DW_LNS_SET_FILE: u8 = 4;
const DW_LNE_END_SEQUENCE: u8 = 1;

/// **The three sections for one image, from the spans it carries.**
///
/// The object writer and the linker both need this and neither should own it: the spans are the same shape in
/// both (`(offset in .text, span)`), the file table is the same `SourceFile`s, and this is the one place that
/// turns a byte offset into a line number - which is a fact only the file knows (`M221`).
pub(super) fn sections_for(
    files: &[crate::source::SourceFile],
    lines: &[(u32, crate::diag::Span)],
    low_pc: u32,
    high_pc: u32,
) -> Sections {
    // **A file appears once in the table**, however many includes reach it: the same header is read by
    // every unit, and `llvm-dwarfdump` warns about a duplicate name in a table that is indexed by number
    // anyway. So the names are deduplicated and the spans are remapped onto the new numbering.
    let mut names: Vec<String> = Vec::new();
    let mut remap: Vec<u16> = Vec::with_capacity(files.len());
    for file in files {
        let name = file.name();
        let at = match names.iter().position(|known| known == name) {
            Some(at) => at,
            None => {
                names.push(name.to_owned());
                names.len() - 1
            }
        };
        remap.push(at as u16);
    }
    let mut rows: Vec<LineRow> = Vec::new();
    for (offset, span) in lines {
        // A span of no length names no line: an operation the front end made up carries `Span::at(0)`, and a
        // row that says "somewhere, nowhere" is worse than none.
        if span.len == 0 {
            continue;
        }
        let Some(file) = files.get(usize::from(span.file)) else {
            continue;
        };
        rows.push(LineRow {
            address: *offset,
            line: file.position(span.start).line,
            file: remap[usize::from(span.file)],
        });
    }
    rows.sort_by_key(|row| row.address);
    let unit = files.first().map_or("", |file| file.name());
    sections(unit, &names, &rows, low_pc, high_pc)
}

/// Build the three sections for one compilation unit.
///
/// `unit_name` is the name the caller gave the translation unit and `lines` is ascending by address,
/// with `files` indexed by [`LineRow::file`]. `low_pc`/`high_pc` bound the unit's address range: a debugger
/// uses it to decide whether an address belongs to this unit at all.
pub(super) fn sections(
    unit_name: &str,
    files: &[String],
    lines: &[LineRow],
    low_pc: u32,
    high_pc: u32,
) -> Sections {
    Sections {
        abbrev: abbrev(),
        info: info(unit_name, low_pc, high_pc),
        line: line_program(files, lines, high_pc),
    }
}

/// One abbreviation: a compile unit with no children, four attributes.
///
/// The forms are the smallest that can hold each value: a string of its own rather than an offset into
/// `.debug_str` (no second section to keep in step), `data8` for the high address (DWARF 4 allows a
/// length there, which is what this is - the unit's size, not its end address).
///
/// **No `DW_AT_comp_dir`**: it would have to be the directory the compiler ran in, and this writer knows
/// file *names*. The first version passed `files.first()` - a file name in the directory's place - and a
/// debugger believes what it is told, so the unit resolved every relative name against a path that cannot
/// exist. Absent is right where wrong is possible.
fn abbrev() -> Vec<u8> {
    let mut bytes = Vec::new();
    varint(&mut bytes, 1); // abbreviation code 1
    varint(&mut bytes, DW_TAG_COMPILE_UNIT);
    bytes.push(0); // no children
    for (attribute, form) in [
        (AT_NAME, FORM_STRING),
        (AT_STMT_LIST, FORM_SEC_OFFSET),
        (AT_LOW_PC, FORM_ADDR),
        (AT_HIGH_PC, FORM_DATA8),
    ] {
        varint(&mut bytes, attribute);
        varint(&mut bytes, form);
    }
    varint(&mut bytes, 0); // no more attributes
    varint(&mut bytes, 0); // no more abbreviations
                           // **Padded to four bytes inside the section, not in the file.** An abbreviation table ends at its
                           // zero code, so trailing zeros are another empty table - legal, and ignored. `llvm-dwarfdump` treated
                           // a thirteen-byte `.debug_abbrev` whose raw size was not a multiple of four as `< EMPTY >` and then
                           // reported the compile unit's abbreviation offset as invalid, while `objdump` and `llvm-readobj`
                           // read the same thirteen bytes correctly.
    while bytes.len() % 4 != 0 {
        bytes.push(0);
    }
    bytes
}

/// The compile unit: a header, then the abbreviation code and its five values.
fn info(unit_name: &str, low_pc: u32, high_pc: u32) -> Vec<u8> {
    let mut body = Vec::new();
    varint(&mut body, 1); // the abbreviation above
    text(&mut body, unit_name);
    body.extend_from_slice(&0u32.to_le_bytes()); // `stmt_list`: offset 0 in `.debug_line`
    body.extend_from_slice(&u64::from(low_pc).to_le_bytes()); // `low_pc`
    body.extend_from_slice(&u64::from(high_pc - low_pc).to_le_bytes()); // `high_pc`, a length

    let mut bytes = Vec::new();
    // **The seven bytes of header that follow the length are inside it** (DWARF 2.2.2: the unit is the
    // length field plus what it counts). Writing `body.len()` there leaves the unit three bytes shorter
    // than its contents, and a reader finds a second unit made of the leftover text.
    let counted = body.len() + 2 + 4 + 1;
    bytes.extend_from_slice(&(counted as u32).to_le_bytes());
    bytes.extend_from_slice(&4u16.to_le_bytes()); // DWARF version 4
    bytes.extend_from_slice(&0u32.to_le_bytes()); // abbreviation table offset
    bytes.push(8); // address size
    bytes.extend_from_slice(&body);
    bytes
}

/// The line-number program: a header naming the files, then one row per address.
fn line_program(files: &[String], lines: &[LineRow], end: u32) -> Vec<u8> {
    // The six header bytes, then the operand lengths of the twelve standard opcodes: minimum
    // instruction length, maximum operations per instruction (DWARF 4), default `is_stmt`, line base,
    // line range, opcode base. A reader that disagrees about the last three decodes the same program
    // into different lines, which is why the test asserts them.
    let mut header = vec![1, 1, 1, (-5i8) as u8, 14, 13];
    header.extend_from_slice(&[0, 1, 1, 1, 1, 0, 0, 0, 1, 0, 0, 1]);
    header.push(0); // no include directories
    for file in files {
        text(&mut header, file);
        varint(&mut header, 0); // directory index
        varint(&mut header, 0); // modification time: unknown
        varint(&mut header, 0); // length: unknown
    }
    header.push(0); // end of the file table

    let mut program = Vec::new();
    // A row of zeros is a row no instruction has: `low_pc` is 0 and the first `advance_pc` reaches the
    // real address, which keeps the program honest without a special case for the first row.
    let mut address = 0u32;
    let mut line = 1u32;
    let mut file = 0u16;
    let mut previous: Option<(u32, u32, u16)> = None;
    for row in lines {
        // The encoder can emit two rows for one address - a line's first instruction and a later one -
        // and a repeated position says nothing the first did.
        if previous == Some((row.address, row.line, row.file)) {
            continue;
        }
        previous = Some((row.address, row.line, row.file));
        if row.file != file {
            program.push(DW_LNS_SET_FILE);
            varint(&mut program, u64::from(row.file) + 1);
            file = row.file;
        }
        if row.line != line {
            program.push(DW_LNS_ADVANCE_LINE);
            signed(&mut program, i64::from(row.line) - i64::from(line));
            line = row.line;
        }
        if row.address != address {
            program.push(DW_LNS_ADVANCE_PC);
            varint(&mut program, u64::from(row.address - address));
            address = row.address;
        }
        program.push(DW_LNS_COPY);
    }
    // The sequence has to end past the last row, or a debugger looks for a line beyond it and finds
    // the one it just left.
    if end > address {
        program.push(DW_LNS_ADVANCE_PC);
        varint(&mut program, u64::from(end - address));
    }
    program.extend_from_slice(&[0, 1, DW_LNE_END_SEQUENCE]);

    let mut bytes = Vec::new();
    let body_len = 2 + 4 + header.len() + program.len();
    bytes.extend_from_slice(&(body_len as u32).to_le_bytes());
    bytes.extend_from_slice(&4u16.to_le_bytes()); // DWARF version 4
    bytes.extend_from_slice(&(header.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&header);
    bytes.extend_from_slice(&program);
    bytes
}

fn text(bytes: &mut Vec<u8>, value: &str) {
    bytes.extend_from_slice(value.as_bytes());
    bytes.push(0);
}

fn varint(bytes: &mut Vec<u8>, value: u64) {
    let mut value = value;
    while value >= 0x80 {
        bytes.push((value as u8) | 0x80);
        value >>= 7;
    }
    bytes.push(value as u8);
}

/// LEB128 for a signed value: the sign bit has to stay in the last group, or a small negative number
/// reads as a large positive one.
fn signed(bytes: &mut Vec<u8>, value: i64) {
    let mut value = value;
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        let done = (value == 0 && byte & 0x40 == 0) || (value == -1 && byte & 0x40 != 0);
        bytes.push(if done { byte } else { byte | 0x80 });
        if done {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_delta_is_signed_and_a_pc_delta_is_not() {
        let mut bytes = Vec::new();
        signed(&mut bytes, -6);
        assert_eq!(bytes, vec![0x7a], "a small negative delta fits one byte");
        bytes.clear();
        signed(&mut bytes, 200);
        assert_eq!(bytes, vec![0xc8, 0x01]);
        bytes.clear();
        varint(&mut bytes, 300);
        assert_eq!(bytes, vec![0xac, 0x02]);
    }

    #[test]
    fn the_unit_length_is_the_bytes_that_follow_it() {
        // **The length field excludes itself** (DWARF 2.2.2), and a reader that disagrees reads the
        // padding after the unit as another unit. This asserts the arithmetic rather than the hex, and
        // then the two fields a debugger uses to place the unit in the code.
        let sections = sections("t.c", &["t.c".to_string()], &[], 0, 0x66);
        let info = &sections.info;
        let length = u32::from_le_bytes([info[0], info[1], info[2], info[3]]) as usize;
        assert_eq!(
            length + 4,
            info.len(),
            "the unit is its length and the four bytes that state it"
        );
        // Header: version, abbreviation offset, address size. Then the abbreviation code, the name
        // ("t.c" and its NUL), `stmt_list`, `low_pc`, `high_pc`.
        assert_eq!(&info[4..6], &[4, 0], "version 4");
        assert_eq!(&info[10..11], &[8], "address size");
        assert_eq!(&info[11..12], &[1], "abbreviation code 1");
        assert_eq!(&info[12..16], b"t.c\0");
        let stmt_list_at = 16;
        assert_eq!(&info[stmt_list_at..stmt_list_at + 4], &[0, 0, 0, 0]);
        let low_pc_at = stmt_list_at + 4;
        assert_eq!(&info[low_pc_at..low_pc_at + 8], &[0; 8]);
        let high_pc_at = low_pc_at + 8;
        assert_eq!(
            &info[high_pc_at..high_pc_at + 8],
            &0x66u64.to_le_bytes(),
            "the high address is the text's length, in its own field"
        );
        assert_eq!(high_pc_at + 8, info.len(), "and nothing follows it");
    }

    #[test]
    fn the_header_says_what_the_program_assumes() {
        // Everything below indexes into this header, and a reader that disagrees about `line_base`,
        // `line_range` or `opcode_base` decodes the same bytes into different lines - so the constants
        // are asserted, not just written.
        let sections = sections("t.c", &["t.c".to_string()], &[], 0, 0);
        let line = &sections.line;
        let header_len = u32::from_le_bytes([line[6], line[7], line[8], line[9]]) as usize;
        assert_eq!(u16::from_le_bytes([line[4], line[5]]), 4, "DWARF version");
        // Six header bytes, twelve operand lengths, one byte for "no include directories", then the
        // file table: `t.c` and its NUL, directory, time and length (four bytes), and the table's own
        // terminator.
        assert_eq!(
            header_len,
            6 + 12 + 1 + 4 + 3 + 1,
            "the file table is one name"
        );
        let header = &line[10..10 + header_len];
        assert_eq!(header[0], 1, "minimum instruction length");
        assert_eq!(header[2], 1, "default is_stmt");
        assert_eq!(header[3], (-5i8) as u8, "line base");
        assert_eq!(header[4], 14, "line range");
        assert_eq!(header[5], 13, "opcode base");
        assert_eq!(&header[6..18], &[0, 1, 1, 1, 1, 0, 0, 0, 1, 0, 0, 1]);
    }

    #[test]
    fn an_empty_table_still_ends_its_sequence() {
        let sections = sections("t.c", &["t.c".to_string()], &[], 0, 16);
        let line = &sections.line;
        let program = &line[line.len() - 5..];
        assert_eq!(
            program[0], DW_LNS_ADVANCE_PC,
            "advance to the end of the text"
        );
        assert_eq!(program[1], 16);
        assert_eq!(
            &program[2..],
            &[0, 1, DW_LNE_END_SEQUENCE],
            "then end the sequence: a zero opcode, its length, and the extended opcode itself"
        );
    }
}
