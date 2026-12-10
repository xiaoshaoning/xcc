//! The object file: a `.text` section, a `.data` section when the program has objects in it, the
//! unwinder's `.pdata`/`.xdata` when any function has a prologue, the symbols those define, the ones
//! the file needs, and the relocations that tie them together.
//!
//! COFF's shape is fixed and old: a 20-byte file header, a 40-byte header per section, the section
//! bytes, a relocation per place that needs a symbol, then an 18-byte record per symbol with a
//! string table for names longer than eight bytes. What is written here is the subset `lld-link`
//! needs to link `main` and nothing else - which is the whole of this slice's claim.

use super::codeview;
use super::dwarf;
use super::encode::{self, Relocation};
use super::regalloc::{self, Allocation};
use super::MachineFunction;

/// The machine type for x86-64.
const MACHINE_AMD64: u16 = 0x8664;
/// `IMAGE_SCN_CNT_CODE | IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_MEM_READ`.
const TEXT_FLAGS: u32 = 0x6000_0020;
/// `IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ`: what a table of numbers nobody
/// writes is.
const DATA_READ_ONLY_FLAGS: u32 = 0x4000_0040;
/// `IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE`, aligned to sixteen
/// bytes. A string literal lives here as readily as a mutable counter, so the section is writable for
/// the second - and readable for both, which is the flag that is easy to leave out and that no test
/// would notice while a linker still mapped the section read-write.
const DATA_FLAGS: u32 = 0xC050_0040;
/// `IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ`, four-byte aligned: the unwinder's two
/// tables, which are read and never executed.
const UNWIND_FLAGS: u32 = 0x4020_0040;
/// A debug section: read-only initialized data that a linker may discard
/// (`IMAGE_SCN_MEM_DISCARDABLE`), which is what `clang`'s own `.debug_*` sections carry.
pub(crate) const DEBUG_FLAGS: u32 = 0x4200_0040;

/// **How COFF spells a name in its eight-byte field**, and the two spellings differ by what the name
/// belongs to. A *section* longer than eight bytes is `/N`: the ASCII offset of the name in the file's string
/// table. A *symbol* is four zero bytes and the offset as a `u32` in the last four - no slash, no text. This
/// rule was spelled in four places once `M222` needed it in the image writer as well, and the fourth copy is
/// where a rule like that goes wrong.
pub(crate) fn section_name_field(name: &str, long: Option<u32>) -> [u8; 8] {
    let mut field = [0u8; 8];
    match long {
        Some(offset) => {
            let spelled = format!("/{offset}");
            field[..spelled.len()].copy_from_slice(spelled.as_bytes());
        }
        None => field[..name.len()].copy_from_slice(name.as_bytes()),
    }
    field
}

/// The symbol-table spelling: see [`section_name_field`].
pub(crate) fn symbol_name_field(name: &str, long: Option<u32>) -> [u8; 8] {
    let mut field = [0u8; 8];
    match long {
        Some(offset) => field[4..].copy_from_slice(&offset.to_le_bytes()),
        None => field[..name.len()].copy_from_slice(name.as_bytes()),
    }
    field
}

/// Append a name to a string table, giving the offset it landed at.
pub(crate) fn append_string(strings: &mut Vec<u8>, name: &str) -> u32 {
    let offset = strings.len() as u32;
    strings.extend_from_slice(name.as_bytes());
    strings.push(0);
    offset
}
/// `IMAGE_SCN_LNK_INFO`'s absence is the default for code; this is the "4-byte relative" reloc.
const REL32: u16 = 0x0004;
/// `IMAGE_REL_AMD64_ADDR32NB`: a thirty-two-bit address relative to the image's start, which is what
/// the exception directory's entries hold.
const ADDR32NB: u16 = 0x0003;
/// `IMAGE_REL_AMD64_ADDR64`: a sixty-four-bit absolute address. A global's initialiser may hold the
/// address of another object - `char *p = "hello"` - and this is how the linker is told which one.
const ADDR64: u16 = 0x0001;
/// `IMAGE_SYM_CLASS_EXTERNAL`.
const EXTERNAL: u8 = 2;
/// `IMAGE_SYM_CLASS_STATIC`, which is what a section symbol is.
const STATIC: u8 = 3;
/// `IMAGE_SYM_DTYPE_FUNCTION`, in the top byte of the type field.
const FUNCTION: u16 = 0x20;

