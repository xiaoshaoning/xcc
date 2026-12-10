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
    /// The address, ascending across the table. **Sixty-four bits**: a PE's addresses are the loader's, and
    /// this image's preferred base is above what thirty-two can hold (`M224`).
    pub address: u64,
    /// One-based line number.
    pub line: u32,
    /// Index into `files`.
    pub file: u16,
}

/// The three sections DWARF needs, in the order they are written: `.debug_abbrev`, `.debug_info`,
/// `.debug_line`.
/// The three sections, **empty when debug information is off**: an absent section and a section holding an
/// empty compile unit look the same to a reader and differ to everything that counts bytes (`M228`).
#[derive(Default)]
pub(super) struct Sections {
    pub abbrev: Vec<u8>,
    pub info: Vec<u8>,
    pub line: Vec<u8>,
    /// `.debug_loc`: the location *lists* of the locals that were promoted to registers. A value in a register is
    /// the variable only while it is live, so it needs a range and not just an address (`M11.4c`).
    pub loc: Vec<u8>,
}

const DW_TAG_COMPILE_UNIT: u64 = 0x11;
const DW_TAG_BASE_TYPE: u64 = 0x24;
const DW_TAG_SUBPROGRAM: u64 = 0x2e;
/// A parameter of a subprogram, listed before the locals a debugger shows beside it (`M241`).
const DW_TAG_FORMAL_PARAMETER: u64 = 0x05;
const DW_TAG_VARIABLE: u64 = 0x34;
/// `DW_AT_name`, `DW_AT_stmt_list`, `DW_AT_low_pc`, `DW_AT_high_pc`, `DW_AT_location`, `DW_AT_type`,
/// `DW_AT_encoding`, `DW_AT_byte_size`, `DW_AT_external`.
const AT_NAME: u64 = 0x03;
const AT_STMT_LIST: u64 = 0x10;
const AT_LOW_PC: u64 = 0x11;
const AT_HIGH_PC: u64 = 0x12;
const AT_LOCATION: u64 = 0x02;
const AT_TYPE: u64 = 0x49;
const AT_ENCODING: u64 = 0x3e;
const AT_BYTE_SIZE: u64 = 0x0b;
const AT_EXTERNAL: u64 = 0x3f;
const AT_FRAME_BASE: u64 = 0x40;
/// `DW_FORM_string`, `DW_FORM_data8`, `DW_FORM_addr`, `DW_FORM_sec_offset`, `DW_FORM_exprloc`,
/// `DW_FORM_ref4`, `DW_FORM_data1`, `DW_FORM_flag_present`.
const FORM_STRING: u64 = 0x08;
const FORM_DATA8: u64 = 0x07;
const FORM_ADDR: u64 = 0x01;
const FORM_SEC_OFFSET: u64 = 0x17;
const FORM_EXPRLOC: u64 = 0x18;
const FORM_REF4: u64 = 0x13;
const FORM_DATA1: u64 = 0x0b;
const FORM_FLAG_PRESENT: u64 = 0x19;

/// `DW_OP_addr`: an operation whose operand is the object's address, which is how a global that lives in
/// `.data` is described for its whole life - no location list, no approximation (`M11.4a`).
const DW_OP_ADDR: u8 = 0x03;
/// `DW_OP_fbreg`: a signed offset from the frame base - how a local that stayed in the frame is described, for
/// its whole life, exactly (`M11.4b`).
const DW_OP_FBREG: u8 = 0x91;
/// `DW_OP_breg7`: `rsp` plus a signed operand, always zero here. **The frame base is `rsp` because that is what
/// the encoder addresses locals from** - `Op::LoadLocal` is `[rsp + body_base + offset]` - so a debug location
/// is the same arithmetic the code uses, with no second rule about where the frame begins that could drift.
const DW_OP_BREG7: u8 = 0x77;
/// `DW_OP_reg0` .. `DW_OP_reg31`: a value that is in a register. The register number is the low five bits of the
/// opcode, so `rax` is `DW_OP_reg0` and `r15` is `DW_OP_reg15`.
const DW_OP_REG0: u8 = 0x50;
/// `DW_UT_compile`: the unit type a version-5 header names before its address size.
const DW_UT_COMPILE: u8 = 0x01;
/// `DW_LLE_start_end` and `DW_LLE_end_of_list`: a location list entry bounded by two addresses, and its end.
///
/// **0x07, not 0x05**: `0x05` is `DW_LLE_default_location`, which takes only an expression - so a list written
/// with 0x05 and two addresses is read as an *empty default* and the addresses become the next entry's kinds. That
/// mistake made the constructed control pass while encoding nothing (`M236`).
const DW_LLE_START_END: u8 = 0x07;
const DW_LLE_END_OF_LIST: u8 = 0x00;

/// **The DWARF x86-64 register number for a register named by its x86-64 *encoding* number**, or `None` for a
/// register DWARF does not number as a general one.
///
/// They are two different numberings and the difference is not a curiosity: the encoding gives RSP=4, RBP=5,
/// RSI=6, RDI=7, while DWARF gives RSI=4, RDI=5, RBP=6, RSP=7, and swaps RCX and RDX. They agree for RAX, RBX and
/// R8-R15 - which is exactly why a test that used only RBX passed while every other register would have been
/// labelled with the wrong name (`M234` review).
pub(super) fn dwarf_register(encoding: u8) -> Option<u8> {
    Some(match encoding {
        0 => 0,             // rax
        1 => 2,             // rcx
        2 => 1,             // rdx
        3 => 3,             // rbx
        4 => 7,             // rsp
        5 => 6,             // rbp
        6 => 4,             // rsi
        7 => 5,             // rdi
        8..=15 => encoding, // r8-r15 keep their numbers
        _ => return None,
    })
}