/// Everything a program keeps in memory that is not code: the bytes, the objects inside them, and
/// the names it only declares.
#[derive(Debug, Default)]
pub(crate) struct Data {
    /// The section's bytes, each object laid out at its own alignment.
    pub bytes: Vec<u8>,
    /// The strictest alignment any object in those bytes asks for. A linker concatenating units
    /// has to start this one there: `jmp_buf` is `_Alignas(16)`, and a unit placed at an 8-byte
    /// boundary made `__intrinsic_setjmp`'s `movdqa` fault on a program that had worked - adding
    /// eight bytes to the C runtime moved the program's data.
    pub align: u32,
    /// The objects in it.
    pub symbols: Vec<DataSymbol>,
    /// Names the file needs from somewhere else.
    pub undefined: Vec<String>,
    /// The places in those bytes that hold an address rather than a value.
    pub relocations: Vec<DataRelocation>,
}

/// One address inside the data section.
#[derive(Debug)]
pub(crate) struct DataRelocation {
    /// Where it goes, in bytes from the section's start.
    pub offset: u32,
    /// The symbol whose address it is.
    pub symbol: String,
    /// How many bytes into it: written into the field, because that is what an `IMAGE_REL_AMD64_
    /// ADDR64` means - the linker's answer is `S + A` and `A` is what the bytes already hold.
    pub addend: i64,
}

/// One object in the data section.
#[derive(Debug)]
pub(crate) struct DataSymbol {
    /// How many bytes it is, and how strictly it must start: a thread-local one is copied into a
    /// block per thread, and the block has to give each object the same alignment `.data` did.
    pub size: u32,
    pub align: u32,
    /// Whether it has thread storage duration: its address is not a link-time constant, and the
    /// program reaches it through the runtime's per-thread block instead of through `.data`.
    pub thread: bool,
    /// Its link name.
    pub name: String,
    /// Where it starts within the section.
    pub offset: u32,
    /// Whether the name is visible outside this translation unit.
    pub external: bool,
    /// Whether this is a *tentative* definition - `int shared;` at file scope, which C99 6.9.2p2
    /// says behaves as if it were one definition initialised to zero. Tentative definitions may
    /// appear in every unit of a program; a real one may appear in exactly one, which is what the
    /// linker's duplicate check reads this for.
    pub tentative: bool,
}

/// One function: where its code went, and which symbols it defines.
pub(crate) struct Placed {
    /// Its link name.
    pub name: String,
    /// Whether the name is visible outside this translation unit: what a `static` function is not.
    pub external: bool,
    /// Where it starts within `.text`.
    pub start: u32,
    /// The places in its code that name a symbol.
    pub relocations: Vec<Relocation>,
}

/// One function as the unwinder needs to find it: where its code is, and the bytes that describe what
/// its prologue did.
pub(crate) struct FunctionUnwind {
    /// Its link name, whose address `.pdata`'s begin and end are.
    pub name: String,
    /// Which unit it belongs to, because a `static` function's name is only unique in its own unit:
    /// a program linking two units that each define `static int helper(void)` has two of them.
    /// A single image's own copy of this is unit zero, which is the only unit it has.
    pub unit: usize,
    /// How long its code is.
    pub size: u32,
    /// The `UNWIND_INFO` that describes it.
    pub info: Vec<u8>,
}

/// What one translation unit comes to before it is written: the sections and the relocations that tie
/// them together. The object writer fills the relocations in with the linker's help; the loader fills
/// them in itself, which is why the two halves are separate.
pub(crate) struct Image {
    /// The code section.
    pub text: Vec<u8>,
    /// The functions in it.
    pub functions: Vec<Placed>,
    /// The data section, which the image owns so the loader can keep it.
    pub data: Data,
    /// Every function whose prologue did anything, in the order the functions were placed - which is
    /// ascending address, the order `.pdata` requires.
    pub unwind: Vec<FunctionUnwind>,
    /// Where each operation begins in `.text`, and the source it came from: the address-to-line
    /// table a debugger or a crash lookup wants, collected where the addresses are still being
    /// decided.
    pub lines: Vec<(u32, crate::diag::Span)>,
    /// Every defined file-scope object a debugger can print, with the C facts about it and where it sits in
    /// `.data`. Filled by `assemble` from the descriptions the front end supplied (`M11.4a`).
    pub globals: Vec<dwarf::GlobalVariable>,
    /// Every function with the locals that live in its frame, ready for the debug information: the addresses
    /// here are section-relative, and the writers add what they know (`M11.4b`).
    pub functions_debug: Vec<dwarf::FunctionDebug>,
}

/// `.xdata` and `.pdata`, laid out once for both consumers: the object writer turns the entries into
/// relocations and the loader turns them into addresses. Two layouts would be two chances to disagree
/// with the unwinder.
pub(crate) struct UnwindLayout {
    /// Every function's `UNWIND_INFO`, four-byte aligned as the format asks.
    pub xdata: Vec<u8>,
    /// The entries, in ascending address.
    pub entries: Vec<UnwindEntry>,
}

/// One `.pdata` entry, before anything has said where the sections will be.
pub(crate) struct UnwindEntry {
    /// The function whose address `begin` and `end` are relative to.
    pub name: String,
    /// The unit that function belongs to, which is what makes its name resolvable.
    pub unit: usize,
    /// Its length: `end` is its address plus this.
    pub size: u32,
    /// Where its `UNWIND_INFO` starts in `.xdata`.
    pub info: u32,
}

/// Lay out the unwinder's data.
pub(crate) fn unwind_layout(unwind: &[FunctionUnwind]) -> UnwindLayout {
    let mut xdata = Vec::new();
    let mut entries = Vec::new();
    for function in unwind {
        while xdata.len() % 4 != 0 {
            xdata.push(0);
        }
        entries.push(UnwindEntry {
            name: function.name.clone(),
            unit: function.unit,
            size: function.size,
            info: xdata.len() as u32,
        });
        xdata.extend_from_slice(&function.info);
    }
    UnwindLayout { xdata, entries }
}

/// What one pass of the encoder produces: the image, and **where each function's values ended up**.
///
/// The two are one result rather than two calls because one loop over the functions makes both, and
/// `--explain` is the only reader of the second: a caller that will not show anybody can ignore it,
/// and a caller that will cannot ask for it from a second scan.
pub(crate) struct Assembled {
    pub image: Image,
    /// One per function, in the order `assemble` was given them.
    pub allocations: Vec<Allocation>,
}

/// Encode every function into one image.
/// `described` says which file-scope objects the source *named* and what C type each has: the back end knows
/// where an object landed, and only the front end knows what to call it.
pub(crate) fn assemble(
    functions: &[MachineFunction],
    data: Data,
    described: &[dwarf::GlobalVariable],
) -> Assembled {
    // **The offset comes from here, the name and type from the caller.** A `static` and an external object
    // are both in `data.symbols`; a description with no symbol is an object the program never defined, and an
    // object with no description is the compiler's own (`.str0`) and not a name a debugger should show.
    let globals: Vec<dwarf::GlobalVariable> = described
        .iter()
        .filter_map(|global| {
            let symbol = data
                .symbols
                .iter()
                .find(|symbol| symbol.name == global.name && !symbol.thread)?;
            Some(dwarf::GlobalVariable {
                offset: symbol.offset,
                ..(*global).clone()
            })
        })
        .collect();
    let mut functions_debug: Vec<dwarf::FunctionDebug> = Vec::with_capacity(functions.len());
    let mut allocations = Vec::with_capacity(functions.len());
    let mut text = Vec::new();
    let mut placed = Vec::new();
    let mut unwind = Vec::new();
    let mut lines = Vec::new();
    for function in functions {
        let allocation = regalloc::allocate(function);
        let encoded = encode::function(function, &allocation);
        placed.push(Placed {
            name: function.name.clone(),
            external: function.external,
            start: text.len() as u32,
            relocations: encoded.relocations,
        });
        if let Some(described) = &encoded.unwind {
            unwind.push(FunctionUnwind {
                name: function.name.clone(),
                unit: 0,
                size: encoded.code.len() as u32,
                info: unwind_info(described),
            });
        }
        // The encoder's offsets are the function's; the object's are the section's.
        let start = text.len() as u32;
        lines.extend(
            encoded
                .lines
                .iter()
                .map(|(offset, span)| (start + offset, *span)),
        );
        // **A local's location is `rsp + body_base + slot_offset`**, which is the arithmetic `Op::LoadLocal`
        // already does - the same number from the same place, so the debug information and the code cannot
        // disagree about where a local is. A function that moves `rsp` (a VLA, an `alloca`) is skipped: its
        // frame base stops being constant, and a location that is right for part of a function is worse than
        // none.
        // **A value with no home is still described** - name and type, no `DW_AT_location` - so the source's
        // declarations reach the CU even where their values cannot. A debugger still refuses to *name* such a
        // variable, and does so for `clang -O2` too (`M240` review 3).
        let describe = |local: &super::PromotedLocal| {
            let address = |index: usize| -> u64 {
                encoded
                    .lines
                    .get(index)
                    .map_or(encoded.code.len() as u64, |(at, _)| u64::from(*at))
            };
            // **One entry per value**, in the order the values were written: a name assigned once has one, a name
            // assigned again has several, and a value with no home or no extent contributes none. A stretch that
            // is left out says "not available then", which is true; a stretch filled in with the previous value
            // would not be (`M242`).
            let locations = local
                .values
                .iter()
                .filter_map(|value| {
                    let register = match allocation.live_location(*value) {
                        Some(regalloc::Location::Register(register)) => register.0,
                        _ => return None,
                    };
                    let range = allocation.ranges.get(value.0 as usize).copied().flatten()?;
                    let (start, end) = dwarf::location_range(range, address)?;
                    Some(dwarf::VariableLocation {
                        register,
                        start,
                        end,
                    })
                })
                .collect();
            dwarf::PromotedVariable {
                name: local.name.clone(),
                type_label: local.type_label.clone(),
                size: local.size,
                encoding: local.encoding,
                locations: dwarf::coalesced(locations),
            }
        };
        if !function.dynamic_stack {
            functions_debug.push(dwarf::FunctionDebug {
                name: function.name.clone(),
                low_pc: u64::from(start),
                high_pc: u64::from(start) + encoded.code.len() as u64,
                // **The promoted ones, with the allocator's answer for each value.** A value's home says which
                // register it is in; its range says over which operations; `Encoded::lines` turns an operation
                // index into an address, one entry per operation (`M11.4c`).
                // **One description for both lists**: a parameter and a promoted local are the same three
                // facts - a name, a type, and the value `cir` gave them - so where the value lives is one
                // computation, and the debug information cannot describe one kind and mislabel the other.
                promoted: function.promoted.iter().map(&describe).collect(),
                parameters: function.parameters.iter().map(describe).collect(),
                locals: function
                    .locals
                    .iter()
                    .map(|local| dwarf::LocalVariable {
                        frame_offset: i64::from(encoded.body_base) + local.frame_offset,
                        ..local.clone()
                    })
                    .collect(),
            });
        }
        // **Outside the `dynamic_stack` check**: that block decides whether the *debug information* describes a
        // function, and an allocation is what `--explain` reads for every function there is.
        allocations.push(allocation);
        text.extend_from_slice(&encoded.code);
    }
    encode::report_copies();
    super::lower::report_addresses();
    crate::cir::pass::mem2reg::report_slot_stores();
    super::lower::report_locals();
    Assembled {
        image: Image {
            text,
            functions: placed,
            lines,
            data,
            unwind,
            globals,
            functions_debug,
        },
        allocations,
    }
}