/// `DW_ATE_*`: how a debugger should read a scalar's bytes.
pub(crate) const DW_ATE_ADDRESS: u8 = 0x01;
pub(crate) const DW_ATE_FLOAT: u8 = 0x04;
pub(crate) const DW_ATE_SIGNED: u8 = 0x05;
pub(crate) const DW_ATE_UNSIGNED: u8 = 0x07;

/// The encoding and byte width of a C type, or `None` for one an object cannot have.
///
/// **One answer for globals and locals both.** The same match had started in two places - the object describer
/// and the lowering - and two copies of the mapping from C's types to DWARF's encodings is knowledge that
/// drifts one entry at a time (`M11.4b`).
pub(crate) fn encoding_of(
    types: &crate::types::Types,
    ty: crate::types::TypeId,
) -> Option<(u8, u8)> {
    Some(match types.kind(ty) {
        crate::types::Type::Int { signed, bits } => (
            if *signed {
                DW_ATE_SIGNED
            } else {
                DW_ATE_UNSIGNED
            },
            bits / 8,
        ),
        crate::types::Type::Bool => (DW_ATE_UNSIGNED, 1),
        crate::types::Type::Pointer(_) => (DW_ATE_ADDRESS, 8),
        crate::types::Type::Float { bits } => (DW_ATE_FLOAT, bits / 8),
        _ => return None,
    })
}

/// A function, as a debugger sees it: its address range, and the locals that live in its frame.
///
/// **Only the locals that stayed in the frame.** A value `mem2reg` promoted lives in a register and moves,
/// which is a location *list*; those are not described here rather than described wrongly.
#[derive(Debug, Clone)]
pub(crate) struct FunctionDebug {
    pub name: String,
    pub low_pc: u64,
    pub high_pc: u64,
    pub locals: Vec<LocalVariable>,
    /// The locals `mem2reg` promoted, with the register the allocator gave them and the addresses their live
    /// range spans. Empty where a value has no range or no home, because a location list must not describe
    /// nothing (`M231` found that the allocator hands out homes for empty ranges too).
    pub promoted: Vec<PromotedVariable>,
    /// The named parameters, described the same way and for the same reason: each arrived in one value, so each
    /// has an ordinary location list rather than a slot (`M241`).
    pub parameters: Vec<PromotedVariable>,
}

/// **Where a promoted value's location list is true**: from the operation *after* the one that writes it, because a
/// breakpoint on the declaration's own line stops at the writing operation, before it has run (`M240`). `None` when
/// nothing remains after it - a one-operation life has no point where the value is both defined and not yet dead,
/// and then the variable is described with a type and no location at all.
pub(crate) fn location_range(
    (start, end): (usize, usize),
    address: impl Fn(usize) -> u64,
) -> Option<(u64, u64)> {
    // **Both ends move by one operation, and they move for the same reason**: a range in operations is bounded by
    // the *starts* of its first and last operation, while a range in addresses must be bounded by the end of the
    // defining operation and the end of the last one. Moving only the start made `int y = n * 3; return y + 1;`
    // report `y` as optimized out at its own use (`M240` review).
    (start < end).then(|| (address(start + 1), address(end + 1)))
}

/// **One entry where one entry will do**: adjacent stretches in the *same* register are one stretch, and a name
/// assigned twice in a row was being described by two entries saying the same thing - `RBX` from `0xefe9` to
/// `0xeffd` and again from `0xeffd` to `0xf015` (`M242`). A reader of a location list should not have to merge
/// entries to learn where a variable lives.
pub(crate) fn coalesced(mut locations: Vec<VariableLocation>) -> Vec<VariableLocation> {
    locations.sort_by_key(|location| (location.start, location.end));
    let mut merged: Vec<VariableLocation> = Vec::with_capacity(locations.len());
    for location in locations {
        match merged.last_mut() {
            // `<=` and not `<`: a value written and rewritten at the same address leaves an empty stretch between
            // the two, and that gap is not a place the variable was somewhere else.
            Some(previous)
                if previous.register == location.register && location.start <= previous.end =>
            {
                previous.end = previous.end.max(location.end);
            }
            _ => merged.push(location),
        }
    }
    merged
}

/// A local that lives in a register over a stretch of the function - one entry of a location list./// A local that lives in a register over a stretch of the function - one entry of a location list.
#[derive(Debug, Clone)]
pub(crate) struct PromotedVariable {
    pub name: String,
    pub type_label: String,
    pub size: u8,
    pub encoding: u8,
    /// **`None` means the value has no location, and the DIE is still written** - carrying a name and a type and
    /// no `DW_AT_location` at all, which is how `clang -O2` describes the same situation and what a debugger reads
    /// as "optimized out" (`M240` review 3). Skipping the DIE instead lost the type as well (`M238`).
    pub locations: Vec<VariableLocation>,
}

/// Where a promoted value is, and over which addresses - the two facts that make a location list entry, kept
/// together because either one without the other is not a location at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VariableLocation {
    /// The register, by the **x86-64 encoding number** this back end uses (`Reg(n)`); [`dwarf_register`] turns it
    /// into DWARF's own numbering, which is not the same one.
    pub register: u8,
    /// The addresses the range spans: `[start, end)`, both real code offsets.
    pub start: u64,
    pub end: u64,
}

/// One local: what to call it, how to print it, and where in the frame it sits.
#[derive(Debug, Clone)]
pub(crate) struct LocalVariable {
    pub name: String,
    pub type_label: String,
    pub size: u8,
    pub encoding: u8,
    /// The offset **from `rsp`**, which is what `DW_AT_frame_base = DW_OP_breg7(0)` declares and what the
    /// encoder already computes for `Op::LoadLocal`.
    pub frame_offset: i64,
}