/// The `UNWIND_INFO` for one prologue: PE/COFF's four-byte header, then the operations as two-byte
/// slots in *decreasing* offset order, each one's extra data right behind it.
fn unwind_info(unwind: &encode::Unwind) -> Vec<u8> {
    debug_assert!(
        unwind.codes.iter().all(|code| code.at <= unwind.prologue),
        "an operation past the prologue it belongs to"
    );
    let mut slots: Vec<u16> = Vec::new();
    for code in unwind.codes.iter().rev() {
        let word =
            u16::from(code.at) | (u16::from(code.operation) << 8) | (u16::from(code.info) << 12);
        slots.push(word);
        if let Some(extra) = code.extra {
            slots.push(extra as u16);
            // `ALLOC_LARGE` with `op_info` 1 names a size in bytes, which takes two slots.
            if code.operation == encode::UWOP_ALLOC_LARGE && code.info == 1 {
                slots.push((extra >> 16) as u16);
            }
        }
    }
    // The count field counts two-byte slots and has to be even, because the array is read as words.
    if slots.len() % 2 == 1 {
        slots.push(0);
    }
    // Version 1, no flags; the prologue's length; the codes as words; and the fourth byte is
    // `FrameRegister:4 | FrameOffset:4` - the register an unwinder must remember when the frame is
    // not addressed from `rsp`, and its offset in sixteen-byte units, which is zero here because
    // `rbp` is set to the frame's own base.
    let frame = unwind.frame_register.map_or(0, |register| register & 0xf);
    let mut bytes = vec![1, unwind.prologue, slots.len() as u8, frame];
    for slot in slots {
        bytes.extend_from_slice(&slot.to_le_bytes());
    }
    bytes
}

/// Write an image that has already been assembled - which is what a linker holds before it has a
/// file to put it in.
pub(crate) fn write_image(
    image: &Image,
    files: &[crate::source::SourceFile],
    debug_info: bool,
) -> Vec<u8> {
    write_object(image, files, debug_info)
}

/// `value` in base 128, low group first, the high bit set on every group but the last: one byte for
/// anything under 128, which is what a delta between two operations is.
fn varint(out: &mut Vec<u8>, value: u32) {
    let mut left = value;
    loop {
        let group = (left & 0x7f) as u8;
        left >>= 7;
        if left == 0 {
            out.push(group);
            return;
        }
        out.push(group | 0x80);
    }
}

/// A signed number as an unsigned one that zigzags - `0, -1, 1, -2` become `0, 1, 2, 3` - so a small
/// negative delta is as short as a small positive one. A loop's back edge is the case.
fn zigzag(value: i32) -> u32 {
    ((value << 1) ^ (value >> 31)) as u32
}

/// One section of the object: its bytes, the names inside it, and the places that need the linker.
struct SectionOut {
    name: &'static str,
    bytes: Vec<u8>,
    flags: u32,
    /// Symbols defined *in* this section: name, offset, storage class.
    symbols: Vec<(String, u32, u8)>,
    /// Relocations of its bytes: offset, symbol, kind.
    relocations: Vec<(u32, String, u16)>,
}

/// Write an image out as a COFF object.
///
/// Every section is described the same way and written by the same loop, which is what adding
/// `.pdata` and `.xdata` needed: two hard-coded sections would have been two more copies of the same
/// fourteen lines, and four chances for one of them to be wrong.
fn write_object(image: &Image, files: &[crate::source::SourceFile], debug_info: bool) -> Vec<u8> {
    let data = &image.data;
    let has_data = !data.bytes.is_empty() || !data.symbols.is_empty();
    let layout = unwind_layout(&image.unwind);
    let mut sections = vec![SectionOut {
        name: ".text",
        flags: TEXT_FLAGS,
        bytes: image.text.clone(),
        symbols: image
            .functions
            .iter()
            .map(|function| {
                let class = if function.external { EXTERNAL } else { STATIC };
                (function.name.clone(), function.start, class)
            })
            .collect(),
        relocations: image
            .functions
            .iter()
            .flat_map(|function| {
                function
                    .relocations
                    .iter()
                    .map(|relocation| {
                        (
                            function.start + relocation.offset,
                            relocation.symbol.clone(),
                            REL32,
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .collect(),
    }];
    // `.xccmap`: where each operation begins, and the source byte range it came from - one record
    // of twelve bytes: the offset in `.text`, the span's offset, and its length. **This compiler's own
    // format**, and the smallest thing a crash address can be looked up against; `.debug_line` below is
    // the same rows published in the form `llvm-dwarfdump` and `gdb` read, and both are written because
    // they answer different questions cheaply (ours is `.text`-relative bytes, theirs is a program).
    // The line *number* is the CLI's to compute, because a span is an offset and only the source
    // file knows where its lines begin.
    if !image.lines.is_empty() {
        // **Twelve bytes a record is too many**, and this is in every object: measured on `tre`,
        // one record per operation was 207 148 bytes against 177 436 of code, and one per *line*
        // still 122 592. So the records are deltas - each relative to the one before it, as
        // `uleb128` varints, one byte for a delta under 128:
        //
        //     offset delta (>= 0)   span.start delta (zigzag: a loop goes backwards)
        //     file delta (zigzag: a macro body and its use are two files)              length
        //
        // A reader walks them in order and accumulates; a lookup takes the last record whose
        // accumulated offset is at or below the address.
        let mut bytes = Vec::with_capacity(image.lines.len() * 4);
        let mut previous: Option<(u32, u32)> = None;
        let (mut at, mut start) = (0u32, 0i32);
        let mut file = 0i32;
        for (offset, span) in &image.lines {
            // A span of no length names no line: `Span::at(0)` is what an instruction the front end
            // made up carries, and a record that says "somewhere, nowhere" is worse than no record.
            if span.len == 0 {
                continue;
            }
            let line = (span.start, span.len);
            if previous == Some(line) {
                continue;
            }
            previous = Some(line);
            varint(&mut bytes, offset - at);
            varint(&mut bytes, zigzag(span.start as i32 - start));
            varint(&mut bytes, zigzag(i32::from(span.file) - file));
            varint(&mut bytes, span.len);
            at = *offset;
            start = span.start as i32;
            file = i32::from(span.file);
        }
        sections.push(SectionOut {
            name: ".xccmap",
            flags: DATA_READ_ONLY_FLAGS,
            bytes,
            symbols: Vec::new(),
            relocations: Vec::new(),
        });
    }
    if has_data {
        // Every relocation's addend is written into the field it belongs to, because that is what an
        // `ADDR64` *means*: the linker's answer is `S + A` and `A` is what the bytes already hold.
        // The struct carries it as well, for this compiler's own linker; leaving it out of the
        // object made every address written into an object file that of the symbol's *start*.
        let mut bytes = data.bytes.clone();
        for relocation in &data.relocations {
            let at = relocation.offset as usize;
            if at + 8 <= bytes.len() {
                bytes[at..at + 8].copy_from_slice(&(relocation.addend as u64).to_le_bytes());
            }
        }
        sections.push(SectionOut {
            name: ".data",
            flags: DATA_FLAGS,
            bytes,
            symbols: data
                .symbols
                .iter()
                .map(|object| {
                    (
                        object.name.clone(),
                        object.offset,
                        if object.external { EXTERNAL } else { STATIC },
                    )
                })
                .collect(),
            relocations: data
                .relocations
                .iter()
                .map(|relocation| (relocation.offset, relocation.symbol.clone(), ADDR64))
                .collect(),
        });
    }
    if !layout.entries.is_empty() {
        // `.xdata` first, so that `.pdata`'s entries can name it: each `UNWIND_INFO` gets a symbol of
        // its own. No function has a language-specific handler, so no chain field is needed either.
        sections.push(SectionOut {
            name: ".xdata",
            flags: UNWIND_FLAGS,
            bytes: layout.xdata.clone(),
            symbols: layout
                .entries
                .iter()
                .enumerate()
                .map(|(index, entry)| (format!(".unwind{index}"), entry.info, STATIC))
                .collect(),
            relocations: Vec::new(),
        });
        // Three words per function, each an image-relative address: where the code starts, where it
        // ends, and the `UNWIND_INFO` that describes it. The end is an *addend* - the function's
        // address plus its length - which is why the length goes in as the field's contents.
        let mut pdata = Vec::new();
        for entry in &layout.entries {
            push_u32(&mut pdata, 0);
            push_u32(&mut pdata, entry.size);
            push_u32(&mut pdata, 0);
        }
        sections.push(SectionOut {
            name: ".pdata",
            flags: UNWIND_FLAGS,
            bytes: pdata,
            symbols: Vec::new(),
            relocations: layout
                .entries
                .iter()
                .enumerate()
                .flat_map(|(index, entry)| {
                    let at = (index * 12) as u32;
                    vec![
                        (at, entry.name.clone(), ADDR32NB),
                        (at + 4, entry.name.clone(), ADDR32NB),
                        (at + 8, format!(".unwind{index}"), ADDR32NB),
                    ]
                })
                .collect(),
        });
    }

    // **The line table, last**, so that nothing above it depends on a debugger's section: `.xccmap`
    // stays (our own format, cheaper to read from a crash dump) and this is the same information in the
    // form `llvm-dwarfdump` and `gdb` read (`M11.1`). Three sections, because DWARF divides them by
    // what a tool asks for: the abbreviations a unit uses, the unit itself, and its line program.
    // **`-g`, and nothing else decides**: the sections cost 23% of an object on `sqlite3.c`, so a host that
    // will not debug does not pay for them.
    if debug_info && !image.lines.is_empty() && !files.is_empty() {
        let length = u64::try_from(image.text.len()).expect("a section fits in an address");
        let globals = image
            .globals
            .iter()
            .map(|global| (global, u64::from(global.offset)))
            .collect::<Vec<_>>();
        // An object's addresses are section-relative, and DWARF carries them as sixty-four-bit values
        // because the format cannot know what a linker will add (`M224`).
        let lines: Vec<(u64, crate::diag::Span)> = image
            .lines
            .iter()
            .map(|(offset, span)| (u64::from(*offset), *span))
            .collect();
        // **The rows are built once** and handed to both formats: DWARF's line program and CodeView's line
        // subsection describe the same addresses, so a disagreement between them would be a defect with two
        // authors (`M245`).
        let (names, rows) = dwarf::line_rows(files, &lines);
        let sections_out =
            dwarf::sections_for(&names, &rows, 0, length, &globals, &image.functions_debug);
        let codeview_lines: Vec<codeview::Line> = rows
            .iter()
            .map(|row| codeview::Line {
                offset: u32::try_from(row.address).unwrap_or(u32::MAX),
                line: row.line,
                file: usize::from(row.file),
            })
            .collect();
        for (name, bytes) in [
            (".debug_abbrev", sections_out.abbrev),
            (".debug_info", sections_out.info),
            (".debug_line", sections_out.line),
            (".debug_loclists", sections_out.loc),
            // **The text's own length, not one past the last row**: an epilogue carries no line, and a
            // location list that stops early says the tail belongs to no source at all (`M245` review).
            (
                ".debug$S",
                codeview::section(
                    files,
                    &codeview_lines,
                    u32::try_from(length).unwrap_or(u32::MAX),
                ),
            ),
        ] {
            sections.push(SectionOut {
                name,
                flags: DEBUG_FLAGS,
                bytes,
                symbols: Vec::new(),
                relocations: Vec::new(),
            });
        }
    }

    // Every symbol the file has, in the order the relocation indices are numbered by: one per
    // section, then the names inside the sections, then the ones the file only needs.
    let mut symbols: Vec<(String, u32, u16, u8)> = Vec::new();
    for (index, section) in sections.iter().enumerate() {
        symbols.push((section.name.to_string(), 0, index as u16 + 1, STATIC));
    }
    for (index, section) in sections.iter().enumerate() {
        for (name, offset, class) in &section.symbols {
            symbols.push((name.clone(), *offset, index as u16 + 1, *class));
        }
    }
    let mut externals: Vec<String> = data.undefined.clone();
    for section in &sections {
        for (_, symbol, _) in &section.relocations {
            let defined = symbols.iter().any(|(name, ..)| name == symbol);
            if !defined && !externals.contains(symbol) {
                externals.push(symbol.clone());
            }
        }
    }
    for external in &externals {
        symbols.push((external.clone(), 0, 0, EXTERNAL));
    }

    let index_of = |name: &str| {
        symbols
            .iter()
            .position(|(candidate, ..)| candidate == name)
            .expect("every relocation names a symbol") as u32
    };

    // Each section's bytes are four-byte aligned in the file, and its relocations follow them.
    let header_size = 20 + 40 * sections.len();
    let mut at = header_size;
    let mut placed = Vec::new();
    for section in &sections {
        let padded = section.bytes.len().div_ceil(4) * 4;
        let bytes_at = at;
        let relocations_at = bytes_at + padded;
        placed.push((bytes_at, relocations_at, padded));
        at = relocations_at + section.relocations.len() * 10;
    }
    let symbol_table_at = at;

    let mut bytes = Vec::new();
    push_u16(&mut bytes, MACHINE_AMD64);
    push_u16(&mut bytes, sections.len() as u16);
    push_u32(&mut bytes, 0); // no timestamp, so the same source writes the same bytes
    push_u32(&mut bytes, symbol_table_at as u32);
    push_u32(&mut bytes, symbols.len() as u32);
    push_u16(&mut bytes, 0); // no optional header
    push_u16(&mut bytes, 0); // no flags

    // **A section name longer than eight bytes is an offset into the string table**, written as `/N` -
    // the form `.debug_line` (eleven bytes) needs and the one a section field cannot hold. The table is
    // built first because the offsets have to be known while the headers are written; the symbols below
    // extend the same table.
    let mut strings: Vec<u8> = vec![0, 0, 0, 0];
    let mut long_section_names: Vec<Option<u32>> = Vec::with_capacity(sections.len());
    for section in &sections {
        if section.name.len() > 8 {
            let offset = append_string(&mut strings, section.name);
            long_section_names.push(Some(offset));
        } else {
            long_section_names.push(None);
        }
    }
    // `padded` is not read here any more: the header states the section's real length, and the padding it
    // skips past is a gap (see the `SizeOfRawData` comment below).
    for ((section, (bytes_at, relocations_at, _padded)), long) in
        sections.iter().zip(&placed).zip(&long_section_names)
    {
        bytes.extend_from_slice(&section_name_field(section.name, *long));
        push_u32(&mut bytes, 0); // physical address / virtual size
        push_u32(&mut bytes, 0); // virtual address
                                 // **The real length, not the padded one.** The four-byte padding that keeps the next section's
                                 // bytes aligned is a gap in the file, and a section a tool *parses* - `.debug_info` - would
                                 // otherwise end with two zero bytes that read as a second unit with length zero: `llvm-dwarfdump
                                 // --verify` said `Units[1] - start offset: 0x46, the 16 bit unit header version is not valid`.
        push_u32(&mut bytes, section.bytes.len() as u32);
        push_u32(&mut bytes, *bytes_at as u32);
        push_u32(&mut bytes, *relocations_at as u32);
        push_u32(&mut bytes, 0); // no line numbers
        push_u16(&mut bytes, section.relocations.len() as u16);
        push_u16(&mut bytes, 0);
        push_u32(&mut bytes, section.flags);
    }

    for (section, (bytes_at, relocations_at, padded)) in sections.iter().zip(&placed) {
        bytes.extend_from_slice(&section.bytes);
        bytes.resize(bytes_at + padded, 0);
        for (offset, symbol, kind) in &section.relocations {
            push_u32(&mut bytes, *offset);
            push_u32(&mut bytes, index_of(symbol));
            push_u16(&mut bytes, *kind);
        }
        bytes.resize(relocations_at + section.relocations.len() * 10, 0);
    }
    bytes.resize(symbol_table_at, 0);

    // The symbol table, then the string table: names of eight bytes or fewer are stored in place,
    // longer ones as an offset into the table the sections already opened.
    for (name, value, section, class) in &symbols {
        if name.len() <= 8 {
            bytes.extend_from_slice(&symbol_name_field(name, None));
        } else {
            let offset = append_string(&mut strings, name);
            bytes.extend_from_slice(&symbol_name_field(name, Some(offset)));
        }
        push_u32(&mut bytes, *value);
        push_u16(&mut bytes, *section);
        // A function's type field says so; the rest is data, including the unwinder's tables.
        let ty = if *class == EXTERNAL && *section == 1 {
            FUNCTION
        } else {
            0
        };
        push_u16(&mut bytes, ty);
        bytes.push(*class);
        bytes.push(0); // no auxiliary records
    }
    let length = strings.len() as u32;
    strings[..4].copy_from_slice(&length.to_le_bytes());
    bytes.extend_from_slice(&strings);
    bytes
}

fn push_u16(bytes: &mut Vec<u8>, value: u16) {
    bytes.extend_from_slice(&value.to_le_bytes());
}

fn push_u32(bytes: &mut Vec<u8>, value: u32) {
    bytes.extend_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(text: Vec<u8>) -> Image {
        Image {
            text,
            functions: Vec::new(),
            data: Data::default(),
            unwind: Vec::new(),
            lines: Vec::new(),
            globals: Vec::new(),
            functions_debug: Vec::new(),
        }
    }

    #[test]
    fn a_data_relocation_puts_its_addend_in_the_field() {
        // `ADDR64` means `S + A`, and `A` is what the bytes already hold. An object that wrote zero
        // there would resolve every `&table[4]` to the start of `table` for any linker but this
        // compiler's own - which is what happened until this was fixed, and `clang` linking that
        // object printed `0 a 0 000` where its own build prints `4 a 10 def`.
        let mut data = Data {
            bytes: vec![0u8; 16],
            ..Data::default()
        };
        data.symbols.push(DataSymbol {
            size: 16,
            align: 1,
            thread: false,
            name: "table".into(),
            offset: 0,
            external: true,
            tentative: false,
        });
        data.relocations.push(DataRelocation {
            offset: 8,
            symbol: "table".into(),
            addend: 4,
        });
        let object = write_object(
            &Image {
                text: vec![0x90],
                functions: Vec::new(),
                data,
                unwind: Vec::new(),
                lines: Vec::new(),
                globals: Vec::new(),
                functions_debug: Vec::new(),
            },
            &[],
            // The tests here are about the object's shape, not about debug information.
            false,
        );
        // The `.data` section's bytes are the second section's, and its contents start after the
        // headers; the field at offset 8 holds the addend, little-endian.
        let field = [4u8, 0, 0, 0, 0, 0, 0, 0];
        assert!(
            object.windows(8).any(|window| window == field),
            "the addend is in the field the relocation names"
        );
    }

    #[test]
    fn an_empty_object_is_a_header_and_an_empty_section() {
        let object = write_object(&image(vec![0x90]), &[], false);
        // The machine type, and one section.
        assert_eq!(&object[..4], &[0x64, 0x86, 1, 0]);
        // Header, section header, four bytes of text, one 18-byte symbol (`.text`), and a string
        // table holding nothing but its own length.
        assert_eq!(object.len(), 20 + 40 + 4 + 18 + 4);
        // The section's name field is ".text" in eight bytes.
        assert_eq!(&object[20..28], b".text\0\0\0");
        // One byte of text, padded to four.
        assert_eq!(object[60], 0x90);
    }

    #[test]
    fn two_pushes_and_a_frame_are_described_in_decreasing_order() {
        // The shape every function with a saved register has: `push rbx` (one byte), `push r12` (two,
        // for the REX prefix), `sub rsp, 0x28` (four: `83 EC 28`... with a REX prefix, five).
        let unwind = encode::Unwind {
            prologue: 8,
            frame_register: None,
            codes: vec![
                encode::UnwindCode {
                    at: 1,
                    operation: encode::UWOP_PUSH_NONVOL,
                    info: 3,
                    extra: None,
                },
                encode::UnwindCode {
                    at: 3,
                    operation: encode::UWOP_PUSH_NONVOL,
                    info: 12,
                    extra: None,
                },
                encode::UnwindCode {
                    at: 8,
                    operation: encode::UWOP_ALLOC_SMALL,
                    info: 4,
                    extra: None,
                },
            ],
        };
        let info = unwind_info(&unwind);
        // Version 1, the prologue's length, four slots for three operations (one word each, plus the
        // padding word that makes the count even), no frame register.
        assert_eq!(&info[..4], &[1, 8, 4, 0]);
        // The operations come back to front: the subtraction first, then `push r12`, then `push rbx`.
        // `at` 8, `ALLOC_SMALL`, `op_info` 4: a 40-byte frame names itself as five eight-byte units.
        assert_eq!(u16::from_le_bytes([info[4], info[5]]), 0x4208);
        assert_eq!(u16::from_le_bytes([info[6], info[7]]), 0xC003);
        assert_eq!(u16::from_le_bytes([info[8], info[9]]), 0x3001);
        assert_eq!(u16::from_le_bytes([info[10], info[11]]), 0);
    }

    #[test]
    fn the_layout_puts_each_functions_description_four_byte_aligned() {
        let layout = unwind_layout(&[
            FunctionUnwind {
                name: "a".into(),
                unit: 0,
                size: 3,
                info: vec![1, 2, 3],
            },
            FunctionUnwind {
                name: "b".into(),
                unit: 1,
                size: 5,
                info: vec![4, 5, 6],
            },
        ]);
        // Three bytes, padded to four, then the next.
        assert_eq!(layout.xdata, vec![1, 2, 3, 0, 4, 5, 6]);
        assert_eq!(layout.entries[0].info, 0);
        assert_eq!(layout.entries[1].info, 4);
        assert_eq!(layout.entries[1].size, 5);
    }
}