/// A file-scope object a debugger can print: its name, the C type to show it as, and where it is.
///
/// The *address* is not here on purpose. An object file holds a section offset and a linked image holds an
/// address, and only the writer knows which it is building (`M11.4a`).
#[derive(Clone)]
pub(crate) struct GlobalVariable {
    pub name: String,
    /// `int`, `unsigned int`, `char *` - whatever the type table should spell.
    pub type_label: String,
    pub size: u8,
    /// `DW_ATE_signed`, `DW_ATE_unsigned`, `DW_ATE_float` or `DW_ATE_address`.
    pub encoding: u8,
    /// Where it sits **in `.data`**: a section offset in an object file, an image-relative address once
    /// linked. The writer adds its section's address and nothing else.
    pub offset: u32,
}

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
    names: &[String],
    rows: &[LineRow],
    low_pc: u64,
    high_pc: u64,
    globals: &[(&GlobalVariable, u64)],
    functions: &[FunctionDebug],
) -> Sections {
    let unit = names.first().map_or("", String::as_str);
    sections(unit, names, rows, low_pc, high_pc, globals, functions)
}

/// **The file table, deduplicated, and each file's index in it** - one answer shared by DWARF and CodeView, so a
/// file that appears once in the line table appears once in `.debug$S` as well.
pub(super) fn line_files(files: &[crate::source::SourceFile]) -> (Vec<String>, Vec<u16>) {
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
    (names, remap)
}

/// **One set of rows for both formats.** DWARF writes a line program and CodeView writes a line subsection, and
/// they must agree about which file each address belongs to - so the deduplication and the drop of zero-length
/// spans happen once, here (`M245`).
pub(super) fn line_rows(
    files: &[crate::source::SourceFile],
    lines: &[(u64, crate::diag::Span)],
) -> (Vec<String>, Vec<LineRow>) {
    let (names, remap) = line_files(files);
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
    (names, rows)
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
    low_pc: u64,
    high_pc: u64,
    globals: &[(&GlobalVariable, u64)],
    functions: &[FunctionDebug],
) -> Sections {
    let mut loc = Vec::new();
    // The section's header: unit length (filled below), version, address size, segment size, and **no offset
    // table** - the lists are addressed absolutely, which is what this reader accepts.
    loc.extend_from_slice(&0u32.to_le_bytes()); // the length, patched at the end
    loc.extend_from_slice(&5u16.to_le_bytes());
    loc.push(8); // address size
    loc.push(0); // segment selector size
    loc.extend_from_slice(&0u32.to_le_bytes()); // offset-entry count: none
    let mut sections = Sections {
        abbrev: abbrev(),
        info: info(unit_name, low_pc, high_pc, globals, functions, &mut loc),
        line: line_program(files, lines, high_pc),
        loc,
    };
    // The unit length counts everything after itself, as everywhere in DWARF.
    let length = (sections.loc.len() - 4) as u32;
    sections.loc[0..4].copy_from_slice(&length.to_le_bytes());
    sections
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
/// The abbreviation table: the compile unit, a scalar type, and an object.
fn abbrev() -> Vec<u8> {
    let mut bytes = Vec::new();
    // 1: the compile unit, which now has **children** - the types and the variables hang off it.
    declaration(
        &mut bytes,
        1,
        DW_TAG_COMPILE_UNIT,
        true,
        &[
            (AT_NAME, FORM_STRING),
            (AT_STMT_LIST, FORM_SEC_OFFSET),
            (AT_LOW_PC, FORM_ADDR),
            (AT_HIGH_PC, FORM_DATA8),
        ],
    );
    // 2: a scalar type. Its encoding is what tells a debugger whether to show a signed number, an unsigned
    // one, or an address - the difference between `-1` and `4294967295` for the same four bytes.
    declaration(
        &mut bytes,
        2,
        DW_TAG_BASE_TYPE,
        false,
        &[
            (AT_NAME, FORM_STRING),
            (AT_ENCODING, FORM_DATA1),
            (AT_BYTE_SIZE, FORM_DATA1),
        ],
    );
    // 3: an object. `DW_AT_location` is an expression - `DW_OP_addr` and eight bytes - and `DW_AT_type` a
    // reference to a type above, counted from the start of the unit.
    declaration(
        &mut bytes,
        3,
        DW_TAG_VARIABLE,
        false,
        &[
            (AT_NAME, FORM_STRING),
            (AT_TYPE, FORM_REF4),
            (AT_LOCATION, FORM_EXPRLOC),
            (AT_EXTERNAL, FORM_FLAG_PRESENT),
        ],
    );
    // 4: a function, with a frame base - so its locals can be described relative to it. The base is `rsp`
    // (`DW_OP_breg7`), which is the register the encoder already addresses locals from.
    declaration(
        &mut bytes,
        4,
        DW_TAG_SUBPROGRAM,
        true,
        &[
            (AT_NAME, FORM_STRING),
            (AT_LOW_PC, FORM_ADDR),
            (AT_HIGH_PC, FORM_DATA8),
            (AT_FRAME_BASE, FORM_EXPRLOC),
        ],
    );
    // 5: the same object with a location *list* - `DW_AT_location` is an offset into `.debug_loclists` rather than an
    // expression, which is what lets a value move between registers as the function runs.
    declaration(
        &mut bytes,
        5,
        DW_TAG_VARIABLE,
        false,
        &[
            (AT_NAME, FORM_STRING),
            (AT_TYPE, FORM_REF4),
            (AT_LOCATION, FORM_SEC_OFFSET),
        ],
    );
    // 6: **the variable that has no location**, and says so by not carrying `DW_AT_location`. An *empty location
    // list* looked like the same statement and is not: `gdb` reads it, reports `Symbol b is multi-location:` with
    // nothing after the colon, and then refuses `ptype b` - a variable that has a DIE and still cannot be named
    // (`M240` review 3).
    declaration(
        &mut bytes,
        6,
        DW_TAG_VARIABLE,
        false,
        &[(AT_NAME, FORM_STRING), (AT_TYPE, FORM_REF4)],
    );
    // 7 and 8: a **parameter**, which is the same pair of shapes under `DW_TAG_formal_parameter` - a debugger
    // lists them separately from the locals, and a source-level name that arrived in a register is not a variable
    // that was assigned (`M241`).
    declaration(
        &mut bytes,
        7,
        DW_TAG_FORMAL_PARAMETER,
        false,
        &[
            (AT_NAME, FORM_STRING),
            (AT_TYPE, FORM_REF4),
            (AT_LOCATION, FORM_SEC_OFFSET),
        ],
    );
    declaration(
        &mut bytes,
        8,
        DW_TAG_FORMAL_PARAMETER,
        false,
        &[(AT_NAME, FORM_STRING), (AT_TYPE, FORM_REF4)],
    );
    varint(&mut bytes, 0); // no more abbreviations
                           // **Padded to four bytes inside the section, not in the file.** An abbreviation table ends at its zero
                           // code, so trailing zeros are another empty table - legal, and ignored. `llvm-dwarfdump` treated a
                           // thirteen-byte `.debug_abbrev` whose raw size was not a multiple of four as `< EMPTY >` (`M221`).
    while bytes.len() % 4 != 0 {
        bytes.push(0);
    }
    bytes
}

/// One abbreviation declaration: its code, tag, whether it has children, and its `(attribute, form)` pairs.
fn declaration(
    bytes: &mut Vec<u8>,
    code: u64,
    tag: u64,
    children: bool,
    attributes: &[(u64, u64)],
) {
    varint(bytes, code);
    varint(bytes, tag);
    bytes.push(u8::from(children));
    for (attribute, form) in attributes {
        varint(bytes, *attribute);
        varint(bytes, *form);
    }
    // **A PAIR of zero bytes ends the attribute list** (DWARF 4, 7.3: "the attribute list is terminated by a
    // pair of zero bytes"), not one. A single zero is what a reader consumes as the *first half* of that pair,
    // so it takes the next declaration's code byte as the second half and every declaration after the first is
    // misread. One declaration appeared to work because the table's own terminator supplied the second zero by
    // accident - which is exactly what a table with one entry hides (`M11.4a`).
    varint(bytes, 0);
    varint(bytes, 0);
}

/// The compile unit: a header, then the abbreviation code and its five values.
/// The compile unit: a header, the unit's own DIE, then a type per distinct scalar and a variable per
/// object, and the null that ends a child list.
///
/// `globals` carries each object's address already added up by the writer - an object file's section offset
/// and a linked image's address are different numbers for the same object.
fn info(
    unit_name: &str,
    low_pc: u64,
    high_pc: u64,
    globals: &[(&GlobalVariable, u64)],
    functions: &[FunctionDebug],
    loc: &mut Vec<u8>,
) -> Vec<u8> {
    let mut body = Vec::new();
    varint(&mut body, 1); // the compile unit's own abbreviation
    text(&mut body, unit_name);
    body.extend_from_slice(&0u32.to_le_bytes()); // `stmt_list`: offset 0 in `.debug_line`
    body.extend_from_slice(&low_pc.to_le_bytes()); // `low_pc`
    body.extend_from_slice(&(high_pc - low_pc).to_le_bytes()); // `high_pc`, a length

    // The type table first: a debugger resolves `DW_AT_type` against the unit, so order does not matter,
    // but types before the things that use them is what every compiler writes and what a reader expects.
    // **Globals and locals share it** - one `DW_TAG_base_type` per distinct C type, however many objects have
    // that type (`M11.4b`).
    let mut types: Vec<(&str, u8, u8)> = Vec::new();
    for (global, _) in globals {
        if !types
            .iter()
            .any(|(label, _, _)| *label == global.type_label)
        {
            types.push((&global.type_label, global.encoding, global.size));
        }
    }
    for function in functions {
        // **Every described value needs a type entry, parameters included**: a DIE refers to the type table, and a
        // parameter whose type is missing would point past it (`M241`).
        let described = function
            .promoted
            .iter()
            .map(|local| (local, false))
            .chain(function.parameters.iter().map(|local| (local, true)));
        for (local, _) in described {
            if !types.iter().any(|(label, _, _)| *label == local.type_label) {
                types.push((&local.type_label, local.encoding, local.size));
            }
        }
        for local in &function.locals {
            if !types.iter().any(|(label, _, _)| *label == local.type_label) {
                types.push((&local.type_label, local.encoding, local.size));
            }
        }
    } // **`DW_AT_type` is an offset from the unit's start**, and a DIE's offset is where its abbreviation code
      // stands: eleven bytes of header, then everything the body already holds. So the offsets are recorded as
      // the body grows rather than computed from sizes that change.
      // The length, the version, **the unit type** (version 5 has one), the address size and the abbreviation
      // offset - twelve bytes, not the eleven a version-4 unit had, which is what made every `DW_AT_type` in this
      // unit one byte short after the header changed (`M236`).
    const HEADER: u32 = 12;
    let mut offset_of: Vec<u32> = Vec::new();
    for (label, encoding, size) in &types {
        offset_of.push(HEADER + body.len() as u32);
        varint(&mut body, 2);
        text(&mut body, label);
        body.push(*encoding);
        body.push(*size);
    }
    for (global, address) in globals {
        varint(&mut body, 3);
        text(&mut body, &global.name);
        let index = types
            .iter()
            .position(|(label, _, _)| *label == global.type_label)
            .expect("the type was collected above");
        body.extend_from_slice(&offset_of[index].to_le_bytes());
        // `DW_OP_addr` and the address, as an expression: a length byte, the operation, eight bytes.
        varint(&mut body, 9);
        body.push(DW_OP_ADDR);
        body.extend_from_slice(&address.to_le_bytes());
    }
    // **The functions, with their frame-resident locals inside them.** A local's location is
    // `DW_OP_fbreg(offset)` - an offset from `rsp`, the base the subprogram declares - and its type is a
    // reference to the same table the globals use.
    for function in functions {
        varint(&mut body, 4);
        text(&mut body, &function.name);
        body.extend_from_slice(&function.low_pc.to_le_bytes());
        body.extend_from_slice(&(function.high_pc - function.low_pc).to_le_bytes());
        // The frame base, as an expression: `DW_OP_breg7` and its zero operand.
        varint(&mut body, 2);
        body.push(DW_OP_BREG7);
        body.push(0);
        for local in &function.locals {
            varint(&mut body, 3);
            text(&mut body, &local.name);
            let index = types
                .iter()
                .position(|(label, _, _)| *label == local.type_label)
                .expect("the type was collected above");
            body.extend_from_slice(&offset_of[index].to_le_bytes());
            let mut expression = vec![DW_OP_FBREG];
            signed(&mut expression, local.frame_offset);
            varint(&mut body, expression.len() as u64);
            body.extend_from_slice(&expression);
        }
        // **The promoted ones come last.** A value with a home over a range is a *location list*: `DW_AT_location`
        // with `DW_FORM_sec_offset` names an offset into `.debug_loclists`, where one entry says "from this address
        // to that one, in this register" and a zero kind ends the list. A value with neither is the same DIE
        // without `DW_AT_location` at all, which is how another compiler spells the same thing (`M11.4c`).
        // **Parameters first, then the locals** - the order a debugger's own listing uses - and one loop body, so
        // the only difference between the two kinds is which abbreviation code names their tag (`M241`).
        let described = function
            .parameters
            .iter()
            .map(|local| (local, true))
            .chain(function.promoted.iter().map(|local| (local, false)));
        for (local, parameter) in described {
            // **The register is resolved before anything is written.** The first version wrote the list's two
            // addresses and *then* discovered the register had no DWARF number, and the `continue` left an
            // unterminated list in the section - which is one reader error per such variable, 57 of them on a
            // program with a CRT (`M235`).
            // **Nothing is dropped.** A register DWARF has no number for makes the value look like one with no
            // home - a DIE with a name and a type - because a list naming the wrong register would be worse than
            // the silence it replaces.
            // **Each stretch whose register DWARF can name becomes one entry.** A stretch it cannot name is left
            // out rather than mislabelled, which is why this filters instead of failing (`M235`, `M242`).
            let locations: Vec<(u8, u64, u64)> = local
                .locations
                .iter()
                .filter_map(|location| {
                    dwarf_register(location.register)
                        .map(|register| (register, location.start, location.end))
                })
                .collect();
            varint(
                &mut body,
                match (parameter, locations.is_empty()) {
                    (false, false) => 5,
                    (false, true) => 6,
                    (true, false) => 7,
                    (true, true) => 8,
                },
            );
            text(&mut body, &local.name);
            let index = types
                .iter()
                .position(|(label, _, _)| *label == local.type_label)
                .expect("the type was collected above");
            body.extend_from_slice(&offset_of[index].to_le_bytes());
            // **DWARF 5, and the offset is absolute in the section** - a constructed control showed this
            // reader wants exactly that: `.debug_loc` in a version-4 unit is not implemented for COFF at all,
            // while a `.debug_loclists` list addressed this way is accepted (`M236`).
            if !locations.is_empty() {
                body.extend_from_slice(&(loc.len() as u32).to_le_bytes());
                for (register, start, end) in locations {
                    loc.push(DW_LLE_START_END);
                    loc.extend_from_slice(&start.to_le_bytes());
                    loc.extend_from_slice(&end.to_le_bytes());
                    // **One byte of expression**: `DW_OP_reg0` + n carries its register in the opcode and has no
                    // operand. Declaring two read the terminator as part of the expression and left the list
                    // unterminated - the same off-by-one the constructed control had (`M236`).
                    loc.push(1);
                    loc.push(DW_OP_REG0 + register);
                }
                loc.push(DW_LLE_END_OF_LIST);
            }
        }
        varint(&mut body, 0); // end of the function's children
    }
    varint(&mut body, 0); // end of the compile unit's children

    let mut bytes = Vec::new();
    // **The seven bytes of header that follow the length are inside it** (DWARF 2.2.2). Writing `body.len()`
    // left the unit three bytes short of its contents and a reader found a second unit (`M221`).
    // **A version-5 unit header is not a version-4 one**: the unit *type* comes before the address size, and a
    // reader that found version 4's layout here said "the unit type encoding is not valid" (`M236`).
    let counted = body.len() + 2 + 1 + 1 + 4;
    bytes.extend_from_slice(&(counted as u32).to_le_bytes());
    bytes.extend_from_slice(&5u16.to_le_bytes()); // DWARF version 5
    bytes.push(DW_UT_COMPILE);
    bytes.push(8); // address size
    bytes.extend_from_slice(&0u32.to_le_bytes()); // abbreviation table offset
    bytes.extend_from_slice(&body);
    bytes
}

/// The line-number program: a header naming the files, then one row per address.
fn line_program(files: &[String], lines: &[LineRow], end: u64) -> Vec<u8> {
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
    let mut address = 0u64;
    let mut line = 1u32;
    let mut file = 0u16;
    let mut previous: Option<(u64, u32, u16)> = None;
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
            varint(&mut program, row.address - address);
            address = row.address;
        }
        program.push(DW_LNS_COPY);
    }
    // The sequence has to end past the last row, or a debugger looks for a line beyond it and finds
    // the one it just left.
    if end > address {
        program.push(DW_LNS_ADVANCE_PC);
        varint(&mut program, end - address);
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
        let sections = sections("t.c", &["t.c".to_string()], &[], 0, 0x66, &[], &[]);
        let info = &sections.info;
        let length = u32::from_le_bytes([info[0], info[1], info[2], info[3]]) as usize;
        assert_eq!(
            length + 4,
            info.len(),
            "the unit is its length and the four bytes that state it"
        );
        // Header: version, abbreviation offset, address size. Then the abbreviation code, the name
        // ("t.c" and its NUL), `stmt_list`, `low_pc`, `high_pc`.
        // **Version 5, and its header has a byte version 4 did not**: the unit type stands between the version
        // and the address size, which is why the offsets below moved by one (`M236`).
        assert_eq!(&info[4..6], &[5, 0], "version 5");
        assert_eq!(
            info[6], DW_UT_COMPILE,
            "a compile unit, named by the unit type"
        );
        assert_eq!(info[7], 8, "address size");
        assert_eq!(&info[12..13], &[1], "abbreviation code 1");
        assert_eq!(&info[13..17], b"t.c\0");
        let stmt_list_at = 17;
        assert_eq!(&info[stmt_list_at..stmt_list_at + 4], &[0, 0, 0, 0]);
        let low_pc_at = stmt_list_at + 4;
        assert_eq!(&info[low_pc_at..low_pc_at + 8], &[0; 8]);
        let high_pc_at = low_pc_at + 8;
        assert_eq!(
            &info[high_pc_at..high_pc_at + 8],
            &0x66u64.to_le_bytes(),
            "the high address is the text's length, in its own field"
        );
        // Since the unit has children (`M11.4a` closes it with a null), one byte follows `high_pc`: the
        // abbreviation code of the terminator. Nothing else may.
        assert_eq!(
            high_pc_at + 8 + 1,
            info.len(),
            "the null that ends the children, and nothing else"
        );
        assert_eq!(
            info[high_pc_at + 8],
            0,
            "a zero abbreviation code ends the child list"
        );
    }

    #[test]
    fn one_global_puts_a_type_and_a_variable_where_the_offsets_say() {
        // **The name is long on purpose.** The first version of this test used `"t.c"` and passed while the
        // product failed: every offset below is derived from the length of the unit's name, so a four-byte
        // name hid an error that only a real path shows. A test whose fixture hides the variable is a test of
        // the fixture (`M223`).
        let global = GlobalVariable {
            name: "counter".to_owned(),
            type_label: "int".to_owned(),
            size: 4,
            encoding: 0x05,
            offset: 0,
        };
        let unit_name = "C:/projects/example/src/main.c";
        let info = sections(
            unit_name,
            &[unit_name.to_owned()],
            &[],
            0,
            0x10,
            &[(&global, 0x1234)],
            &[],
        )
        .info;
        let length = u32::from_le_bytes([info[0], info[1], info[2], info[3]]) as usize;
        assert_eq!(
            length + 4,
            info.len(),
            "the unit is its length and the four bytes that state it"
        );
        // Find the children by what they *are*, not by where a computation says they should be: the type DIE
        // is the one whose name is `int`, and the variable is the one whose name is `counter`.
        let int_at = info
            .windows(4)
            .position(|window| window == b"int\0")
            .expect("the base type's name");
        assert_eq!(
            info[int_at - 1],
            2,
            "a base type's abbreviation code stands before its name"
        );
        assert_eq!(info[int_at + 4], 0x05, "signed");
        assert_eq!(info[int_at + 5], 4, "four bytes");
        let counter_at = info
            .windows(8)
            .position(|window| window == b"counter\0")
            .expect("the object's name");
        assert_eq!(info[counter_at - 1], 3, "then the object");
        // The type reference is a four-byte unit-relative offset (`DW_FORM_ref4`): where the type DIE's
        // abbreviation code stands.
        let reference = counter_at + 8; // "counter" and its NUL
        let type_offset = u32::from_le_bytes(info[reference..reference + 4].try_into().unwrap());
        assert_eq!(
            type_offset,
            (int_at - 1) as u32,
            "the reference points at the type's abbreviation code"
        );
        assert_eq!(
            info[reference + 4],
            9,
            "then an expression: nine bytes long"
        );
        assert_eq!(info[reference + 5], DW_OP_ADDR);
        assert_eq!(
            &info[reference + 6..reference + 14],
            &0x1234u64.to_le_bytes()
        );
        assert_eq!(info[info.len() - 1], 0, "a zero code ends the children");
    }

    #[test]
    fn a_function_carries_its_frame_resident_locals() {
        // **This path had no test and no caller**: every writer passed an empty function list while the DIE
        // emission was written, so nothing exercised it (`M226` review). A test that builds one function and
        // reads the bytes back is the smallest thing that would notice a mistake in it.
        let function = FunctionDebug {
            name: "f".to_owned(),
            low_pc: 0x1000,
            high_pc: 0x1010,
            locals: vec![LocalVariable {
                name: "x".to_owned(),
                type_label: "int".to_owned(),
                size: 4,
                encoding: DW_ATE_SIGNED,
                frame_offset: -8,
            }],
            promoted: Vec::new(),
            parameters: Vec::new(),
        };
        let info = sections(
            "t.c",
            &["t.c".to_owned()],
            &[],
            0x1000,
            0x1010,
            &[],
            &[function],
        )
        .info;
        let length = u32::from_le_bytes([info[0], info[1], info[2], info[3]]) as usize;
        assert_eq!(length + 4, info.len());

        // The base type, then the subprogram, then the local inside it, then two zero codes: the local's
        // parent's children end, and the unit's do.
        let int_at = info
            .windows(4)
            .position(|window| window == b"int\0")
            .expect("the base type's name");
        let type_code_at = int_at - 1;
        let function_at = info
            .windows(2)
            .position(|window| window == b"f\0")
            .expect("the function's name")
            - 1;
        assert_eq!(info[function_at], 4, "a subprogram's abbreviation code");
        let after_name = function_at + 3; // the code, `f`, and its NUL
        assert_eq!(
            &info[after_name..after_name + 8],
            &0x1000u64.to_le_bytes(),
            "the function's address"
        );
        assert_eq!(
            &info[after_name + 8..after_name + 16],
            &0x10u64.to_le_bytes(),
            "its length, not its end"
        );
        // The frame base: an expression of two bytes, `DW_OP_breg7` and a zero operand.
        let frame_base = after_name + 16;
        assert_eq!(info[frame_base], 2, "the expression's length");
        assert_eq!(info[frame_base + 1], DW_OP_BREG7);
        assert_eq!(info[frame_base + 2], 0);

        let local_at = frame_base + 3;
        assert_eq!(info[local_at], 3, "the local's abbreviation code");
        assert_eq!(&info[local_at + 1..local_at + 3], b"x\0");
        let reference = u32::from_le_bytes(info[local_at + 3..local_at + 7].try_into().unwrap());
        assert_eq!(
            reference, type_code_at as u32,
            "the local's type is the shared one"
        );
        // The location: two bytes, `DW_OP_fbreg`, and the offset as a signed LEB128 - so `-8` is one byte.
        assert_eq!(info[local_at + 7], 2);
        assert_eq!(info[local_at + 8], DW_OP_FBREG);
        assert_eq!(info[local_at + 9], 0x78, "-8 in a signed LEB128");
        assert_eq!(
            &info[info.len() - 2..],
            &[0, 0],
            "both child lists are closed"
        );
    }

    #[test]
    fn a_promoted_local_is_a_location_list_of_one_range() {
        // **The shape `11.4c` will fill**: a variable that lives in a register over a stretch gets an offset into
        // `.debug_loc`, and the list says "from this address to that one, in this register" with a zero pair to
        // end it. Written here because a path no caller reaches yet is a path nothing checks - the lesson of
        // `M226`'s review, applied before the caller exists rather than after.
        let function = FunctionDebug {
            name: "f".to_owned(),
            low_pc: 0x1000,
            high_pc: 0x1010,
            locals: Vec::new(),
            promoted: vec![PromotedVariable {
                name: "x".to_owned(),
                type_label: "int".to_owned(),
                size: 4,
                encoding: DW_ATE_SIGNED,
                // `rcx`, by the encoding number this back end uses: DWARF calls it 2, not 1. The first
                // version of this test used `rbx`, whose two numbers agree, so it could not see the
                // difference - and every other register would have been mislabelled.
                locations: vec![VariableLocation {
                    register: 1,
                    start: 0x1004,
                    end: 0x100c,
                }],
            }],
            parameters: Vec::new(),
        };
        let sections = sections(
            "t.c",
            &["t.c".to_owned()],
            &[],
            0x1000,
            0x1010,
            &[],
            &[function],
        );
        // The variable's DIE: code 5, its name, its type, and an offset into `.debug_loc`.
        let info = &sections.info;
        let x_at = info
            .windows(2)
            .position(|window| window == b"x\0")
            .expect("the variable's name");
        assert_eq!(info[x_at - 1], 5, "the list-carrying abbreviation");
        let after_type = x_at + 2 + 4; // the name, then the four-byte type reference
                                       // **The list starts after the section's own header** - twelve bytes: length, version 5, address size,
                                       // segment size, offset-entry count - and the DIE names it absolutely, which is the convention this
                                       // reader accepts (`M236`).
        let offset = u32::from_le_bytes(info[after_type..after_type + 4].try_into().unwrap());
        assert_eq!(offset, 12, "the first list starts after the header");
        let loc = &sections.loc;
        assert_eq!(&loc[4..6], &[5, 0], "the section says DWARF 5");
        let at = offset as usize;
        assert_eq!(
            loc[at], DW_LLE_START_END,
            "an entry bounded by two addresses"
        );
        assert_eq!(
            &loc[at + 1..at + 9],
            &0x1004u64.to_le_bytes(),
            "the range's start"
        );
        assert_eq!(&loc[at + 9..at + 17], &0x100cu64.to_le_bytes(), "its end");
        assert_eq!(
            loc[at + 17],
            1,
            "the expression is one byte: `DW_OP_reg0 + n` has no operand"
        );
        assert_eq!(
            loc[at + 18],
            DW_OP_REG0 + 2,
            "`rcx` is DWARF's register 2, though its x86-64 encoding number is 1"
        );
        assert_eq!(
            loc[at + 19],
            DW_LLE_END_OF_LIST,
            "and a zero kind ends the list"
        );
    }

    #[test]
    fn a_location_opens_after_the_operation_that_defines_it() {
        // The measured defect: `int x = n * 2;` read as 21 in gdb, which is `n`'s content in the register the value
        // would take - because the range opened at the writing operation, before it had run (`M240`).
        let address = |index: usize| index as u64 * 8;
        assert_eq!(
            location_range((0, 5), address),
            Some((8, 48)),
            "the list runs from the end of the defining operation to the end of the last use"
        );
        // **The case the review measured**: a value defined and used immediately is live during its use, so it keeps
        // a location - one operation wide, not none. Dropping it made `print y` say `optimized out` at `return y`.
        assert_eq!(
            location_range((3, 4), address),
            Some((32, 40)),
            "a value used by the very next operation is available there"
        );
        // **An assertion written before the review recorded the bug it was supposed to catch**: it said a value
        // used by the next operation has no range, which is the behaviour that made `print y` say `optimized out`.
        assert_eq!(
            location_range((0, 1), address),
            Some((8, 16)),
            "a value whose only live point is the next operation is available over that operation"
        );
        assert_eq!(
            location_range((4, 4), address),
            None,
            "a value with no live extent has no range at all"
        );
    }

    #[test]
    fn a_promoted_local_without_a_location_says_so_by_saying_nothing() {
        // A variable with no home keeps its DIE and loses its `DW_AT_location` - the form `clang -O2` emits for the
        // same variable. An *empty location list* looked equivalent and is not: `gdb` reads it as
        // `Symbol b is multi-location:` with nothing after the colon and refuses `ptype b` (`M240` review 3).
        let function = FunctionDebug {
            name: "f".to_owned(),
            low_pc: 0x1000,
            high_pc: 0x1010,
            locals: Vec::new(),
            promoted: vec![PromotedVariable {
                name: "b".to_owned(),
                type_label: "int".to_owned(),
                size: 4,
                encoding: DW_ATE_SIGNED,
                locations: Vec::new(),
            }],
            parameters: Vec::new(),
        };
        let sections = sections(
            "t.c",
            &["t.c".to_owned()],
            &[],
            0x1000,
            0x1010,
            &[],
            &[function],
        );
        let info = &sections.info;
        let at = info
            .windows(2)
            .position(|window| window == b"b\0")
            .expect("the variable's name, so the DIE is still written");
        assert_eq!(
            info[at - 1],
            6,
            "abbreviation 6 - a variable with a name and a type and no location"
        );
        assert_eq!(
            sections.loc.len(),
            12,
            "and nothing was added to `.debug_loclists`: the section is its own header alone"
        );
    }

    #[test]
    fn adjacent_stretches_in_one_register_are_one_entry() {
        let at = |start, end, register| VariableLocation {
            register,
            start,
            end,
        };
        assert_eq!(
            coalesced(vec![at(0x10, 0x20, 3), at(0x20, 0x30, 3)]),
            vec![at(0x10, 0x30, 3)],
            "a value written twice in a row is one stretch, not two saying the same thing"
        );
        assert_eq!(
            coalesced(vec![at(0x10, 0x20, 3), at(0x20, 0x30, 4)]),
            vec![at(0x10, 0x20, 3), at(0x20, 0x30, 4)],
            "a change of register is a genuine boundary"
        );
        assert_eq!(
            coalesced(vec![at(0x20, 0x30, 3), at(0x10, 0x20, 3)]),
            vec![at(0x10, 0x30, 3)],
            "and the stretches are put in program order before they are merged"
        );
        assert_eq!(
            coalesced(vec![at(0x10, 0x20, 3), at(0x18, 0x30, 3)]),
            vec![at(0x10, 0x30, 3)],
            "an overlap is one stretch too"
        );
    }

    #[test]
    fn a_parameter_is_its_own_tag_and_comes_before_the_locals() {
        // **A parameter is not a local.** It arrived in a register and was never assigned, so a debugger lists it
        // apart from the variables - and `DW_TAG_formal_parameter` is how one says that. Measured in `gdb`:
        // `ptype n` answered `type = int` for a parameter whose value has a register (`M241`).
        let parameter = |name: &str, locations| PromotedVariable {
            name: name.to_owned(),
            type_label: "int".to_owned(),
            size: 4,
            encoding: DW_ATE_SIGNED,
            locations,
        };
        let function = FunctionDebug {
            name: "f".to_owned(),
            low_pc: 0x1000,
            high_pc: 0x1010,
            locals: Vec::new(),
            promoted: vec![parameter("local", Vec::new())],
            parameters: vec![
                parameter(
                    "n",
                    vec![VariableLocation {
                        register: 0,
                        start: 0x1000,
                        end: 0x1008,
                    }],
                ),
                parameter("m", Vec::new()),
            ],
        };
        let sections = sections(
            "t.c",
            &["t.c".to_owned()],
            &[],
            0x1000,
            0x1010,
            &[],
            &[function],
        );
        let info = &sections.info;
        let at = |name: &[u8]| {
            info.windows(name.len())
                .position(|window| window == name)
                .expect("the name is in the unit")
        };
        let named = at(b"n\0");
        assert_eq!(
            info[named - 1],
            7,
            "a parameter with a location is abbreviation 7, not the variable's 5"
        );
        assert_eq!(
            info[at(b"m\0") - 1],
            8,
            "and one without a location is 8, not 6"
        );
        assert_eq!(info[at(b"local\0") - 1], 6, "the local keeps its own codes");
        assert!(
            named < at(b"local\0"),
            "the parameter's DIE comes before the local's: {named} vs {}",
            at(b"local\0")
        );
        // The parameter's list is an ordinary one: a range and the register that holds it.
        assert_eq!(sections.loc[12], DW_LLE_START_END, "the first list entry");
        assert_eq!(
            &sections.loc[13..21],
            &0x1000u64.to_le_bytes(),
            "the parameter's range starts at the function's first address"
        );
    }

    #[test]
    fn the_two_register_numberings_are_reconciled_in_one_place() {
        // Every register this back end can allocate, and what DWARF calls it. The values are the DWARF x86-64
        // table, not a guess: rax 0, rdx 1, rcx 2, rbx 3, rsi 4, rdi 5, rbp 6, rsp 7, r8-r15 8-15.
        let expected = [0, 2, 1, 3, 7, 6, 4, 5, 8, 9, 10, 11, 12, 13, 14, 15];
        for (encoding, dwarf) in expected.iter().enumerate() {
            assert_eq!(
                dwarf_register(encoding as u8),
                Some(*dwarf),
                "encoding {encoding} is DWARF register {dwarf}"
            );
        }
        assert_eq!(dwarf_register(16), None, "and there is no seventeenth");
    }

    #[test]
    fn the_header_says_what_the_program_assumes() {
        // Everything below indexes into this header, and a reader that disagrees about `line_base`,
        // `line_range` or `opcode_base` decodes the same bytes into different lines - so the constants
        // are asserted, not just written.
        let sections = sections("t.c", &["t.c".to_string()], &[], 0, 0, &[], &[]);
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
        let sections = sections("t.c", &["t.c".to_string()], &[], 0, 16, &[], &[]);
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
